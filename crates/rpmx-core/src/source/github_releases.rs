//! Verified user-scoped GitHub Releases binary [`SourceProvider`].

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
    copy_regular_file_no_symlinks, encode_query_component, resolve_user_xdg_dirs,
    tarball::{ensure_safe_destination_ancestors, resolve_tarball_paths, validate_sha256_hex},
};
use crate::state::{InstalledFileEntry, InstalledTarball, StateScope, StateStore};

const DEFAULT_GITHUB_API: &str = "https://api.github.com";
const GITHUB_USER_AGENT: &str = "rpmx/0.1.0 (https://github.com/aka-0x4C3DD/rpmx)";
static DL_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// Normalizes `<owner>/<repo>` or `https://github.com/<owner>/<repo>` strictly without path traversal.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if the repository specifier is invalid or untrusted.
pub fn normalize_github_repo(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let slug = if trimmed.starts_with("https://github.com/") {
        trimmed.trim_start_matches("https://github.com/")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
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
    for seg in parts {
        if seg.is_empty()
            || seg.starts_with('-')
            || seg == "."
            || seg == ".."
            || !seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(BackendError::UnsupportedOp(format!(
                "invalid GitHub repository identifier `{raw}`"
            )));
        }
    }
    Ok(clean.to_owned())
}

/// User-scoped GitHub Releases binary provider delegating installs cleanly to verified
/// [`TarballProvider`] and [`AppImageProvider`] handlers.
pub struct GithubReleasesProvider<'r> {
    paths: GithubReleasePaths,
    xdg_dirs: UserXdgDirs,
    expected_sha256: Option<String>,
    desktop_entry: bool,
    accelerator: DownloadAccelerator,
    parallel_downloads: u8,
    backup_on_overwrite: bool,
    max_backups: usize,
    runner: &'r dyn CommandRunner,
}

impl<'r> GithubReleasesProvider<'r> {
    #[must_use]
    pub fn from_env(expected_sha256: Option<String>, runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths: resolve_github_release_paths(),
            xdg_dirs: resolve_user_xdg_dirs(),
            expected_sha256,
            desktop_entry: true,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

    #[must_use]
    pub const fn with_paths(
        paths: GithubReleasePaths,
        expected_sha256: Option<String>,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        Self {
            paths,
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
            runner,
        }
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
            self.paths.appimages_dir = expanded;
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
        TarballProvider::with_paths(
            StateScope::User,
            self.paths.tarball.clone(),
            self.expected_sha256.clone(),
            self.runner,
        )
        .with_source_id("github-releases")
        .with_xdg_dirs(
            self.xdg_dirs.data_home.clone(),
            self.xdg_dirs.cache_home.clone(),
        )
        .with_accelerator(self.accelerator, self.parallel_downloads)
        .with_backup_policy(self.backup_on_overwrite, self.max_backups)
    }

    fn appimage_desktop_ids_for_repo(&self, repo: &str) -> Vec<String> {
        let Ok(Some((_, files))) =
            self.state_store()
                .find_manifest_for_source(StateScope::User, "github-releases", repo)
        else {
            return Vec::new();
        };
        files
            .into_iter()
            .filter(|f| has_appimage_ext(&f.path))
            .filter_map(|f| {
                Path::new(&f.path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|name| strip_appimage_ext(name).to_owned())
            })
            .collect()
    }

    fn fetch_latest_release(&self, repo_slug: &str) -> Result<ReleaseMeta, BackendError> {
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
        let installed: std::collections::HashSet<String> = self
            .list(ListFilter::Installed)?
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
        let release = self.fetch_latest_release(&repo)?;
        let installed = self
            .state_store()
            .find_manifest_for_source(StateScope::User, "github-releases", &repo)?
            .is_some();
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
            MutatingOp::Install { target } => {
                if let Some(ref hex) = self.expected_sha256 {
                    validate_sha256_hex(hex)?;
                }
                let repo = normalize_github_repo(target)?;
                let release = self.fetch_latest_release(&repo)?;
                let (_action, _, mut changes) = op_action_and_changes(op, "github-releases");
                if let Some(first) = changes.first_mut() {
                    first.name.clone_from(&repo);
                    first.version = Some(release.tag_name.clone());
                }
                Ok(ActionOutcome {
                    staged: false,
                    reboot_required: false,
                    summary: format!(
                        "Install GitHub release {repo} {} ({})",
                        release.tag_name, release.asset_name
                    ),
                    changes,
                })
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                if let Some(ref hex) = self.expected_sha256 {
                    validate_sha256_hex(hex)?;
                }
                let repo = normalize_github_repo(pkg)?;
                let release = self.fetch_latest_release(&repo)?;
                let (_action, _, mut changes) = op_action_and_changes(op, "github-releases");
                if let Some(first) = changes.first_mut() {
                    first.name.clone_from(&repo);
                    first.version = Some(release.tag_name.clone());
                }
                Ok(ActionOutcome {
                    staged: false,
                    reboot_required: false,
                    summary: format!(
                        "Update GitHub release {repo} to {} ({})",
                        release.tag_name, release.asset_name
                    ),
                    changes,
                })
            }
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
            MutatingOp::Install { target } => {
                let repo = normalize_github_repo(target)?;
                let release = self.fetch_latest_release(&repo)?;
                self.install_release(&repo, &release, op)
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                let repo = normalize_github_repo(pkg)?;
                let release = self.fetch_latest_release(&repo)?;
                self.install_release(&repo, &release, op)
            }
            MutatingOp::Remove { pkg, delete_data } => {
                let repo = normalize_github_repo(pkg)?;
                let desktop_ids = self.appimage_desktop_ids_for_repo(&repo);
                let outcome = self.tarball_delegate().apply(&MutatingOp::Remove {
                    pkg: repo,
                    delete_data: *delete_data,
                })?;
                for id in desktop_ids {
                    let desktop = self
                        .paths
                        .applications_dir
                        .join(format!("rpmx-appimage-{id}.desktop"));
                    if desktop.is_file() {
                        let _ = fs::remove_file(desktop);
                    }
                }
                Ok(outcome)
            }
            MutatingOp::Rollback { .. } => {
                let outcome = self.tarball_delegate().apply(op)?;
                if self.desktop_entry
                    && let Some(change) = outcome.changes.first()
                    && let Ok(Some((row, files))) = self.state_store().find_manifest_for_source(
                        StateScope::User,
                        "github-releases",
                        &change.name,
                    )
                {
                    let origin = row.uri.as_deref().unwrap_or(&change.name);
                    for file in files {
                        if has_appimage_ext(&file.path)
                            && let Some(file_name) =
                                Path::new(&file.path).file_name().and_then(|s| s.to_str())
                        {
                            let id = strip_appimage_ext(file_name);
                            let desktop_path = self
                                .paths
                                .applications_dir
                                .join(format!("rpmx-appimage-{id}.desktop"));
                            if !desktop_path.exists() {
                                let _ =
                                    self.write_appimage_desktop(id, Path::new(&file.path), origin);
                            }
                        }
                    }
                }
                Ok(outcome)
            }
            _ => Err(BackendError::UnsupportedOp(format!(
                "operation not supported on `github-releases`: {op:?}"
            ))),
        }
    }
}

impl GithubReleasesProvider<'_> {
    fn install_release(
        &self,
        repo: &str,
        release: &ReleaseMeta,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let dl_guard = DlTempDir::new()?;
        let dest = dl_guard.path.join(&release.asset_name);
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
            return self.install_appimage_release(repo, release, &dest, op);
        }

        self.tarball_delegate().apply_local_archive_install(
            &dest,
            repo,
            Some(&release.tag_name),
            &release.asset_url,
            op,
        )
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
        let desktop = render_desktop_entry_for_source(id, dest_bin, origin, "github-releases");
        fs::write(&path, desktop)
            .map_err(|e| BackendError::Io(format!("failed writing .desktop entry: {e}")))?;
        Ok(path)
    }

    fn install_appimage_release(
        &self,
        repo: &str,
        release: &ReleaseMeta,
        dest: &Path,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        let tarball = self.tarball_delegate();
        if let Some(ref expected) = self.expected_sha256 {
            validate_sha256_hex(expected)?;
        }
        let actual_sha = tarball.compute_sha256(dest)?;
        if let Some(ref expected) = self.expected_sha256
            && !actual_sha.eq_ignore_ascii_case(expected)
        {
            return Err(BackendError::UnsupportedOp(format!(
                "SHA256 mismatch for {}: expected {expected}, got {actual_sha}",
                dest.display()
            )));
        }
        validate_appimage_payload(dest)?;

        let id = derive_app_id(&release.asset_name)?;
        let dest_bin = self.paths.appimages_dir.join(format!("{id}.AppImage"));
        let dest_bin_str = dest_bin.to_string_lossy().into_owned();
        let store = self.state_store();
        let previous = store.find_manifest_for_source(StateScope::User, "github-releases", repo)?;
        let owned_by_repo = previous
            .as_ref()
            .is_some_and(|(_, files)| files.iter().any(|f| f.path == dest_bin_str));
        if (dest_bin.exists() || fs::symlink_metadata(&dest_bin).is_ok()) && !owned_by_repo {
            return Err(BackendError::Io(format!(
                "refusing to overwrite existing unowned file `{dest_bin_str}`"
            )));
        }

        fs::create_dir_all(&self.paths.appimages_dir).map_err(|e| {
            BackendError::Io(format!(
                "failed creating {}: {e}",
                self.paths.appimages_dir.display()
            ))
        })?;
        ensure_safe_destination_ancestors(&self.paths.appimages_dir, &dest_bin)?;
        if let Some((ref prev_row, ref prev_files)) = previous {
            tarball.save_tarball_backup(&store, prev_row, prev_files, "install")?;
        }
        let _ = copy_regular_file_no_symlinks(dest, &dest_bin, Some(0o755))?;

        let desktop_path = if self.desktop_entry {
            match self.write_appimage_desktop(&id, &dest_bin, &release.asset_url) {
                Ok(path) => Some(path),
                Err(err) => {
                    let _ = fs::remove_file(&dest_bin);
                    return Err(err);
                }
            }
        } else {
            None
        };

        let installed_at = unix_now_secs();
        let pkg_row = InstalledTarball {
            scope: StateScope::User,
            source: "github-releases".to_owned(),
            name: repo.to_owned(),
            version: release.tag_name.clone(),
            prefix: self.paths.appimages_dir.to_string_lossy().into_owned(),
            sha256: Some(actual_sha.clone()),
            uri: Some(release.asset_url.clone()),
            installed_at,
        };
        let manifest_entries = vec![InstalledFileEntry {
            path: dest_bin_str,
            sha256: actual_sha,
        }];
        if let Err(err) = store.record_tarball(&pkg_row, &manifest_entries) {
            let _ = fs::remove_file(&dest_bin);
            if let Some(dp) = desktop_path {
                let _ = fs::remove_file(dp);
            }
            return Err(err);
        }
        let _ = store.record_history(
            StateScope::User,
            "github-releases",
            installed_at,
            &format!("install {repo}"),
            Some(&format!("AppImage -> {}", dest_bin.display())),
        );

        let (_action, _, mut changes) = op_action_and_changes(op, "github-releases");
        if let Some(first) = changes.first_mut() {
            repo.clone_into(&mut first.name);
            first.version = Some(release.tag_name.clone());
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("Installed github-releases {repo} ({})", dest_bin.display()),
            changes,
        })
    }
}

struct DlTempDir {
    path: PathBuf,
}

impl DlTempDir {
    fn new() -> Result<Self, BackendError> {
        let id = DL_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("rpmx-gh-dl-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|e| BackendError::Io(format!("failed creating download temp dir: {e}")))?;
        Ok(Self { path })
    }
}

impl Drop for DlTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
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
    validate_asset_url(&asset_url)?;

    Ok(ReleaseMeta {
        tag_name,
        asset_name,
        asset_url,
        description,
    })
}

fn score_linux_asset(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    if lower.contains("windows")
        || lower.contains("darwin")
        || lower.contains("macos")
        || matches!(
            ext.as_deref(),
            Some("sha256" | "sig" | "asc" | "zip" | "exe" | "msi" | "dmg")
        )
    {
        return 0;
    }

    let ext_score: u8 = if lower.ends_with(".tar.zst") {
        40
    } else if lower.ends_with(".tar.xz")
        || lower.ends_with(".tar.gz")
        || ext.as_deref() == Some("tgz")
    {
        35
    } else if ext.as_deref() == Some("appimage") {
        30
    } else {
        return 0;
    };

    let arch_score: u8 = if env::consts::ARCH == "aarch64" {
        if lower.contains("x86_64") || lower.contains("amd64") {
            return 0;
        }
        if lower.contains("aarch64") || lower.contains("arm64") {
            20
        } else {
            5
        }
    } else {
        if lower.contains("aarch64") || lower.contains("arm64") || lower.contains("i686") {
            return 0;
        }
        if lower.contains("x86_64") || lower.contains("amd64") {
            20
        } else {
            5
        }
    };

    let os_bonus: u8 = if lower.contains("linux") { 10 } else { 0 };
    ext_score + arch_score + os_bonus
}
