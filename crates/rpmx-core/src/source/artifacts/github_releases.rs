//! Verified user-scoped GitHub Releases binary [`SourceProvider`].

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked, validate_op,
    validate_query,
};
use crate::config::DownloadAccelerator;
use crate::events::unix_now_secs;
use crate::source::{
    SourceProvider, TarballPaths, TarballProvider, UserXdgDirs,
    appimage::{
        derive_app_id, has_appimage_ext, render_desktop_entry_for_source, strip_appimage_ext,
        validate_appimage_payload,
    },
    copy_regular_file_no_symlinks, encode_query_component, is_http_url, metadata_uri,
    regular_file_exists, resolve_user_xdg_dirs, safe_single_component,
    staging::ArchiveStage,
    tarball::{ensure_safe_destination_ancestors, resolve_tarball_paths},
    validate_sha256_hex,
};
use crate::state::{InstalledFileEntry, InstalledTarball, StateScope, StateStore};

const DEFAULT_GITHUB_API: &str = "https://api.github.com";
const GITHUB_USER_AGENT: &str = concat!(
    "rpmx/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/aka-0x4C3DD/rpmx)"
);

/// Resolved installation prefixes and DB paths for user-scoped GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubReleasePaths {
    pub tarball: TarballPaths,
    pub appimages_dir: PathBuf,
    pub applications_dir: PathBuf,
}

/// Resolves user-scoped archive and `AppImage` destination paths for GitHub Releases.
#[must_use]
pub fn resolve_github_release_paths() -> GithubReleasePaths {
    let app = crate::source::appimage::resolve_appimage_paths();
    GithubReleasePaths {
        tarball: resolve_tarball_paths(StateScope::User),
        appimages_dir: app.appimages_dir,
        applications_dir: app.applications_dir,
    }
}

fn is_valid_github_segment(seg: &str) -> bool {
    let valid_chars = seg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    !seg.is_empty() && !seg.starts_with('-') && !matches!(seg, "." | "..") && valid_chars
}

/// Normalizes `<owner>/<repo>` or `https://github.com/<owner>/<repo>` strictly without path traversal.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if the repository specifier is invalid or untrusted.
pub fn normalize_github_repo(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let slug = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if is_http_url(trimmed) {
        return Err(BackendError::UnsupportedOp(format!(
            "unsupported GitHub repository URL `{raw}` (expected https://github.com/owner/repo)"
        )));
    } else {
        trimmed
    };
    let clean = slug.strip_suffix(".git").unwrap_or(slug);
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() != 2 {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid GitHub repository `{raw}` (expected owner/repo)"
        )));
    }
    if !parts.into_iter().all(is_valid_github_segment) {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid GitHub repository identifier `{raw}`"
        )));
    }
    Ok(clean.to_owned())
}

/// User-scoped GitHub Releases binary provider delegating installs cleanly to verified
/// [`crate::source::tarball::TarballProvider`] and [`crate::source::appimage::AppImageProvider`] handlers.
pub struct GithubReleasesProvider<'r> {
    paths: GithubReleasePaths,
    home_dir: Option<PathBuf>,
    xdg_dirs: UserXdgDirs,
    expected_sha256: Option<String>,
    desktop_entry: bool,
    accelerator: DownloadAccelerator,
    parallel_downloads: u8,
    backup_on_overwrite: bool,
    max_backups: usize,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> GithubReleasesProvider<'r> {
    /// Creates a GitHub Releases provider resolving paths from the current environment.
    #[must_use]
    pub fn from_env(expected_sha256: Option<String>, runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths: resolve_github_release_paths(),
            home_dir: env::var_os("HOME").and_then(crate::source::is_clean_absolute_dir_var),
            xdg_dirs: resolve_user_xdg_dirs(),
            expected_sha256,
            desktop_entry: true,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            offline: false,
            runner,
        }
    }

    /// Creates a GitHub Releases provider using explicit resolved `paths`.
    #[must_use]
    pub const fn with_paths(
        paths: GithubReleasePaths,
        expected_sha256: Option<String>,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        Self {
            paths,
            home_dir: None,
            xdg_dirs: UserXdgDirs {
                data_home: None,
                cache_home: None,
            },
            expected_sha256,
            desktop_entry: true,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            offline: false,
            runner,
        }
    }

    /// Skips remote GitHub API queries when running offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Overrides the `$HOME` root forwarded to delegated archive installs.
    #[must_use]
    pub fn with_home_dir(mut self, home: PathBuf) -> Self {
        self.home_dir = Some(home);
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
            let expanded = if let Some(rest) = custom.strip_prefix("~/")
                && let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty())
            {
                PathBuf::from(home).join(rest)
            } else {
                PathBuf::from(custom)
            };
            if let Some(valid_dir) = super::tarball::validate_prefix_override(expanded.as_os_str())
            {
                self.paths.appimages_dir = valid_dir;
            }
        }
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

    /// Configures archive download accelerator and concurrency limit.
    #[must_use]
    pub const fn with_accelerator(
        mut self,
        accelerator: DownloadAccelerator,
        parallel_downloads: u8,
    ) -> Self {
        self.accelerator = accelerator;
        self.parallel_downloads = parallel_downloads;
        self
    }

    /// Configures backup retention when overwriting or removing installed releases.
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

    fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.tarball.state.user_db.clone(),
            self.paths.tarball.state.system_db.clone(),
        )
    }

    fn tarball_delegate(&self) -> TarballProvider<'r> {
        let mut provider = TarballProvider::with_paths(
            StateScope::User,
            self.paths.tarball.clone(),
            self.expected_sha256.clone(),
            self.runner,
        )
        .with_source_id("github-releases")
        .with_alt_prefix(self.paths.appimages_dir.clone())
        .with_xdg_dirs(
            self.xdg_dirs.data_home.clone(),
            self.xdg_dirs.cache_home.clone(),
        )
        .with_accelerator(self.accelerator, self.parallel_downloads)
        .with_backup_policy(self.backup_on_overwrite, self.max_backups);
        if let Some(ref home) = self.home_dir {
            provider = provider.with_home_dir(home.clone());
        }
        provider
    }

    fn appimage_desktop_ids_for_repo(&self, repo: &str) -> Vec<String> {
        let Ok(Some((_, files))) =
            self.state_store()
                .find_manifest_for_source(StateScope::User, "github-releases", repo)
        else {
            return Vec::new();
        };
        appimage_ids_from_files(&files)
    }

    fn remove_appimage_desktop(&self, id: &str) {
        let desktop = self
            .paths
            .applications_dir
            .join(format!("rpmx-appimage-{id}.desktop"));
        if let Ok(meta) = fs::symlink_metadata(&desktop)
            && !meta.file_type().is_symlink()
            && meta.is_file()
        {
            let _ = fs::remove_file(desktop);
        }
    }

    fn fetch_latest_release(&self, repo_slug: &str) -> Result<ReleaseMeta, BackendError> {
        if self.offline {
            return Err(BackendError::UnsupportedOp(
                "cannot query GitHub Releases API in offline mode".to_owned(),
            ));
        }
        let url = format!(
            "{}/repos/{}/releases/latest",
            github_api_base().trim_end_matches('/'),
            repo_slug
        );
        let out = run_checked(
            self.runner,
            "curl",
            &[
                "-fsSL".to_owned(),
                "-H".to_owned(),
                "Accept: application/vnd.github+json".to_owned(),
                "-A".to_owned(),
                GITHUB_USER_AGENT.to_owned(),
                url,
            ],
            false,
        )?;
        parse_release_json(&out.stdout, repo_slug)
    }
}

impl SourceProvider for GithubReleasesProvider<'_> {
    fn id(&self) -> &'static str {
        "github-releases"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        false
    }

    fn supports_delete_data(&self) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let installed_items = self.list(ListFilter::Installed)?;
        if self.offline {
            let needle = query.trim().to_ascii_lowercase();
            return Ok(installed_items
                .into_iter()
                .filter(|p| {
                    needle.is_empty()
                        || p.name.to_ascii_lowercase().contains(&needle)
                        || p.summary
                            .as_deref()
                            .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
                })
                .collect());
        }
        let installed: std::collections::HashSet<String> = installed_items
            .into_iter()
            .map(|p| p.name.to_ascii_lowercase())
            .collect();
        let url = format!(
            "{}/search/repositories?q={}&per_page=10",
            github_api_base().trim_end_matches('/'),
            encode_query_component(query.trim())
        );
        let out = run_checked(
            self.runner,
            "curl",
            &[
                "-fsSL".to_owned(),
                "-H".to_owned(),
                "Accept: application/vnd.github+json".to_owned(),
                "-A".to_owned(),
                GITHUB_USER_AGENT.to_owned(),
                url,
            ],
            false,
        )?;
        parse_repo_search_json(&out.stdout, &installed)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let repo = normalize_github_repo(pkg)?;
        let local_manifest = self.state_store().find_manifest_for_source(
            StateScope::User,
            "github-releases",
            &repo,
        )?;
        if self.offline {
            return match local_manifest {
                Some((row, _)) => Ok(PackageDetails {
                    name: repo.clone(),
                    version: row.version,
                    source: "github-releases".to_owned(),
                    installed: true,
                    summary: Some(format!("GitHub Release -> {}", row.prefix)),
                    description: row.uri,
                    arch: Some(env::consts::ARCH.to_owned()),
                    repo: Some(format!("https://github.com/{repo}")),
                    license: None,
                }),
                None => Err(BackendError::NotFound(repo)),
            };
        }
        let release = self.fetch_latest_release(&repo)?;
        let installed = local_manifest.is_some();
        Ok(PackageDetails {
            name: repo.clone(),
            version: release.tag_name,
            source: "github-releases".to_owned(),
            installed,
            summary: Some(format!("Asset: {}", release.asset_name)),
            description: release.description,
            arch: Some(env::consts::ARCH.to_owned()),
            repo: Some(format!("https://github.com/{repo}")),
            license: None,
        })
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        if filter == ListFilter::Updates {
            return Ok(Vec::new());
        }
        let rows = self
            .state_store()
            .list_manifests_for_source(Some(StateScope::User), "github-releases")?;
        Ok(rows
            .into_iter()
            .map(|r| PackageSummary {
                name: r.name,
                version: Some(r.version),
                source: "github-releases".to_owned(),
                installed: true,
                summary: Some(format!("GitHub Release -> {}", r.prefix)),
                verified: Some(false),
                scope: Some("user".to_owned()),
            })
            .collect())
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(vec![RepoSource {
            id: "github-releases-user".to_owned(),
            name: "GitHub Releases (~/.local)".to_owned(),
            enabled: true,
            uri: Some("https://github.com".to_owned()),
            source: Some("github-releases".to_owned()),
        }])
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let store = self.state_store();
        let mut records =
            store.history_from_journal(Some(StateScope::User), Some("github-releases"))?;
        records.extend(store.read_source_history("github-releases")?);
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => self.plan_release_mutation(op, target, "Install"),
            MutatingOp::Update { pkg: Some(pkg) } => self.plan_release_mutation(op, pkg, "Update"),
            MutatingOp::Remove { pkg, delete_data } => {
                let repo = normalize_github_repo(pkg)?;
                self.tarball_delegate().plan(&MutatingOp::Remove {
                    pkg: repo,
                    delete_data: *delete_data,
                })
            }
            MutatingOp::Rollback { .. } => self.tarball_delegate().plan(op),
            _ => Err(BackendError::UnsupportedOp(format!(
                "operation not supported on `github-releases`: {op:?}"
            ))),
        }
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } | MutatingOp::Update { pkg: Some(target) } => {
                let repo = normalize_github_repo(target)?;
                let release = self.fetch_latest_release(&repo)?;
                self.install_release(&repo, &release, op)
            }
            MutatingOp::Remove { pkg, delete_data } => self.apply_remove(pkg, *delete_data),
            MutatingOp::Rollback { tx_id } => self.apply_rollback(op, tx_id.as_deref()),
            _ => Err(BackendError::UnsupportedOp(format!(
                "operation not supported on `github-releases`: {op:?}"
            ))),
        }
    }
}

struct RestoredAppImages {
    origin: String,
    items: Vec<(String, PathBuf)>,
}

struct PreparedAppImageTarget {
    id: String,
    dest_bin: PathBuf,
    actual_sha: String,
    previous: Option<(InstalledTarball, Vec<InstalledFileEntry>)>,
}

impl GithubReleasesProvider<'_> {
    fn apply_remove(&self, pkg: &str, delete_data: bool) -> Result<ActionOutcome, BackendError> {
        let repo = normalize_github_repo(pkg)?;
        let desktop_ids = self.appimage_desktop_ids_for_repo(&repo);
        let outcome = self.tarball_delegate().apply(&MutatingOp::Remove {
            pkg: repo,
            delete_data,
        })?;
        for id in desktop_ids {
            self.remove_appimage_desktop(&id);
        }
        Ok(outcome)
    }

    fn apply_rollback(
        &self,
        op: &MutatingOp,
        tx_id: Option<&str>,
    ) -> Result<ActionOutcome, BackendError> {
        let tarball = self.tarball_delegate();
        let target_repo = tarball.resolve_rollback_target(tx_id)?;
        let prev_desktop_ids = self.appimage_desktop_ids_for_repo(&target_repo);
        let outcome = tarball.apply(op)?;
        let restored_appimages = self.restored_appimage_entries(&target_repo)?;
        self.sync_desktop_entries_after_rollback(&prev_desktop_ids, restored_appimages);
        Ok(outcome)
    }

    fn sync_desktop_entries_after_rollback(
        &self,
        prev_desktop_ids: &[String],
        restored_appimages: Option<RestoredAppImages>,
    ) {
        let restored_ids: std::collections::HashSet<&str> = restored_appimages
            .as_ref()
            .map_or_else(std::collections::HashSet::new, |restored| {
                restored.items.iter().map(|(id, _)| id.as_str()).collect()
            });
        for old_id in prev_desktop_ids {
            if !restored_ids.contains(old_id.as_str()) {
                self.remove_appimage_desktop(old_id);
            }
        }
        if self.desktop_entry
            && let Some(restored) = restored_appimages
        {
            for (id, bin_path) in restored.items {
                let _ = self.write_appimage_desktop(&id, &bin_path, &restored.origin);
            }
        }
    }

    fn restored_appimage_entries(
        &self,
        target_repo: &str,
    ) -> Result<Option<RestoredAppImages>, BackendError> {
        let manifest = self.state_store().find_manifest_for_source(
            StateScope::User,
            "github-releases",
            target_repo,
        )?;
        Ok(manifest.map(|(row, files)| {
            let origin = row.uri.unwrap_or_else(|| target_repo.to_owned());
            let items = files
                .into_iter()
                .filter(|f| has_appimage_ext(&f.path))
                .filter_map(|f| {
                    let p = PathBuf::from(&f.path);
                    let stem = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(|name| strip_appimage_ext(name).to_owned())?;
                    Some((stem, p))
                })
                .collect();
            RestoredAppImages { origin, items }
        }))
    }
    fn plan_release_mutation(
        &self,
        op: &MutatingOp,
        raw_target: &str,
        action_verb: &str,
    ) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let repo = normalize_github_repo(raw_target)?;
        let release = self.fetch_latest_release(&repo)?;
        let (_action, _, mut changes) = op_action_and_changes(op, "github-releases");
        if let Some(first) = changes.first_mut() {
            first.name.clone_from(&repo);
            first.version = Some(release.tag_name.clone());
        }
        let prep = if action_verb == "Update" {
            format!("to {}", release.tag_name)
        } else {
            release.tag_name
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "{action_verb} GitHub release {repo} {prep} ({})",
                release.asset_name
            ),
            changes,
        })
    }

    fn install_release(
        &self,
        repo: &str,
        release: &ReleaseMeta,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let stage = ArchiveStage::new(StateScope::User)?;
        let dest = stage.payload();
        let _ = run_checked(
            self.runner,
            "curl",
            &[
                "-fsSL".to_owned(),
                "-A".to_owned(),
                GITHUB_USER_AGENT.to_owned(),
                "-o".to_owned(),
                dest.to_string_lossy().into_owned(),
                release.asset_url.clone(),
            ],
            false,
        )?;

        if release
            .asset_name
            .to_ascii_lowercase()
            .ends_with(".appimage")
        {
            return self.install_appimage_release(repo, release, &stage, op);
        }

        let prev_desktop_ids = self.appimage_desktop_ids_for_repo(repo);
        let outcome = self.tarball_delegate().apply_staged_archive_install(
            &super::tarball::StagedArchiveInstall {
                stage: &stage,
                logical_name: repo,
                version_override: Some(&release.tag_name),
                source_uri: &release.asset_url,
                op,
            },
        )?;
        for id in prev_desktop_ids {
            self.remove_appimage_desktop(&id);
        }
        Ok(outcome)
    }

    fn write_appimage_desktop(
        &self,
        id: &str,
        dest_bin: &Path,
        origin: &str,
    ) -> Result<PathBuf, BackendError> {
        fs::create_dir_all(&self.paths.applications_dir).map_err(|e| {
            BackendError::Io(format!(
                "failed creating {}: {e}",
                self.paths.applications_dir.display()
            ))
        })?;
        let path = self
            .paths
            .applications_dir
            .join(format!("rpmx-appimage-{id}.desktop"));
        regular_file_exists(&path)?;
        let desktop = render_desktop_entry_for_source(id, dest_bin, origin, "github-releases");
        fs::write(&path, desktop)
            .map_err(|e| BackendError::Io(format!("failed writing .desktop entry: {e}")))?;
        Ok(path)
    }

    fn verify_appimage_release_destination(
        &self,
        store: &StateStore,
        repo: &str,
        id: &str,
        dest_bin: &Path,
    ) -> Result<Option<(InstalledTarball, Vec<InstalledFileEntry>)>, BackendError> {
        let dest_bin_str = dest_bin.to_string_lossy().into_owned();
        let previous = store.find_manifest_for_source(StateScope::User, "github-releases", repo)?;
        let owned_by_repo = previous
            .as_ref()
            .is_some_and(|(_, files)| files.iter().any(|f| f.path == dest_bin_str));
        if self.desktop_entry {
            regular_file_exists(
                &self
                    .paths
                    .applications_dir
                    .join(format!("rpmx-appimage-{id}.desktop")),
            )?;
        }
        if regular_file_exists(dest_bin)? && !owned_by_repo {
            return Err(BackendError::Io(format!(
                "refusing to overwrite existing unowned file `{dest_bin_str}`"
            )));
        }
        Ok(previous)
    }

    fn verify_appimage_release_payload(
        &self,
        tarball: &TarballProvider<'_>,
        stage: &ArchiveStage,
    ) -> Result<String, BackendError> {
        let _ =
            tarball.ensure_matching_scope_prefix(&self.paths.appimages_dir.to_string_lossy())?;
        if let Some(ref expected) = self.expected_sha256 {
            validate_sha256_hex(expected)?;
        }
        let actual_sha = tarball.verified_sha256(stage)?;
        validate_appimage_payload(&stage.payload())?;
        Ok(actual_sha)
    }

    fn prepare_appimage_release_target(
        &self,
        store: &StateStore,
        repo: &str,
        release: &ReleaseMeta,
        stage: &ArchiveStage,
    ) -> Result<PreparedAppImageTarget, BackendError> {
        let tarball = self.tarball_delegate();
        let actual_sha = self.verify_appimage_release_payload(&tarball, stage)?;
        let id = derive_app_id(&release.asset_name)?;
        let dest_bin = self.paths.appimages_dir.join(format!("{id}.AppImage"));
        let previous = self.verify_appimage_release_destination(store, repo, &id, &dest_bin)?;
        fs::create_dir_all(&self.paths.appimages_dir).map_err(|e| {
            BackendError::Io(format!(
                "failed creating {}: {e}",
                self.paths.appimages_dir.display()
            ))
        })?;
        ensure_safe_destination_ancestors(&self.paths.appimages_dir, &dest_bin)?;
        if let Some((ref prev_row, ref prev_files)) = previous {
            tarball.save_tarball_backup(store, prev_row, prev_files, "install")?;
        }
        Ok(PreparedAppImageTarget {
            id,
            dest_bin,
            actual_sha,
            previous,
        })
    }

    fn write_optional_appimage_desktop(
        &self,
        prep: &PreparedAppImageTarget,
        origin: &str,
    ) -> Result<Option<PathBuf>, BackendError> {
        if !self.desktop_entry {
            return Ok(None);
        }
        let path = self
            .write_appimage_desktop(&prep.id, &prep.dest_bin, origin)
            .inspect_err(|_| {
                let _ = fs::remove_file(&prep.dest_bin);
            })?;
        Ok(Some(path))
    }

    fn commit_appimage_release_manifest(
        &self,
        store: &StateStore,
        repo: &str,
        release: &ReleaseMeta,
        prep: &PreparedAppImageTarget,
    ) -> Result<(), BackendError> {
        let origin = metadata_uri(&release.asset_url);
        let desktop = self.write_optional_appimage_desktop(prep, &origin)?;
        let dest_bin_str = prep.dest_bin.to_string_lossy().into_owned();
        let installed_at = unix_now_secs();
        let pkg_row = InstalledTarball {
            scope: StateScope::User,
            source: "github-releases".to_owned(),
            name: repo.to_owned(),
            version: release.tag_name.clone(),
            prefix: self.paths.appimages_dir.to_string_lossy().into_owned(),
            sha256: Some(prep.actual_sha.clone()),
            uri: Some(origin),
            installed_at,
        };
        let entries = vec![InstalledFileEntry {
            path: dest_bin_str.clone(),
            sha256: prep.actual_sha.clone(),
        }];
        if let Err(err) = store.record_tarball(&pkg_row, &entries) {
            let _ = fs::remove_file(&prep.dest_bin);
            if let Some(ref dp) = desktop {
                let _ = fs::remove_file(dp);
            }
            return Err(err);
        }
        if let Some((ref prev_row, ref prev_files)) = prep.previous {
            self.prune_previous_appimage_artifacts(prev_row, prev_files, &dest_bin_str, &prep.id);
        }
        let _ = store.record_history(
            StateScope::User,
            "github-releases",
            installed_at,
            &format!("install {repo}"),
            Some(&format!("AppImage -> {}", prep.dest_bin.display())),
        );
        Ok(())
    }

    fn install_appimage_release(
        &self,
        repo: &str,
        release: &ReleaseMeta,
        stage: &ArchiveStage,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let store = self.state_store();
        let prep = self.prepare_appimage_release_target(&store, repo, release, stage)?;
        let _ = copy_regular_file_no_symlinks(&stage.payload(), &prep.dest_bin, Some(0o755))?;
        self.commit_appimage_release_manifest(&store, repo, release, &prep)?;
        let (_action, _, mut changes) = op_action_and_changes(op, "github-releases");
        if let Some(first) = changes.first_mut() {
            repo.clone_into(&mut first.name);
            first.version = Some(release.tag_name.clone());
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Installed github-releases {repo} ({})",
                prep.dest_bin.display()
            ),
            changes,
        })
    }

    fn prune_previous_appimage_artifacts(
        &self,
        prev_row: &InstalledTarball,
        prev_files: &[InstalledFileEntry],
        current_dest: &str,
        current_id: &str,
    ) {
        let stale_files: Vec<InstalledFileEntry> = prev_files
            .iter()
            .filter(|f| f.path != current_dest)
            .cloned()
            .collect();
        let _ =
            crate::source::tarball::remove_managed_files(Path::new(&prev_row.prefix), &stale_files);
        for prev_id in appimage_ids_from_files(prev_files) {
            if prev_id != current_id {
                self.remove_appimage_desktop(&prev_id);
            }
        }
    }
}

fn appimage_ids_from_files(files: &[InstalledFileEntry]) -> Vec<String> {
    files
        .iter()
        .filter(|f| has_appimage_ext(&f.path))
        .filter_map(|f| {
            Path::new(&f.path)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|name| strip_appimage_ext(name).to_owned())
        })
        .collect()
}

struct ReleaseMeta {
    tag_name: String,
    asset_name: String,
    asset_url: String,
    description: Option<String>,
}

fn github_api_base() -> String {
    env::var("RPMX_GITHUB_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_API.to_owned())
}

fn validate_asset_url(url: &str) -> Result<(), BackendError> {
    let custom = env::var("RPMX_GITHUB_API")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let allowed = url.starts_with("https://github.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
        || custom
            .as_deref()
            .is_some_and(|prefix| url.starts_with(prefix));
    if allowed {
        return Ok(());
    }
    Err(BackendError::UnsupportedOp(format!(
        "refusing untrusted GitHub release asset URL `{url}`"
    )))
}

fn parse_repo_search_json(
    stdout: &str,
    installed: &std::collections::HashSet<String>,
) -> Result<Vec<PackageSummary>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid GitHub search JSON: {e}")))?;
    let Some(items) = val.get("items").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let Some(name) = item.get("full_name").and_then(Value::as_str) else {
            continue;
        };
        let summary = item
            .get("description")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned());
        out.push(PackageSummary {
            name: name.to_owned(),
            version: None,
            source: "github-releases".to_owned(),
            installed: installed.contains(&name.to_ascii_lowercase()),
            summary,
            verified: Some(false),
            scope: None,
        });
    }
    Ok(out)
}

fn parse_release_json(stdout: &str, repo: &str) -> Result<ReleaseMeta, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid GitHub release JSON: {e}")))?;
    let tag_name = val
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .to_owned();
    let description = val
        .get("body")
        .and_then(Value::as_str)
        .map(|s| s.lines().take(6).collect::<Vec<_>>().join(" "));
    let assets = val
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::NotFound(format!("no release assets found for `{repo}`")))?;

    let mut best: Option<(u8, String, String)> = None;
    for asset in assets {
        let Some(name) = asset.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = asset.get("browser_download_url").and_then(Value::as_str) else {
            continue;
        };
        let score = score_linux_asset(name);
        if score == 0 {
            continue;
        }
        if best.as_ref().is_none_or(|b| score > b.0) {
            best = Some((score, name.to_owned(), url.to_owned()));
        }
    }

    let (_, asset_name, asset_url) = best.ok_or_else(|| {
        BackendError::NotFound(format!(
            "no compatible Linux release tarball/AppImage found for `{repo}` ({tag_name})"
        ))
    })?;
    safe_single_component(&asset_name, "GitHub release asset name")?;
    validate_asset_url(&asset_url)?;

    Ok(ReleaseMeta {
        tag_name,
        asset_name,
        asset_url,
        description,
    })
}

fn contains_any_substr(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn score_asset_extension(lower: &str, ext: Option<&str>) -> Option<u8> {
    if contains_any_substr(lower, &["windows", "darwin", "macos"]) {
        return None;
    }
    if lower.ends_with(".tar.zst") {
        Some(40)
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".tar.gz") || ext == Some("tgz") {
        Some(35)
    } else if ext == Some("appimage") {
        Some(30)
    } else {
        None
    }
}

fn score_asset_arch(lower: &str) -> Option<u8> {
    score_asset_arch_for(lower, env::consts::ARCH)
}

fn score_asset_arch_for(lower: &str, host_arch: &str) -> Option<u8> {
    let (disallowed, preferred): (&[&str], &[&str]) = if host_arch == "aarch64" {
        (&["x86_64", "amd64"], &["aarch64", "arm64"])
    } else {
        (&["aarch64", "arm64", "i686"], &["x86_64", "amd64"])
    };
    if contains_any_substr(lower, disallowed) {
        return None;
    }
    Some(if contains_any_substr(lower, preferred) {
        20
    } else {
        5
    })
}

fn score_linux_asset(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let Some(ext_score) = score_asset_extension(&lower, ext.as_deref()) else {
        return 0;
    };
    let Some(arch_score) = score_asset_arch(&lower) else {
        return 0;
    };
    let os_bonus: u8 = if lower.contains("linux") { 10 } else { 0 };
    ext_score + arch_score + os_bonus
}

#[test]
fn staging_tests_reject_release_names_with_directories() {
    let metadata = r#"{"assets":[{"name":"folder/demo-linux.tar.gz","browser_download_url":"https://github.com/example/demo/releases/download/v1/demo-linux.tar.gz"}]}"#;
    assert!(parse_release_json(metadata, "example/demo").is_err());
}

#[cfg(test)]
#[test]
fn with_appimage_config_rejects_relative_and_parent_dirs() {
    struct NoopRunner;
    impl CommandRunner for NoopRunner {
        fn run(
            &self,
            _req: &crate::adapter::CommandRequest,
        ) -> Result<crate::adapter::CommandOutput, BackendError> {
            Err(BackendError::UnsupportedOp("unused".to_owned()))
        }
    }
    let runner = NoopRunner;
    let default_paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: PathBuf::from("/tmp/p"),
            state: crate::state::StatePaths {
                user_db: PathBuf::from("/tmp/u.db"),
                system_db: PathBuf::from("/tmp/s.db"),
            },
        },
        appimages_dir: PathBuf::from("/tmp/default-apps"),
        applications_dir: PathBuf::from("/tmp/apps"),
    };
    let rel = GithubReleasesProvider::with_paths(default_paths.clone(), None, &runner)
        .with_appimage_config(Some("relative/dir"), false);
    assert_eq!(rel.paths.appimages_dir, PathBuf::from("/tmp/default-apps"));
    let parent = GithubReleasesProvider::with_paths(default_paths.clone(), None, &runner)
        .with_appimage_config(Some("/tmp/../escape"), false);
    assert_eq!(
        parent.paths.appimages_dir,
        PathBuf::from("/tmp/default-apps")
    );
    let ok = GithubReleasesProvider::with_paths(default_paths, None, &runner)
        .with_appimage_config(Some("/tmp/custom-apps"), false);
    assert_eq!(ok.paths.appimages_dir, PathBuf::from("/tmp/custom-apps"));
}

#[cfg(test)]
#[test]
fn release_asset_scoring_and_update_plan_prefer_native_linux_formats() {
    assert_eq!(score_linux_asset("app-x86_64.exe"), 0);
    assert_eq!(score_linux_asset("app-darwin.tar.gz"), 0);
    assert_eq!(score_linux_asset("app-macos.dmg"), 0);
    assert_eq!(score_linux_asset("app-windows.zip"), 0);
    assert_eq!(score_linux_asset("app-linux.sha256"), 0);
    assert_eq!(score_linux_asset("app-linux-i686.tar.gz"), 0);

    let zst = score_linux_asset("app-linux.tar.zst");
    let txz = score_linux_asset("app-linux.tar.xz");
    let tgz = score_linux_asset("app-linux.tgz");
    let appimg = score_linux_asset("app-linux.AppImage");
    assert!(zst > txz && txz == tgz && tgz > appimg && appimg > 0);
    assert!(score_linux_asset("app-linux.AppImage") > score_linux_asset("app.AppImage"));

    if cfg!(target_arch = "x86_64") {
        assert!(
            score_asset_arch("app-amd64").expect("amd64")
                > score_asset_arch("app-generic").expect("gen")
        );
        assert!(score_asset_arch("app-aarch64").is_none());
        assert!(score_asset_arch("app-arm64").is_none());
    }
    assert_eq!(score_asset_arch_for("app-x86_64", "x86_64"), Some(20));
    assert_eq!(score_asset_arch_for("app-amd64", "x86_64"), Some(20));
    assert_eq!(score_asset_arch_for("app-aarch64", "x86_64"), None);
    assert_eq!(score_asset_arch_for("app-arm64", "x86_64"), None);
    assert_eq!(score_asset_arch_for("app-i686", "x86_64"), None);
    assert_eq!(score_asset_arch_for("app-generic", "x86_64"), Some(5));
    assert_eq!(score_asset_arch_for("app-aarch64", "aarch64"), Some(20));
    assert_eq!(score_asset_arch_for("app-arm64", "aarch64"), Some(20));
    assert_eq!(score_asset_arch_for("app-x86_64", "aarch64"), None);
    assert_eq!(score_asset_arch_for("app-amd64", "aarch64"), None);
    assert_eq!(score_asset_arch_for("app-generic", "aarch64"), Some(5));
}

#[cfg(test)]
#[test]
fn github_release_update_plan_selects_tar_zst_asset() {
    use crate::source::ScriptedRunner;

    let runner = ScriptedRunner::from_ok(&[
        r#"{"tag_name":"v1.2.3","assets":[{"name":"demo-linux-x86_64.tar.zst","browser_download_url":"https://github.com/acme/demo/releases/download/v1.2.3/demo-linux-x86_64.tar.zst"}]}"#,
    ]);
    let paths = GithubReleasePaths {
        tarball: TarballPaths {
            prefix: PathBuf::from("/tmp/ghp"),
            state: crate::state::StatePaths {
                user_db: PathBuf::from("/tmp/ghu.db"),
                system_db: PathBuf::from("/tmp/ghs.db"),
            },
        },
        appimages_dir: PathBuf::from("/tmp/ghapps"),
        applications_dir: PathBuf::from("/tmp/ghdesk"),
    };
    let provider = GithubReleasesProvider::with_paths(paths, None, &runner);
    let outcome = provider
        .plan(&MutatingOp::Update {
            pkg: Some("acme/demo".to_owned()),
        })
        .expect("plan update");
    assert!(
        outcome
            .summary
            .contains("Update GitHub release acme/demo to v1.2.3")
    );
}
