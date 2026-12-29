//! Multi-source package providers (`SourceProvider`) routed via `config.toml`.

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[path = "artifacts/adopt.rs"]
mod adopt;
#[cfg(feature = "provider-appimage")]
#[path = "artifacts/appimage.rs"]
mod appimage;
#[cfg(feature = "provider-appimage")]
#[path = "artifacts/appimage_desktop.rs"]
mod appimage_desktop;
#[cfg(feature = "provider-appimage")]
#[path = "artifacts/appimage_external.rs"]
mod appimage_external;
#[cfg(feature = "provider-cargo-binstall")]
#[path = "toolchains/cargo_binstall.rs"]
mod cargo_binstall;
#[cfg(feature = "provider-cargo-binstall")]
#[path = "toolchains/cargo_crates2.rs"]
mod cargo_crates2;
#[cfg(feature = "provider-copr")]
#[path = "ecosystems/copr.rs"]
mod copr;
#[cfg(feature = "provider-flatpak")]
#[path = "ecosystems/flatpak.rs"]
mod flatpak;
#[cfg(feature = "provider-github-releases")]
#[path = "artifacts/github_releases.rs"]
mod github_releases;
#[cfg(feature = "provider-homebrew")]
#[path = "toolchains/homebrew/mod.rs"]
mod homebrew;
#[cfg(feature = "provider-obs")]
#[path = "ecosystems/obs.rs"]
mod obs;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[path = "artifacts/staging.rs"]
mod staging;
#[cfg(feature = "provider-tarball")]
#[path = "artifacts/tar_listing.rs"]
mod tar_listing;
#[cfg(feature = "provider-tarball")]
#[path = "artifacts/tarball.rs"]
mod tarball;
#[cfg(feature = "provider-appimage")]
#[path = "artifacts/xdg_trash.rs"]
mod xdg_trash;

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub use adopt::{
    AdoptPaths, apply_adopt_target, apply_adopt_target_with_paths, plan_adopt_target,
    plan_adopt_target_with_paths,
};
#[cfg(feature = "provider-appimage")]
pub use appimage::{AppImagePaths, AppImageProvider};
#[cfg(feature = "provider-appimage")]
pub use appimage_external::ExternalAppImage;
#[cfg(feature = "provider-cargo-binstall")]
pub use cargo_binstall::{CargoBinstallPaths, CargoBinstallProvider, validate_crate_name};
#[cfg(feature = "provider-copr")]
pub use copr::{CoprProvider, normalize_copr_spec};
#[cfg(feature = "provider-flatpak")]
pub use flatpak::FlatpakProvider;
#[cfg(feature = "provider-github-releases")]
pub use github_releases::{GithubReleasePaths, GithubReleasesProvider, normalize_github_repo};
#[cfg(feature = "provider-homebrew")]
pub use homebrew::{
    HomebrewPaths, HomebrewProvider, resolve_homebrew_paths, validate_formula_name,
};
#[cfg(feature = "provider-obs")]
pub use obs::{ObsProvider, obs_distro_target};
#[cfg(feature = "provider-tarball")]
pub use tar_listing::validate_tar_listing_text;
#[cfg(feature = "provider-tarball")]
pub use tarball::{TarballPaths, TarballProvider};
#[cfg(feature = "provider-appimage")]
pub use xdg_trash::move_to_xdg_trash;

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

    /// Returns `true` when this provider supports opt-in per-app user data/cache deletion.
    fn supports_delete_data(&self) -> bool {
        false
    }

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
    /// Returns `"native"`.
    fn id(&self) -> &'static str {
        "native"
    }

    /// Returns `true` because native distro package operations require elevation.
    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    /// Delegates package search to the wrapped [`DistroAdapter`].
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.search(query)
    }

    /// Delegates `--provides` search to the wrapped [`DistroAdapter`].
    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.search_provides(target)
    }

    /// Delegates package metadata inspection to the wrapped [`DistroAdapter`].
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        self.0.info(pkg)
    }

    /// Delegates installed/updates listing to the wrapped [`DistroAdapter`].
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.list(filter)
    }

    /// Delegates repository listing to the wrapped [`DistroAdapter`].
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        self.0.sources_list()
    }

    /// Delegates transaction history retrieval to the wrapped [`DistroAdapter`].
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.0.history()
    }

    /// Rejects `--delete-data` and delegates operation planning to the wrapped [`DistroAdapter`].
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        crate::adapter::reject_delete_data_if_requested(op, self.id())?;
        self.0.plan(op)
    }

    /// Rejects `--delete-data` and delegates operation execution to the wrapped [`DistroAdapter`].
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        crate::adapter::reject_delete_data_if_requested(op, self.id())?;
        self.0.apply(op)
    }
}

#[cfg(any(
    feature = "provider-copr",
    feature = "provider-obs",
    feature = "provider-cargo-binstall",
    feature = "provider-github-releases",
    feature = "provider-homebrew"
))]
/// Percent-encodes `raw` for safe use inside a `URL` query component.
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
/// Parses an optional positive rollback transaction `ID` for `source`.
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

/// Returns `true` when `target` begins with `https://` or `http://`.
#[must_use]
pub fn is_http_url(target: &str) -> bool {
    target.starts_with("https://") || target.starts_with("http://")
}

/// Validates that `name` is a single safe path component with no separators or `NUL` bytes.
#[cfg(any(
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-cargo-binstall"
))]
pub(crate) fn safe_single_component(name: &str, label: &str) -> Result<(), BackendError> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0']) {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {label} `{name}`"
        )));
    }
    Ok(())
}

/// Rejects any symlink path components strictly below `root` along `target`.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn verify_no_symlink_under_root(
    root: &std::path::Path,
    target: &std::path::Path,
) -> Result<(), BackendError> {
    let Ok(rel) = target.strip_prefix(root) else {
        return Ok(());
    };
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(BackendError::UnsupportedOp(format!(
                "refusing symlinked path component `{}`",
                cur.display()
            )));
        }
    }
    Ok(())
}

/// Returns `Ok(canonical)` when `dir` exists as a non-symlink directory.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn canonical_non_symlink_dir(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let meta = std::fs::symlink_metadata(dir).ok()?;
    // `symlink_metadata` uses `lstat`, so `is_dir()` is false for symlinks.
    meta.is_dir()
        .then(|| std::fs::canonicalize(dir).ok())
        .flatten()
}

/// Normalizes a user-supplied target path, rejecting parent traversal (`..`) and resolving relative paths.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn normalize_user_local_target(
    target: &std::path::Path,
) -> Result<std::path::PathBuf, BackendError> {
    if target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing parent traversal in `{}`",
            target.display()
        )));
    }
    if target.is_absolute() {
        return Ok(target.to_path_buf());
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(target))
        .map_err(|e| BackendError::Io(format!("failed resolving cwd `{}`: {e}", target.display())))
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn matches_non_symlink_root(
    path: &std::path::Path,
    canon: &std::path::Path,
    pair: &(Option<std::path::PathBuf>, std::path::PathBuf),
) -> Result<bool, BackendError> {
    let (raw_root, canon_root) = pair;
    if canon == canon_root || !canon.starts_with(canon_root) {
        return Ok(false);
    }
    verify_no_symlink_under_root(canon_root, canon)?;
    if let Some(raw_r) = raw_root.as_deref().filter(|r| path.starts_with(r)) {
        verify_no_symlink_under_root(raw_r, path)?;
    }
    Ok(true)
}

/// Canonicalizes `path` and verifies it sits strictly inside one of `roots` with no symlinked components.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn verify_path_strictly_inside_roots(
    path: &std::path::Path,
    roots: &[(Option<std::path::PathBuf>, std::path::PathBuf)],
    deny_msg: &str,
) -> Result<std::path::PathBuf, BackendError> {
    let canon = std::fs::canonicalize(path).map_err(|e| {
        BackendError::Io(format!("failed canonicalizing `{}`: {e}", path.display()))
    })?;
    for pair in roots {
        if matches_non_symlink_root(path, &canon, pair)? {
            return Ok(canon);
        }
    }
    Err(BackendError::UnsupportedOp(format!(
        "{deny_msg} `{}`",
        path.display()
    )))
}

/// Strips credentials, query strings, and fragments from `HTTP`/`HTTPS` `URI`s before storing metadata.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn metadata_uri(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_owned();
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return uri.to_owned();
    }
    // Keep the download location without persisting credentials or signed query parameters.
    let public = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = public.split_at(public.find('/').unwrap_or(public.len()));
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

/// Validates that `hex` is a 64-character hexadecimal `SHA256` digest string.
pub(crate) fn validate_sha256_hex(hex: &str) -> Result<(), BackendError> {
    let trimmed = hex.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(BackendError::UnsupportedOp(format!(
        "invalid SHA256 checksum `{hex}` (expected 64 hex characters)"
    )))
}

/// Computes the lowercase `SHA256` hex digest for `file_path` using `sha256sum`.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn compute_sha256(
    runner: &dyn crate::adapter::CommandRunner,
    file_path: &std::path::Path,
) -> Result<String, BackendError> {
    let path = file_path.to_str().ok_or_else(|| {
        BackendError::UnsupportedOp("cannot verify SHA256 of a non-UTF-8 path".to_owned())
    })?;
    let out = crate::adapter::run_checked(
        runner,
        "sha256sum",
        &["--".to_owned(), path.to_owned()],
        false,
    )?;
    let digest = out
        .stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| BackendError::Io("unexpected empty sha256sum output".to_owned()))?
        .trim_start_matches('\\');
    validate_sha256_hex(digest)?;
    Ok(digest.to_ascii_lowercase())
}

#[cfg(all(unix, any(feature = "provider-appimage", feature = "provider-tarball")))]
fn ensure_single_hardlink(
    path: &std::path::Path,
    meta: &std::fs::Metadata,
) -> Result<(), BackendError> {
    if std::os::unix::fs::MetadataExt::nlink(meta) != 1 {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing hardlinked file `{}`",
            path.display()
        )));
    }
    Ok(())
}

/// Returns `Ok(true)` if `path` is a single-link regular file, `Ok(false)` if absent, or rejects symbolic and hard links.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn regular_file_exists(path: &std::path::Path) -> Result<bool, BackendError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            #[cfg(unix)]
            ensure_single_hardlink(path, &meta)?;
            Ok(true)
        }
        Ok(_) => Err(BackendError::UnsupportedOp(format!(
            "refusing symlink or non-regular file `{}`",
            path.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BackendError::Io(format!(
            "failed inspecting {}: {err}",
            path.display()
        ))),
    }
}

/// Copies a regular file without following symbolic links and returns its original Unix mode.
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
    regular_file_exists(dest)?;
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

/// Creates a fresh backup directory for journal row `id`, rolling back the row on error.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn reserve_backup_dir(
    store: &crate::state::StateStore,
    scope: crate::state::StateScope,
    source: &str,
    id: i64,
) -> Result<std::path::PathBuf, BackendError> {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    // A restored database can reuse an ID. Only clean up a directory we created.
    let reserve = || {
        let dir = store.checked_backup_dir(scope, source, id, None)?;
        crate::state::create_dir_all_for_scope(&store.backup_root(scope, source), scope)?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&dir).map_err(|e| {
            BackendError::Io(format!(
                "failed creating new backup directory {}: {e}",
                dir.display()
            ))
        })?;
        // Keep system backups accessible (`0o755`) for unprivileged rollback plans under umask 0077.
        #[cfg(unix)]
        if scope == crate::state::StateScope::System {
            let res = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)); // NOSONAR
            if let Err(e) = res {
                let _ = fs::remove_dir(&dir);
                return Err(BackendError::Io(format!(
                    "failed setting permissions on {}: {e}",
                    dir.display()
                )));
            }
        }
        Ok(dir)
    };
    reserve().inspect_err(|_| {
        let _ = store.mark_journal_rolled_back(scope, id);
    })
}

/// Verifies and returns the non-symlink backup directory recorded on journal `entry`.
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
    let path =
        store.checked_backup_dir(scope, source, entry.id, Some(std::path::Path::new(raw_dir)))?;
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

#[cfg(any(
    feature = "provider-flatpak",
    feature = "provider-appimage",
    feature = "provider-tarball",
    feature = "provider-cargo-binstall"
))]
/// Rejects user data/cache cleanup when running as root or under `pkexec`.
pub(crate) fn ensure_unprivileged_for_data_cleanup() -> Result<(), BackendError> {
    let has_pkexec_uid = std::env::var_os("PKEXEC_UID").is_some_and(|v| !v.is_empty());
    if crate::adapter::is_effective_root() || has_pkexec_uid {
        return Err(BackendError::UnsupportedOp(
            "refusing user data/cache deletion while running as root or under pkexec".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UserXdgDirs {
    pub data_home: Option<std::path::PathBuf>,
    pub cache_home: Option<std::path::PathBuf>,
}

/// Parses `raw` as an absolute, non-root directory path without `..` segments.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn is_clean_absolute_dir_var(raw: std::ffi::OsString) -> Option<std::path::PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = std::path::PathBuf::from(raw);
    if !path.is_absolute()
        || path == std::path::Path::new("/")
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(path)
}

/// Resolves the invoking unprivileged user's `XDG` data and cache base directories.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn resolve_user_xdg_dirs() -> UserXdgDirs {
    if ensure_unprivileged_for_data_cleanup().is_err() {
        return UserXdgDirs::default();
    }
    let home = std::env::var_os("HOME").and_then(is_clean_absolute_dir_var);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .and_then(is_clean_absolute_dir_var)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    let cache_home = std::env::var_os("XDG_CACHE_HOME")
        .and_then(is_clean_absolute_dir_var)
        .or_else(|| home.as_ref().map(|h| h.join(".cache")));
    UserXdgDirs {
        data_home,
        cache_home,
    }
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
const PROTECTED_XDG_DIRS: &[&str] = &[
    "rpmx",
    "applications",
    "icons",
    "flatpak",
    "mime",
    "pixmaps",
    "desktop-directories",
    "trash",
    "gvfs-metadata",
    "keyrings",
    "dbus-1",
    "fonts",
    "themes",
    "sounds",
    "wayland",
    "xorg",
    "fontconfig",
    "mesa_shader_cache",
    "shader_cache",
    "thumbnails",
    "cargo",
    "rustup",
    "git",
    "pip",
    "systemd",
    "pulse",
    "pipewire",
    "gnupg",
    "ssh",
    "pki",
    "ca-certificates",
    "mozilla",
    "chromium",
    "google-chrome",
];

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
const GENERIC_XDG_APP_NAMES: &[&str] = &[
    "app",
    "bin",
    "cli",
    "client",
    "config",
    "data",
    "cache",
    "desktop",
    "doc",
    "docs",
    "documents",
    "download",
    "downloads",
    "files",
    "gui",
    "home",
    "lib",
    "lib64",
    "linux",
    "local",
    "music",
    "opt",
    "pictures",
    "pkg",
    "projects",
    "public",
    "release",
    "releases",
    "root",
    "server",
    "share",
    "src",
    "state",
    "sys",
    "system",
    "temp",
    "templates",
    "tmp",
    "tool",
    "tools",
    "user",
    "usr",
    "var",
    "videos",
    "web",
];

/// Returns `true` when `name` is a safe, non-generic `XDG` application directory name.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn is_safe_xdg_app_dir_name(name: &str) -> bool {
    if name.len() < 2
        || name.starts_with(['-', '.'])
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    if safe_single_component(name, "XDG app directory").is_err() {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    !PROTECTED_XDG_DIRS.contains(&lower.as_str())
        && !GENERIC_XDG_APP_NAMES.contains(&lower.as_str())
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn is_version_suffix_token(head: &str, tail: &str) -> bool {
    let ver = tail.strip_prefix(['v', 'V']).unwrap_or(tail);
    if head.is_empty() || ver.is_empty() || !ver.as_bytes()[0].is_ascii_digit() {
        return false;
    }
    ver.contains('.')
        && ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+'))
}

/// Strips trailing platform target and version suffixes from a package or archive stem.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn strip_version_and_arch_suffix(raw: &str) -> &str {
    const PLATFORM_TOKENS: &[&str] = &[
        "-unknown-linux-gnu",
        "-unknown-linux-musl",
        "-pc-linux-gnu",
        "-linux-gnu",
        "-linux-musl",
        "-linux",
        "-gnu",
        "-musl",
        "-x86_64",
        "-amd64",
        "-aarch64",
        "-arm64",
        "-i686",
        "-riscv64",
        "-ppc64le",
        "-s390x",
    ];
    let mut cur = raw.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        if let Some(tok) = PLATFORM_TOKENS.iter().find(|t| lower.ends_with(*t)) {
            cur = &cur[..cur.len() - tok.len()];
            continue;
        }
        if let Some((head, tail)) = cur.rsplit_once('-')
            && is_version_suffix_token(head, tail)
        {
            cur = head;
            continue;
        }
        break;
    }
    cur
}

/// Derives safe deduplicated `XDG` directory candidate names from a package or repo identifier.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn xdg_candidates_for_name(raw: &str, is_github_repo: bool) -> Vec<String> {
    let base = if is_github_repo {
        let Some((_owner, repo)) = raw.split_once('/') else {
            return Vec::new();
        };
        repo
    } else {
        raw
    };
    let stripped = strip_version_and_arch_suffix(base);
    let base_lower = base.to_ascii_lowercase();
    let stripped_lower = stripped.to_ascii_lowercase();
    let mut out = Vec::new();
    for cand in [base, stripped, base_lower.as_str(), stripped_lower.as_str()] {
        if is_safe_xdg_app_dir_name(cand) && !out.iter().any(|existing| existing == cand) {
            out.push(cand.to_owned());
        }
    }
    out
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
const FORBIDDEN_XDG_BASES: &[&str] = &[
    "/",
    "/home",
    "/var/home",
    "/root",
    "/tmp",
    "/var",
    "/var/tmp",
    "/usr",
    "/usr/local",
    "/var/usrlocal",
    "/etc",
    "/opt",
    "/run",
    "/srv",
];

/// Expands a leading `~/` prefix using `$HOME` when present and non-empty.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(super) fn expand_tilde_path(raw: &str) -> std::path::PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    std::path::PathBuf::from(raw)
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn is_forbidden_xdg_dir(check: &std::path::Path, canon_tmp: Option<&std::path::Path>) -> bool {
    check.parent().is_none()
        || FORBIDDEN_XDG_BASES
            .iter()
            .any(|f| check == std::path::Path::new(f))
        || canon_tmp == Some(check)
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn check_xdg_base_candidate(
    base_dir: &std::path::Path,
    check: &std::path::Path,
    canon_tmp: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
    canon_home: Option<&std::path::Path>,
) -> Result<(), BackendError> {
    if is_forbidden_xdg_dir(check, canon_tmp) {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing root or shared system directory as XDG base `{}`",
            base_dir.display()
        )));
    }
    if home == Some(check) || canon_home == Some(check) {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing `$HOME` root as XDG base directory `{}`",
            base_dir.display()
        )));
    }
    Ok(())
}

/// Rejects relative, root, system, temp, or `$HOME` paths as `XDG` cleanup base directories.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn validate_xdg_base_root(
    base_dir: &std::path::Path,
    canon_base: Option<&std::path::Path>,
) -> Result<(), BackendError> {
    if !base_dir.is_absolute()
        || base_dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing relative or parent-traversal XDG directory `{}`",
            base_dir.display()
        )));
    }
    let home = std::env::var_os("HOME").and_then(is_clean_absolute_dir_var);
    let canon_home = home.as_deref().and_then(|h| std::fs::canonicalize(h).ok());
    let canon_tmp = std::fs::canonicalize(std::env::temp_dir()).ok();

    for check in [Some(base_dir), canon_base].into_iter().flatten() {
        check_xdg_base_candidate(
            base_dir,
            check,
            canon_tmp.as_deref(),
            home.as_deref(),
            canon_home.as_deref(),
        )?;
    }
    Ok(())
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn resolve_verified_xdg_base_canon(
    base_dir: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, BackendError> {
    validate_xdg_base_root(base_dir, None)?;
    let base_meta = match std::fs::symlink_metadata(base_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BackendError::Io(format!(
                "failed inspecting XDG base `{}`: {err}",
                base_dir.display()
            )));
        }
    };
    if !base_meta.file_type().is_dir() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlinked or non-directory XDG base `{}`",
            base_dir.display()
        )));
    }
    let canon_base = std::fs::canonicalize(base_dir).map_err(|err| {
        BackendError::Io(format!(
            "failed canonicalizing XDG base `{}`: {err}",
            base_dir.display()
        ))
    })?;
    validate_xdg_base_root(base_dir, Some(&canon_base))?;
    Ok(Some(canon_base))
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn resolve_verified_xdg_child_target(
    base_dir: &std::path::Path,
    canon_base: &std::path::Path,
    cand: &str,
) -> Result<Option<std::path::PathBuf>, BackendError> {
    let target = base_dir.join(cand);
    if target.parent() != Some(base_dir) {
        return Err(BackendError::UnsupportedOp(format!(
            "XDG target `{}` escapes `{}`",
            target.display(),
            base_dir.display()
        )));
    }
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BackendError::Io(format!(
                "failed inspecting XDG target `{}`: {err}",
                target.display()
            )));
        }
    };
    if !meta.file_type().is_dir() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlinked or non-directory XDG path `{}`",
            target.display()
        )));
    }
    let canon_target = std::fs::canonicalize(&target).map_err(|err| {
        BackendError::Io(format!(
            "failed canonicalizing XDG target `{}`: {err}",
            target.display()
        ))
    })?;
    if canon_target.parent() != Some(canon_base) {
        return Err(BackendError::UnsupportedOp(format!(
            "XDG target `{}` escapes `{}`",
            canon_target.display(),
            canon_base.display()
        )));
    }
    Ok(Some(target))
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn collect_verified_targets_under_base(
    base_dir: &std::path::Path,
    candidates: &[String],
    targets: &mut Vec<std::path::PathBuf>,
) -> Result<(), BackendError> {
    let Some(canon_base) = resolve_verified_xdg_base_canon(base_dir)? else {
        return Ok(());
    };
    for cand in candidates {
        if !is_safe_xdg_app_dir_name(cand) {
            continue;
        }
        if let Some(target) = resolve_verified_xdg_child_target(base_dir, &canon_base, cand)? {
            targets.push(target);
        }
    }
    Ok(())
}

/// Collects verified non-symlink `XDG` data/cache directories matching `candidates`.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn collect_verified_xdg_targets(
    xdg_dirs: &UserXdgDirs,
    candidates: &[String],
) -> Result<Vec<std::path::PathBuf>, BackendError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut targets = Vec::new();
    for base_dir in [&xdg_dirs.data_home, &xdg_dirs.cache_home]
        .into_iter()
        .flatten()
    {
        collect_verified_targets_under_base(base_dir, candidates, &mut targets)?;
    }
    Ok(targets)
}

/// Validates candidate `XDG` cleanup directories without deleting anything.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn preflight_user_xdg_dirs(
    xdg_dirs: &UserXdgDirs,
    candidates: &[String],
) -> Result<(), BackendError> {
    let _ = collect_verified_xdg_targets(xdg_dirs, candidates)?;
    Ok(())
}

/// Removes verified candidate `XDG` data/cache directories and returns the count removed.
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
pub(crate) fn cleanup_user_xdg_dirs(
    xdg_dirs: &UserXdgDirs,
    candidates: &[String],
) -> Result<usize, BackendError> {
    let targets = collect_verified_xdg_targets(xdg_dirs, candidates)?;
    for target in &targets {
        std::fs::remove_dir_all(target).map_err(|err| {
            BackendError::Io(format!(
                "failed removing XDG directory `{}`: {err}",
                target.display()
            ))
        })?;
    }
    Ok(targets.len())
}

#[cfg(all(
    test,
    any(
        feature = "provider-appimage",
        feature = "provider-tarball",
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-flatpak"
    )
))]
pub(super) struct ScriptedRunner {
    replies: std::sync::Mutex<
        std::collections::VecDeque<Result<crate::adapter::CommandOutput, BackendError>>,
    >,
}

#[cfg(all(
    test,
    any(
        feature = "provider-appimage",
        feature = "provider-tarball",
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-flatpak"
    )
))]
impl ScriptedRunner {
    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    pub(super) fn from_outputs(
        items: Vec<Result<crate::adapter::CommandOutput, BackendError>>,
    ) -> Self {
        Self {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from(items)),
        }
    }

    #[cfg(any(
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-flatpak"
    ))]
    pub(super) fn from_ok(stdouts: &[&str]) -> Self {
        let replies = stdouts
            .iter()
            .map(|stdout| {
                Ok(crate::adapter::CommandOutput {
                    exit_code: 0,
                    stdout: (*stdout).to_owned(),
                    stderr: String::new(),
                })
            })
            .collect();
        Self {
            replies: std::sync::Mutex::new(replies),
        }
    }
}

#[cfg(all(
    test,
    any(
        feature = "provider-appimage",
        feature = "provider-tarball",
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-flatpak"
    )
))]
impl crate::adapter::CommandRunner for ScriptedRunner {
    fn run(
        &self,
        _req: &crate::adapter::CommandRequest,
    ) -> Result<crate::adapter::CommandOutput, BackendError> {
        self.replies
            .lock()
            .expect("lock scripted runner")
            .pop_front()
            .unwrap_or_else(|| {
                Err(BackendError::Io(
                    "no scripted command response left".to_owned(),
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-cargo-binstall",
        feature = "provider-github-releases",
        feature = "provider-homebrew"
    ))]
    #[test]
    fn encode_query_component_encodes_spaces_slashes_and_pluses() {
        assert_eq!(
            encode_query_component("hello world/c++"),
            "hello%20world%2Fc%2B%2B"
        );
    }

    #[test]
    fn sha256_validation_handles_case_and_length_edge_cases() {
        assert!(validate_sha256_hex(&"A".repeat(64)).is_ok());
        assert!(validate_sha256_hex("short").is_err());
        assert!(validate_sha256_hex(&format!("{}z", "a".repeat(63))).is_err());
    }

    #[cfg(any(
        feature = "provider-flatpak",
        feature = "provider-appimage",
        feature = "provider-tarball"
    ))]
    #[test]
    fn parse_rollback_id_validates_positive_integers() {
        assert_eq!(parse_rollback_id(None, "tarball").unwrap(), None);
        assert_eq!(
            parse_rollback_id(Some(" 42 "), "tarball").unwrap(),
            Some(42)
        );
        assert!(parse_rollback_id(Some("0"), "tarball").is_err());
        assert!(parse_rollback_id(Some("-5"), "tarball").is_err());
        assert!(parse_rollback_id(Some("abc"), "tarball").is_err());
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    fn srcmod_scratch_dir(tag: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("workspace root")
            .join("target/rpmx-test-tmp")
            .join(format!("rpmx-{tag}-{}", std::process::id()))
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    fn with_srcmod_dir(tag: &str, f: impl FnOnce(&std::path::Path, &std::path::Path)) {
        let dir = srcmod_scratch_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        let src = dir.join("src.bin");
        std::fs::write(&src, b"data").expect("write");
        f(&dir, &src);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    #[test]
    fn metadata_uri_file_checks_and_sha256_helpers_cover_error_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        assert_eq!(metadata_uri("/tmp/local.tar.gz"), "/tmp/local.tar.gz");
        assert_eq!(
            metadata_uri("ftp://example.com/a.tar"),
            "ftp://example.com/a.tar"
        );
        assert_eq!(
            metadata_uri("HTTPS://user:pass@example.com/a/b?sig=1#top"),
            "HTTPS://example.com/a/b"
        );

        let non_utf8 = std::path::PathBuf::from(OsStr::from_bytes(b"/tmp/\xff"));
        let empty_runner = ScriptedRunner::from_outputs(vec![Ok(crate::adapter::CommandOutput {
            exit_code: 0,
            stdout: "   \n".to_owned(),
            stderr: String::new(),
        })]);
        assert!(compute_sha256(&empty_runner, &non_utf8).is_err());
        assert!(compute_sha256(&empty_runner, std::path::Path::new("/tmp/ok")).is_err());

        with_srcmod_dir("srcmod-ut", |dir, src| {
            assert!(!regular_file_exists(&dir.join("missing")).expect("missing ok"));
            assert!(regular_file_exists(dir).is_err());
            let dest = dir.join("sub").join("dest.bin");
            let orig_mode = copy_regular_file_no_symlinks(src, &dest, Some(0o600)).expect("copy");
            assert!(orig_mode > 0);
            assert_eq!(std::fs::read(&dest).expect("read dest"), b"data");
            assert!(copy_regular_file_no_symlinks(dir, &dir.join("x"), None).is_err());
        });
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    #[test]
    fn xdg_preflight_cleanup_and_notdir_checks_cover_error_paths() {
        with_srcmod_dir("srcmod-xdg", |dir, src| {
            let xdg = UserXdgDirs {
                data_home: Some(dir.to_path_buf()),
                cache_home: None,
            };
            std::fs::create_dir_all(dir.join("keep")).expect("mkdir keep");
            assert!(preflight_user_xdg_dirs(&xdg, &[]).is_ok());
            assert!(preflight_user_xdg_dirs(&xdg, &["keep".to_owned()]).is_ok());
            assert_eq!(
                cleanup_user_xdg_dirs(&xdg, &["keep".to_owned()]).expect("cleanup"),
                1
            );
            assert!(!dir.join("keep").exists());
            assert!(matches!(
                preflight_user_xdg_dirs(
                    &UserXdgDirs {
                        data_home: Some(src.to_path_buf()),
                        cache_home: None,
                    },
                    &["keep".to_owned()],
                ),
                Err(BackendError::UnsupportedOp(_))
            ));
            #[cfg(unix)]
            {
                let sym_target = dir.join("sym-keep");
                std::os::unix::fs::symlink(dir.join("sub"), &sym_target).expect("symlink");
                assert!(matches!(
                    preflight_user_xdg_dirs(&xdg, &["sym-keep".to_owned()]),
                    Err(BackendError::UnsupportedOp(_))
                ));
            }
        });
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    #[test]
    fn xdg_targets_under_regular_file_returns_io_error() {
        with_srcmod_dir("srcmod-notdir", |dir, src| {
            let mut out_targets = Vec::new();
            assert!(matches!(
                collect_verified_targets_under_base(
                    &src.join("child"),
                    &["app".to_owned()],
                    &mut out_targets
                ),
                Err(BackendError::Io(_))
            ));
            assert!(matches!(
                collect_verified_targets_under_base(dir, &["a".repeat(300)], &mut out_targets),
                Err(BackendError::Io(_))
            ));
        });
    }

    #[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
    #[test]
    fn safe_component_xdg_dir_and_version_suffix_cover_boundaries() {
        assert!(safe_single_component("", "item").is_err());
        assert!(safe_single_component(".", "item").is_err());
        assert!(safe_single_component("..", "item").is_err());
        assert!(safe_single_component("a/b", "item").is_err());
        assert!(safe_single_component("a\\b", "item").is_err());
        assert!(safe_single_component("a\0b", "item").is_err());
        assert!(safe_single_component("valid_item-1", "item").is_ok());

        assert!(!is_safe_xdg_app_dir_name(""));
        assert!(!is_safe_xdg_app_dir_name("a"));
        assert!(is_safe_xdg_app_dir_name("ab"));
        assert!(!is_safe_xdg_app_dir_name("-app"));
        assert!(!is_safe_xdg_app_dir_name(".app"));
        assert!(!is_safe_xdg_app_dir_name("my app"));
        assert!(!is_safe_xdg_app_dir_name("my\x1bapp"));
        assert!(!is_safe_xdg_app_dir_name("config"));

        assert!(!is_version_suffix_token("", "1.2.3"));
        assert!(!is_version_suffix_token("app", ""));
        assert!(!is_version_suffix_token("app", "v"));
        assert!(!is_version_suffix_token("app", "a1.2"));
        assert!(!is_version_suffix_token("app", "123"));
        assert!(!is_version_suffix_token("app", "1.2-rc1"));
        assert!(is_version_suffix_token("app", "v1.2+git"));
        assert!(is_version_suffix_token("app", "V2.0.1"));
    }

    #[cfg(all(unix, any(feature = "provider-appimage", feature = "provider-tarball")))]
    #[test]
    fn verify_path_rejects_symlink_component_pointing_back_into_same_root() {
        with_srcmod_dir("srcmod-self-sym", |dir, src| {
            let real_sub = dir.join("real");
            let real_file = real_sub.join("app.bin");
            let sym_sub = dir.join("sym");
            std::fs::create_dir_all(&real_sub).expect("mkdir real");
            std::fs::write(&real_file, b"ok").expect("write real");
            std::os::unix::fs::symlink(&real_sub, &sym_sub).expect("symlink sub");
            let _ = src;
            let canon_root = canonical_non_symlink_dir(dir).expect("canon dir");
            assert_eq!(canonical_non_symlink_dir(&sym_sub), None);
            let roots = [(Some(dir.to_path_buf()), canon_root)];
            assert!(verify_path_strictly_inside_roots(&real_file, &roots, "outside").is_ok());
            assert!(matches!(
                verify_path_strictly_inside_roots(&sym_sub.join("app.bin"), &roots, "outside"),
                Err(BackendError::UnsupportedOp(_))
            ));
        });
    }

    #[cfg(all(unix, any(feature = "provider-appimage", feature = "provider-tarball")))]
    #[test]
    fn check_xdg_base_candidate_rejects_symlink_home_and_canonical_home() {
        with_srcmod_dir("srcmod-xdg-symhome", |dir, _| {
            let real_home = dir.join("real-home");
            let sym_home = dir.join("sym-home");
            std::fs::create_dir_all(&real_home).expect("mkdir real home");
            std::os::unix::fs::symlink(&real_home, &sym_home).expect("symlink home");
            assert!(
                check_xdg_base_candidate(
                    &sym_home,
                    &sym_home,
                    None,
                    Some(&sym_home),
                    Some(&real_home),
                )
                .is_err()
            );
            assert!(
                check_xdg_base_candidate(
                    &real_home,
                    &real_home,
                    None,
                    Some(&sym_home),
                    Some(&real_home),
                )
                .is_err()
            );
            assert!(
                check_xdg_base_candidate(dir, dir, None, Some(&sym_home), Some(&real_home),)
                    .is_ok()
            );
        });
    }
}
