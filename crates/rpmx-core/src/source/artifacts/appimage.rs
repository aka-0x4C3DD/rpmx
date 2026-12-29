//! User-scoped `AppImage` [`SourceProvider`] with desktop entry generation and `AppImageUpdate`.

use std::collections::HashSet;
use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked, validate_op,
};
use crate::distro::is_binary_available;
use crate::events::{PlannedChange, unix_now_secs};
use crate::source::appimage_desktop::{
    collect_matching_desktop_launchers, desktop_targets_canon_bin,
};
use crate::source::appimage_external::parse_external_appimage_dirs_env;
use crate::source::staging::ArchiveStage;
use crate::source::xdg_trash::move_to_xdg_trash;
use crate::source::{
    SourceProvider, UserXdgDirs, cleanup_user_xdg_dirs, compute_sha256,
    copy_regular_file_no_symlinks, ensure_unprivileged_for_data_cleanup, is_clean_absolute_dir_var,
    is_http_url, metadata_uri, parse_rollback_id, preflight_user_xdg_dirs, regular_file_exists,
    reserve_backup_dir, resolve_user_xdg_dirs, safe_single_component,
    strip_version_and_arch_suffix, validate_sha256_hex, verified_backup_dir,
    xdg_candidates_for_name,
};
use crate::state::{
    JournalEntry, NewJournalEntry, StatePaths, StateScope, StateStore, resolve_state_paths,
};

/// Resolved managed directories for user `AppImage` storage and desktop entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppImagePaths {
    pub appimages_dir: PathBuf,
    pub applications_dir: PathBuf,
    pub state: StatePaths,
}

/// Resolves user-scoped `AppImage` paths from environment variables and XDG defaults.
#[must_use]
pub fn resolve_appimage_paths() -> AppImagePaths {
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let appimages_dir = env::var_os("RPMX_APPIMAGE_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| data_home.join("rpmx/appimages"), PathBuf::from);
    let applications_dir = env::var_os("RPMX_APPLICATIONS_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| data_home.join("applications"), PathBuf::from);

    AppImagePaths {
        appimages_dir,
        applications_dir,
        state: resolve_state_paths(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HomeExternalScan {
    Disabled,
    DefaultHomeDirs,
}

/// User-scoped `AppImage` provider (`~/.local/share/rpmx/appimages`).
pub struct AppImageProvider<'r> {
    pub(super) paths: AppImagePaths,
    xdg_dirs: UserXdgDirs,
    pub(super) home_dir: Option<PathBuf>,
    pub(super) external_dirs: Option<Vec<PathBuf>>,
    pub(super) home_external_scan: HomeExternalScan,
    has_updater: bool,
    desktop_entry: bool,
    backup_on_overwrite: bool,
    max_backups: usize,
    pub(super) runner: &'r dyn CommandRunner,
}

fn is_env_var_unset(
    get_var: &mut impl FnMut(&str) -> Option<std::ffi::OsString>,
    name: &str,
) -> bool {
    get_var(name)
        .as_deref()
        .is_none_or(std::ffi::OsStr::is_empty)
}

fn home_external_scan_policy_with(
    mut get_var: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> HomeExternalScan {
    if is_env_var_unset(&mut get_var, "RPMX_APPIMAGE_DIR")
        && is_env_var_unset(&mut get_var, "MOCK_BACKEND")
    {
        HomeExternalScan::DefaultHomeDirs
    } else {
        HomeExternalScan::Disabled
    }
}

impl<'r> AppImageProvider<'r> {
    /// Creates an [`AppImageProvider`] using paths and updater availability resolved from the environment.
    #[must_use]
    pub fn from_env(runner: &'r dyn CommandRunner) -> Self {
        let home_external_scan = home_external_scan_policy_with(|k| env::var_os(k));
        Self {
            paths: resolve_appimage_paths(),
            xdg_dirs: resolve_user_xdg_dirs(),
            home_dir: env::var_os("HOME").and_then(is_clean_absolute_dir_var),
            external_dirs: parse_external_appimage_dirs_env(),
            home_external_scan,
            has_updater: is_binary_available("AppImageUpdate"),
            desktop_entry: true,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

    /// Creates an [`AppImageProvider`] bound to explicit directory `paths` and updater flag.
    #[must_use]
    pub const fn with_paths(
        paths: AppImagePaths,
        has_updater: bool,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        Self {
            paths,
            xdg_dirs: UserXdgDirs {
                data_home: None,
                cache_home: None,
            },
            home_dir: None,
            external_dirs: None,
            home_external_scan: HomeExternalScan::Disabled,
            has_updater,
            desktop_entry: true,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

    /// Configures explicit external directories scanned for unadopted `AppImage` binaries.
    #[must_use]
    pub fn with_external_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.external_dirs = Some(dirs);
        self
    }

    /// Overrides the `$HOME` root used for external `AppImage` discovery and adoption.
    #[must_use]
    pub fn with_home_dir(mut self, home: PathBuf) -> Self {
        self.home_dir = Some(home);
        self.home_external_scan = HomeExternalScan::DefaultHomeDirs;
        self
    }

    /// Applies `config.appimage` directory (unless `$RPMX_APPIMAGE_DIR` overrides it) and `.desktop` policy.
    #[must_use]
    pub fn with_appimage_config(mut self, dir: Option<&str>, desktop_entry: bool) -> Self {
        if env::var_os("RPMX_APPIMAGE_DIR")
            .as_deref()
            .is_none_or(std::ffi::OsStr::is_empty)
            && let Some(custom) = dir.map(str::trim).filter(|s| !s.is_empty())
        {
            self.paths.appimages_dir = expand_tilde_path(custom);
        }
        self.desktop_entry = desktop_entry;
        self
    }

    /// Sets whether `.desktop` launcher shortcuts are written during `install`.
    #[must_use]
    pub const fn with_desktop_entry(mut self, desktop_entry: bool) -> Self {
        self.desktop_entry = desktop_entry;
        self
    }

    /// Configures optional XDG data/cache directories (primarily for deterministic tests).
    #[must_use]
    pub fn with_xdg_dirs(
        mut self,
        data_home: Option<PathBuf>,
        cache_home: Option<PathBuf>,
    ) -> Self {
        self.xdg_dirs = UserXdgDirs {
            data_home,
            cache_home,
        };
        self
    }

    /// Configures backup retention when overwriting or removing existing `AppImage` files.
    #[must_use]
    pub const fn with_backup_policy(
        mut self,
        backup_on_overwrite: bool,
        max_backups: usize,
    ) -> Self {
        self.backup_on_overwrite = backup_on_overwrite;
        self.max_backups = max_backups;
        self
    }

    /// Constructs a [`StateStore`] backed by this provider's configured DB paths.
    pub(super) fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.state.user_db.clone(),
            self.paths.state.system_db.clone(),
        )
    }

    /// Resolves an installed `AppImage` by case-insensitive ID, requiring an exact match when ambiguous.
    fn find_installed(&self, pkg: &str) -> Result<(String, PathBuf), BackendError> {
        let needle = strip_appimage_ext(pkg.trim());
        let mut matches: Vec<_> = self
            .installed_images()?
            .into_iter()
            .filter(|(id, _)| id.eq_ignore_ascii_case(needle))
            .collect();
        if matches.len() > 1 && matches.iter().any(|(id, _)| id == needle) {
            matches.retain(|(id, _)| id == needle);
        }
        if matches.len() > 1 {
            return Err(BackendError::UnsupportedOp(format!(
                "multiple AppImages match `{pkg}`. Specify an unambiguous application ID"
            )));
        }
        matches
            .pop()
            .ok_or_else(|| BackendError::NotFound(pkg.to_owned()))
    }

    /// Scans `appimages_dir` and adopted manifests for managed `AppImage` files, excluding `github-releases`-owned binaries.
    pub(super) fn installed_images(&self) -> Result<Vec<(String, PathBuf)>, BackendError> {
        let mut images = self.scan_managed_appimages_dir()?;
        let mut seen_paths: HashSet<PathBuf> = images.iter().map(|(_, p)| p.clone()).collect();
        for (id, bin_path, _) in self.adopted_external_records()? {
            if seen_paths.insert(bin_path.clone()) {
                images.push((id, bin_path));
            }
        }
        Ok(images)
    }

    fn scan_managed_appimages_dir(&self) -> Result<Vec<(String, PathBuf)>, BackendError> {
        let Some(entries) = open_optional_appimages_dir(&self.paths.appimages_dir)? else {
            return Ok(Vec::new());
        };
        let gh_owned = self.github_owned_appimage_paths()?;
        let mut images = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| appimage_scan_error(&e))?;
            if let Some(item) = read_managed_appimage_entry(&entry, &gh_owned)
                .map_err(|e| appimage_scan_error(&e))?
            {
                images.push(item);
            }
        }
        Ok(images)
    }

    /// Collects all `AppImage` paths owned by the `github-releases` provider in user state.
    pub(super) fn github_owned_appimage_paths(&self) -> Result<HashSet<PathBuf>, BackendError> {
        let mut owned = HashSet::new();
        let store = self.state_store();
        // A failed ownership lookup must not expose GitHub-managed files to removal.
        let rows = store.list_manifests_for_source(Some(StateScope::User), "github-releases")?;
        for row in rows {
            let (_, files) = store
                .find_manifest_for_source(StateScope::User, "github-releases", &row.name)?
                .ok_or_else(|| {
                    BackendError::Io("GitHub release ownership changed during lookup".to_owned())
                })?;
            for file in files {
                if has_appimage_ext(&file.path) {
                    owned.insert(PathBuf::from(file.path));
                }
            }
        }
        Ok(owned)
    }

    /// Rejects overwriting an `AppImage` path managed by the `github-releases` provider.
    fn ensure_not_github_owned(&self, dest_bin: &Path) -> Result<(), BackendError> {
        if self.github_owned_appimage_paths()?.contains(dest_bin) {
            return Err(BackendError::Io(format!(
                "refusing to overwrite existing github-releases-managed AppImage `{}`",
                dest_bin.display()
            )));
        }
        Ok(())
    }

    /// Rejects installing an `AppImage` whose derived ID collides with an existing adopted `AppImage`.
    fn ensure_not_adopted_collision(&self, id: &str, dest_bin: &Path) -> Result<(), BackendError> {
        for (adopted_id, adopted_bin, _) in self.adopted_external_records()? {
            if adopted_id.eq_ignore_ascii_case(id) && adopted_bin != dest_bin {
                return Err(BackendError::UnsupportedOp(format!(
                    "an adopted AppImage `{adopted_id}` already exists at `{}`; remove it first before installing `{id}`",
                    adopted_bin.display()
                )));
            }
        }
        Ok(())
    }

    /// Appends an `appimage` history record to user state, ignoring storage errors.
    pub(super) fn record_history_best_effort(&self, command: &str, summary: Option<&str>) {
        let _ = self.state_store().record_history(
            StateScope::User,
            "appimage",
            unix_now_secs(),
            command,
            summary,
        );
    }

    /// Computes `XDG` data/cache candidate names for `id` excluding names shared with sibling `AppImages`.
    fn appimage_xdg_candidates(
        &self,
        id: &str,
        bin_path: &Path,
    ) -> Result<Vec<String>, BackendError> {
        let mut cands = xdg_candidates_for_name(id, false);
        for (other_id, other_bin) in self.installed_images()? {
            if other_bin == bin_path {
                continue;
            }
            let stem = strip_version_and_arch_suffix(&other_id);
            // Even an exact ID can be the shared stem of a versioned sibling.
            cands.retain(|c| !c.eq_ignore_ascii_case(&other_id) && !c.eq_ignore_ascii_case(stem));
        }
        Ok(cands)
    }

    /// Resolves an installed `AppImage` binary path and verified `.desktop` launchers for removal.
    fn removal_files(&self, pkg: &str) -> Result<(String, PathBuf, Vec<PathBuf>), BackendError> {
        let (id, bin) = match self.find_installed(pkg) {
            Ok(pair) => pair,
            Err(BackendError::NotFound(_)) => return Err(self.classify_unmanaged_target(pkg)),
            Err(err) => return Err(err),
        };
        if !regular_file_exists(&bin)? {
            return Err(BackendError::NotFound(pkg.to_owned()));
        }
        let launchers = self.collect_verified_launchers(&id, &bin)?;
        Ok((id, bin, launchers))
    }

    fn classify_unmanaged_target(&self, pkg: &str) -> BackendError {
        if ensure_unprivileged_for_data_cleanup().is_ok()
            && let Ok(externals) = self.discover_external_appimages()
        {
            let trimmed = pkg.trim();
            let needle = strip_appimage_ext(trimmed);
            let is_external = externals.iter().any(|ext| {
                ext.id.eq_ignore_ascii_case(needle) || ext.binary_path == Path::new(trimmed)
            });
            if is_external {
                return BackendError::UnsupportedOp(format!(
                    "`{pkg}` is an external AppImage; run `Manage with YAPA` (`rpmx adopt`) before removing it"
                ));
            }
        }
        BackendError::NotFound(pkg.to_owned())
    }

    fn collect_verified_launchers(
        &self,
        id: &str,
        bin_path: &Path,
    ) -> Result<Vec<PathBuf>, BackendError> {
        let mut launchers = Vec::new();
        let mut seen = HashSet::new();
        let managed = self.desktop_path(id);
        if regular_file_exists(&managed)? {
            push_unique_launcher(&mut launchers, &mut seen, managed);
        }
        self.append_adopted_launchers(id, bin_path, &mut launchers, &mut seen)?;
        self.append_matching_desktop_launchers(bin_path, &mut launchers, &mut seen);
        Ok(launchers)
    }

    fn append_adopted_launchers(
        &self,
        id: &str,
        bin_path: &Path,
        launchers: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
    ) -> Result<(), BackendError> {
        let Some((_, files)) =
            self.state_store()
                .find_manifest_for_source(StateScope::User, "appimage", id)?
        else {
            return Ok(());
        };
        let canon_bin = fs::canonicalize(bin_path).ok();
        for f in files.iter().filter(|f| f.path.ends_with(".desktop")) {
            let p = PathBuf::from(&f.path);
            if regular_file_exists(&p)?
                && canon_bin
                    .as_deref()
                    .is_some_and(|cb| desktop_targets_canon_bin(&p, cb))
            {
                push_unique_launcher(launchers, seen, p);
            }
        }
        Ok(())
    }

    fn append_matching_desktop_launchers(
        &self,
        bin_path: &Path,
        launchers: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
    ) {
        if let Ok(canon_bin) = fs::canonicalize(bin_path) {
            for p in collect_matching_desktop_launchers(&self.paths.applications_dir, &canon_bin) {
                push_unique_launcher(launchers, seen, p);
            }
        }
    }

    /// Collects verified non-symlink portable `.home` and `.config` sidecar directories for `id`.
    fn collect_verified_portable_sidecars(&self, id: &str) -> Result<Vec<PathBuf>, BackendError> {
        safe_single_component(id, "AppImage ID")?;
        let dir = &self.paths.appimages_dir;
        let names = [
            format!("{id}.AppImage.home"),
            format!("{id}.AppImage.config"),
        ];
        let mut present = Vec::new();
        for name in &names {
            let target = dir.join(name);
            match fs::symlink_metadata(&target) {
                Ok(meta) => present.push((target, meta)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(BackendError::Io(format!(
                        "failed inspecting AppImage portable dir `{}`: {err}",
                        target.display()
                    )));
                }
            }
        }
        if present.is_empty() {
            return Ok(Vec::new());
        }
        let dir_meta = fs::symlink_metadata(dir).map_err(|err| {
            BackendError::Io(format!(
                "failed inspecting AppImage directory `{}`: {err}",
                dir.display()
            ))
        })?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(BackendError::UnsupportedOp(format!(
                "refusing symlinked or non-directory AppImage root `{}`",
                dir.display()
            )));
        }
        let canon_dir = fs::canonicalize(dir).map_err(|err| {
            BackendError::Io(format!(
                "failed canonicalizing AppImage directory `{}`: {err}",
                dir.display()
            ))
        })?;
        let mut verified = Vec::with_capacity(present.len());
        for (target, meta) in present {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing symlinked or non-directory AppImage sidecar `{}`",
                    target.display()
                )));
            }
            let canon_target = fs::canonicalize(&target).map_err(|err| {
                BackendError::Io(format!(
                    "failed canonicalizing AppImage sidecar `{}`: {err}",
                    target.display()
                ))
            })?;
            if canon_target.parent() != Some(canon_dir.as_path()) {
                return Err(BackendError::UnsupportedOp(format!(
                    "AppImage sidecar `{}` escapes `{}`",
                    canon_target.display(),
                    canon_dir.display()
                )));
            }
            verified.push(target);
        }
        Ok(verified)
    }
}

impl SourceProvider for AppImageProvider<'_> {
    /// Returns `"appimage"`.
    fn id(&self) -> &'static str {
        "appimage"
    }

    /// Returns `false` because user-scoped `AppImages` do not require elevation.
    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        false
    }

    /// Returns `true` because `AppImage` removal supports opt-in user data cleanup.
    fn supports_delete_data(&self) -> bool {
        true
    }

    /// Searches installed `AppImages` by case-insensitive name or desktop origin substring.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        let needle = query.trim().to_ascii_lowercase();
        let all = self.list(ListFilter::Installed)?;
        Ok(all
            .into_iter()
            .filter(|item| {
                needle.is_empty()
                    || item.name.to_ascii_lowercase().contains(&needle)
                    || item
                        .summary
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
            })
            .collect())
    }

    /// Returns metadata for an installed or discovered external `AppImage` matching `pkg`.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        match self.find_installed(pkg) {
            Ok((id, bin_path)) => {
                let desktop_path = self.desktop_path(&id);
                let summary = read_desktop_origin(&desktop_path)
                    .unwrap_or_else(|| format!("Installed at {}", bin_path.display()));
                Ok(PackageDetails {
                    name: id,
                    version: "installed".to_owned(),
                    source: "appimage".to_owned(),
                    installed: true,
                    summary: Some(summary),
                    description: Some(format!("Managed AppImage binary: {}", bin_path.display())),
                    arch: None,
                    repo: Some(self.paths.appimages_dir.to_string_lossy().into_owned()),
                    license: None,
                })
            }
            Err(BackendError::NotFound(_)) => self.external_info(pkg),
            Err(err) => Err(err),
        }
    }

    /// Lists installed user-scoped and discovered external `AppImages` (returns empty for [`ListFilter::Updates`]).
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        if filter == ListFilter::Updates {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        let mut seen_names = HashSet::new();
        for (id, path) in self.installed_images()? {
            seen_names.insert(id.to_ascii_lowercase());
            let desktop_path = self.desktop_path(&id);
            let summary = read_desktop_origin(&desktop_path)
                .or_else(|| Some(path.to_string_lossy().into_owned()));
            items.push(PackageSummary {
                name: id,
                version: None,
                source: "appimage".to_owned(),
                installed: true,
                summary,
                verified: Some(false),
                scope: Some("user".to_owned()),
            });
        }
        self.append_external_summaries(&mut items, &mut seen_names)?;
        items.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(items)
    }

    /// Returns the single configured user `AppImage` directory source entry.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(vec![RepoSource {
            id: "appimage-user".to_owned(),
            name: "User AppImage directory".to_owned(),
            enabled: true,
            uri: Some(self.paths.appimages_dir.to_string_lossy().into_owned()),
            source: Some("appimage".to_owned()),
        }])
    }

    /// Returns merged journal and source history entries for `appimage`.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let store = self.state_store();
        let mut records = store.history_from_journal(Some(StateScope::User), Some("appimage"))?;
        records.extend(store.read_source_history("appimage")?);
        Ok(records)
    }

    /// Validates and plans an `AppImage` install, remove, update, or rollback operation.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => self.plan_install(target, op),
            MutatingOp::Remove { pkg, delete_data } => self.plan_remove(pkg, *delete_data, op),
            MutatingOp::Update { pkg } => self.plan_update(pkg.as_deref(), op),
            MutatingOp::Rollback { tx_id } => self.plan_rollback(tx_id.as_deref()),
            _ => Err(BackendError::UnsupportedOp(
                "AppImage provider supports install, remove, update, and rollback".to_owned(),
            )),
        }
    }

    /// Validates and executes an `AppImage` install, remove, update, or rollback operation.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => self.apply_install(target, op),
            MutatingOp::Remove { pkg, delete_data } => self.apply_remove(pkg, *delete_data, op),
            MutatingOp::Update { pkg } => self.apply_update(pkg.as_deref(), op),
            MutatingOp::Rollback { tx_id } => self.apply_rollback(tx_id.as_deref()),
            _ => Err(BackendError::UnsupportedOp(
                "AppImage provider supports install, remove, update, and rollback".to_owned(),
            )),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AppImageExtraLauncherBackup {
    blob: String,
    sha256: String,
    dest_path: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AppImageBackupMeta {
    id: String,
    bin_blob: String,
    desktop_blob: Option<String>,
    // Older journals have no digests. Never establish trust from the backup itself.
    bin_sha256: Option<String>,
    desktop_sha256: Option<String>,
    mode: u32,
    #[serde(default)]
    dest_bin_path: Option<String>,
    #[serde(default)]
    dest_desktop_path: Option<String>,
    #[serde(default)]
    extra_launchers: Vec<AppImageExtraLauncherBackup>,
}

impl AppImageProvider<'_> {
    fn plan_install(&self, target: &str, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let id = derive_app_id(&metadata_uri(target))?;
        let dest_bin = self.paths.appimages_dir.join(format!("{id}.AppImage"));
        self.ensure_not_github_owned(&dest_bin)?;
        self.ensure_not_adopted_collision(&id, &dest_bin)?;
        if !is_http_url(target) {
            let src = Path::new(target);
            if !src.is_file() {
                return Err(BackendError::NotFound(format!(
                    "AppImage file not found: {target}"
                )));
            }
            validate_appimage_payload(src)?;
        }
        let (_action, _, mut changes) = op_action_and_changes(op, "appimage");
        if let Some(first) = changes.first_mut() {
            id.clone_into(&mut first.name);
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Install AppImage {id} to user directory"),
            changes,
        })
    }

    fn plan_remove(
        &self,
        pkg: &str,
        delete_data: bool,
        _op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let (id, bin_path, launchers) = self.removal_files(pkg)?;
        if delete_data {
            ensure_unprivileged_for_data_cleanup()?;
            let candidates = self.appimage_xdg_candidates(&id, &bin_path)?;
            preflight_user_xdg_dirs(&self.xdg_dirs, &candidates)?;
            let _ = self.collect_verified_portable_sidecars(&id)?;
        }
        let changes = build_appimage_remove_changes(&id, &bin_path, &launchers);
        let paths_summary = format_appimage_remove_paths(&bin_path, &launchers);
        let summary = if delete_data {
            format!("Remove AppImage {id} ({paths_summary}) and user data/cache")
        } else {
            format!("Remove AppImage {id} ({paths_summary})")
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    fn plan_update(
        &self,
        pkg: Option<&str>,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        if !self.has_updater {
            return Err(BackendError::UnsupportedOp(
                "AppImageUpdate not found in PATH; download an updated .AppImage manually"
                    .to_owned(),
            ));
        }
        if let Some(name) = pkg {
            self.find_installed(name)?;
        }
        let (_action, base_summary, changes) = op_action_and_changes(op, "appimage");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (via AppImageUpdate)"),
            changes,
        })
    }

    fn plan_rollback(&self, tx_id: Option<&str>) -> Result<ActionOutcome, BackendError> {
        let (_store, entry, meta, _dir) = self.resolve_rollback(tx_id)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Rollback AppImage {} from backup", meta.id),
            changes: vec![PlannedChange {
                action: "rollback".to_owned(),
                name: meta.id,
                version: entry.previous_ref,
                source: "appimage".to_owned(),
            }],
        })
    }

    fn verify_backup_blob(
        &self,
        dir: &Path,
        name: &str,
        expected: &str,
    ) -> Result<(), BackendError> {
        safe_single_component(name, "AppImage backup blob")?;
        validate_sha256_hex(expected)?;
        let path = dir.join(name);
        if !regular_file_exists(&path)? {
            return Err(BackendError::Io(format!(
                "missing AppImage backup blob `{name}`"
            )));
        }
        if !compute_sha256(self.runner, &path)?.eq_ignore_ascii_case(expected) {
            return Err(BackendError::Io(format!(
                "AppImage backup SHA256 mismatch for `{name}`"
            )));
        }
        Ok(())
    }

    /// Verifies that every backup blob recorded in `meta` exists and matches its `SHA256` digest.
    fn verify_backup(&self, dir: &Path, meta: &AppImageBackupMeta) -> Result<(), BackendError> {
        if meta.bin_sha256.is_none() || meta.desktop_blob.is_some() != meta.desktop_sha256.is_some()
        {
            return Err(BackendError::UnsupportedOp(
                "This AppImage backup lacks SHA256 digests. Please reinstall from a trusted source."
                    .to_owned(),
            ));
        }
        for (name, expected) in [
            Some(&meta.bin_blob).zip(meta.bin_sha256.as_ref()),
            meta.desktop_blob.as_ref().zip(meta.desktop_sha256.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            self.verify_backup_blob(dir, name, expected)?;
        }
        for extra in &meta.extra_launchers {
            self.verify_backup_blob(dir, &extra.blob, &extra.sha256)?;
        }
        Ok(())
    }

    /// Looks up and validates the backup journal entry, metadata, and target paths for rollback.
    fn resolve_rollback(
        &self,
        tx_id: Option<&str>,
    ) -> Result<(StateStore, JournalEntry, AppImageBackupMeta, PathBuf), BackendError> {
        let parsed_id = parse_rollback_id(tx_id, "appimage")?;
        let store = self.state_store();
        let entry = store
            .find_journal(StateScope::User, "appimage", parsed_id)?
            .ok_or_else(|| {
                BackendError::NotFound(match parsed_id {
                    Some(id) => format!("appimage rollback transaction `{id}`"),
                    None => "no rollbackable AppImage transaction recorded".to_owned(),
                })
            })?;
        let dir = verified_backup_dir(&store, StateScope::User, "appimage", &entry)?;
        let meta_raw = entry.metadata_json.as_deref().ok_or_else(|| {
            BackendError::UnsupportedOp("AppImage backup metadata missing".to_owned())
        })?;
        let meta: AppImageBackupMeta = serde_json::from_str(meta_raw)
            .map_err(|e| BackendError::Io(format!("invalid AppImage backup metadata: {e}")))?;
        safe_single_component(&meta.id, "AppImage ID")?;
        let (dest_bin, dest_desktop, extra_desktops) = self.resolve_rollback_destinations(&meta)?;
        self.ensure_not_github_owned(&dest_bin)?;
        self.ensure_rollback_no_id_collision(&meta.id, &dest_bin)?;
        self.verify_backup(&dir, &meta)?;
        regular_file_exists(&dest_bin)?;
        if meta.desktop_blob.is_some() {
            regular_file_exists(&dest_desktop)?;
        }
        for extra_dest in &extra_desktops {
            regular_file_exists(extra_dest)?;
        }
        Ok((store, entry, meta, dir))
    }

    fn ensure_rollback_no_id_collision(
        &self,
        id: &str,
        dest_bin: &Path,
    ) -> Result<(), BackendError> {
        for (existing_id, existing_path) in self.installed_images()? {
            if existing_id.eq_ignore_ascii_case(id) && existing_path != dest_bin {
                return Err(BackendError::UnsupportedOp(format!(
                    "cannot roll back `{id}`: another AppImage `{existing_id}` is already installed at `{}`",
                    existing_path.display()
                )));
            }
        }
        Ok(())
    }

    fn validate_rollback_launcher_path(&self, raw_desk: &str) -> Result<PathBuf, BackendError> {
        let target = Path::new(raw_desk);
        let fname = validate_rollback_filename(
            target,
            |n| n.ends_with(".desktop"),
            "AppImage launcher restore path",
        )?;
        let parent = target.parent().ok_or_else(|| {
            BackendError::UnsupportedOp("invalid AppImage launcher restore path".to_owned())
        })?;
        let mut roots = self.adoption_allowed_roots().unwrap_or_default();
        if let Some(canon) = crate::source::canonical_non_symlink_dir(&self.paths.applications_dir)
        {
            roots.push((Some(self.paths.applications_dir.clone()), canon));
        }
        if let Ok(canon_parent) =
            verify_restore_parent_dir(parent, &roots, "AppImage launcher restore path")
        {
            return Ok(canon_parent.join(fname));
        }
        if is_missing_apps_dir_restore_target(parent, &self.paths.applications_dir)? {
            return Ok(parent.join(fname));
        }
        Err(BackendError::UnsupportedOp(format!(
            "refusing AppImage launcher restore path outside allowed directories `{raw_desk}`"
        )))
    }

    fn resolve_rollback_bin_target(
        &self,
        meta: &AppImageBackupMeta,
    ) -> Result<PathBuf, BackendError> {
        match meta.dest_bin_path.as_deref() {
            Some(raw_bin) => validate_rollback_external_path(
                raw_bin,
                &self.adoption_allowed_roots()?,
                has_appimage_ext,
                "AppImage restore path",
            ),
            None => Ok(self
                .paths
                .appimages_dir
                .join(format!("{}.AppImage", meta.id))),
        }
    }

    fn resolve_rollback_destinations(
        &self,
        meta: &AppImageBackupMeta,
    ) -> Result<(PathBuf, PathBuf, Vec<PathBuf>), BackendError> {
        let bin_target = self.resolve_rollback_bin_target(meta)?;
        let desk_target = match meta.dest_desktop_path.as_deref() {
            Some(raw_desk) => self.validate_rollback_launcher_path(raw_desk)?,
            None => self.desktop_path(&meta.id),
        };
        let mut extra_desktops = Vec::with_capacity(meta.extra_launchers.len());
        for extra in &meta.extra_launchers {
            extra_desktops.push(self.validate_rollback_launcher_path(&extra.dest_path)?);
        }
        Ok((bin_target, desk_target, extra_desktops))
    }

    fn snapshot_extra_launchers(
        &self,
        launchers: &[PathBuf],
        dir: &Path,
    ) -> Result<Vec<AppImageExtraLauncherBackup>, BackendError> {
        let mut extras = Vec::new();
        for (idx, path) in launchers.iter().enumerate().skip(1) {
            if !regular_file_exists(path)? {
                continue;
            }
            let blob = format!("extra-{idx}.desktop");
            let _ = copy_regular_file_no_symlinks(path, &dir.join(&blob), None)?;
            extras.push(AppImageExtraLauncherBackup {
                blob,
                sha256: compute_sha256(self.runner, path)?,
                dest_path: path.to_string_lossy().into_owned(),
            });
        }
        Ok(extras)
    }

    fn snapshot_primary_desktop(
        &self,
        desk: Option<&Path>,
        dir: &Path,
    ) -> Result<(Option<String>, Option<String>), BackendError> {
        let Some(desk_path) = desk else {
            return Ok((None, None));
        };
        if !regular_file_exists(desk_path)? {
            return Ok((None, None));
        }
        let dname = "app.desktop".to_owned();
        let _ = copy_regular_file_no_symlinks(desk_path, &dir.join(&dname), None)?;
        Ok((Some(dname), Some(compute_sha256(self.runner, desk_path)?)))
    }
}

struct AppImageBackupTarget<'a> {
    id: &'a str,
    bin_path: &'a Path,
    launchers: &'a [PathBuf],
    is_adopted: bool,
}

impl AppImageProvider<'_> {
    fn assemble_backup_meta(
        target: &AppImageBackupTarget<'_>,
        primary_desk: Option<&Path>,
        bin_meta: (u32, String),
        primary: (Option<String>, Option<String>),
        extra_launchers: Vec<AppImageExtraLauncherBackup>,
    ) -> AppImageBackupMeta {
        let (mode, bin_sha256) = bin_meta;
        let (desktop_blob, desktop_sha256) = primary;
        let dest_desktop_path = desktop_blob
            .is_some()
            .then(|| primary_desk.map(|p| p.to_string_lossy().into_owned()))
            .flatten();
        AppImageBackupMeta {
            id: target.id.to_owned(),
            bin_blob: "app.AppImage".to_owned(),
            bin_sha256: Some(bin_sha256),
            desktop_blob,
            desktop_sha256,
            mode,
            dest_bin_path: target
                .is_adopted
                .then(|| target.bin_path.to_string_lossy().into_owned()),
            dest_desktop_path,
            extra_launchers,
        }
    }

    fn snapshot_appimage_backup(
        &self,
        target: &AppImageBackupTarget<'_>,
        dir: &Path,
    ) -> Result<AppImageBackupMeta, BackendError> {
        let mode = copy_regular_file_no_symlinks(target.bin_path, &dir.join("app.AppImage"), None)?;
        let primary_desk = target.launchers.first().map(PathBuf::as_path);
        let primary = self.snapshot_primary_desktop(primary_desk, dir)?;
        let extra_launchers = self.snapshot_extra_launchers(target.launchers, dir)?;
        let bin_sha = compute_sha256(self.runner, target.bin_path)?;
        let meta = Self::assemble_backup_meta(
            target,
            primary_desk,
            (mode, bin_sha),
            primary,
            extra_launchers,
        );
        self.verify_backup(dir, &meta)?;
        Ok(meta)
    }

    fn persist_backup_snapshot(
        &self,
        store: &StateStore,
        jid: i64,
        target: &AppImageBackupTarget<'_>,
    ) -> Result<(), BackendError> {
        let dir = reserve_backup_dir(store, StateScope::User, "appimage", jid)?;
        let meta = match self.snapshot_appimage_backup(target, &dir) {
            Ok(m) => m,
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                let _ = store.mark_journal_rolled_back(StateScope::User, jid);
                return Err(err);
            }
        };
        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| BackendError::Io(format!("failed serializing backup metadata: {e}")))?;
        store.update_journal_backup(
            StateScope::User,
            jid,
            Some(&dir.to_string_lossy()),
            Some(&meta_json),
        )
    }

    fn should_save_backup(&self, bin_path: &Path) -> Result<bool, BackendError> {
        Ok(self.backup_on_overwrite && self.max_backups > 0 && regular_file_exists(bin_path)?)
    }

    fn persist_appimage_journal_backup(
        &self,
        target: &AppImageBackupTarget<'_>,
        op: &str,
        origin_hint: Option<&str>,
    ) -> Result<(), BackendError> {
        let store = self.state_store();
        let jid = store.record_journal(
            StateScope::User,
            &NewJournalEntry {
                source: "appimage",
                op,
                target: target.id,
                previous_ref: origin_hint,
                backup_dir: None,
                metadata_json: None,
                ts: unix_now_secs(),
            },
        )?;
        self.persist_backup_snapshot(&store, jid, target)?;
        let _ = store.prune_backup_dirs(StateScope::User, "appimage", self.max_backups)?;
        Ok(())
    }

    /// Backs up an existing `AppImage` binary and verified `.desktop` launchers before overwrite or removal.
    fn save_backup(
        &self,
        id: &str,
        bin_path: &Path,
        launchers: &[PathBuf],
        op: &str,
        origin_hint: Option<&str>,
    ) -> Result<(), BackendError> {
        if !self.should_save_backup(bin_path)? {
            return Ok(());
        }
        safe_single_component(id, "AppImage ID")?;
        let canon_managed = fs::canonicalize(&self.paths.appimages_dir).ok();
        let is_adopted = !crate::source::appimage_external::is_inside_managed_dir(
            bin_path,
            &self.paths.appimages_dir,
            canon_managed.as_deref(),
        );
        let default_launchers = [self.desktop_path(id)];
        let target_launchers = if launchers.is_empty() && !is_adopted {
            &default_launchers[..]
        } else {
            launchers
        };
        let target = AppImageBackupTarget {
            id,
            bin_path,
            launchers: target_launchers,
            is_adopted,
        };
        self.persist_appimage_journal_backup(&target, op, origin_hint)
    }

    fn restore_desktop_file(
        dir: &Path,
        blob: &str,
        dest: &Path,
        restored: &mut Vec<PathBuf>,
    ) -> Result<(), BackendError> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                BackendError::Io(format!("failed creating desktop restore dir: {e}"))
            })?;
        }
        let _ = copy_regular_file_no_symlinks(&dir.join(blob), dest, None)?;
        restored.push(dest.to_path_buf());
        Ok(())
    }

    fn restore_rollback_bin(
        dir: &Path,
        meta: &AppImageBackupMeta,
        dest_bin: &Path,
    ) -> Result<(), BackendError> {
        if let Some(parent) = dest_bin.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| BackendError::Io(format!("failed creating restore dir: {e}")))?;
        }
        #[cfg(unix)]
        let restore_mode = Some(meta.mode | 0o755);
        #[cfg(not(unix))]
        let restore_mode = Some(meta.mode);
        let _ = copy_regular_file_no_symlinks(&dir.join(&meta.bin_blob), dest_bin, restore_mode)?;
        Ok(())
    }

    fn restore_rollback_desktops(
        dir: &Path,
        meta: &AppImageBackupMeta,
        dest_desktop: &Path,
        extra_desktops: &[PathBuf],
    ) -> Result<Vec<PathBuf>, BackendError> {
        let mut restored_desktops = Vec::new();
        if let Some(ref desk_blob) = meta.desktop_blob {
            Self::restore_desktop_file(dir, desk_blob, dest_desktop, &mut restored_desktops)?;
        }
        for (extra, extra_dest) in meta.extra_launchers.iter().zip(extra_desktops) {
            Self::restore_desktop_file(dir, &extra.blob, extra_dest, &mut restored_desktops)?;
        }
        Ok(restored_desktops)
    }

    fn record_adopted_rollback_state(
        &self,
        meta: &AppImageBackupMeta,
        dest_bin: &Path,
        restored_desktops: &[PathBuf],
    ) -> Result<(), BackendError> {
        let (true, Some(bin_sha)) = (meta.dest_bin_path.is_some(), meta.bin_sha256.as_ref()) else {
            return Ok(());
        };
        let entries = crate::source::appimage_external::build_adopted_file_entries(
            self.runner,
            dest_bin,
            bin_sha.clone(),
            restored_desktops,
        )?;
        self.persist_adopted_appimage(&meta.id, dest_bin, bin_sha.clone(), &entries)
    }

    /// Restores an `AppImage` binary and all backed-up `.desktop` entries from a verified backup directory.
    fn apply_rollback(&self, tx_id: Option<&str>) -> Result<ActionOutcome, BackendError> {
        let (store, entry, meta, dir) = self.resolve_rollback(tx_id)?;
        let (dest_bin, dest_desktop, extra_desktops) = self.resolve_rollback_destinations(&meta)?;
        Self::restore_rollback_bin(&dir, &meta, &dest_bin)?;
        let restored_desktops =
            Self::restore_rollback_desktops(&dir, &meta, &dest_desktop, &extra_desktops)?;
        self.record_adopted_rollback_state(&meta, &dest_bin, &restored_desktops)?;
        store.mark_journal_rolled_back(StateScope::User, entry.id)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Restored AppImage {} from backup", meta.id),
            changes: vec![PlannedChange {
                action: "rollback".to_owned(),
                name: meta.id,
                version: entry.previous_ref,
                source: "appimage".to_owned(),
            }],
        })
    }

    /// Returns the managed `.desktop` launcher path for `AppImage` `id`.
    fn desktop_path(&self, id: &str) -> PathBuf {
        self.paths
            .applications_dir
            .join(format!("rpmx-appimage-{id}.desktop"))
    }

    fn prepare_install_dirs(&self, desktop_dest: &Path) -> Result<(), BackendError> {
        fs::create_dir_all(&self.paths.appimages_dir).map_err(|e| {
            BackendError::Io(format!(
                "failed creating {}: {e}",
                self.paths.appimages_dir.display()
            ))
        })?;
        if self.desktop_entry {
            fs::create_dir_all(&self.paths.applications_dir).map_err(|e| {
                BackendError::Io(format!(
                    "failed creating {}: {e}",
                    self.paths.applications_dir.display()
                ))
            })?;
            regular_file_exists(desktop_dest)?;
        }
        Ok(())
    }

    fn stage_validated_appimage(&self, target: &str) -> Result<ArchiveStage, BackendError> {
        // Always validate and install the same bytes, even on a self-reinstall.
        let stage = ArchiveStage::new(StateScope::User)?;
        let source_file = stage.payload();
        if is_http_url(target) {
            let _ = run_checked(
                self.runner,
                "curl",
                &[
                    "-fsSL".to_owned(),
                    "-o".to_owned(),
                    source_file.to_string_lossy().into_owned(),
                    target.to_owned(),
                ],
                false,
            )?;
        } else {
            stage.copy_local(Path::new(target))?;
        }
        validate_appimage_payload(&source_file)?;
        Ok(stage)
    }

    fn finalize_installed_appimage(
        &self,
        id: &str,
        dest_bin: &Path,
        desktop_dest: &Path,
        origin: &str,
    ) -> Result<(), BackendError> {
        // AppImage binaries must remain executable (`0o755`) for the installing user and launchers.
        #[cfg(unix)]
        fs::set_permissions(dest_bin, fs::Permissions::from_mode(0o755)) // NOSONAR: exec mode
            .map_err(|e| {
                BackendError::Io(format!(
                    "failed setting executable bit on {}: {e}",
                    dest_bin.display()
                ))
            })?;

        if self.desktop_entry {
            regular_file_exists(desktop_dest)?;
            fs::write(desktop_dest, render_desktop_entry(id, dest_bin, origin))
                .map_err(|e| BackendError::Io(format!("failed writing .desktop entry: {e}")))?;
        }
        self.record_history_best_effort(&format!("install {id}"), Some(origin));
        Ok(())
    }

    fn stage_backup_and_copy(
        &self,
        id: &str,
        target: &str,
        dest_bin: &Path,
        desktop_dest: &Path,
    ) -> Result<(), BackendError> {
        self.ensure_not_github_owned(dest_bin)?;
        self.ensure_not_adopted_collision(id, dest_bin)?;
        self.prepare_install_dirs(desktop_dest)?;
        regular_file_exists(dest_bin)?;
        let stage = self.stage_validated_appimage(target)?;
        let prev_origin = read_desktop_origin(desktop_dest);
        self.save_backup(
            id,
            dest_bin,
            &[],
            "install",
            prev_origin.as_deref().or(Some("overwritten")),
        )?;
        copy_regular_file_no_symlinks(&stage.payload(), dest_bin, Some(0o755))?;
        Ok(())
    }

    /// Stages, validates, backs up, installs, and optionally registers a desktop entry for an `AppImage`.
    fn apply_install(&self, target: &str, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let origin = metadata_uri(target);
        let id = derive_app_id(&origin)?;
        let dest_bin = self.paths.appimages_dir.join(format!("{id}.AppImage"));
        let desktop_dest = self.desktop_path(&id);
        self.stage_backup_and_copy(&id, target, &dest_bin, &desktop_dest)?;
        self.finalize_installed_appimage(&id, &dest_bin, &desktop_dest, &origin)?;

        let (_action, _, mut changes) = op_action_and_changes(op, "appimage");
        if let Some(first) = changes.first_mut() {
            id.clone_into(&mut first.name);
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Installed AppImage {id} ({})", dest_bin.display()),
            changes,
        })
    }

    /// Backs up and removes an installed `AppImage`, launchers, and optional user data/sidecars.
    fn apply_remove(
        &self,
        pkg: &str,
        delete_data: bool,
        _op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        ensure_unprivileged_for_data_cleanup()?;
        let (id, bin_path, launchers) = self.removal_files(pkg)?;
        let (candidates, sidecars) = self.preflight_remove_cleanup(&id, &bin_path, delete_data)?;
        let prev_origin = launchers
            .first()
            .and_then(|p| read_desktop_origin(p.as_path()));
        self.save_backup(
            &id,
            &bin_path,
            &launchers,
            "remove",
            prev_origin.as_deref().or(Some("installed")),
        )?;
        self.trash_remove_targets(&id, &bin_path, &launchers)?;
        let cleaned_dirs = self.cleanup_remove_user_data(delete_data, &candidates, &sidecars)?;
        self.record_history_best_effort(&format!("remove {id}"), None);
        Ok(build_appimage_remove_outcome(
            &id,
            &bin_path,
            &launchers,
            delete_data.then_some(cleaned_dirs),
        ))
    }

    fn trash_remove_targets(
        &self,
        id: &str,
        bin_path: &Path,
        launchers: &[PathBuf],
    ) -> Result<(), BackendError> {
        let data_home = self.xdg_dirs.data_home.as_deref();
        trash_or_unlink_file(bin_path, data_home)?;
        for desktop in launchers {
            trash_or_unlink_file(desktop, data_home)?;
        }
        self.state_store()
            .remove_manifest_for_source(StateScope::User, "appimage", id)
    }

    fn preflight_remove_cleanup(
        &self,
        id: &str,
        bin_path: &Path,
        delete_data: bool,
    ) -> Result<(Vec<String>, Vec<PathBuf>), BackendError> {
        if !delete_data {
            return Ok((Vec::new(), Vec::new()));
        }
        ensure_unprivileged_for_data_cleanup()?;
        let cands = self.appimage_xdg_candidates(id, bin_path)?;
        preflight_user_xdg_dirs(&self.xdg_dirs, &cands)?;
        let sc = self.collect_verified_portable_sidecars(id)?;
        Ok((cands, sc))
    }

    fn cleanup_remove_user_data(
        &self,
        delete_data: bool,
        candidates: &[String],
        sidecars: &[PathBuf],
    ) -> Result<usize, BackendError> {
        if !delete_data {
            return Ok(0);
        }
        let mut total = cleanup_user_xdg_dirs(&self.xdg_dirs, candidates)?;
        for sc in sidecars {
            fs::remove_dir_all(sc).map_err(|err| {
                BackendError::Io(format!(
                    "failed removing AppImage sidecar `{}`: {err}",
                    sc.display()
                ))
            })?;
            total += 1;
        }
        Ok(total)
    }

    fn external_info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        if ensure_unprivileged_for_data_cleanup().is_ok()
            && let Ok(externals) = self.discover_external_appimages()
        {
            let trimmed = pkg.trim();
            let needle = strip_appimage_ext(trimmed);
            if let Some(ext) = externals
                .into_iter()
                .find(|e| e.id.eq_ignore_ascii_case(needle) || e.binary_path == Path::new(trimmed))
            {
                return Ok(PackageDetails {
                    name: ext.id,
                    version: "external".to_owned(),
                    source: "appimage".to_owned(),
                    installed: true,
                    summary: Some(format!("External AppImage ({})", ext.binary_path.display())),
                    description: Some(format!(
                        "Unadopted external AppImage binary: {}",
                        ext.binary_path.display()
                    )),
                    arch: None,
                    repo: Some("external".to_owned()),
                    license: None,
                });
            }
        }
        Err(BackendError::NotFound(pkg.to_owned()))
    }

    fn append_external_summaries(
        &self,
        items: &mut Vec<PackageSummary>,
        seen_names: &mut HashSet<String>,
    ) -> Result<(), BackendError> {
        if ensure_unprivileged_for_data_cleanup().is_err() {
            return Ok(());
        }
        for ext in self.discover_external_appimages()? {
            let name = unique_external_name(&ext.id, &ext.binary_path, seen_names);
            seen_names.insert(name.to_ascii_lowercase());
            items.push(PackageSummary {
                name,
                version: None,
                source: "appimage".to_owned(),
                installed: true,
                summary: Some(format!("External AppImage ({})", ext.binary_path.display())),
                verified: Some(false),
                scope: Some("external".to_owned()),
            });
        }
        Ok(())
    }

    /// Updates one or all installed `AppImages` via `AppImageUpdate`.
    fn apply_update(
        &self,
        pkg: Option<&str>,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        if !self.has_updater {
            return Err(BackendError::UnsupportedOp(
                "AppImageUpdate not found in PATH; download an updated .AppImage manually"
                    .to_owned(),
            ));
        }
        let targets: Vec<(String, PathBuf)> = if let Some(name) = pkg {
            vec![self.find_installed(name)?]
        } else {
            self.installed_images()?
        };
        if targets.is_empty() {
            return Err(BackendError::NotFound("no AppImages installed".to_owned()));
        }
        for (id, path) in &targets {
            let _ = run_checked(
                self.runner,
                "AppImageUpdate",
                &[path.to_string_lossy().into_owned()],
                false,
            )?;
            self.record_history_best_effort(&format!("update {id}"), None);
        }
        let (_action, _, changes) = op_action_and_changes(op, "appimage");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Updated {} AppImage(s) via AppImageUpdate", targets.len()),
            changes,
        })
    }
}

/// Returns `true` when `name` ends with an `.appimage` extension (case-insensitive).
pub(crate) fn has_appimage_ext(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("appimage"))
}

fn appimage_scan_error(err: &std::io::Error) -> BackendError {
    BackendError::Io(format!("failed scanning installed AppImages: {err}"))
}

fn open_optional_appimages_dir(dir: &Path) -> Result<Option<fs::ReadDir>, BackendError> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(appimage_scan_error(&e)),
    }
}

fn read_managed_appimage_entry(
    entry: &fs::DirEntry,
    gh_owned: &HashSet<PathBuf>,
) -> std::io::Result<Option<(String, PathBuf)>> {
    let path = entry.path();
    if !entry.file_type()?.is_file() || gh_owned.contains(&path) {
        return Ok(None);
    }
    let id = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|name| has_appimage_ext(name))
        .map(|name| strip_appimage_ext(name).to_owned());
    Ok(id.map(|name| (name, path)))
}

fn build_appimage_remove_outcome(
    id: &str,
    bin_path: &Path,
    launchers: &[PathBuf],
    cleaned_dirs: Option<usize>,
) -> ActionOutcome {
    let changes = build_appimage_remove_changes(id, bin_path, launchers);
    let paths_summary = format_appimage_remove_paths(bin_path, launchers);
    let summary = match cleaned_dirs {
        Some(n) => {
            format!("Removed AppImage {id} ({paths_summary}) (cleaned {n} user data/cache dir(s))")
        }
        None => format!("Removed AppImage {id} ({paths_summary})"),
    };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

fn push_unique_launcher(launchers: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if seen.insert(key) {
        launchers.push(path);
    }
}

fn build_appimage_remove_changes(
    id: &str,
    bin_path: &Path,
    launchers: &[PathBuf],
) -> Vec<PlannedChange> {
    let mut changes = vec![
        PlannedChange {
            action: "remove".to_owned(),
            name: id.to_owned(),
            version: None,
            source: "appimage".to_owned(),
        },
        PlannedChange {
            action: "remove".to_owned(),
            name: bin_path.display().to_string(),
            version: None,
            source: "appimage".to_owned(),
        },
    ];
    for launcher in launchers {
        changes.push(PlannedChange {
            action: "remove".to_owned(),
            name: launcher.display().to_string(),
            version: None,
            source: "appimage".to_owned(),
        });
    }
    changes
}

fn format_appimage_remove_paths(bin_path: &Path, launchers: &[PathBuf]) -> String {
    let mut parts = vec![bin_path.display().to_string()];
    parts.extend(launchers.iter().map(|p| p.display().to_string()));
    parts.join(", ")
}

fn verify_restore_parent_dir(
    parent: &Path,
    roots: &[crate::source::appimage_external::RootPair],
    label: &str,
) -> Result<PathBuf, BackendError> {
    if let Some(canon_parent) = crate::source::canonical_non_symlink_dir(parent)
        && roots.iter().any(|(raw_r, canon_r)| {
            canon_parent == *canon_r && raw_r.as_deref().is_none_or(|r| r == parent)
        })
    {
        return Ok(canon_parent);
    }
    crate::source::verify_path_strictly_inside_roots(
        parent,
        roots,
        &format!("refusing {label} outside allowed directories"),
    )
}

fn verify_existing_ancestor_non_symlink(applications_dir: &Path) -> Result<bool, BackendError> {
    for ancestor in applications_dir.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => return Ok(!meta.file_type().is_symlink() && meta.is_dir()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BackendError::Io(format!(
                    "failed inspecting {}: {e}",
                    ancestor.display()
                )));
            }
        }
    }
    Ok(false)
}

fn is_missing_apps_dir_restore_target(
    parent: &Path,
    applications_dir: &Path,
) -> Result<bool, BackendError> {
    if !parent.starts_with(applications_dir) {
        return Ok(false);
    }
    match fs::symlink_metadata(applications_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            verify_existing_ancestor_non_symlink(applications_dir)
        }
        Ok(_) | Err(_) => Ok(false),
    }
}

fn validate_rollback_filename<'a, F>(
    target: &'a Path,
    ext_ok: F,
    label: &str,
) -> Result<&'a str, BackendError>
where
    F: Fn(&str) -> bool,
{
    if !target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing unsafe {label} `{}`",
            target.display()
        )));
    }
    let fname = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| BackendError::UnsupportedOp(format!("invalid {label}")))?;
    safe_single_component(fname, label)?;
    if !ext_ok(fname) {
        return Err(BackendError::UnsupportedOp(format!(
            "unexpected extension for {label} `{}`",
            target.display()
        )));
    }
    Ok(fname)
}

fn validate_rollback_external_path<F>(
    raw: &str,
    roots: &[crate::source::appimage_external::RootPair],
    ext_ok: F,
    label: &str,
) -> Result<PathBuf, BackendError>
where
    F: Fn(&str) -> bool,
{
    let target = Path::new(raw);
    let fname = validate_rollback_filename(target, ext_ok, label)?;
    let parent = target
        .parent()
        .ok_or_else(|| BackendError::UnsupportedOp(format!("invalid {label}")))?;
    let canon_parent = verify_restore_parent_dir(parent, roots, label)?;
    Ok(canon_parent.join(fname))
}

fn trash_or_unlink_file(path: &Path, data_home: Option<&Path>) -> Result<(), BackendError> {
    ensure_unprivileged_for_data_cleanup()?;
    if let Some(dh) = data_home
        && move_to_xdg_trash(path, Some(dh))?.is_some()
    {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(BackendError::Io(format!(
            "failed removing {}: {err}",
            path.display()
        ))),
    }
}

fn unique_external_name(id: &str, bin_path: &Path, seen_names: &HashSet<String>) -> String {
    if !seen_names.contains(&id.to_ascii_lowercase()) {
        return id.to_owned();
    }
    if let Some(parent) = bin_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
    {
        let candidate = format!("{id}@{parent}");
        if !seen_names.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    for idx in 2..1000_usize {
        let candidate = format!("{id}#{idx}");
        if !seen_names.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    id.to_owned()
}

/// Strips a trailing `.appimage` extension (case-insensitive) when a non-empty stem remains.
pub(crate) fn strip_appimage_ext(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.eq_ignore_ascii_case("appimage") => stem,
        _ => name,
    }
}

/// Derives a sanitized, single-component `AppImage` identifier from a path or `URL`.
pub(crate) fn derive_app_id(target: &str) -> Result<String, BackendError> {
    let raw_last = target
        .split('?')
        .next()
        .unwrap_or(target)
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    let stem = strip_appimage_ext(raw_last);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "cannot derive valid AppImage identifier from `{target}`"
        )));
    }
    Ok(cleaned)
}

/// Checks that `path` is a non-empty regular file starting with an `ELF` or shebang header.
pub(crate) fn validate_appimage_payload(path: &Path) -> Result<(), BackendError> {
    use std::io::Read as _;

    if !regular_file_exists(path)? {
        return Err(BackendError::NotFound(path.display().to_string()));
    }
    let mut file = fs::File::open(path)
        .map_err(|e| BackendError::Io(format!("failed opening {}: {e}", path.display())))?;
    let mut head = [0_u8; 256];
    let n = file
        .read(&mut head)
        .map_err(|e| BackendError::Io(format!("failed reading {}: {e}", path.display())))?;
    if n == 0 {
        return Err(BackendError::UnsupportedOp(format!(
            "AppImage file `{}` is empty",
            path.display()
        )));
    }
    // Type 1 images can use an interpreter. This checks only the executable
    // header, not provenance or the embedded filesystem.
    let header = &head[..n];
    if !header.starts_with(b"\x7fELF") && !header.starts_with(b"#!") {
        return Err(BackendError::UnsupportedOp(format!(
            "target `{}` has no ELF or interpreter header",
            path.display()
        )));
    }
    Ok(())
}

/// Removes carriage returns, newlines, and `NUL` bytes from `.desktop` entry field values.
fn sanitize_desktop_val(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

/// Renders a `.desktop` entry owned by the `appimage` provider.
fn render_desktop_entry(id: &str, bin_path: &Path, origin: &str) -> String {
    render_desktop_entry_for_source(id, bin_path, origin, "appimage")
}

/// Renders a `.desktop` launcher entry recording the owning `source` and sanitized `origin`.
pub(crate) fn render_desktop_entry_for_source(
    id: &str,
    bin_path: &Path,
    origin: &str,
    source: &str,
) -> String {
    let safe_id = sanitize_desktop_val(id);
    let safe_exec = sanitize_desktop_val(&bin_path.to_string_lossy());
    let safe_origin = sanitize_desktop_val(origin);
    let safe_source = sanitize_desktop_val(source);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={safe_id}\n\
         Exec={safe_exec} %U\n\
         Terminal=false\n\
         Categories=Utility;\n\
         X-Rpmx-Source={safe_source}\n\
         X-Rpmx-Origin={safe_origin}\n"
    )
}

/// Reads and sanitizes the `X-Rpmx-Origin=` line from an existing `.desktop` file.
fn read_desktop_origin(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    raw.lines().find_map(|line| {
        line.strip_prefix("X-Rpmx-Origin=")
            .map(|v| metadata_uri(v.trim()))
    })
}

/// Expands a leading `~/` prefix using `$HOME` when present and non-empty.
fn expand_tilde_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{CommandOutput, CommandRequest};
    use crate::state::StatePaths;

    struct NoopRunner;
    impl CommandRunner for NoopRunner {
        /// Always fails because unit tests using `NoopRunner` do not expect subprocess calls.
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Err(BackendError::UnsupportedOp(
                "unexpected subprocess".to_owned(),
            ))
        }
    }

    fn appimage_test_dir(tag: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .join("target/rpmx-test-tmp")
            .join(format!("appimage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create test root");
        root
    }

    fn test_appimage_paths(root: &Path, dir_name: &str) -> AppImagePaths {
        AppImagePaths {
            appimages_dir: root.join(dir_name),
            applications_dir: root.join("applications"),
            state: StatePaths {
                user_db: root.join("state/user.db"),
                system_db: root.join("state/system.db"),
            },
        }
    }

    /// Verifies custom `AppImage` directory configuration and disabled `.desktop` shortcut creation.
    #[test]
    fn with_appimage_config_honors_custom_dir_and_disables_desktop_shortcut() {
        let root = appimage_test_dir("cfg");
        let custom_dir = root.join("custom-appimages");
        let paths = test_appimage_paths(&root, "default-appimages");
        let default_dir = paths.appimages_dir.clone();
        let apps_dir = paths.applications_dir.clone();
        let src_file = root.join("DemoTool.AppImage");
        fs::write(&src_file, b"\x7fELF\x02\x01\x01AppImagePayload").expect("write appimage");

        let runner = NoopRunner;
        let mut provider =
            AppImageProvider::with_paths(paths, false, &runner).with_desktop_entry(false);
        let install_op = MutatingOp::Install {
            target: src_file.to_string_lossy().into_owned(),
        };
        if env::var_os("RPMX_APPIMAGE_DIR").is_none() {
            provider = provider.with_appimage_config(Some(&custom_dir.to_string_lossy()), false);
            provider.apply(&install_op).expect("install to custom dir");
            assert!(custom_dir.join("DemoTool.AppImage").is_file());
            assert!(!default_dir.join("DemoTool.AppImage").exists());
        } else {
            provider.apply(&install_op).expect("install");
        }
        assert!(!apps_dir.join("rpmx-appimage-DemoTool.desktop").exists());
        let _ = fs::remove_dir_all(&root);
    }

    struct OkRunner;
    impl CommandRunner for OkRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[cfg(unix)]
    struct HttpDownloadRunner;
    #[cfg(unix)]
    impl CommandRunner for HttpDownloadRunner {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            if req.program == "curl"
                && let Some(pos) = req.args.iter().position(|a| a == "-o")
                && let Some(dest) = req.args.get(pos + 1)
            {
                fs::write(dest, b"\x7fELF\x02\x01\x01http-payload").expect("write dl");
            }
            Ok(CommandOutput {
                exit_code: 0,
                stdout: "0".repeat(64) + "  blob\n",
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn expand_tilde_and_payload_validation_reject_missing_and_empty() {
        let root = appimage_test_dir("payload");
        assert_eq!(
            expand_tilde_path("/opt/A.AppImage"),
            PathBuf::from("/opt/A.AppImage")
        );
        let tilde = expand_tilde_path("~/A.AppImage");
        if env::var_os("HOME").is_some_and(|h| !h.is_empty()) {
            assert_ne!(tilde, PathBuf::from("~/A.AppImage"));
        }
        let empty_file = root.join("Empty.AppImage");
        fs::write(&empty_file, b"").expect("write empty");
        assert!(matches!(
            validate_appimage_payload(&root.join("Missing.AppImage")),
            Err(BackendError::NotFound(_))
        ));
        assert!(matches!(
            validate_appimage_payload(&empty_file),
            Err(BackendError::UnsupportedOp(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appimage_discovery_search_and_info_handle_case_and_desktop_entries() {
        let root = appimage_test_dir("edge");
        let paths = test_appimage_paths(&root, "appimages");
        fs::create_dir_all(&paths.appimages_dir).expect("mkdir appimages");
        fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
        let runner = NoopRunner;
        let provider = AppImageProvider::with_paths(paths.clone(), true, &runner);
        assert!(matches!(
            provider.apply(&MutatingOp::Update { pkg: None }),
            Err(BackendError::NotFound(_))
        ));

        fs::write(paths.appimages_dir.join("Demo.AppImage"), b"\x7fELFdemo").expect("write Demo");
        fs::write(paths.appimages_dir.join("demo.AppImage"), b"\x7fELFdemo2").expect("write demo");
        fs::write(paths.appimages_dir.join("notes.txt"), b"skip").expect("write notes");
        fs::create_dir_all(paths.appimages_dir.join("SubDir.AppImage")).expect("mkdir ignore");
        let desktop = render_desktop_entry(
            "Demo",
            &paths.appimages_dir.join("Demo.AppImage"),
            "https://example.invalid/Demo.AppImage",
        );
        fs::write(
            paths.applications_dir.join("rpmx-appimage-Demo.desktop"),
            desktop,
        )
        .expect("write desktop");

        assert!(matches!(
            provider.find_installed("DEMO"),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert_eq!(provider.find_installed("Demo").expect("exact").0, "Demo");
        assert_eq!(provider.search("example.invalid").expect("search").len(), 1);
        let summary = provider.info("demo").expect("info").summary.unwrap();
        assert!(summary.starts_with("Installed at "));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appimage_rejects_disabled_updates_and_all_upgrades() {
        let root = appimage_test_dir("upd-dis");
        let base_paths = test_appimage_paths(&root, "appimages");
        let noop = NoopRunner;
        let no_upd = AppImageProvider::with_paths(base_paths, false, &noop);
        for op in [MutatingOp::Update { pkg: None }, MutatingOp::Upgrade] {
            assert!(matches!(
                no_upd.plan(&op),
                Err(BackendError::UnsupportedOp(_))
            ));
            assert!(matches!(
                no_upd.apply(&op),
                Err(BackendError::UnsupportedOp(_))
            ));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appimage_update_plans_and_applies_for_installed_images() {
        let root = appimage_test_dir("upd-ok");
        let base_paths = test_appimage_paths(&root, "appimages");
        fs::create_dir_all(&base_paths.appimages_dir).expect("mkdir appimages");
        fs::write(
            base_paths.appimages_dir.join("Demo.AppImage"),
            b"\x7fELFdemo",
        )
        .expect("write Demo");

        let ok_runner = OkRunner;
        let upd_provider = AppImageProvider::with_paths(base_paths, true, &ok_runner);
        assert!(
            upd_provider
                .plan(&MutatingOp::Update {
                    pkg: Some("Demo".into())
                })
                .is_ok()
        );
        assert!(matches!(
            upd_provider.plan(&MutatingOp::Update {
                pkg: Some("missing".into())
            }),
            Err(BackendError::NotFound(_))
        ));
        let applied = upd_provider
            .apply(&MutatingOp::Update { pkg: None })
            .expect("update all");
        assert!(applied.summary.contains("1 AppImage(s)"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn appimage_http_install_and_sidecar_safety_guards() {
        let root = appimage_test_dir("sidecar");
        let paths = test_appimage_paths(&root, "appimages");
        fs::create_dir_all(&paths.appimages_dir).expect("mkdir appimages");

        let dl_runner = HttpDownloadRunner;
        let provider = AppImageProvider::with_paths(paths.clone(), false, &dl_runner)
            .with_desktop_entry(false);
        let op = MutatingOp::Install {
            target: "https://example.invalid/CloudTool.AppImage".into(),
        };
        assert!(
            provider
                .plan(&op)
                .expect("plan http")
                .summary
                .contains("CloudTool")
        );
        provider.apply(&op).expect("apply http");
        assert!(paths.appimages_dir.join("CloudTool.AppImage").is_file());

        let sym_sc = paths.appimages_dir.join("CloudTool.AppImage.home");
        std::os::unix::fs::symlink(&root, &sym_sc).expect("symlink sidecar");
        assert!(matches!(
            provider.collect_verified_portable_sidecars("CloudTool"),
            Err(BackendError::UnsupportedOp(_))
        ));
        let _ = fs::remove_file(&sym_sc);
        fs::write(&sym_sc, b"file-not-dir").expect("file sidecar");
        assert!(matches!(
            provider.collect_verified_portable_sidecars("CloudTool"),
            Err(BackendError::UnsupportedOp(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn insert_backup_journal_row(store: &StateStore, meta: Option<&str>, ts: u64) -> String {
        let jid = store
            .record_journal(
                StateScope::User,
                &crate::state::NewJournalEntry {
                    source: "appimage",
                    op: "remove",
                    target: "CloudTool",
                    previous_ref: None,
                    backup_dir: None,
                    metadata_json: meta,
                    ts,
                },
            )
            .expect("record journal");
        let bdir = store.backup_dir_for(StateScope::User, "appimage", jid);
        fs::create_dir_all(&bdir).expect("mkdir backup");
        store
            .update_journal_backup(StateScope::User, jid, Some(&bdir.to_string_lossy()), meta)
            .expect("set backup");
        jid.to_string()
    }

    #[cfg(unix)]
    #[test]
    fn appimage_resolve_rollback_rejects_missing_or_corrupt_metadata() {
        let root = appimage_test_dir("rb-meta");
        let paths = test_appimage_paths(&root, "appimages");
        let dl_runner = HttpDownloadRunner;
        let provider = AppImageProvider::with_paths(paths, false, &dl_runner);
        let store = provider.state_store();

        let missing_id = insert_backup_journal_row(&store, None, 100);
        assert!(matches!(
            provider.resolve_rollback(Some(&missing_id)),
            Err(BackendError::UnsupportedOp(_))
        ));
        let corrupt_id = insert_backup_journal_row(&store, Some("{bad"), 101);
        assert!(matches!(
            provider.resolve_rollback(Some(&corrupt_id)),
            Err(BackendError::Io(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn appimage_should_save_backup_respects_zero_max_backups() {
        let root = appimage_test_dir("zero-bk");
        let paths = test_appimage_paths(&root, "appimages");
        fs::create_dir_all(&paths.appimages_dir).expect("mkdir");
        let bin = paths.appimages_dir.join("Demo.AppImage");
        fs::write(&bin, b"app").expect("write bin");
        let dl_runner = HttpDownloadRunner;
        let zero = AppImageProvider::with_paths(paths.clone(), false, &dl_runner)
            .with_backup_policy(true, 0);
        let one =
            AppImageProvider::with_paths(paths, false, &dl_runner).with_backup_policy(true, 1);
        assert!(!zero.should_save_backup(&bin).expect("zero backups"));
        assert!(one.should_save_backup(&bin).expect("one backup"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn setup_mock_ext_tree(root: &Path) -> (AppImagePaths, PathBuf, PathBuf, PathBuf) {
        let (home, extra) = (root.join("home"), root.join("extra"));
        let mut paths = test_appimage_paths(root, "managed");
        paths.applications_dir = home.join(".local/share/applications");
        for d in [
            home.join("AppImages"),
            home.join("Applications"),
            paths.applications_dir.clone(),
            extra.clone(),
            paths.appimages_dir.clone(),
        ] {
            fs::create_dir_all(d).expect("mkdir");
        }
        let home_ai = home.join("AppImages/HomeOnly.AppImage");
        let apps_ai = home.join("Applications/AppsOnly.AppImage");
        let extra_ai = extra.join("Explicit.AppImage");
        for p in [&home_ai, &apps_ai, &extra_ai] {
            fs::write(p, b"\x7fELFappimage").expect("write ai");
        }
        fs::write(
            paths.applications_dir.join("leak.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nExec={}\n",
                apps_ai.display()
            ),
        )
        .expect("desktop");
        (paths, home, extra, home_ai)
    }

    #[cfg(unix)]
    #[test]
    fn mock_backend_skips_home_external_scan_while_allowing_explicit_dirs_and_adopt() {
        use std::ffi::OsString;
        struct ShaStub;
        impl CommandRunner for ShaStub {
            fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{}  f\n", "a".repeat(64)),
                    stderr: String::new(),
                })
            }
        }
        assert_eq!(
            home_external_scan_policy_with(|k| (k == "MOCK_BACKEND").then(|| OsString::from("/m"))),
            HomeExternalScan::Disabled
        );
        assert_eq!(
            home_external_scan_policy_with(
                |k| (k == "RPMX_APPIMAGE_DIR").then(|| OsString::from("/x"))
            ),
            HomeExternalScan::Disabled
        );
        assert_eq!(
            home_external_scan_policy_with(|_| None),
            HomeExternalScan::DefaultHomeDirs
        );

        let root = appimage_test_dir("mock-ext-scan");
        let (paths, home, extra, home_ai) = setup_mock_ext_tree(&root);
        let runner = ShaStub;
        let mut p = AppImageProvider::with_paths(paths, false, &runner).with_home_dir(home);
        p.home_external_scan = HomeExternalScan::Disabled;
        assert_eq!(
            p.discover_external_appimages().expect("none without ext"),
            Vec::new()
        );

        let p_ext = p.with_external_dirs(vec![extra]);
        let found = p_ext.discover_external_appimages().expect("only explicit");
        assert_eq!(
            found.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["Explicit"]
        );
        let adopted = p_ext
            .adopt_external_appimage(&home_ai, None, false)
            .expect("adopt ok");
        assert_eq!(adopted.changes[0].source, "appimage");
        let _ = fs::remove_dir_all(&root);
    }

    struct ShaOkTestRunner;
    impl CommandRunner for ShaOkTestRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{}  f\n", "a".repeat(64)),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn appimage_internal_backup_and_scan_guards() {
        let root = appimage_test_dir("internal-guards-scan");
        let paths = test_appimage_paths(&root, "appimages");
        let reg_file = root.join("f.AppImage");
        let desk = root.join("a.desktop");
        let bdir = root.join("bkp");
        fs::create_dir_all(paths.appimages_dir.join("Dir.AppImage")).expect("mkdir Dir");
        fs::create_dir_all(&bdir).expect("mkdir bkp");
        fs::write(&reg_file, b"\x7fELF\x02\x01\x01ok").expect("write app");
        fs::write(&desk, b"[Desktop Entry]\n").expect("write desk");
        let gh_ai = paths.appimages_dir.join("Gh.AppImage");
        fs::write(&gh_ai, b"\x7fELF\x02\x01\x01gh").expect("write gh");
        let runner = ShaOkTestRunner;
        let prov = AppImageProvider::with_paths(paths.clone(), false, &runner);
        let desk_slice = [desk];
        let target = AppImageBackupTarget {
            id: "id",
            bin_path: &reg_file,
            launchers: &desk_slice,
            is_adopted: false,
        };
        let meta = prov
            .snapshot_appimage_backup(&target, &bdir)
            .expect("backup");
        assert_eq!(meta.dest_bin_path, None);
        assert_eq!(
            meta.dest_desktop_path.as_deref(),
            Some(desk_slice[0].to_string_lossy().as_ref())
        );
        assert!(open_optional_appimages_dir(&reg_file).is_err());
        let gh_set = HashSet::from([gh_ai]);
        for entry in fs::read_dir(&paths.appimages_dir)
            .expect("readdir")
            .flatten()
        {
            assert_eq!(
                read_managed_appimage_entry(&entry, &gh_set).expect("ok"),
                None
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appimage_internal_restore_and_unlink_guards() {
        let root = appimage_test_dir("internal-guards-unlink");
        let reg_file = root.join("f.AppImage");
        fs::write(&reg_file, b"\x7fELF\x02\x01\x01ok").expect("write app");
        let canon_root = fs::canonicalize(&root).expect("canon");
        assert!(
            verify_restore_parent_dir(
                &root,
                &[(Some(PathBuf::from("/mismatch")), canon_root)],
                "l"
            )
            .is_err()
        );
        assert!(matches!(
            validate_rollback_external_path("rel/A.AppImage", &[], has_appimage_ext, "l"),
            Err(BackendError::UnsupportedOp(msg)) if msg.contains("refusing unsafe")
        ));
        assert!(matches!(
            validate_rollback_external_path("/abs/../A.AppImage", &[], has_appimage_ext, "l"),
            Err(BackendError::UnsupportedOp(msg)) if msg.contains("refusing unsafe")
        ));
        assert!(trash_or_unlink_file(&root.join("absent"), None).is_ok());
        assert!(trash_or_unlink_file(&reg_file.join("child"), None).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn should_save_backup_and_missing_apps_dir_guards() {
        let root = appimage_test_dir("backup-missing-apps-guards");
        let paths = test_appimage_paths(&root, "appimages");
        let reg = root.join("Tool.AppImage");
        let missing = root.join("Missing.AppImage");
        fs::create_dir_all(paths.state.user_db.parent().unwrap()).expect("mkdir state parent");
        fs::write(&reg, b"\x7fELF\x02\x01\x01ok").expect("write reg");
        let runner = ShaOkTestRunner;

        let mut disabled = AppImageProvider::with_paths(paths.clone(), false, &runner);
        disabled.backup_on_overwrite = false;
        assert!(!disabled.should_save_backup(&reg).expect("ok"));
        disabled.max_backups = 0;
        disabled.backup_on_overwrite = true;
        assert!(!disabled.should_save_backup(&reg).expect("ok"));

        let enabled = AppImageProvider::with_paths(paths.clone(), false, &runner);
        assert!(!enabled.should_save_backup(&missing).expect("ok"));
        assert!(enabled.should_save_backup(&reg).expect("ok"));
        enabled
            .save_backup("missing", &missing, &[], "remove", None)
            .expect("no-op for missing file");
        assert!(matches!(
            enabled
                .state_store()
                .list_journal(Some(StateScope::User), Some("appimage"))
                .expect("journal")
                .as_slice(),
            []
        ));

        let existing_apps = root.join("existing-apps");
        fs::create_dir_all(&existing_apps).expect("mkdir apps");
        assert!(!is_missing_apps_dir_restore_target(&existing_apps, &existing_apps).expect("ok"));
        let not_dir_apps = reg.join("apps");
        assert!(!is_missing_apps_dir_restore_target(&not_dir_apps, &not_dir_apps).expect("ok"));
        let sym_parent = root.join("sym-parent");
        std::os::unix::fs::symlink(&existing_apps, &sym_parent).expect("sym");
        let sym_apps = sym_parent.join("apps");
        assert!(!is_missing_apps_dir_restore_target(&sym_apps, &sym_apps).expect("ok"));
        assert!(!verify_existing_ancestor_non_symlink(&reg).expect("non-dir"));
        assert!(verify_existing_ancestor_non_symlink(&reg.join("sub")).is_err());
        let valid_missing = root.join("missing-apps/sub");
        assert!(is_missing_apps_dir_restore_target(&valid_missing, &valid_missing).expect("ok"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_backup_desktop_fallback_respects_adopted_and_explicit_launchers() {
        let root = appimage_test_dir("save-backup-launchers");
        let paths = test_appimage_paths(&root, "appimages");
        fs::create_dir_all(&paths.appimages_dir).expect("mkdir appimages");
        fs::create_dir_all(&paths.applications_dir).expect("mkdir apps");
        fs::create_dir_all(paths.state.user_db.parent().unwrap()).expect("mkdir state");
        let managed_bin = paths.appimages_dir.join("Tool.AppImage");
        let adopted_bin = root.join("ext/Ext.AppImage");
        fs::create_dir_all(adopted_bin.parent().unwrap()).expect("mkdir ext");
        fs::write(&managed_bin, b"\x7fELF\x02\x01\x01m").expect("write managed");
        fs::write(&adopted_bin, b"\x7fELF\x02\x01\x01a").expect("write adopted");
        let default_tool_desk = paths.applications_dir.join("rpmx-appimage-Tool.desktop");
        let default_ext_desk = paths.applications_dir.join("rpmx-appimage-Ext.desktop");
        let custom_desk = paths.applications_dir.join("custom-tool.desktop");
        for d in [&default_tool_desk, &default_ext_desk, &custom_desk] {
            fs::write(d, b"[Desktop Entry]\n").expect("write desktop");
        }
        let runner = ShaOkTestRunner;
        let prov = AppImageProvider::with_paths(paths, false, &runner);

        prov.save_backup("Tool", &managed_bin, &[], "remove", None)
            .expect("managed default fallback");
        prov.save_backup("Ext", &adopted_bin, &[], "remove", None)
            .expect("adopted no default fallback");
        prov.save_backup(
            "Tool",
            &managed_bin,
            std::slice::from_ref(&custom_desk),
            "remove",
            None,
        )
        .expect("managed explicit launcher");

        let metas: Vec<AppImageBackupMeta> = prov
            .state_store()
            .list_journal(Some(StateScope::User), Some("appimage"))
            .expect("journal")
            .into_iter()
            .map(|e| serde_json::from_str(e.metadata_json.as_deref().unwrap()).unwrap())
            .collect();
        assert!(metas[2].desktop_sha256.is_some());
        assert_eq!(metas[1].desktop_sha256, None);
        assert_eq!(metas[0].dest_bin_path, None);
        assert_eq!(
            metas[0].dest_desktop_path.as_deref(),
            Some(custom_desk.to_string_lossy().as_ref())
        );
        assert!(metas[0].desktop_sha256.is_some());
        let _ = fs::remove_dir_all(&root);
    }
}
