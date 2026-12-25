//! Verified prebuilt tarball [`SourceProvider`] with SHA256 checks, FHS validation, and `SQLite` manifests.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, is_hm_time, is_hms_time, is_iso_date,
    op_action_and_changes, run_checked, validate_non_flag, validate_op, validate_query,
};
use crate::config::DownloadAccelerator;
use crate::distro::is_binary_available;
use crate::events::{PlannedChange, unix_now_secs};
use crate::source::staging::{ArchiveStage, regular_archive_metadata};
use crate::source::{
    SourceProvider, UserXdgDirs, cleanup_user_xdg_dirs, copy_regular_file_no_symlinks,
    ensure_unprivileged_for_data_cleanup, is_http_url, metadata_uri, parse_rollback_id,
    preflight_user_xdg_dirs, reserve_backup_dir, resolve_user_xdg_dirs, safe_single_component,
    strip_version_and_arch_suffix, validate_sha256_hex, verified_backup_dir,
    xdg_candidates_for_name,
};
use crate::state::{
    InstalledFileEntry, InstalledTarball, NewJournalEntry, StatePaths, StateScope, StateStore,
    create_dir_all_for_scope, resolve_state_paths,
};

#[cfg(all(test, unix))]
#[path = "tests/staging_tests.rs"]
mod staging_tests;

const FHS_DIRS: &[&str] = &["bin", "lib", "lib64", "share", "include", "etc"];
const SOURCE_BUILD_MARKERS: &[&str] = &[
    "Makefile",
    "GNUmakefile",
    "makefile",
    "CMakeLists.txt",
    "meson.build",
    "configure",
    "Cargo.toml",
    "setup.py",
    "pyproject.toml",
    "go.mod",
];

/// Maximum allowed compressed archive size (512 MiB) before invoking `tar`.
pub const MAX_TARBALL_COMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum allowed number of entries inside a tarball archive.
pub const MAX_TARBALL_ENTRIES: usize = 25_000;
/// Maximum allowed uncompressed size of any single regular file (512 MiB).
pub const MAX_TARBALL_SINGLE_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum allowed cumulative uncompressed size of regular files (2 GiB).
pub const MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Resolved installation prefix and split `SQLite` state DB paths for tarball installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarballPaths {
    pub prefix: PathBuf,
    pub state: StatePaths,
}

/// Validates an optional prefix override as absolute and free of parent-traversal segments.
pub(super) fn validate_prefix_override(raw: &std::ffi::OsStr) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|comp| matches!(comp, Component::ParentDir))
    {
        return None;
    }
    Some(path)
}

/// Resolves the system install prefix, honoring overrides only when unprivileged or under `MOCK_BACKEND`.
fn resolve_system_prefix(
    is_root: bool,
    mock_backend: Option<&std::ffi::OsStr>,
    system_prefix: Option<&std::ffi::OsStr>,
) -> PathBuf {
    let allow_override = !is_root || mock_backend.is_some_and(|v| !v.is_empty());
    if allow_override {
        system_prefix.and_then(validate_prefix_override)
    } else {
        None
    }
    .unwrap_or_else(|| PathBuf::from("/usr/local"))
}

/// Resolves target installation prefix (`/usr/local` or `~/.local`) and DB paths by scope.
#[must_use]
pub fn resolve_tarball_paths(scope: StateScope) -> TarballPaths {
    let prefix = match scope {
        StateScope::System => resolve_system_prefix(
            crate::adapter::is_effective_root(),
            env::var_os("MOCK_BACKEND").as_deref(),
            env::var_os("RPMX_SYSTEM_PREFIX").as_deref(),
        ),
        StateScope::User => env::var_os("RPMX_USER_PREFIX")
            .and_then(|v| validate_prefix_override(&v))
            .or_else(|| {
                env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp/rpmx-local")),
    };

    TarballPaths {
        prefix,
        state: resolve_state_paths(),
    }
}

/// Verified prebuilt-binary / FHS tarball provider backed by split `SQLite` manifests.
pub struct TarballProvider<'r> {
    scope: StateScope,
    source_id: &'static str,
    paths: TarballPaths,
    #[cfg(feature = "provider-github-releases")]
    allowed_alt_prefix: Option<PathBuf>,
    xdg_dirs: UserXdgDirs,
    expected_sha256: Option<String>,
    accelerator: DownloadAccelerator,
    parallel_downloads: u8,
    backup_on_overwrite: bool,
    max_backups: usize,
    runner: &'r dyn CommandRunner,
}

impl<'r> TarballProvider<'r> {
    /// Creates a tarball provider resolving prefix and state DB paths from the environment.
    #[must_use]
    pub fn from_env(
        scope: StateScope,
        expected_sha256: Option<String>,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        let xdg_dirs = if scope == StateScope::User {
            resolve_user_xdg_dirs()
        } else {
            UserXdgDirs::default()
        };
        Self {
            scope,
            source_id: "tarball",
            paths: resolve_tarball_paths(scope),
            #[cfg(feature = "provider-github-releases")]
            allowed_alt_prefix: None,
            xdg_dirs,
            expected_sha256,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

    /// Creates a tarball provider using explicit resolved `paths`.
    #[must_use]
    pub const fn with_paths(
        scope: StateScope,
        paths: TarballPaths,
        expected_sha256: Option<String>,
        runner: &'r dyn CommandRunner,
    ) -> Self {
        Self {
            scope,
            source_id: "tarball",
            paths,
            #[cfg(feature = "provider-github-releases")]
            allowed_alt_prefix: None,
            xdg_dirs: UserXdgDirs {
                data_home: None,
                cache_home: None,
            },
            expected_sha256,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

    /// Overrides the owning source identifier (used by `github-releases`).
    #[cfg(feature = "provider-github-releases")]
    #[must_use]
    pub(crate) const fn with_source_id(mut self, source_id: &'static str) -> Self {
        self.source_id = source_id;
        self
    }

    /// Permits an alternate install prefix (used for GitHub Releases `AppImage` assets).
    #[cfg(feature = "provider-github-releases")]
    #[must_use]
    pub(crate) fn with_alt_prefix(mut self, prefix: PathBuf) -> Self {
        self.allowed_alt_prefix = Some(prefix);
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

    /// Configures backup retention when overwriting or removing existing tarball packages.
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

    /// Configures optional archive download backend (`auto`, `curl`, `aria2c`) and connection count.
    #[must_use]
    pub const fn with_accelerator(
        mut self,
        accelerator: DownloadAccelerator,
        parallel_downloads: u8,
    ) -> Self {
        self.accelerator = accelerator;
        self.parallel_downloads = if parallel_downloads == 0 {
            1
        } else if parallel_downloads > 16 {
            16
        } else {
            parallel_downloads
        };
        self
    }

    /// Verifies `recorded_prefix` is absolute, traversal-free, and matches the configured or allowed prefix.
    pub(super) fn ensure_matching_scope_prefix(
        &self,
        recorded_prefix: &str,
    ) -> Result<PathBuf, BackendError> {
        let prefix = PathBuf::from(recorded_prefix);
        let matches_primary = prefix == self.paths.prefix;
        #[cfg(feature = "provider-github-releases")]
        let matches_alt = self.allowed_alt_prefix.as_deref() == Some(prefix.as_path());
        #[cfg(not(feature = "provider-github-releases"))]
        let matches_alt = false;
        if !prefix.is_absolute()
            || prefix
                .components()
                .any(|comp| matches!(comp, Component::ParentDir))
            || (!matches_primary && !matches_alt)
        {
            return Err(BackendError::UnsupportedOp(format!(
                "refusing recorded prefix `{recorded_prefix}` outside configured prefix `{}`",
                self.paths.prefix.display()
            )));
        }
        Ok(prefix)
    }

    /// Rejects non-loopback `http://` tarball URLs unless an expected `SHA256` digest is provided.
    fn validate_remote_tarball_authenticity(&self, target: &str) -> Result<(), BackendError> {
        if target.starts_with("http://")
            && !is_loopback_http_url(target)
            && self.expected_sha256.is_none()
        {
            return Err(BackendError::UnsupportedOp(
                "unencrypted http:// tarball installs require `--sha256` verification or an `https://` URL".to_owned(),
            ));
        }
        Ok(())
    }

    /// Constructs a [`StateStore`] backed by this provider's configured DB paths.
    fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.state.user_db.clone(),
            self.paths.state.system_db.clone(),
        )
    }

    /// Computes and verifies the staged archive's `SHA256` digest against `expected_sha256` if set.
    pub(super) fn verified_sha256(&self, stage: &ArchiveStage) -> Result<String, BackendError> {
        let path = stage.payload();
        regular_archive_metadata(&path)?;
        let actual = super::compute_sha256(self.runner, &path)?;
        if let Some(expected) = &self.expected_sha256
            && !actual.eq_ignore_ascii_case(expected)
        {
            return Err(BackendError::UnsupportedOp(format!(
                "SHA256 mismatch: expected {expected}, got {actual}"
            )));
        }
        Ok(actual)
    }

    /// Computes lowercase `SHA256` digests for `file_paths` in batches via `sha256sum`.
    fn compute_sha256_batch(&self, file_paths: &[PathBuf]) -> Result<Vec<String>, BackendError> {
        let mut digests = Vec::with_capacity(file_paths.len());
        for chunk in file_paths.chunks(256) {
            let mut args = Vec::with_capacity(chunk.len() + 1);
            args.push("--".to_owned());
            for path in chunk {
                args.push(path.to_string_lossy().into_owned());
            }
            let out = run_checked(self.runner, "sha256sum", &args, false)?;
            let before = digests.len();
            for line in out.stdout.lines() {
                if let Some(hex) = line.split_whitespace().next() {
                    let clean = hex.trim_start_matches('\\');
                    validate_sha256_hex(clean)?;
                    digests.push(clean.to_ascii_lowercase());
                }
            }
            if digests.len() - before != chunk.len() {
                return Err(BackendError::Io(format!(
                    "unexpected sha256sum output line count (expected {}, got {})",
                    chunk.len(),
                    digests.len() - before
                )));
            }
        }
        Ok(digests)
    }

    /// Validates tarball size and listing entries, extracts into `stage`, and returns file mappings.
    fn inspect_archive(&self, stage: &ArchiveStage) -> Result<Vec<FileMapping>, BackendError> {
        let archive_path = stage.payload();
        let archive_len = fs::symlink_metadata(&archive_path)
            .map_err(|e| {
                BackendError::Io(format!(
                    "failed inspecting tarball `{}`: {e}",
                    archive_path.display()
                ))
            })?
            .len();
        if archive_len > MAX_TARBALL_COMPRESSED_BYTES {
            return Err(BackendError::UnsupportedOp(format!(
                "tarball exceeds maximum compressed size limit ({archive_len} > {MAX_TARBALL_COMPRESSED_BYTES} bytes)"
            )));
        }
        let list_out = run_checked(
            self.runner,
            "tar",
            &[
                "--numeric-owner".to_owned(),
                "-tvf".to_owned(),
                archive_path.to_string_lossy().into_owned(),
            ],
            false,
        )?;
        validate_tar_listing_text(&list_out.stdout)?;

        // Extract inside the private directory. An archive may change the mode of ".".
        let extracted = stage.path.join("files");
        fs::create_dir(&extracted)
            .map_err(|e| BackendError::Io(format!("failed creating extraction directory: {e}")))?;
        let _ = run_checked(
            self.runner,
            "tar",
            &[
                "--no-same-owner".to_owned(),
                "-xf".to_owned(),
                archive_path.to_string_lossy().into_owned(),
                "-C".to_owned(),
                extracted.to_string_lossy().into_owned(),
            ],
            false,
        )?;

        inspect_extracted_stage(&extracted)
    }

    /// Finds an installed manifest by exact name, unambiguous stem, or matching `/bin/<pkg>` path.
    fn resolve_installed_manifest(
        &self,
        store: &StateStore,
        pkg: &str,
    ) -> Result<Option<(InstalledTarball, Vec<InstalledFileEntry>)>, BackendError> {
        if let Some(exact) = store.find_manifest_for_source(self.scope, self.source_id, pkg)? {
            return Ok(Some(exact));
        }
        let needle = pkg.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let rows = store.list_manifests_for_source(Some(self.scope), self.source_id)?;
        let mut matched: Option<(InstalledTarball, Vec<InstalledFileEntry>)> = None;
        for row in rows {
            let stem = strip_version_and_arch_suffix(&row.name);
            let stem_matches = stem.eq_ignore_ascii_case(needle);
            let Some((full_row, files)) =
                store.find_manifest_for_source(self.scope, self.source_id, &row.name)?
            else {
                continue;
            };
            let bin_suffix = format!("/bin/{needle}");
            let bin_matches = files.iter().any(|f| {
                f.path
                    .to_ascii_lowercase()
                    .ends_with(&bin_suffix.to_ascii_lowercase())
            });
            if stem_matches || bin_matches {
                if matched.is_some() {
                    return Ok(None);
                }
                matched = Some((full_row, files));
            }
        }
        Ok(matched)
    }

    /// Check the whole manifest before backing up or deleting anything. A replaced
    /// file no longer belongs to this package and would also fail rollback checks.
    fn resolve_removal(
        &self,
        store: &StateStore,
        pkg: &str,
    ) -> Result<(InstalledTarball, Vec<InstalledFileEntry>), BackendError> {
        let (row, files) = self
            .resolve_installed_manifest(store, pkg)?
            .ok_or_else(|| BackendError::NotFound(pkg.to_owned()))?;
        let prefix = self.ensure_matching_scope_prefix(&row.prefix)?;
        let mut paths = Vec::with_capacity(files.len());
        let mut present = Vec::with_capacity(files.len());
        for file in files {
            let path = PathBuf::from(&file.path);
            ensure_safe_destination_ancestors(&prefix, &path)?;
            match fs::symlink_metadata(&path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(BackendError::Io(format!(
                        "failed inspecting {}: {err}",
                        file.path
                    )));
                }
                Ok(meta) if !meta.is_file() => {
                    return Err(BackendError::UnsupportedOp(format!(
                        "refusing to remove non-regular file `{}`",
                        file.path
                    )));
                }
                Ok(_) => {}
            }
            paths.push(path);
            present.push(file);
        }
        for (file, digest) in present.iter().zip(self.compute_sha256_batch(&paths)?) {
            if !digest.eq_ignore_ascii_case(&file.sha256) {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing to remove modified file `{}`. Move it aside and retry",
                    file.path
                )));
            }
        }
        Ok((row, present))
    }

    /// Collects candidate `XDG` directory names from the package name and installed `bin/` entries.
    fn tarball_xdg_candidates(&self, row_name: &str, files: &[InstalledFileEntry]) -> Vec<String> {
        let is_gh = self.source_id == "github-releases";
        let mut out = xdg_candidates_for_name(row_name, is_gh);
        if is_gh {
            return out;
        }
        let bin_names = files.iter().filter_map(|file| {
            let path = Path::new(&file.path);
            let is_bin = path.parent()?.file_name()?.to_str() == Some("bin");
            is_bin.then(|| path.file_name()?.to_str()).flatten()
        });
        for bin_name in bin_names {
            for cand in xdg_candidates_for_name(bin_name, false) {
                if !out.iter().any(|e| e == &cand) {
                    out.push(cand);
                }
            }
        }
        out
    }

    fn validate_delete_data_scope(&self, delete_data: bool) -> Result<(), BackendError> {
        if !delete_data {
            return Ok(());
        }
        if self.scope != StateScope::User {
            return Err(BackendError::UnsupportedOp(format!(
                "`{}` `--delete-data` is only supported for user-scope installations",
                self.source_id
            )));
        }
        ensure_unprivileged_for_data_cleanup()
    }

    fn plan_install(&self, target: &str, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let (name, _ver) = derive_tarball_name_version(target)?;
        if is_http_url(target) {
            self.validate_remote_tarball_authenticity(target)?;
        } else {
            let stage = self.fetch_target_archive(target)?;
            if self.expected_sha256.is_some() {
                self.verified_sha256(&stage)?;
            }
            let mappings = self.inspect_archive(&stage)?;
            check_destination_conflicts(&ConflictCheck {
                store: &self.state_store(),
                scope: self.scope,
                source: self.source_id,
                pkg_name: &name,
                prefix: &self.paths.prefix,
                mappings: &mappings,
            })?;
        }
        let (_action, _, mut changes) = op_action_and_changes(op, self.source_id);
        if let Some(first) = changes.first_mut() {
            first.name.clone_from(&name);
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Install tarball {name} to {} ({})",
                self.paths.prefix.display(),
                self.scope.as_str()
            ),
            changes,
        })
    }

    fn plan_remove(
        &self,
        pkg: &str,
        delete_data: bool,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        self.validate_delete_data_scope(delete_data)?;
        let store = self.state_store();
        let (row, files) = self.resolve_removal(&store, pkg)?;
        if delete_data {
            let candidates = self.tarball_xdg_candidates(&row.name, &files);
            preflight_user_xdg_dirs(&self.xdg_dirs, &candidates)?;
        }
        let (_action, _, changes) = op_action_and_changes(op, self.source_id);
        let summary = if delete_data {
            format!(
                "Remove {} {} from {} and user data/cache",
                self.source_id, row.name, row.prefix
            )
        } else {
            format!("Remove {} {} from {}", self.source_id, row.name, row.prefix)
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    fn plan_rollback(&self, tx_id: Option<&str>) -> Result<ActionOutcome, BackendError> {
        let (_store, entry, meta, _dir) = self.resolve_rollback(tx_id)?;
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Rollback {} {} to version {} ({})",
                self.source_id,
                meta.name,
                meta.version,
                self.scope.as_str()
            ),
            changes: vec![PlannedChange {
                action: "rollback".to_owned(),
                name: meta.name,
                version: entry.previous_ref,
                source: self.source_id.to_owned(),
            }],
        })
    }
}

impl SourceProvider for TarballProvider<'_> {
    /// Returns this provider's source identifier (`"tarball"` or override).
    fn id(&self) -> &'static str {
        self.source_id
    }

    /// Returns `true` for system-scoped tarball mutations.
    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        self.scope == StateScope::System
    }

    /// Returns `true` for user-scoped tarball providers supporting `--delete-data`.
    fn supports_delete_data(&self) -> bool {
        self.scope == StateScope::User
    }

    /// Searches installed tarball manifests by case-insensitive name or summary substring.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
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

    /// Returns manifest details for an installed tarball matching `pkg`.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "tarball package name")?;
        let store = self.state_store();
        let Some((row, files)) = self.resolve_installed_manifest(&store, pkg)? else {
            return Err(BackendError::NotFound(pkg.to_owned()));
        };
        Ok(PackageDetails {
            name: row.name,
            version: row.version,
            source: self.source_id.to_owned(),
            installed: true,
            summary: Some(format!(
                "Installed under {} ({} file(s))",
                row.prefix,
                files.len()
            )),
            description: Some(format!(
                "Prebuilt tarball manifest ({} scope): {} file(s) tracked in SQLite state DB",
                row.scope.as_str(),
                files.len()
            )),
            arch: None,
            repo: Some(row.prefix),
            license: row.sha256.map(|h| format!("sha256:{h}")),
        })
    }

    /// Lists installed tarball packages for this scope (returns empty for [`ListFilter::Updates`]).
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        if filter == ListFilter::Updates {
            return Ok(Vec::new());
        }
        let rows = self
            .state_store()
            .list_manifests_for_source(Some(self.scope), self.source_id)?;
        Ok(rows
            .into_iter()
            .map(|row| PackageSummary {
                name: row.name,
                version: Some(row.version),
                source: self.source_id.to_owned(),
                installed: true,
                summary: Some(format!("{} ({})", row.prefix, row.scope.as_str())),
                verified: Some(false),
                scope: Some(row.scope.as_str().to_owned()),
            })
            .collect())
    }

    /// Returns the single configured tarball prefix source entry for this scope.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(vec![RepoSource {
            id: format!("{}-{}", self.source_id, self.scope.as_str()),
            name: format!("Verified prebuilt tarballs ({})", self.scope.as_str()),
            enabled: true,
            uri: Some(self.paths.prefix.to_string_lossy().into_owned()),
            source: Some(self.source_id.to_owned()),
        }])
    }

    /// Returns merged journal and source history records for this provider.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let store = self.state_store();
        let mut records = store.history_from_journal(Some(self.scope), Some(self.source_id))?;
        records.extend(store.read_source_history(self.source_id)?);
        Ok(records)
    }

    /// Validates and plans a tarball install, remove, or rollback operation.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => self.plan_install(target, op),
            MutatingOp::Remove { pkg, delete_data } => self.plan_remove(pkg, *delete_data, op),
            MutatingOp::Rollback { tx_id } => self.plan_rollback(tx_id.as_deref()),
            _ => Err(BackendError::UnsupportedOp(
                "tarball provider supports install, remove, and rollback of prebuilt binary/FHS archives"
                    .to_owned(),
            )),
        }
    }

    /// Validates and executes a tarball install, remove, or rollback operation.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => self.apply_install(target, op),
            MutatingOp::Remove { pkg, delete_data } => self.apply_remove(pkg, *delete_data, op),
            MutatingOp::Rollback { tx_id } => self.apply_rollback(tx_id.as_deref()),
            _ => Err(BackendError::UnsupportedOp(
                "tarball provider supports install, remove, and rollback of prebuilt binary/FHS archives"
                    .to_owned(),
            )),
        }
    }
}

impl TarballProvider<'_> {
    /// Copies a local archive or downloads a remote `HTTP`/`HTTPS` tarball into a private stage directory.
    fn fetch_target_archive(&self, target: &str) -> Result<ArchiveStage, BackendError> {
        let stage = ArchiveStage::new(self.scope)?;
        if !is_http_url(target) {
            stage.copy_local(Path::new(target))?;
            return Ok(stage);
        }
        self.validate_remote_tarball_authenticity(target)?;
        let dl_path = stage.payload();
        let use_aria2 = match self.accelerator {
            DownloadAccelerator::Aria2c => true,
            DownloadAccelerator::Curl => false,
            DownloadAccelerator::Auto => is_binary_available("aria2c"),
        };
        if use_aria2 {
            let max_conn = format!(
                "--max-connection-per-server={}",
                self.parallel_downloads.clamp(1, 16)
            );
            let _ = run_checked(
                self.runner,
                "aria2c",
                &[
                    max_conn,
                    "--connect-timeout=30".to_owned(),
                    "--timeout=60".to_owned(),
                    "-d".to_owned(),
                    stage.path.to_string_lossy().into_owned(),
                    "-o".to_owned(),
                    ArchiveStage::PAYLOAD.to_owned(),
                    "--".to_owned(),
                    target.to_owned(),
                ],
                false,
            )?;
        } else {
            let mut curl_args = vec![
                "-fsSL".to_owned(),
                "--connect-timeout".to_owned(),
                "30".to_owned(),
                "--max-filesize".to_owned(),
                MAX_TARBALL_COMPRESSED_BYTES.to_string(),
            ];
            if target.starts_with("https://") {
                curl_args.push("--proto".to_owned());
                curl_args.push("=https".to_owned());
            }
            curl_args.extend([
                "-o".to_owned(),
                dl_path.to_string_lossy().into_owned(),
                "--".to_owned(),
                target.to_owned(),
            ]);
            let _ = run_checked(self.runner, "curl", &curl_args, false)?;
        }
        Ok(stage)
    }

    /// Copies mapped files into `prefix`, applies Unix permissions, and computes installed `SHA256` entries.
    fn install_mapped_files(
        &self,
        mappings: &[FileMapping],
    ) -> Result<(Vec<PathBuf>, Vec<InstalledFileEntry>), BackendError> {
        ensure_prefix_dir_ready(&self.paths.prefix, self.scope)?;
        let mut copied_paths = Vec::with_capacity(mappings.len());
        for mapping in mappings {
            let dest = self.paths.prefix.join(&mapping.rel_dest);
            if let Err(err) = ensure_safe_destination_ancestors(&self.paths.prefix, &dest) {
                cleanup_copied(&copied_paths, &self.paths.prefix);
                return Err(err);
            }
            if let Some(parent) = dest.parent()
                && let Err(err) = create_dir_all_for_scope(parent, self.scope)
            {
                cleanup_copied(&copied_paths, &self.paths.prefix);
                return Err(err);
            }
            if let Err(err) = fs::copy(&mapping.src, &dest) {
                cleanup_copied(&copied_paths, &self.paths.prefix);
                return Err(BackendError::Io(format!(
                    "failed copying {} to {}: {err}",
                    mapping.src.display(),
                    dest.display()
                )));
            }
            copied_paths.push(dest.clone());

            // FHS system installs require executable (`0o755`) binaries and readable (`0o644`) assets.
            #[cfg(unix)]
            if mapping.executable {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)); // NOSONAR
            } else if self.scope == StateScope::System {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)); // NOSONAR
            }
        }

        let digests = match self.compute_sha256_batch(&copied_paths) {
            Ok(d) => d,
            Err(err) => {
                cleanup_copied(&copied_paths, &self.paths.prefix);
                return Err(err);
            }
        };
        let manifest_entries = copied_paths
            .iter()
            .zip(digests)
            .map(|(dest, file_sha)| InstalledFileEntry {
                path: dest.to_string_lossy().into_owned(),
                sha256: file_sha,
            })
            .collect();
        Ok((copied_paths, manifest_entries))
    }

    /// Validates `expected_sha256`, stages `target`, and commits the archive install.
    fn apply_install(&self, target: &str, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let (name, version) = derive_tarball_name_version(target)?;
        let stage = self.fetch_target_archive(target)?;
        self.apply_staged_archive_install(&stage, &name, Some(&version), target, op)
    }

    /// Installs a pre-staged archive, records its `SQLite` manifest, and cleans stale files on upgrade.
    pub(super) fn apply_staged_archive_install(
        &self,
        stage: &ArchiveStage,
        logical_name: &str,
        version_override: Option<&str>,
        source_uri: &str,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let version = version_override.unwrap_or("prebuilt").to_owned();
        let archive_sha = self.verified_sha256(stage)?;
        let mappings = self.inspect_archive(stage)?;

        let store = self.state_store();
        let previous = store.find_manifest_for_source(self.scope, self.source_id, logical_name)?;
        let prev_cleanup = match previous {
            Some((ref prev_row, ref prev_files)) => Some((
                self.ensure_matching_scope_prefix(&prev_row.prefix)?,
                prev_files,
            )),
            None => None,
        };
        check_destination_conflicts(&ConflictCheck {
            store: &store,
            scope: self.scope,
            source: self.source_id,
            pkg_name: logical_name,
            prefix: &self.paths.prefix,
            mappings: &mappings,
        })?;
        if let Some((ref prev_row, ref prev_files)) = previous {
            self.save_tarball_backup(&store, prev_row, prev_files, "install")?;
        }

        let file_count = self.commit_staged_tarball_install(StagedTarballCommit {
            store: &store,
            mappings: &mappings,
            logical_name,
            version: &version,
            archive_sha,
            source_uri,
            prev_cleanup,
        })?;
        let (_action, _, mut changes) = op_action_and_changes(op, self.source_id);
        if let Some(first) = changes.first_mut() {
            logical_name.clone_into(&mut first.name);
            first.version = Some(version);
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Installed {} {logical_name} ({file_count} file(s)) to {}",
                self.source_id,
                self.paths.prefix.display()
            ),
            changes,
        })
    }

    fn commit_staged_tarball_install(
        &self,
        commit: StagedTarballCommit<'_>,
    ) -> Result<usize, BackendError> {
        self.runner.emit_progress(
            "tarball-commit",
            &format!(
                "Installing {} files and SQLite manifest",
                commit.logical_name
            ),
            Some(90.0),
            Some(false),
        );
        let (copied_paths, manifest_entries) = self.install_mapped_files(commit.mappings)?;
        let pkg_row = InstalledTarball {
            scope: self.scope,
            source: self.source_id.to_owned(),
            name: commit.logical_name.to_owned(),
            version: commit.version.to_owned(),
            prefix: self.paths.prefix.to_string_lossy().into_owned(),
            sha256: Some(commit.archive_sha),
            uri: Some(metadata_uri(commit.source_uri)),
            installed_at: unix_now_secs(),
        };
        if let Err(err) = commit.store.record_tarball(&pkg_row, &manifest_entries) {
            cleanup_copied(&copied_paths, &self.paths.prefix);
            return Err(err);
        }
        if let Some((prev_prefix, prev_files)) = commit.prev_cleanup {
            remove_stale_tarball_files(&prev_prefix, prev_files, &manifest_entries);
        }
        let _ = commit.store.record_history(
            self.scope,
            self.source_id,
            pkg_row.installed_at,
            &format!("install {}", commit.logical_name),
            Some(&format!(
                "{} file(s) -> {}",
                manifest_entries.len(),
                self.paths.prefix.display()
            )),
        );
        Ok(manifest_entries.len())
    }

    /// Backs up and removes a managed tarball manifest, its files, and optional user data directories.
    fn apply_remove(
        &self,
        pkg: &str,
        delete_data: bool,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        self.validate_delete_data_scope(delete_data)?;
        let store = self.state_store();
        let (row, files) = self.resolve_removal(&store, pkg)?;
        let candidates = if delete_data {
            let cands = self.tarball_xdg_candidates(&row.name, &files);
            preflight_user_xdg_dirs(&self.xdg_dirs, &cands)?;
            cands
        } else {
            Vec::new()
        };
        self.save_tarball_backup(&store, &row, &files, "remove")?;

        let prefix = Path::new(&row.prefix);
        remove_managed_files(prefix, &files)?;

        store.remove_manifest_for_source(self.scope, self.source_id, &row.name)?;
        let cleaned_dirs = if delete_data {
            cleanup_user_xdg_dirs(&self.xdg_dirs, &candidates)?
        } else {
            0
        };
        let _ = store.record_history(
            self.scope,
            self.source_id,
            unix_now_secs(),
            &format!("remove {}", row.name),
            Some(&format!("Removed {} file(s)", files.len())),
        );

        let (_action, _, changes) = op_action_and_changes(op, self.source_id);
        let summary = if delete_data {
            format!(
                "Removed {} {} ({} file(s), {cleaned_dirs} user data/cache dir(s))",
                self.source_id,
                row.name,
                files.len()
            )
        } else {
            format!(
                "Removed {} {} ({} file(s))",
                self.source_id,
                row.name,
                files.len()
            )
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }

    fn snapshot_tarball_backup_files(
        &self,
        dir: &Path,
        prefix: &Path,
        files: &[InstalledFileEntry],
    ) -> Result<Vec<TarballBackupFile>, BackendError> {
        let mut backup_files = Vec::new();
        for (idx, file) in files.iter().enumerate() {
            let p = Path::new(&file.path);
            let rel = p.strip_prefix(prefix).map_err(|_| {
                BackendError::UnsupportedOp(format!(
                    "installed path `{}` escapes prefix `{}`",
                    p.display(),
                    prefix.display()
                ))
            })?;
            validate_relative_normal_path(rel)?;
            ensure_safe_destination_ancestors(prefix, p)?;
            if fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                continue;
            }
            let blob = format!("{idx}.blob");
            let mode = copy_regular_file_no_symlinks(p, &dir.join(&blob), None)?;
            backup_files.push(TarballBackupFile {
                rel_path: rel.to_string_lossy().into_owned(),
                blob,
                sha256: file.sha256.clone(),
                mode,
            });
        }
        self.verify_backup_blobs(dir, &backup_files)?;
        Ok(backup_files)
    }

    /// Snapshots existing managed files and metadata into a verified backup directory before mutation.
    pub(crate) fn save_tarball_backup(
        &self,
        store: &StateStore,
        row: &InstalledTarball,
        files: &[InstalledFileEntry],
        op: &str,
    ) -> Result<(), BackendError> {
        if files.is_empty() || !self.backup_on_overwrite || self.max_backups == 0 {
            return Ok(());
        }
        let jid = store.record_journal(
            self.scope,
            &NewJournalEntry {
                source: self.source_id,
                op,
                target: &row.name,
                previous_ref: Some(&row.version),
                backup_dir: None,
                metadata_json: None,
                ts: unix_now_secs(),
            },
        )?;
        let dir = reserve_backup_dir(store, self.scope, self.source_id, jid)?;
        let prefix = self.ensure_matching_scope_prefix(&row.prefix)?;
        let meta = match self.snapshot_tarball_backup_files(&dir, &prefix, files) {
            Ok(backup_files) => TarballBackupMeta {
                name: row.name.clone(),
                version: row.version.clone(),
                prefix: row.prefix.clone(),
                sha256: row.sha256.clone(),
                uri: row.uri.as_deref().map(metadata_uri),
                installed_at: row.installed_at,
                files: backup_files,
            },
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                let _ = store.mark_journal_rolled_back(self.scope, jid);
                return Err(err);
            }
        };
        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| BackendError::Io(format!("failed serializing backup metadata: {e}")))?;
        store.update_journal_backup(
            self.scope,
            jid,
            Some(&dir.to_string_lossy()),
            Some(&meta_json),
        )?;
        let _ = store.prune_backup_dirs(self.scope, self.source_id, self.max_backups)?;
        Ok(())
    }

    /// Resolves the logical package name targeted by a rollback transaction.
    #[cfg(feature = "provider-github-releases")]
    pub(crate) fn resolve_rollback_target(
        &self,
        tx_id: Option<&str>,
    ) -> Result<String, BackendError> {
        self.resolve_rollback(tx_id)
            .map(|(_, _, meta, _)| meta.name)
    }

    /// Looks up and validates the rollback journal entry, backup metadata, and blob specifications.
    fn resolve_rollback(
        &self,
        tx_id: Option<&str>,
    ) -> Result<
        (
            StateStore,
            crate::state::JournalEntry,
            TarballBackupMeta,
            PathBuf,
        ),
        BackendError,
    > {
        let parsed_id = parse_rollback_id(tx_id, self.source_id)?;
        let store = self.state_store();
        let entry = store
            .find_journal(self.scope, self.source_id, parsed_id)?
            .ok_or_else(|| {
                BackendError::NotFound(match parsed_id {
                    Some(id) => format!("{} rollback transaction `{id}`", self.source_id),
                    None => format!("no rollbackable {} transaction recorded", self.source_id),
                })
            })?;
        let dir = verified_backup_dir(&store, self.scope, self.source_id, &entry)?;
        let meta_raw = entry.metadata_json.as_deref().ok_or_else(|| {
            BackendError::UnsupportedOp(format!("{} backup metadata missing", self.source_id))
        })?;
        let meta: TarballBackupMeta = serde_json::from_str(meta_raw).map_err(|e| {
            BackendError::Io(format!("invalid {} backup metadata: {e}", self.source_id))
        })?;
        let blob_label = format!("{} backup blob", self.source_id);
        if meta.files.is_empty() {
            return Err(BackendError::UnsupportedOp(
                "Backup contains no files to restore.".to_owned(),
            ));
        }
        for f in &meta.files {
            safe_single_component(&f.blob, &blob_label)?;
            validate_relative_normal_path(Path::new(&f.rel_path))?;
            validate_sha256_hex(&f.sha256)?;
        }
        Ok((store, entry, meta, dir))
    }

    /// Verifies that every backup blob is a regular non-symlink file matching its recorded `SHA256` digest.
    fn verify_backup_blobs(
        &self,
        dir: &Path,
        files: &[TarballBackupFile],
    ) -> Result<Vec<PathBuf>, BackendError> {
        let mut blob_paths = Vec::with_capacity(files.len());
        for f in files {
            let blob = dir.join(&f.blob);
            let b_meta = fs::symlink_metadata(&blob).map_err(|e| {
                BackendError::Io(format!("missing backup blob {}: {e}", blob.display()))
            })?;
            if b_meta.file_type().is_symlink() || !b_meta.is_file() {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing symlink or non-regular backup blob `{}`",
                    blob.display()
                )));
            }
            blob_paths.push(blob);
        }
        if !blob_paths.is_empty() {
            let digests = self.compute_sha256_batch(&blob_paths)?;
            for (file_meta, actual_sha) in files.iter().zip(digests) {
                if !actual_sha.eq_ignore_ascii_case(&file_meta.sha256) {
                    return Err(BackendError::Io(format!(
                        "backup SHA256 mismatch for {}: expected {}, got {}",
                        file_meta.rel_path, file_meta.sha256, actual_sha
                    )));
                }
            }
        }
        Ok(blob_paths)
    }

    fn restore_rollback_files(
        &self,
        restore_prefix: &Path,
        files: &[TarballBackupFile],
        blob_paths: &[PathBuf],
    ) -> Result<(Vec<PathBuf>, Vec<InstalledFileEntry>), BackendError> {
        let mut restored_entries = Vec::with_capacity(files.len());
        let mut copied_dests = Vec::with_capacity(files.len());
        for (file_meta, blob) in files.iter().zip(blob_paths) {
            let dest = restore_prefix.join(&file_meta.rel_path);
            let step_res = (|| -> Result<(), BackendError> {
                ensure_safe_destination_ancestors(restore_prefix, &dest)?;
                if let Some(parent) = dest.parent() {
                    create_dir_all_for_scope(parent, self.scope)?;
                }
                copy_regular_file_no_symlinks(blob, &dest, Some(file_meta.mode))?;
                Ok(())
            })();
            if let Err(err) = step_res {
                cleanup_copied(&copied_dests, restore_prefix);
                return Err(err);
            }
            copied_dests.push(dest.clone());
            restored_entries.push(InstalledFileEntry {
                path: dest.to_string_lossy().into_owned(),
                sha256: file_meta.sha256.clone(),
            });
        }
        Ok((copied_dests, restored_entries))
    }

    /// Restores files and manifest metadata from a verified tarball backup transaction.
    fn apply_rollback(&self, tx_id: Option<&str>) -> Result<ActionOutcome, BackendError> {
        let (store, entry, meta, dir) = self.resolve_rollback(tx_id)?;
        let restore_prefix = self.ensure_matching_scope_prefix(&meta.prefix)?;
        let blob_paths = self.verify_backup_blobs(&dir, &meta.files)?;
        let cur_manifest =
            store.find_manifest_for_source(self.scope, self.source_id, &meta.name)?;
        preflight_rollback_destinations(&restore_prefix, &meta.files, cur_manifest.as_ref())?;

        if let Some((cur_row, cur_files)) = cur_manifest {
            let cur_prefix = self.ensure_matching_scope_prefix(&cur_row.prefix)?;
            remove_managed_files(&cur_prefix, &cur_files)?;
        }
        ensure_prefix_dir_ready(&restore_prefix, self.scope)?;

        let (copied_dests, restored_entries) =
            self.restore_rollback_files(&restore_prefix, &meta.files, &blob_paths)?;
        let pkg_row = InstalledTarball {
            scope: self.scope,
            source: self.source_id.to_owned(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            prefix: meta.prefix.clone(),
            sha256: meta.sha256.clone(),
            uri: meta.uri.as_deref().map(metadata_uri),
            installed_at: meta.installed_at,
        };
        if let Err(err) = store.record_tarball(&pkg_row, &restored_entries) {
            cleanup_copied(&copied_dests, &restore_prefix);
            return Err(err);
        }
        store.mark_journal_rolled_back(self.scope, entry.id)?;

        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Rolled back {} {} to version {} ({})",
                self.source_id,
                meta.name,
                meta.version,
                self.scope.as_str()
            ),
            changes: vec![PlannedChange {
                action: "rollback".to_owned(),
                name: meta.name,
                version: Some(meta.version),
                source: self.source_id.to_owned(),
            }],
        })
    }
}

struct StagedTarballCommit<'a> {
    store: &'a StateStore,
    mappings: &'a [FileMapping],
    logical_name: &'a str,
    version: &'a str,
    archive_sha: String,
    source_uri: &'a str,
    prev_cleanup: Option<(PathBuf, &'a Vec<InstalledFileEntry>)>,
}

fn remove_stale_tarball_files(
    prev_prefix: &Path,
    prev_files: &[InstalledFileEntry],
    manifest_entries: &[InstalledFileEntry],
) {
    let new_paths: HashSet<&str> = manifest_entries.iter().map(|e| e.path.as_str()).collect();
    let stale_files: Vec<InstalledFileEntry> = prev_files
        .iter()
        .filter(|entry| !new_paths.contains(entry.path.as_str()))
        .cloned()
        .collect();
    let _ = remove_managed_files(prev_prefix, &stale_files);
}

fn preflight_rollback_destinations(
    restore_prefix: &Path,
    files: &[TarballBackupFile],
    cur_manifest: Option<&(InstalledTarball, Vec<InstalledFileEntry>)>,
) -> Result<(), BackendError> {
    let cur_owned: HashSet<&str> = cur_manifest.map_or_else(HashSet::new, |(_, cur_files)| {
        cur_files.iter().map(|f| f.path.as_str()).collect()
    });
    for file_meta in files {
        let dest = restore_prefix.join(&file_meta.rel_path);
        ensure_safe_destination_ancestors(restore_prefix, &dest)?;
        let dest_str = dest.to_string_lossy();
        if (dest.exists() || fs::symlink_metadata(&dest).is_ok())
            && !cur_owned.contains(dest_str.as_ref())
        {
            return Err(BackendError::Io(format!(
                "refusing to overwrite existing unowned file `{dest_str}`"
            )));
        }
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TarballBackupMeta {
    name: String,
    version: String,
    prefix: String,
    sha256: Option<String>,
    uri: Option<String>,
    installed_at: u64,
    files: Vec<TarballBackupFile>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TarballBackupFile {
    rel_path: String,
    blob: String,
    sha256: String,
    mode: u32,
}

/// Deletes managed files under `prefix` in deepest-first order and prunes empty parent directories.
pub(crate) fn remove_managed_files(
    prefix: &Path,
    files: &[InstalledFileEntry],
) -> Result<(), BackendError> {
    let mut sorted_files = files.to_vec();
    sorted_files.sort_by(|a, b| {
        b.path
            .len()
            .cmp(&a.path.len())
            .then_with(|| b.path.cmp(&a.path))
    });
    for entry in &sorted_files {
        let p = Path::new(&entry.path);
        if p.starts_with(prefix) && (p.is_file() || fs::symlink_metadata(p).is_ok()) {
            ensure_safe_destination_ancestors(prefix, p)?;
            fs::remove_file(p)
                .map_err(|e| BackendError::Io(format!("failed removing {}: {e}", p.display())))?;
            prune_empty_parents(p.parent(), prefix);
        }
    }
    Ok(())
}

/// Ensures `rel` is non-empty and consists strictly of normal path components.
fn validate_relative_normal_path(rel: &Path) -> Result<(), BackendError> {
    if rel.as_os_str().is_empty()
        || !rel
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid relative backup path `{}`",
            rel.display()
        )));
    }
    Ok(())
}

struct FileMapping {
    src: PathBuf,
    rel_dest: PathBuf,
    executable: bool,
}

/// Splits an HTTP authority into `(host, optional_port_tail)` while preserving `:port`.
fn split_http_host_and_port(authority: &str) -> Option<(&str, &str)> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split_once(']')
    } else if let Some((host, _)) = authority.split_once(':') {
        Some((host, &authority[host.len()..]))
    } else {
        Some((authority, ""))
    }
}

/// Returns `true` when `port_tail` is empty or `:` followed by one or more ASCII digits.
fn is_valid_optional_port(port_tail: &str) -> bool {
    port_tail.is_empty()
        || port_tail
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Returns `true` when `target` is an `http://` URL pointing to a loopback host without userinfo.
fn is_loopback_http_url(target: &str) -> bool {
    let Some(rest) = target.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let Some((host, port_tail)) = split_http_host_and_port(authority) else {
        return false;
    };
    let is_loopback_host = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    is_valid_optional_port(port_tail) && is_loopback_host
}

/// Derives a sanitized logical package name and version hint from a tarball path or `URL`.
fn derive_tarball_name_version(target: &str) -> Result<(String, String), BackendError> {
    let public_target = metadata_uri(target);
    let raw_last = public_target.rsplit('/').next().unwrap_or("").trim();
    let stem = strip_tar_extension(raw_last);
    if stem.is_empty() || stem == "." || stem == ".." || stem.starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "cannot derive package name from tarball `{public_target}`"
        )));
    }
    let clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let version = extract_version_hint(&clean).unwrap_or_else(|| "prebuilt".to_owned());
    Ok((clean, version))
}

/// Strips a recognized `.tar*` or `.t*z`/`.tbz2` archive extension from `file`.
fn strip_tar_extension(file: &str) -> &str {
    const EXTS: &[&str] = &[
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".tar",
    ];
    let lower = file.to_ascii_lowercase();
    for ext in EXTS {
        if lower.ends_with(ext) {
            return &file[..file.len() - ext.len()];
        }
    }
    file
}

/// Extracts the first dash-delimited version-like token from an archive stem.
fn extract_version_hint(stem: &str) -> Option<String> {
    for part in stem.split('-') {
        let trimmed = part.trim_start_matches('v');
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) && trimmed.contains('.') {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn reject_disallowed_tar_kind(kind: char, line: &str) -> Result<(), BackendError> {
    let reason = match kind {
        'h' => "disallowed hardlink entry",
        'l' => "disallowed symlink entry",
        'b' | 'c' | 'p' | 's' | 'D' | 'S' => "unsupported special file entry",
        _ => return Ok(()),
    };
    Err(BackendError::UnsupportedOp(format!(
        "tarball contains {reason} `{line}`"
    )))
}

fn record_tar_entry_bytes(
    size: u64,
    line: &str,
    total_uncompressed_bytes: &mut u64,
) -> Result<(), BackendError> {
    if size > MAX_TARBALL_SINGLE_FILE_BYTES {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball entry exceeds maximum size limit ({size} > {MAX_TARBALL_SINGLE_FILE_BYTES} bytes): `{line}`"
        )));
    }
    *total_uncompressed_bytes = total_uncompressed_bytes
        .checked_add(size)
        .filter(|&total| total <= MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES)
        .ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "tarball exceeds maximum cumulative uncompressed size limit ({MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES} bytes)"
            ))
        })?;
    Ok(())
}

/// Validates a `tar -tf` or `tar -tvf` archive listing before extracting anything.
///
/// # Errors
fn validate_tar_verbose_item(
    kind: char,
    parsed_size: Option<u64>,
    payload: &str,
    line: &str,
    total_uncompressed_bytes: &mut u64,
) -> Result<(), BackendError> {
    reject_disallowed_tar_kind(kind, line)?;
    let size_opt = if kind == '-' {
        Some(parsed_size.ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "tarball regular file entry has unparseable size `{line}`"
            ))
        })?)
    } else {
        parsed_size
    };
    if let Some(size) = size_opt {
        record_tar_entry_bytes(size, line, total_uncompressed_bytes)?;
    }
    validate_archive_entry_path(payload, line)
}

/// Validates every line emitted by `tar -tvf` against path, link, count, and size safety rules.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any archive entry is a traversal path,
/// hardlink, special file, symlink, unparseable regular-file size, or exceeds archive
/// entry-count or uncompressed-size limits.
pub fn validate_tar_listing_text(stdout: &str) -> Result<(), BackendError> {
    let mut entry_count: usize = 0;
    let mut total_uncompressed_bytes: u64 = 0;
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        entry_count += 1;
        if entry_count > MAX_TARBALL_ENTRIES {
            return Err(BackendError::UnsupportedOp(format!(
                "tarball exceeds maximum entry count limit ({MAX_TARBALL_ENTRIES})"
            )));
        }
        if let Some((kind, parsed_size, payload)) = parse_tar_verbose_entry(line) {
            validate_tar_verbose_item(
                kind,
                parsed_size,
                payload,
                line,
                &mut total_uncompressed_bytes,
            )?;
        } else {
            validate_archive_entry_path(line, line)?;
        }
    }
    if entry_count == 0 {
        return Err(BackendError::UnsupportedOp(
            "tarball archive is empty".to_owned(),
        ));
    }
    Ok(())
}

/// Parses a non-empty `ASCII` digit token as `u64`.
fn parse_ascii_u64(tok: &str) -> Option<u64> {
    (!tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()))
        .then(|| tok.parse::<u64>().ok())
        .flatten()
}

/// Returns `true` when `tok` matches `HH:MM` or `HH:MM:SS`.
fn is_tar_time(tok: &str) -> bool {
    is_hm_time(tok) || is_hms_time(tok)
}

/// Returns `true` when `tok` is a three-letter `ASCII` month abbreviation.
fn is_bsd_month(tok: &str) -> bool {
    tok.len() == 3 && tok.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Returns `true` when `tok` is a one- or two-digit `ASCII` day number.
fn is_bsd_day(tok: &str) -> bool {
    (1..=2).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` when `tok` is a four-digit `ASCII` year.
fn is_ascii_year(tok: &str) -> bool {
    tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit())
}

fn is_tar_mode_prefix(mode: &str) -> Option<char> {
    let bytes = mode.as_bytes();
    let mode_ok =
        bytes.len() == 10 || (bytes.len() == 11 && matches!(bytes[10], b'.' | b'+' | b'@'));
    if !mode_ok {
        return None;
    }
    let kind = char::from(bytes[0]);
    let valid_kind = matches!(
        kind,
        '-' | 'd' | 'l' | 'h' | 'b' | 'c' | 'p' | 's' | 'D' | 'S'
    );
    let valid_perms = bytes[1..10]
        .iter()
        .all(|b| matches!(*b, b'r' | b'w' | b'x' | b's' | b't' | b'S' | b'T' | b'-'));
    (valid_kind && valid_perms).then_some(kind)
}

fn tokenize_tar_prefix(line: &str) -> Vec<(usize, usize, &str)> {
    let mut tokens: Vec<(usize, usize, &str)> = Vec::with_capacity(16);
    let mut idx = 0usize;
    let raw = line.as_bytes();
    while idx < raw.len() && tokens.len() < 16 {
        while idx < raw.len() && raw[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let start = idx;
        while idx < raw.len() && !raw[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if start == idx {
            break;
        }
        tokens.push((start, idx, &line[start..idx]));
    }
    tokens
}

fn is_iso_tar_stamp(date_tok: &str, time_tok: &str) -> bool {
    is_iso_date(date_tok) && is_tar_time(time_tok)
}

fn is_bsd_tar_stamp(mon: &str, day: &str, time_or_year: &str) -> bool {
    is_bsd_month(mon)
        && is_bsd_day(day)
        && (is_tar_time(time_or_year) || is_ascii_year(time_or_year))
}

fn tar_fallback_timestamp_tail<'a>(
    line: &'a str,
    tokens: &[(usize, usize, &'a str)],
    size_idx: usize,
) -> Option<&'a str> {
    if size_idx + 3 < tokens.len()
        && is_iso_tar_stamp(tokens[size_idx + 1].2, tokens[size_idx + 2].2)
    {
        return Some(line[tokens[size_idx + 2].1..].trim_start());
    }
    let has_bsd = size_idx >= 4
        && size_idx + 4 < tokens.len()
        && is_bsd_tar_stamp(
            tokens[size_idx + 1].2,
            tokens[size_idx + 2].2,
            tokens[size_idx + 3].2,
        );
    has_bsd.then(|| line[tokens[size_idx + 3].1..].trim_start())
}

fn match_tar_fallback_size_and_path<'a>(
    line: &'a str,
    tokens: &[(usize, usize, &'a str)],
) -> (Option<u64>, &'a str) {
    let mut matched: Option<(Option<u64>, &str)> = None;
    for size_idx in 2..tokens.len() {
        let Some(size) = parse_ascii_u64(tokens[size_idx].2) else {
            continue;
        };
        if let Some(rest) = tar_fallback_timestamp_tail(line, tokens, size_idx) {
            if matched.is_some() {
                return (None, "");
            }
            matched = Some((Some(size), rest));
        }
    }
    matched.unwrap_or((None, ""))
}

fn is_all_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_numeric_bsd_tar_line(tokens: &[(usize, usize, &str)]) -> bool {
    tokens.len() >= 9
        && [1, 2, 3]
            .into_iter()
            .all(|i| is_all_ascii_digits(tokens[i].2))
        && is_bsd_tar_stamp(tokens[5].2, tokens[6].2, tokens[7].2)
}

/// Parses a `tar -tvf` verbose listing line into `(entry_kind, byte_size, entry_path)`.
fn parse_tar_verbose_entry(line: &str) -> Option<(char, Option<u64>, &str)> {
    let first_space = line.find(char::is_whitespace)?;
    let kind = is_tar_mode_prefix(&line[..first_space])?;
    let tokens = tokenize_tar_prefix(line);
    if tokens.len() >= 6
        && tokens[1]
            .2
            .split_once('/')
            .is_some_and(|(u, g)| is_all_ascii_digits(u) && is_all_ascii_digits(g))
    {
        return if is_iso_tar_stamp(tokens[3].2, tokens[4].2) {
            Some((
                kind,
                parse_ascii_u64(tokens[2].2),
                line[tokens[4].1..].trim_start(),
            ))
        } else {
            Some((kind, None, ""))
        };
    }
    if is_numeric_bsd_tar_line(&tokens) {
        return Some((
            kind,
            parse_ascii_u64(tokens[4].2),
            line[tokens[7].1..].trim_start(),
        ));
    }
    let (size, rest) = match_tar_fallback_size_and_path(line, &tokens);
    Some((kind, size, rest))
}

/// Rejects empty, absolute, backslash, `NUL`, or parent-traversal archive entry paths.
fn validate_archive_entry_path(entry: &str, raw_line: &str) -> Result<(), BackendError> {
    if entry.is_empty() || entry.starts_with('/') || entry.contains('\\') || entry.contains('\0') {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball contains unsafe path entry `{raw_line}`"
        )));
    }
    for comp in Path::new(entry).components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(BackendError::UnsupportedOp(format!(
                "tarball contains path-traversal entry `{raw_line}`"
            )));
        }
    }
    Ok(())
}

/// Verifies an extracted staging tree and collects FHS or single-binary install mappings.
fn inspect_extracted_stage(stage: &Path) -> Result<Vec<FileMapping>, BackendError> {
    verify_extracted_tree(stage)?;
    let root = unwrap_single_root(stage)?;
    reject_source_tree(&root)?;

    let mut mappings = Vec::new();
    for fhs in FHS_DIRS {
        let sub = root.join(fhs);
        if sub.is_dir() {
            collect_regular_files(&sub, &root, &mut mappings, *fhs == "bin")?;
        }
    }

    if mappings.is_empty() {
        collect_single_executable_mapping(&root, &mut mappings)?;
    }

    if mappings.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "tarball must contain an FHS layout (`bin/`, `lib/`, `share/`) or a prebuilt executable binary"
                .to_owned(),
        ));
    }

    Ok(mappings)
}

/// Walks an extracted directory enforcing file-type, hardlink, count, and size limits.
fn verify_extracted_tree(dir: &Path) -> Result<(), BackendError> {
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    verify_extracted_tree_inner(dir, &mut entries, &mut total_bytes)
}

fn verify_extracted_file_entry(
    path: &Path,
    meta: &fs::Metadata,
    total_bytes: &mut u64,
) -> Result<(), BackendError> {
    if !meta.is_file() {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball contains a symlink or special file `{}`",
            path.display()
        )));
    }
    #[cfg(unix)]
    if meta.nlink() > 1 {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball contains disallowed hardlink file `{}`",
            path.display()
        )));
    }
    let len = meta.len();
    if len > MAX_TARBALL_SINGLE_FILE_BYTES {
        return Err(BackendError::UnsupportedOp(format!(
            "extracted tarball file exceeds maximum size limit ({len} > {MAX_TARBALL_SINGLE_FILE_BYTES} bytes): `{}`",
            path.display()
        )));
    }
    *total_bytes = total_bytes
        .checked_add(len)
        .filter(|&total| total <= MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES)
        .ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "extracted tarball exceeds maximum cumulative uncompressed size limit ({MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES} bytes)"
            ))
        })?;
    Ok(())
}

/// Recursive helper validating extracted entries against safety and size quotas.
fn verify_extracted_tree_inner(
    dir: &Path,
    entries: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), BackendError> {
    let read_error = |e| BackendError::Io(format!("failed reading {}: {e}", dir.display()));
    for entry in fs::read_dir(dir).map_err(read_error)? {
        let path = entry.map_err(read_error)?.path();
        *entries += 1;
        if *entries > MAX_TARBALL_ENTRIES {
            return Err(BackendError::UnsupportedOp(format!(
                "extracted tarball exceeds maximum entry count limit ({MAX_TARBALL_ENTRIES})"
            )));
        }
        let meta = fs::symlink_metadata(&path).map_err(read_error)?;
        if meta.is_dir() {
            verify_extracted_tree_inner(&path, entries, total_bytes)?;
        } else {
            verify_extracted_file_entry(&path, &meta, total_bytes)?;
        }
    }
    Ok(())
}

/// Unwraps up to two levels of single-directory archive wrapper folders.
fn unwrap_single_root(stage: &Path) -> Result<PathBuf, BackendError> {
    let mut current = stage.to_path_buf();
    for _ in 0..2 {
        let entries: Vec<_> = fs::read_dir(&current)
            .map_err(|e| BackendError::Io(format!("failed reading {}: {e}", current.display())))?
            .filter_map(Result::ok)
            .collect();
        if entries.len() == 1 && entries[0].path().is_dir() {
            current = entries[0].path();
        } else {
            break;
        }
    }
    Ok(current)
}

/// Rejects archives that contain source-build markers without a prebuilt `bin/` directory.
fn reject_source_tree(root: &Path) -> Result<(), BackendError> {
    let has_bin = root.join("bin").is_dir();
    if has_bin {
        return Ok(());
    }
    for marker in SOURCE_BUILD_MARKERS {
        if root.join(marker).exists() {
            return Err(BackendError::UnsupportedOp(format!(
                "tarball appears to require source compilation (found `{marker}` without `bin/`)"
            )));
        }
    }
    Ok(())
}

/// Recursively collects regular files under `dir` as install [`FileMapping`] entries.
fn collect_regular_files(
    dir: &Path,
    rel_base: &Path,
    out: &mut Vec<FileMapping>,
    force_exec: bool,
) -> Result<(), BackendError> {
    let entries = fs::read_dir(dir)
        .map_err(|e| BackendError::Io(format!("failed reading {}: {e}", dir.display())))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| BackendError::Io(format!("failed stat {}: {e}", path.display())))?;
        if meta.is_dir() {
            collect_regular_files(&path, rel_base, out, force_exec)?;
        } else if meta.is_file() {
            let rel_dest = path
                .strip_prefix(rel_base)
                .map(Path::to_path_buf)
                .map_err(|e| BackendError::Io(format!("failed computing relative path: {e}")))?;
            let executable = force_exec || is_executable_file(&path);
            out.push(FileMapping {
                src: path,
                rel_dest,
                executable,
            });
        }
    }
    Ok(())
}

/// Maps a lone prebuilt executable in `root` into `bin/<name>` when no FHS layout is present.
fn collect_single_executable_mapping(
    root: &Path,
    out: &mut Vec<FileMapping>,
) -> Result<(), BackendError> {
    let entries = fs::read_dir(root)
        .map_err(|e| BackendError::Io(format!("failed reading {}: {e}", root.display())))?;
    let mut executables = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| BackendError::Io(format!("failed stat {}: {e}", path.display())))?;
        if meta.is_file() && is_prebuilt_binary(&path) {
            executables.push(path);
        }
    }
    if executables.len() == 1 {
        let bin = executables.remove(0);
        if let Some(name) = bin.file_name() {
            out.push(FileMapping {
                src: bin.clone(),
                rel_dest: Path::new("bin").join(name),
                executable: true,
            });
        }
    }
    Ok(())
}

/// Returns `true` when `path` has any Unix execute permission bit set.
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Returns `true` when `path` is an executable or carries an `ELF`/shebang header (excluding docs).
fn is_prebuilt_binary(path: &Path) -> bool {
    let name_lower = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        name_lower.as_str(),
        "readme" | "readme.md" | "readme.txt" | "license" | "license.md" | "copying" | "changelog"
    ) {
        return false;
    }
    if is_executable_file(path) {
        return true;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0_u8; 4];
    if file.read(&mut magic).unwrap_or(0) < 2 {
        return false;
    }
    magic.starts_with(b"\x7fELF") || magic.starts_with(b"#!")
}

struct ConflictCheck<'a> {
    store: &'a StateStore,
    scope: StateScope,
    source: &'a str,
    pkg_name: &'a str,
    prefix: &'a Path,
    mappings: &'a [FileMapping],
}

/// Checks mapped destination paths for duplicates, unsafe ancestors, and collisions with files not owned by this package.
fn check_destination_conflicts(ctx: &ConflictCheck<'_>) -> Result<(), BackendError> {
    let owned: HashSet<String> = ctx
        .store
        .find_manifest_for_source(ctx.scope, ctx.source, ctx.pkg_name)?
        .map_or_else(HashSet::new, |(_, files)| {
            files.into_iter().map(|f| f.path).collect()
        });

    let mut seen_rel = HashSet::new();
    for m in ctx.mappings {
        let dest = ctx.prefix.join(&m.rel_dest);
        ensure_safe_destination_ancestors(ctx.prefix, &dest)?;
        let dest_str = dest.to_string_lossy().into_owned();
        if !seen_rel.insert(dest_str.clone()) {
            return Err(BackendError::Io(format!(
                "duplicate destination path `{dest_str}` inside archive"
            )));
        }
        if (dest.exists() || fs::symlink_metadata(&dest).is_ok()) && !owned.contains(&dest_str) {
            return Err(BackendError::Io(format!(
                "refusing to overwrite existing unowned file `{dest_str}`"
            )));
        }
    }
    Ok(())
}

/// Ensures `prefix` exists as a directory (following up to 8 prefix symbolic links) or creates it for `scope`.
pub(crate) fn ensure_prefix_dir_ready(
    prefix: &Path,
    scope: StateScope,
) -> Result<(), BackendError> {
    let mut cur = prefix.to_path_buf();
    for _ in 0..8 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if cur.is_dir() {
                    return Ok(());
                }
                let target = fs::read_link(&cur).map_err(|e| {
                    BackendError::Io(format!(
                        "failed reading prefix symlink {}: {e}",
                        cur.display()
                    ))
                })?;
                cur = if target.is_absolute() {
                    target
                } else {
                    cur.parent().unwrap_or_else(|| Path::new("/")).join(target)
                };
            }
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing non-directory tarball prefix `{}`",
                    prefix.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                create_dir_all_for_scope(&cur, scope)?;
                return Ok(());
            }
            Err(err) => {
                return Err(BackendError::Io(format!(
                    "failed inspecting tarball prefix `{}`: {err}",
                    cur.display()
                )));
            }
        }
    }
    Err(BackendError::Io(format!(
        "too many symlink levels resolving tarball prefix `{}`",
        prefix.display()
    )))
}

fn verify_destination_component(
    cur: &Path,
    canon_prefix: Option<&Path>,
) -> Result<(), BackendError> {
    let Ok(meta) = fs::symlink_metadata(cur) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing destination path with symlink component `{}`",
            cur.display()
        )));
    }
    let Some(base) = canon_prefix else {
        return Ok(());
    };
    let canon_cur = fs::canonicalize(cur)
        .map_err(|e| BackendError::Io(format!("failed canonicalizing {}: {e}", cur.display())))?;
    if !canon_cur.starts_with(base) {
        return Err(BackendError::UnsupportedOp(format!(
            "destination path `{}` escapes prefix `{}`",
            canon_cur.display(),
            base.display()
        )));
    }
    Ok(())
}

/// Verifies that every existing path component between `prefix` and `dest` is non-symlink and stays inside `prefix`.
pub(crate) fn ensure_safe_destination_ancestors(
    prefix: &Path,
    dest: &Path,
) -> Result<(), BackendError> {
    let rel = dest.strip_prefix(prefix).map_err(|_| {
        BackendError::UnsupportedOp(format!(
            "destination `{}` escapes target prefix `{}`",
            dest.display(),
            prefix.display()
        ))
    })?;
    let canon_prefix = prefix
        .exists()
        .then(|| {
            fs::canonicalize(prefix).map_err(|e| {
                BackendError::Io(format!(
                    "failed canonicalizing prefix {}: {e}",
                    prefix.display()
                ))
            })
        })
        .transpose()?;

    let mut cur = prefix.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        verify_destination_component(&cur, canon_prefix.as_deref())?;
    }
    Ok(())
}

/// Removes copied destination files in reverse order and prunes newly empty parent directories.
fn cleanup_copied(paths: &[PathBuf], prefix: &Path) {
    for p in paths.iter().rev() {
        let _ = fs::remove_file(p);
        prune_empty_parents(p.parent(), prefix);
    }
}

/// Removes empty directories walking up to `prefix` while preserving top-level FHS directories.
fn prune_empty_parents(mut current: Option<&Path>, prefix: &Path) {
    while let Some(dir) = current {
        if dir == prefix {
            break;
        }
        let is_top_fhs = dir.parent().is_some_and(|p| p == prefix)
            && dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| FHS_DIRS.contains(&n));
        if is_top_fhs {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{CommandOutput, CommandRequest};
    use std::ffi::OsStr;

    struct NoopRunner;

    impl CommandRunner for NoopRunner {
        /// Always fails because unit tests using `NoopRunner` do not expect subprocess calls.
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Err(BackendError::UnsupportedOp("unused".to_owned()))
        }
    }

    #[cfg(unix)]
    struct Sha256StubRunner;

    #[cfg(unix)]
    impl CommandRunner for Sha256StubRunner {
        /// Returns deterministic `SHA256` digest lines for each input path passed to `sha256sum`.
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            use std::fmt::Write as _;

            let mut stdout = String::new();
            for path in req.args.iter().skip(1) {
                let _ = writeln!(stdout, "{:064x}  {path}", 1);
            }
            Ok(CommandOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        }
    }

    /// Verifies prefix override validation rejects empty, relative, and traversal paths.
    #[test]
    fn validate_prefix_override_enforces_absolute_without_parent_dir() {
        assert_eq!(validate_prefix_override(OsStr::new("")), None);
        assert_eq!(validate_prefix_override(OsStr::new("rel/prefix")), None);
        assert_eq!(validate_prefix_override(OsStr::new("/opt/../usr")), None);
        assert_eq!(
            validate_prefix_override(OsStr::new("/opt/rpmx")),
            Some(PathBuf::from("/opt/rpmx"))
        );
    }

    /// Verifies root system-prefix overrides apply only when `MOCK_BACKEND` is non-empty.
    #[test]
    fn resolve_system_prefix_gates_root_overrides_behind_mock_backend() {
        let custom = Some(OsStr::new("/tmp/p"));
        assert_eq!(
            resolve_system_prefix(true, None, custom),
            PathBuf::from("/usr/local")
        );
        assert_eq!(
            resolve_system_prefix(true, Some(OsStr::new("")), custom),
            PathBuf::from("/usr/local")
        );
        assert_eq!(
            resolve_system_prefix(true, Some(OsStr::new("1")), custom),
            PathBuf::from("/tmp/p")
        );
        assert_eq!(
            resolve_system_prefix(false, None, custom),
            PathBuf::from("/tmp/p")
        );
        assert_eq!(
            resolve_system_prefix(false, None, None),
            PathBuf::from("/usr/local")
        );
    }

    /// Verifies scope-prefix matching rejects relative, traversal, and mismatched prefixes.
    #[test]
    fn ensure_matching_scope_prefix_rejects_relative_parent_and_mismatched_prefixes() {
        let runner = NoopRunner;
        let paths = TarballPaths {
            prefix: PathBuf::from("/tmp/p"),
            state: StatePaths {
                user_db: PathBuf::from("/tmp/u.db"),
                system_db: PathBuf::from("/tmp/s.db"),
            },
        };
        let provider = TarballProvider::with_paths(StateScope::User, paths, None, &runner);

        for bad in ["rel/path", "/tmp/p/../p", "/tmp/other"] {
            assert!(
                matches!(
                    provider.ensure_matching_scope_prefix(bad),
                    Err(BackendError::UnsupportedOp(_))
                ),
                "expected refusal for {bad}"
            );
        }
        assert_eq!(
            provider.ensure_matching_scope_prefix("/tmp/p").ok(),
            Some(PathBuf::from("/tmp/p"))
        );

        for invalid_primary in ["rel/path", "/tmp/p/../p"] {
            let bad_paths = TarballPaths {
                prefix: PathBuf::from(invalid_primary),
                state: StatePaths {
                    user_db: PathBuf::from("/tmp/u.db"),
                    system_db: PathBuf::from("/tmp/s.db"),
                },
            };
            let bad_provider =
                TarballProvider::with_paths(StateScope::User, bad_paths, None, &runner);
            assert!(
                matches!(
                    bad_provider.ensure_matching_scope_prefix(invalid_primary),
                    Err(BackendError::UnsupportedOp(_))
                ),
                "expected refusal even when matching invalid primary prefix {invalid_primary}"
            );
        }
    }

    /// Verifies alternate-prefix validation for `github-releases` installs.
    #[cfg(feature = "provider-github-releases")]
    #[test]
    fn ensure_matching_scope_prefix_validates_alt_prefix() {
        let runner = NoopRunner;
        let alt_paths = TarballPaths {
            prefix: PathBuf::from("/tmp/p"),
            state: StatePaths {
                user_db: PathBuf::from("/tmp/u.db"),
                system_db: PathBuf::from("/tmp/s.db"),
            },
        };
        let alt_ok =
            TarballProvider::with_paths(StateScope::User, alt_paths.clone(), None, &runner)
                .with_alt_prefix(PathBuf::from("/tmp/alt-appimages"));
        assert_eq!(
            alt_ok
                .ensure_matching_scope_prefix("/tmp/alt-appimages")
                .ok(),
            Some(PathBuf::from("/tmp/alt-appimages"))
        );
        for bad_alt in ["rel/appimages", "/tmp/../appimages"] {
            let alt_bad =
                TarballProvider::with_paths(StateScope::User, alt_paths.clone(), None, &runner)
                    .with_alt_prefix(PathBuf::from(bad_alt));
            assert!(
                matches!(
                    alt_bad.ensure_matching_scope_prefix(bad_alt),
                    Err(BackendError::UnsupportedOp(_))
                ),
                "expected refusal for invalid alt prefix {bad_alt}"
            );
        }
    }

    /// Verifies loopback `HTTP` URL detection rejects spoofing, userinfo, and non-loopback hosts.
    #[test]
    fn is_loopback_http_url_matches_only_loopback_hosts() {
        for url in [
            "http://127.0.0.1:8080/pkg.tar.gz",
            "http://127.0.0.1/pkg.tar.gz",
            "http://localhost:8080/pkg.tar.gz",
            "http://localhost/pkg.tar.gz",
            "http://LOCALHOST/pkg.tar.gz",
            "http://127.0.0.1?dl=1",
            "http://127.0.0.1#v1",
            "http://[::1]:8080/pkg.tar.gz",
            "http://[::1]/pkg.tar.gz",
        ] {
            assert!(is_loopback_http_url(url), "expected loopback for {url}");
        }
        for url in [
            "http://127.0.0.1.evil.test/pkg.tar.gz",
            "http://localhost.evil.test/pkg.tar.gz",
            "http://[::1].evil.test/pkg.tar.gz",
            "http://localhost:x@evil.test/pkg.tar.gz",
            "http://127.0.0.1:80@attacker.example/pkg.tar.gz",
            "http://user@127.0.0.1/pkg.tar.gz",
            "http://[::1/pkg.tar.gz",
            "http://[::1]extra/pkg.tar.gz",
            "http://localhost:/pkg.tar.gz",
            "http://localhost:80a/pkg.tar.gz",
            "http://192.0.2.1:8080/pkg.tar.gz",
            "https://127.0.0.1/pkg.tar.gz",
        ] {
            assert!(
                !is_loopback_http_url(url),
                "expected non-loopback for {url}"
            );
        }
    }

    /// Verifies `install_mapped_files` applies mode `0o644` to non-executable files only under `StateScope::System`.
    #[cfg(unix)]
    #[test]
    fn install_mapped_files_sets_system_file_mode_0644_and_preserves_user() {
        let stage = ArchiveStage::new(StateScope::User).expect("temp stage");
        let src = stage.path.join("asset.txt");
        fs::write(&src, "readme\n").expect("write source");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let runner = Sha256StubRunner;
        let run_case = |scope: StateScope, tag: &str| -> u32 {
            let base = stage.path.join(tag);
            let paths = TarballPaths {
                prefix: base.join("prefix"),
                state: StatePaths {
                    user_db: base.join("user.db"),
                    system_db: base.join("system.db"),
                },
            };
            let provider = TarballProvider::with_paths(scope, paths.clone(), None, &runner);
            let mapping = FileMapping {
                src: src.clone(),
                rel_dest: PathBuf::from("share/doc/asset.txt"),
                executable: false,
            };
            let _ = provider.install_mapped_files(&[mapping]).expect("install");
            fs::metadata(paths.prefix.join("share/doc/asset.txt"))
                .expect("dest metadata")
                .mode()
                & 0o777
        };

        assert_eq!(run_case(StateScope::System, "sys"), 0o644);
        assert_eq!(run_case(StateScope::User, "usr"), 0o600);
    }

    #[test]
    fn tar_verbose_listing_validator_checks_exact_size_bounds_bsd_dates_and_modes() {
        let mut total = 0u64;
        assert!(
            validate_tar_verbose_item(
                '-',
                Some(MAX_TARBALL_SINGLE_FILE_BYTES),
                "max.bin",
                "max.bin",
                &mut total
            )
            .is_ok()
        );
        assert!(
            validate_tar_verbose_item(
                '-',
                Some(MAX_TARBALL_SINGLE_FILE_BYTES + 1),
                "too_big.bin",
                "too_big.bin",
                &mut total
            )
            .is_err()
        );
        assert!(validate_tar_verbose_item('d', None, "bin/", "bin/", &mut 0).is_ok());
        assert!(validate_tar_verbose_item('-', None, "nosize.bin", "nosize.bin", &mut 0).is_err());
        let mut cap_total = MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES - 16;
        assert!(
            validate_tar_verbose_item('-', Some(16), "fit.bin", "fit.bin", &mut cap_total).is_ok()
        );
        assert_eq!(cap_total, MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES);
        assert!(
            validate_tar_listing_text("-rwxr-xr-x 0 user group 1024 Jan 5 2025 bin/tool\n").is_ok()
        );
        assert!(
            validate_tar_listing_text("-rwxr-xr-x 0/0 1024 2025-01-05 12:00:05 bin/tool2\n")
                .is_ok()
        );
        assert!(validate_tar_listing_text("-rwxr-xr-x 0/0 1024 bad-date 12:00 bin/bad\n").is_err());
        assert!(
            validate_tar_listing_text("-rwxr-xr-x 0/0 1024 2025-01-05 12:00 ../bad\n").is_err()
        );
    }

    #[test]
    fn tar_verbose_entry_parser_covers_mode_prefixes_iso_and_bsd_formats() {
        assert!(is_iso_tar_stamp("2025-01-05", "12:00"));
        assert!(!is_iso_tar_stamp("bad-date", "12:00"));
        assert!(!is_iso_tar_stamp("2025-01-05", "bad-time"));
        assert_eq!(is_tar_mode_prefix("-rwxr-xr-x"), Some('-'));
        assert_eq!(is_tar_mode_prefix("Zrwxr-xr-x"), None);
        assert_eq!(is_tar_mode_prefix("-rwxZxr-xr"), None);
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x user group 2048 2025-01-05 12:00 bin/iso_tool"),
            Some(('-', Some(2048), "bin/iso_tool"))
        );
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x user group 2048 2025-01-05 12:00"),
            Some(('-', None, ""))
        );
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x 1 user group 4096 Jan 5 2025 bin/bsd_tool"),
            Some(('-', Some(4096), "bin/bsd_tool"))
        );
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x 1 user group 4096 Jan 5 2025"),
            Some(('-', None, ""))
        );
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x 1 user group 4096 Janu 5 2025 bin/bsd_tool"),
            Some(('-', None, ""))
        );
        assert_eq!(
            parse_tar_verbose_entry("-rwxr-xr-x 1 user group 4096 J1n 5 2025 bin/bsd_tool"),
            Some(('-', None, ""))
        );
        assert_eq!(
            parse_tar_verbose_entry(
                "-rwxr-xr-x user group 1024 2025-01-05 12:00 2048 2025-01-05 12:00 bin/ambig"
            ),
            Some(('-', None, ""))
        );
    }

    #[cfg(unix)]
    struct DownloadArgsRunner(std::cell::RefCell<Vec<CommandRequest>>);

    #[cfg(unix)]
    impl CommandRunner for DownloadArgsRunner {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            self.0.borrow_mut().push(req.clone());
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[cfg(unix)]
    #[test]
    fn tarball_accelerator_args_prefix_safety_and_xdg_candidates_cover_edges() {
        let stage = ArchiveStage::new(StateScope::User).expect("temp stage");
        let base = stage.path.join("t");
        let paths = TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        };

        let noop = NoopRunner;
        assert_eq!(
            TarballProvider::with_paths(StateScope::User, paths.clone(), None, &noop)
                .with_accelerator(DownloadAccelerator::Auto, 0)
                .parallel_downloads,
            1
        );
        assert_eq!(
            TarballProvider::with_paths(StateScope::User, paths.clone(), None, &noop)
                .with_accelerator(DownloadAccelerator::Aria2c, 64)
                .parallel_downloads,
            16
        );
        assert!(matches!(
            TarballProvider::with_paths(StateScope::User, paths.clone(), None, &noop)
                .plan(&MutatingOp::Upgrade),
            Err(BackendError::UnsupportedOp(_))
        ));

        let dl_runner = DownloadArgsRunner(std::cell::RefCell::new(Vec::new()));
        let curl_p = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &dl_runner)
            .with_accelerator(DownloadAccelerator::Curl, 4);
        let http_plan = curl_p
            .plan(&MutatingOp::Install {
                target: "https://example.org/demo-1.0.tar.gz".into(),
            })
            .expect("remote plan");
        assert!(http_plan.summary.contains("demo"));
        assert!(
            curl_p
                .fetch_target_archive("https://example.org/demo-1.0.tar.gz")
                .is_ok()
        );
        assert!(
            curl_p
                .fetch_target_archive("http://example.org/demo-1.0.tar.gz")
                .is_err()
        );

        let aria_p = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &dl_runner)
            .with_accelerator(DownloadAccelerator::Aria2c, 4);
        assert!(
            aria_p
                .fetch_target_archive("https://example.org/demo-1.0.tar.gz")
                .is_ok()
        );

        let calls = dl_runner.0.borrow();
        assert!(calls[0].args.iter().any(|a| a == "=https"));
        assert!(
            calls[1]
                .args
                .iter()
                .any(|a| a == "--max-connection-per-server=4")
        );

        let cands = curl_p.tarball_xdg_candidates(
            "demo",
            &[
                InstalledFileEntry {
                    path: "/opt/bin/demo".into(),
                    sha256: "a".repeat(64),
                },
                InstalledFileEntry {
                    path: "/opt/bin/helper".into(),
                    sha256: "b".repeat(64),
                },
            ],
        );
        assert!(cands.iter().any(|c| c == "helper"));
    }

    #[cfg(unix)]
    #[test]
    fn tarball_prefix_and_destination_ancestors_reject_symlinks_loops_and_escapes() {
        let stage = ArchiveStage::new(StateScope::User).expect("temp stage");
        let base = stage.path.join("t");
        let prefix = base.join("prefix");

        let file_prefix = stage.path.join("not-a-dir");
        fs::write(&file_prefix, b"x").expect("write file prefix");
        assert!(ensure_prefix_dir_ready(&file_prefix, StateScope::User).is_err());

        let loop_a = stage.path.join("loop-a");
        let loop_b = stage.path.join("loop-b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).expect("sym a");
        std::os::unix::fs::symlink(&loop_a, &loop_b).expect("sym b");
        assert!(matches!(
            ensure_prefix_dir_ready(&loop_a, StateScope::User),
            Err(BackendError::Io(msg)) if msg.contains("too many symlink levels")
        ));

        fs::create_dir_all(&prefix).expect("mkdir prefix");
        assert!(
            ensure_safe_destination_ancestors(&prefix, Path::new("/outside/bin/demo")).is_err()
        );
        let sym_sub = prefix.join("symbin");
        std::os::unix::fs::symlink(&stage.path, &sym_sub).expect("symbin");
        assert!(ensure_safe_destination_ancestors(&prefix, &sym_sub.join("demo")).is_err());
    }
}
