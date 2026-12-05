//! Verified prebuilt tarball [`SourceProvider`] with SHA256 checks, FHS validation, and `SQLite` manifests.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked,
    validate_non_flag, validate_op, validate_query,
};
use crate::config::DownloadAccelerator;
use crate::distro::is_binary_available;
use crate::events::{PlannedChange, unix_now_secs};
use crate::source::{
    SourceProvider, UserXdgDirs, cleanup_user_xdg_dirs, copy_regular_file_no_symlinks,
    ensure_unprivileged_for_data_cleanup, parse_rollback_id, preflight_user_xdg_dirs,
    resolve_user_xdg_dirs, safe_single_component, strip_version_and_arch_suffix,
    verified_backup_dir, xdg_candidates_for_name,
};
use crate::state::{
    InstalledFileEntry, InstalledTarball, NewJournalEntry, StatePaths, StateScope, StateStore,
    create_dir_all_for_scope, resolve_state_paths,
};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// Resolved installation prefix and split `SQLite` state DB paths for tarball installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarballPaths {
    pub prefix: PathBuf,
    pub state: StatePaths,
}

/// Resolves target installation prefix (`/usr/local` or `~/.local`) and DB paths by scope.
#[must_use]
pub fn resolve_tarball_paths(scope: StateScope) -> TarballPaths {
    let prefix = match scope {
        StateScope::System => env::var_os("RPMX_SYSTEM_PREFIX")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/usr/local"), PathBuf::from),
        StateScope::User => env::var_os("RPMX_USER_PREFIX")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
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
    xdg_dirs: UserXdgDirs,
    expected_sha256: Option<String>,
    accelerator: DownloadAccelerator,
    parallel_downloads: u8,
    backup_on_overwrite: bool,
    max_backups: usize,
    runner: &'r dyn CommandRunner,
}

impl<'r> TarballProvider<'r> {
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
            xdg_dirs,
            expected_sha256,
            accelerator: DownloadAccelerator::Auto,
            parallel_downloads: 5,
            backup_on_overwrite: true,
            max_backups: 5,
            runner,
        }
    }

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

    #[cfg(feature = "provider-github-releases")]
    #[must_use]
    pub(crate) const fn with_source_id(mut self, source_id: &'static str) -> Self {
        self.source_id = source_id;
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

    fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.state.user_db.clone(),
            self.paths.state.system_db.clone(),
        )
    }

    pub(crate) fn compute_sha256(&self, file_path: &Path) -> Result<String, BackendError> {
        let out = run_checked(
            self.runner,
            "sha256sum",
            &[file_path.to_string_lossy().into_owned()],
            false,
        )?;
        let digest = out
            .stdout
            .split_whitespace()
            .next()
            .map(str::trim)
            .ok_or_else(|| BackendError::Io("unexpected empty sha256sum output".to_owned()))?;
        validate_sha256_hex(digest)?;
        Ok(digest.to_ascii_lowercase())
    }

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

    fn verify_and_inspect_archive(
        &self,
        archive_path: &Path,
    ) -> Result<InspectedStage, BackendError> {
        if let Some(ref expected) = self.expected_sha256 {
            validate_sha256_hex(expected)?;
            let actual = self.compute_sha256(archive_path)?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(BackendError::UnsupportedOp(format!(
                    "SHA256 mismatch for {}: expected {expected}, got {actual}",
                    archive_path.display()
                )));
            }
        }

        let list_out = run_checked(
            self.runner,
            "tar",
            &[
                "-tvf".to_owned(),
                archive_path.to_string_lossy().into_owned(),
            ],
            false,
        )?;
        validate_tar_listing_text(&list_out.stdout)?;

        let stage_guard = TempDirGuard::new("rpmx-tar-stage")?;
        let _ = run_checked(
            self.runner,
            "tar",
            &[
                "--no-same-owner".to_owned(),
                "-xf".to_owned(),
                archive_path.to_string_lossy().into_owned(),
                "-C".to_owned(),
                stage_guard.path.to_string_lossy().into_owned(),
            ],
            false,
        )?;

        inspect_extracted_stage(stage_guard)
    }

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

    fn tarball_xdg_candidates(&self, row_name: &str, files: &[InstalledFileEntry]) -> Vec<String> {
        let is_gh = self.source_id == "github-releases";
        let mut out = xdg_candidates_for_name(row_name, is_gh);
        if !is_gh {
            for file in files {
                if let Some(parent) = Path::new(&file.path).parent()
                    && parent.file_name().and_then(|s| s.to_str()) == Some("bin")
                    && let Some(bin_name) =
                        Path::new(&file.path).file_name().and_then(|s| s.to_str())
                {
                    for cand in xdg_candidates_for_name(bin_name, false) {
                        if !out.iter().any(|e| e == &cand) {
                            out.push(cand);
                        }
                    }
                }
            }
        }
        out
    }
}

impl SourceProvider for TarballProvider<'_> {
    fn id(&self) -> &'static str {
        self.source_id
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        self.scope == StateScope::System
    }

    fn supports_delete_data(&self) -> bool {
        self.scope == StateScope::User
    }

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
            })
            .collect())
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(vec![RepoSource {
            id: format!("{}-{}", self.source_id, self.scope.as_str()),
            name: format!("Verified prebuilt tarballs ({})", self.scope.as_str()),
            enabled: true,
            uri: Some(self.paths.prefix.to_string_lossy().into_owned()),
            source: Some(self.source_id.to_owned()),
        }])
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let store = self.state_store();
        let mut records = store.history_from_journal(Some(self.scope), Some(self.source_id))?;
        records.extend(store.read_source_history(self.source_id)?);
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        match op {
            MutatingOp::Install { target } => {
                if let Some(ref hex) = self.expected_sha256 {
                    validate_sha256_hex(hex)?;
                }
                let (name, _ver) = derive_tarball_name_version(target)?;
                if !is_http_url(target) {
                    let path = Path::new(target);
                    if !path.is_file() {
                        return Err(BackendError::NotFound(format!(
                            "tarball file not found: {target}"
                        )));
                    }
                    let inspected = self.verify_and_inspect_archive(path)?;
                    check_destination_conflicts(
                        &self.state_store(),
                        self.scope,
                        self.source_id,
                        &name,
                        &self.paths.prefix,
                        &inspected.mappings,
                    )?;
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
            MutatingOp::Remove { pkg, delete_data } => {
                if *delete_data {
                    if self.scope != StateScope::User {
                        return Err(BackendError::UnsupportedOp(format!(
                            "`{}` `--delete-data` is only supported for user-scope installations",
                            self.source_id
                        )));
                    }
                    ensure_unprivileged_for_data_cleanup()?;
                }
                let store = self.state_store();
                let Some((row, files)) = self.resolve_installed_manifest(&store, pkg)? else {
                    return Err(BackendError::NotFound(pkg.clone()));
                };
                if *delete_data {
                    let candidates = self.tarball_xdg_candidates(&row.name, &files);
                    preflight_user_xdg_dirs(&self.xdg_dirs, &candidates)?;
                }
                let (_action, _, changes) = op_action_and_changes(op, self.source_id);
                let summary = if *delete_data {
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
            MutatingOp::Rollback { tx_id } => {
                let (_store, entry, meta, _dir) = self.resolve_rollback(tx_id.as_deref())?;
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
            _ => Err(BackendError::UnsupportedOp(
                "tarball provider supports install, remove, and rollback of prebuilt binary/FHS archives"
                    .to_owned(),
            )),
        }
    }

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
    fn fetch_target_archive(
        &self,
        target: &str,
    ) -> Result<(Option<TempDirGuard>, PathBuf), BackendError> {
        if !is_http_url(target) {
            let local = Path::new(target);
            if !local.is_file() {
                return Err(BackendError::NotFound(format!(
                    "tarball file not found: {target}"
                )));
            }
            return Ok((None, local.to_path_buf()));
        }
        let guard = TempDirGuard::new("rpmx-tar-dl")?;
        let filename = target
            .split('?')
            .next()
            .unwrap_or(target)
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("archive.tar.gz");
        let dl_path = guard.path.join(filename);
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
                    "-d".to_owned(),
                    guard.path.to_string_lossy().into_owned(),
                    "-o".to_owned(),
                    filename.to_owned(),
                    target.to_owned(),
                ],
                false,
            )?;
        } else {
            let _ = run_checked(
                self.runner,
                "curl",
                &[
                    "-fsSL".to_owned(),
                    "-o".to_owned(),
                    dl_path.to_string_lossy().into_owned(),
                    target.to_owned(),
                ],
                false,
            )?;
        }
        Ok((Some(guard), dl_path))
    }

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

            #[cfg(unix)]
            if mapping.executable {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
            } else if self.scope == StateScope::System {
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o644));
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

    fn apply_install(&self, target: &str, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let (name, version) = derive_tarball_name_version(target)?;
        let (_dl_guard, archive_path) = self.fetch_target_archive(target)?;
        self.apply_local_archive_install(&archive_path, &name, Some(&version), target, op)
    }

    pub(crate) fn apply_local_archive_install(
        &self,
        archive_path: &Path,
        logical_name: &str,
        version_override: Option<&str>,
        source_uri: &str,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        if let Some(ref hex) = self.expected_sha256 {
            validate_sha256_hex(hex)?;
        }
        let version = version_override.unwrap_or("prebuilt").to_owned();
        let archive_sha = self.compute_sha256(archive_path)?;
        let inspected = self.verify_and_inspect_archive(archive_path)?;

        let store = self.state_store();
        let previous = store.find_manifest_for_source(self.scope, self.source_id, logical_name)?;
        check_destination_conflicts(
            &store,
            self.scope,
            self.source_id,
            logical_name,
            &self.paths.prefix,
            &inspected.mappings,
        )?;
        if let Some((ref prev_row, ref prev_files)) = previous {
            self.save_tarball_backup(&store, prev_row, prev_files, "install")?;
        }

        self.runner.emit_progress(
            "tarball-commit",
            &format!("Installing {logical_name} files and SQLite manifest"),
            Some(90.0),
            Some(false),
        );
        let (copied_paths, manifest_entries) = self.install_mapped_files(&inspected.mappings)?;
        let pkg_row = InstalledTarball {
            scope: self.scope,
            source: self.source_id.to_owned(),
            name: logical_name.to_owned(),
            version: version.clone(),
            prefix: self.paths.prefix.to_string_lossy().into_owned(),
            sha256: Some(archive_sha),
            uri: Some(source_uri.to_owned()),
            installed_at: unix_now_secs(),
        };
        if let Err(err) = store.record_tarball(&pkg_row, &manifest_entries) {
            cleanup_copied(&copied_paths, &self.paths.prefix);
            return Err(err);
        }
        if let Some((ref prev_row, ref prev_files)) = previous {
            let new_paths: HashSet<&str> = manifest_entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect();
            let stale: Vec<InstalledFileEntry> = prev_files
                .iter()
                .filter(|entry| !new_paths.contains(entry.path.as_str()))
                .cloned()
                .collect();
            let _ = remove_managed_files(Path::new(&prev_row.prefix), &stale);
        }
        let _ = store.record_history(
            self.scope,
            self.source_id,
            pkg_row.installed_at,
            &format!("install {logical_name}"),
            Some(&format!(
                "{} file(s) -> {}",
                manifest_entries.len(),
                self.paths.prefix.display()
            )),
        );

        let (_action, _, mut changes) = op_action_and_changes(op, self.source_id);
        if let Some(first) = changes.first_mut() {
            logical_name.clone_into(&mut first.name);
            first.version = Some(version);
        }
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!(
                "Installed {} {logical_name} ({} file(s)) to {}",
                self.source_id,
                manifest_entries.len(),
                self.paths.prefix.display()
            ),
            changes,
        })
    }

    fn apply_remove(
        &self,
        pkg: &str,
        delete_data: bool,
        op: &MutatingOp,
    ) -> Result<ActionOutcome, BackendError> {
        if delete_data {
            if self.scope != StateScope::User {
                return Err(BackendError::UnsupportedOp(format!(
                    "`{}` `--delete-data` is only supported for user-scope installations",
                    self.source_id
                )));
            }
            ensure_unprivileged_for_data_cleanup()?;
        }
        let store = self.state_store();
        let Some((row, files)) = self.resolve_installed_manifest(&store, pkg)? else {
            return Err(BackendError::NotFound(pkg.to_owned()));
        };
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

    pub(crate) fn save_tarball_backup(
        &self,
        store: &StateStore,
        row: &InstalledTarball,
        files: &[InstalledFileEntry],
        op: &str,
    ) -> Result<(), BackendError> {
        if !self.backup_on_overwrite || self.max_backups == 0 {
            return Ok(());
        }
        let ts = unix_now_secs();
        let jid = store.record_journal(
            self.scope,
            &NewJournalEntry {
                source: self.source_id,
                op,
                target: &row.name,
                previous_ref: Some(&row.version),
                backup_dir: None,
                metadata_json: None,
                ts,
            },
        )?;
        let dir = store.backup_dir_for(self.scope, self.source_id, jid);
        let prefix = Path::new(&row.prefix);
        let meta_res = (|| -> Result<TarballBackupMeta, BackendError> {
            create_dir_all_for_scope(&dir, self.scope)?;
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
                if fs::symlink_metadata(p).is_err() {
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
            Ok(TarballBackupMeta {
                name: row.name.clone(),
                version: row.version.clone(),
                prefix: row.prefix.clone(),
                sha256: row.sha256.clone(),
                uri: row.uri.clone(),
                installed_at: row.installed_at,
                files: backup_files,
            })
        })();
        let meta = match meta_res {
            Ok(m) => m,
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

    #[cfg(feature = "provider-github-releases")]
    pub(crate) fn resolve_rollback_target(
        &self,
        tx_id: Option<&str>,
    ) -> Result<String, BackendError> {
        self.resolve_rollback(tx_id)
            .map(|(_, _, meta, _)| meta.name)
    }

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
        for f in &meta.files {
            safe_single_component(&f.blob, &blob_label)?;
            validate_relative_normal_path(Path::new(&f.rel_path))?;
            validate_sha256_hex(&f.sha256)?;
        }
        Ok((store, entry, meta, dir))
    }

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

    fn apply_rollback(&self, tx_id: Option<&str>) -> Result<ActionOutcome, BackendError> {
        let (store, entry, meta, dir) = self.resolve_rollback(tx_id)?;
        let restore_prefix = Path::new(&meta.prefix);
        let blob_paths = self.verify_backup_blobs(&dir, &meta.files)?;

        let cur_manifest =
            store.find_manifest_for_source(self.scope, self.source_id, &meta.name)?;
        let cur_owned: HashSet<String> = cur_manifest
            .as_ref()
            .map_or_else(HashSet::new, |(_, files)| {
                files.iter().map(|f| f.path.clone()).collect()
            });
        for file_meta in &meta.files {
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

        if let Some((cur_row, cur_files)) = cur_manifest {
            remove_managed_files(Path::new(&cur_row.prefix), &cur_files)?;
        }
        ensure_prefix_dir_ready(restore_prefix, self.scope)?;

        let mut restored_entries = Vec::with_capacity(meta.files.len());
        let mut copied_dests = Vec::with_capacity(meta.files.len());
        for (file_meta, blob) in meta.files.iter().zip(blob_paths) {
            let dest = restore_prefix.join(&file_meta.rel_path);
            if let Err(err) = ensure_safe_destination_ancestors(restore_prefix, &dest) {
                cleanup_copied(&copied_dests, restore_prefix);
                return Err(err);
            }
            if let Some(parent) = dest.parent()
                && let Err(err) = create_dir_all_for_scope(parent, self.scope)
            {
                cleanup_copied(&copied_dests, restore_prefix);
                return Err(err);
            }
            if let Err(err) = copy_regular_file_no_symlinks(&blob, &dest, Some(file_meta.mode)) {
                cleanup_copied(&copied_dests, restore_prefix);
                return Err(err);
            }
            copied_dests.push(dest.clone());
            restored_entries.push(InstalledFileEntry {
                path: dest.to_string_lossy().into_owned(),
                sha256: file_meta.sha256.clone(),
            });
        }

        let pkg_row = InstalledTarball {
            scope: self.scope,
            source: self.source_id.to_owned(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            prefix: meta.prefix.clone(),
            sha256: meta.sha256.clone(),
            uri: meta.uri.clone(),
            installed_at: meta.installed_at,
        };
        if let Err(err) = store.record_tarball(&pkg_row, &restored_entries) {
            cleanup_copied(&copied_dests, restore_prefix);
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

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, BackendError> {
        let id = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| {
            BackendError::Io(format!(
                "failed creating temporary directory {}: {e}",
                path.display()
            ))
        })?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct FileMapping {
    src: PathBuf,
    rel_dest: PathBuf,
    executable: bool,
}

struct InspectedStage {
    _guard: TempDirGuard,
    mappings: Vec<FileMapping>,
}

pub(crate) fn validate_sha256_hex(hex: &str) -> Result<(), BackendError> {
    let trimmed = hex.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(BackendError::UnsupportedOp(format!(
        "invalid SHA256 checksum `{hex}` (expected 64 hex characters)"
    )))
}

fn is_http_url(target: &str) -> bool {
    target.starts_with("https://") || target.starts_with("http://")
}

fn derive_tarball_name_version(target: &str) -> Result<(String, String), BackendError> {
    let raw_last = target
        .split('?')
        .next()
        .unwrap_or(target)
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    let stem = strip_tar_extension(raw_last);
    if stem.is_empty() || stem == "." || stem == ".." || stem.starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "cannot derive package name from tarball `{target}`"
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

fn extract_version_hint(stem: &str) -> Option<String> {
    for part in stem.split('-') {
        let trimmed = part.trim_start_matches('v');
        if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) && trimmed.contains('.') {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Validates a `tar -tf` or `tar -tvf` archive listing before extracting anything.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any archive entry is a traversal path,
/// hardlink, special file, or unsafe symlink.
pub fn validate_tar_listing_text(stdout: &str) -> Result<(), BackendError> {
    let mut non_empty = false;
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        non_empty = true;
        if let Some((kind, payload)) = parse_tar_verbose_entry(line) {
            if kind == 'h' {
                return Err(BackendError::UnsupportedOp(format!(
                    "tarball contains disallowed hardlink entry `{line}`"
                )));
            }
            if matches!(kind, 'b' | 'c' | 'p' | 's' | 'D' | 'S') {
                return Err(BackendError::UnsupportedOp(format!(
                    "tarball contains unsupported special file entry `{line}`"
                )));
            }
            if kind == 'l'
                && let Some((link_path, target)) = payload.split_once(" -> ")
            {
                validate_archive_entry_path(link_path, line)?;
                validate_symlink_target(target, line)?;
                continue;
            }
            validate_archive_entry_path(payload, line)?;
        } else {
            validate_archive_entry_path(line, line)?;
        }
    }
    if !non_empty {
        return Err(BackendError::UnsupportedOp(
            "tarball archive is empty".to_owned(),
        ));
    }
    Ok(())
}

fn parse_tar_verbose_entry(line: &str) -> Option<(char, &str)> {
    let first_space = line.find(char::is_whitespace)?;
    let mode = &line[..first_space];
    let bytes = mode.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let kind = char::from(bytes[0]);
    if !matches!(
        kind,
        '-' | 'd' | 'l' | 'h' | 'b' | 'c' | 'p' | 's' | 'D' | 'S'
    ) || !bytes[1..10]
        .iter()
        .all(|b| matches!(*b, b'r' | b'w' | b'x' | b's' | b't' | b'S' | b'T' | b'-'))
    {
        return None;
    }
    let mut idx = 0usize;
    let mut col = 0usize;
    let raw = line.as_bytes();
    while idx < raw.len() {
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
        let tok = &line[start..idx];
        let is_time = tok.len() == 5
            && tok.as_bytes()[2] == b':'
            && tok.as_bytes()[0].is_ascii_digit()
            && tok.as_bytes()[4].is_ascii_digit();
        if (col >= 4 && is_time) || col >= 5 {
            let rest = line[idx..].trim_start();
            return Some((kind, rest));
        }
        col += 1;
    }
    None
}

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

fn validate_symlink_target(target: &str, raw_line: &str) -> Result<(), BackendError> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains('\0')
        || Path::new(target).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball contains unsafe symlink target `{raw_line}`"
        )));
    }
    Ok(())
}

fn inspect_extracted_stage(guard: TempDirGuard) -> Result<InspectedStage, BackendError> {
    verify_no_escaping_symlinks(&guard.path, &guard.path)?;

    let root = unwrap_single_root(&guard.path)?;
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

    Ok(InspectedStage {
        _guard: guard,
        mappings,
    })
}

fn verify_no_escaping_symlinks(dir: &Path, stage_root: &Path) -> Result<(), BackendError> {
    let entries = fs::read_dir(dir)
        .map_err(|e| BackendError::Io(format!("failed reading {}: {e}", dir.display())))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| BackendError::Io(format!("failed stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).map_err(|e| {
                BackendError::Io(format!("failed reading symlink {}: {e}", path.display()))
            })?;
            if target.is_absolute()
                || !dir.join(&target).starts_with(stage_root)
                || target
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(BackendError::UnsupportedOp(format!(
                    "tarball contains unsafe symlink `{}` -> `{}`",
                    path.display(),
                    target.display()
                )));
            }
        } else if meta.is_dir() {
            verify_no_escaping_symlinks(&path, stage_root)?;
        } else {
            #[cfg(unix)]
            if meta.nlink() > 1 {
                return Err(BackendError::UnsupportedOp(format!(
                    "tarball contains disallowed hardlink file `{}`",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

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

fn check_destination_conflicts(
    store: &StateStore,
    scope: StateScope,
    source: &str,
    pkg_name: &str,
    prefix: &Path,
    mappings: &[FileMapping],
) -> Result<(), BackendError> {
    let owned: HashSet<String> = store
        .find_manifest_for_source(scope, source, pkg_name)?
        .map_or_else(HashSet::new, |(_, files)| {
            files.into_iter().map(|f| f.path).collect()
        });

    let mut seen_rel = HashSet::new();
    for m in mappings {
        let dest = prefix.join(&m.rel_dest);
        ensure_safe_destination_ancestors(prefix, &dest)?;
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
    let canon_prefix = if prefix.exists() {
        Some(fs::canonicalize(prefix).map_err(|e| {
            BackendError::Io(format!(
                "failed canonicalizing prefix {}: {e}",
                prefix.display()
            ))
        })?)
    } else {
        None
    };

    let mut cur = prefix.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(BackendError::UnsupportedOp(format!(
                    "refusing destination path with symlink component `{}`",
                    cur.display()
                )));
            }
            if let Some(ref base) = canon_prefix {
                let canon_cur = fs::canonicalize(&cur).map_err(|e| {
                    BackendError::Io(format!("failed canonicalizing {}: {e}", cur.display()))
                })?;
                if !canon_cur.starts_with(base) {
                    return Err(BackendError::UnsupportedOp(format!(
                        "destination path `{}` escapes prefix `{}`",
                        canon_cur.display(),
                        base.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn cleanup_copied(paths: &[PathBuf], prefix: &Path) {
    for p in paths.iter().rev() {
        let _ = fs::remove_file(p);
        prune_empty_parents(p.parent(), prefix);
    }
}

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
