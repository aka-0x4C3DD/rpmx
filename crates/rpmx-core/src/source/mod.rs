//! Multi-source package providers (`SourceProvider`) routed via `config.toml`.

#[cfg(feature = "provider-appimage")]
mod appimage;
#[cfg(feature = "provider-cargo-binstall")]
mod cargo_binstall;
#[cfg(feature = "provider-copr")]
mod copr;
#[cfg(feature = "provider-flatpak")]
mod flatpak;
#[cfg(feature = "provider-github-releases")]
mod github_releases;
#[cfg(feature = "provider-obs")]
mod obs;
#[cfg(feature = "provider-tarball")]
mod tarball;

#[cfg(feature = "provider-appimage")]
pub use appimage::{AppImagePaths, AppImageProvider};
#[cfg(feature = "provider-cargo-binstall")]
pub use cargo_binstall::{CargoBinstallPaths, CargoBinstallProvider, validate_crate_name};
#[cfg(feature = "provider-copr")]
pub use copr::{CoprProvider, normalize_copr_spec};
#[cfg(feature = "provider-flatpak")]
pub use flatpak::FlatpakProvider;
#[cfg(feature = "provider-github-releases")]
pub use github_releases::{GithubReleasePaths, GithubReleasesProvider, normalize_github_repo};
#[cfg(feature = "provider-obs")]
pub use obs::{ObsProvider, obs_distro_target};
#[cfg(feature = "provider-tarball")]
pub use tarball::{TarballPaths, TarballProvider, validate_tar_listing_text};

use crate::adapter::{
    ActionOutcome, BackendError, DistroAdapter, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource,
};

/// Uniform source provider contract for native and Phase 2+ sources (Flatpak, COPR, OBS, ...).
pub trait SourceProvider {
    /// Canonical lowercase provider identifier (`"native"`, `"flatpak"`, ...).
    fn id(&self) -> &'static str;

    /// Returns `true` when applying `op` requires root/`pkexec` privilege elevation.
    fn requires_elevation_for(&self, op: &MutatingOp) -> bool;

    /// Searches packages exposed by this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] when the underlying source fails.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError>;

    /// Searches packages providing a given file path or capability (`--provides`).
    ///
    /// # Errors
    /// Returns [`BackendError::UnsupportedOp`] for providers that do not index file provides.
    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "source `{}` does not support `--provides` file search for `{target}`",
            self.id()
        )))
    }

    /// Inspects metadata for a package or app identifier.
    ///
    /// # Errors
    /// Returns [`BackendError::NotFound`] or [`BackendError`] on failure.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError>;

    /// Lists installed packages or available updates in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError>;

    /// Lists configured repositories or remotes in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError>;

    /// Lists transaction/operation history in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError>;

    /// Plans a mutating operation without mutating state.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;

    /// Applies a mutating operation.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;
}

/// Exposes any [`DistroAdapter`] through the uniform [`SourceProvider`] interface.
pub struct NativeSourceProvider<'a>(pub &'a dyn DistroAdapter);

impl SourceProvider for NativeSourceProvider<'_> {
    fn id(&self) -> &'static str {
        "native"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.search(query)
    }

    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.search_provides(target)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        self.0.info(pkg)
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.list(filter)
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        self.0.sources_list()
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.0.history()
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        self.0.plan(op)
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        self.0.apply(op)
    }
}

#[cfg(any(
    feature = "provider-copr",
    feature = "provider-obs",
    feature = "provider-cargo-binstall",
    feature = "provider-github-releases"
))]
pub(crate) fn encode_query_component(raw: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(any(
    feature = "provider-flatpak",
    feature = "provider-appimage",
    feature = "provider-tarball"
))]
pub(crate) fn parse_rollback_id(
    tx_id: Option<&str>,
    source: &str,
) -> Result<Option<i64>, BackendError> {
    let Some(raw) = tx_id else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let id = trimmed.parse::<i64>().map_err(|_| {
        BackendError::UnsupportedOp(format!(
            "invalid {source} rollback transaction ID `{trimmed}`"
        ))
    })?;
    if id <= 0 {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {source} rollback transaction ID `{trimmed}`"
        )));
    }
    Ok(Some(id))
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn safe_single_component(name: &str, label: &str) -> Result<(), BackendError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {label} `{name}`"
        )));
    }
    Ok(())
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn copy_regular_file_no_symlinks(
    src: &std::path::Path,
    dest: &std::path::Path,
    mode_override: Option<u32>,
) -> Result<u32, BackendError> {
    let src_meta = std::fs::symlink_metadata(src)
        .map_err(|e| BackendError::Io(format!("failed inspecting {}: {e}", src.display())))?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing non-regular or symlink source `{}`",
            src.display()
        )));
    }
    if let Ok(dest_meta) = std::fs::symlink_metadata(dest)
        && dest_meta.file_type().is_symlink()
    {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlink destination `{}`",
            dest.display()
        )));
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| BackendError::Io(format!("failed creating {}: {e}", parent.display())))?;
    }
    std::fs::copy(src, dest).map_err(|e| {
        BackendError::Io(format!(
            "failed copying {} to {}: {e}",
            src.display(),
            dest.display()
        ))
    })?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        let orig = src_meta.permissions().mode();
        let target_mode = mode_override.unwrap_or(orig);
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(target_mode)).map_err(
            |e| {
                BackendError::Io(format!(
                    "failed setting permissions on {}: {e}",
                    dest.display()
                ))
            },
        )?;
        orig
    };
    #[cfg(not(unix))]
    let mode = {
        let _ = mode_override;
        0o644
    };
    Ok(mode)
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn verified_backup_dir(
    store: &crate::state::StateStore,
    scope: crate::state::StateScope,
    source: &str,
    entry: &crate::state::JournalEntry,
) -> Result<std::path::PathBuf, BackendError> {
    let raw_dir = entry.backup_dir.as_deref().ok_or_else(|| {
        BackendError::UnsupportedOp(format!(
            "{source} transaction `{}` has no backup data",
            entry.id
        ))
    })?;
    let path = std::path::PathBuf::from(raw_dir);
    let root = store.backup_root(scope, source);
    if !path.starts_with(&root) {
        return Err(BackendError::UnsupportedOp(format!(
            "backup path `{raw_dir}` escapes scoped backup root"
        )));
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| {
        BackendError::Io(format!("backup directory {} missing: {e}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing non-directory or symlink backup `{}`",
            path.display()
        )));
    }
    Ok(path)
}
