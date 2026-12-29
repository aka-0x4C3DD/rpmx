//! Explicit user-scoped adoption of existing local binaries and external `AppImage`s.

#[cfg(feature = "provider-tarball")]
use std::collections::HashSet;
use std::env;
#[cfg(feature = "provider-tarball")]
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapter::{ActionOutcome, BackendError, CommandRunner};
#[cfg(feature = "provider-tarball")]
use crate::events::{PlannedChange, unix_now_secs};
#[cfg(feature = "provider-appimage")]
use crate::source::appimage::{AppImagePaths, AppImageProvider, resolve_appimage_paths};
#[cfg(feature = "provider-github-releases")]
use crate::source::github_releases::normalize_github_repo;
#[cfg(feature = "provider-tarball")]
use crate::source::tarball::resolve_tarball_paths;
#[cfg(feature = "provider-tarball")]
use crate::source::{
    canonical_non_symlink_dir, compute_sha256, normalize_user_local_target, regular_file_exists,
    safe_single_component, verify_path_strictly_inside_roots,
};
use crate::source::{ensure_unprivileged_for_data_cleanup, is_clean_absolute_dir_var};
#[cfg(feature = "provider-tarball")]
use crate::state::{InstalledFileEntry, InstalledTarball, StateScope, StateStore};
use crate::state::{StatePaths, resolve_state_paths};

/// Resolved directories and state DB paths for user-scoped binary and `AppImage` adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptPaths {
    /// Invoking user's `$HOME` directory (`target` must reside strictly inside it).
    pub home_dir: Option<PathBuf>,
    /// User tarball installation prefix (`~/.local`).
    pub user_prefix: PathBuf,
    /// Managed `AppImage` storage directory.
    pub appimages_dir: PathBuf,
    /// User `.desktop` applications directory.
    pub applications_dir: PathBuf,
    /// Split `SQLite` state database paths.
    pub state: StatePaths,
    /// Optional extra external directories permitted for `AppImage` adoption.
    pub external_appimage_dirs: Vec<PathBuf>,
}

impl AdoptPaths {
    /// Resolves adoption paths from environment variables and user XDG defaults.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with(|k| env::var_os(k))
    }

    fn from_env_with(get_var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        let home_dir = get_var("HOME").and_then(is_clean_absolute_dir_var);
        let state = resolve_state_paths();
        let user_prefix = resolve_default_user_prefix(home_dir.as_deref());
        let (appimages_dir, applications_dir) = resolve_default_appimage_dirs(home_dir.as_deref());
        Self {
            home_dir,
            user_prefix,
            appimages_dir,
            applications_dir,
            state,
            external_appimage_dirs: resolve_default_external_appimage_dirs_with(get_var),
        }
    }
}

fn resolve_default_external_appimage_dirs_with(
    get_var: impl FnOnce(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    #[cfg(feature = "provider-appimage")]
    {
        crate::source::appimage_external::parse_external_appimage_dirs_with(get_var)
            .unwrap_or_default()
    }
    #[cfg(not(feature = "provider-appimage"))]
    {
        let _ = get_var;
        Vec::new()
    }
}

fn resolve_default_user_prefix(home_dir: Option<&Path>) -> PathBuf {
    #[cfg(feature = "provider-tarball")]
    {
        let _ = home_dir;
        resolve_tarball_paths(StateScope::User).prefix
    }
    #[cfg(not(feature = "provider-tarball"))]
    {
        home_dir.map_or_else(|| PathBuf::from("/.local"), |h| h.join(".local"))
    }
}

fn resolve_default_appimage_dirs(home_dir: Option<&Path>) -> (PathBuf, PathBuf) {
    #[cfg(feature = "provider-appimage")]
    {
        let _ = home_dir;
        let ai = resolve_appimage_paths();
        (ai.appimages_dir, ai.applications_dir)
    }
    #[cfg(not(feature = "provider-appimage"))]
    {
        let data = env::var_os("XDG_DATA_HOME")
            .and_then(is_clean_absolute_dir_var)
            .or_else(|| home_dir.map(|h| h.join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("/.local/share"));
        (data.join("rpmx/appimages"), data.join("applications"))
    }
}

struct AdoptRequest<'a> {
    paths: &'a AdoptPaths,
    target: &'a Path,
    name_override: Option<&'a str>,
    github_repo: Option<&'a str>,
    dry_run: bool,
}

/// Plans adopting an existing user-owned binary or `.AppImage` without modifying files or `state.db`.
///
/// # Errors
/// Returns [`BackendError`] when running as root/`pkexec`, when `target` is absent, symlinked,
/// outside `$HOME`, invalid, or collides with an already-managed package.
pub fn plan_adopt_target(
    target: &Path,
    name_override: Option<&str>,
    github_repo: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    let paths = AdoptPaths::from_env();
    plan_adopt_target_with_paths(&paths, target, name_override, github_repo, runner)
}

/// Adopts an existing user-owned binary or `.AppImage` into user `state.db` without moving it.
///
/// # Errors
/// Returns [`BackendError`] when running as root/`pkexec`, when validation fails, or when
/// writing `state.db` fails.
pub fn apply_adopt_target(
    target: &Path,
    name_override: Option<&str>,
    github_repo: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    let paths = AdoptPaths::from_env();
    apply_adopt_target_with_paths(&paths, target, name_override, github_repo, runner)
}

/// Plans adopting `target` using explicit [`AdoptPaths`] (ideal for deterministic tests).
///
/// # Errors
/// Returns [`BackendError`] when running privileged or when validation fails.
pub fn plan_adopt_target_with_paths(
    paths: &AdoptPaths,
    target: &Path,
    name_override: Option<&str>,
    github_repo: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    let req = AdoptRequest {
        paths,
        target,
        name_override,
        github_repo,
        dry_run: true,
    };
    adopt_target_inner(&req, runner)
}

/// Adopts `target` using explicit [`AdoptPaths`] (ideal for deterministic tests).
///
/// # Errors
/// Returns [`BackendError`] when running privileged, validation fails, or `state.db` write fails.
pub fn apply_adopt_target_with_paths(
    paths: &AdoptPaths,
    target: &Path,
    name_override: Option<&str>,
    github_repo: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    let req = AdoptRequest {
        paths,
        target,
        name_override,
        github_repo,
        dry_run: false,
    };
    adopt_target_inner(&req, runner)
}

fn adopt_target_inner(
    req: &AdoptRequest<'_>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    ensure_unprivileged_for_data_cleanup()?;
    if req
        .target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("appimage"))
    {
        return adopt_appimage_branch(req, runner);
    }
    adopt_binary_branch(req, runner)
}

fn adopt_appimage_branch(
    req: &AdoptRequest<'_>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    if req.github_repo.is_some() {
        return Err(BackendError::UnsupportedOp(
            "`--github` is only supported for standalone binaries".to_owned(),
        ));
    }
    #[cfg(feature = "provider-appimage")]
    {
        let ai_paths = AppImagePaths {
            appimages_dir: req.paths.appimages_dir.clone(),
            applications_dir: req.paths.applications_dir.clone(),
            state: req.paths.state.clone(),
        };
        let mut provider = AppImageProvider::with_paths(ai_paths, false, runner);
        if let Some(ref home) = req.paths.home_dir {
            provider = provider.with_home_dir(home.clone());
        }
        if !req.paths.external_appimage_dirs.is_empty() {
            provider = provider.with_external_dirs(req.paths.external_appimage_dirs.clone());
        }
        provider.adopt_external_appimage(req.target, req.name_override, req.dry_run)
    }
    #[cfg(not(feature = "provider-appimage"))]
    {
        let _ = (req, runner);
        Err(BackendError::UnsupportedOp(
            "`appimage` provider feature is disabled".to_owned(),
        ))
    }
}

fn adopt_binary_branch(
    req: &AdoptRequest<'_>,
    runner: &dyn CommandRunner,
) -> Result<ActionOutcome, BackendError> {
    #[cfg(feature = "provider-tarball")]
    {
        let (abs_target, canon_target) =
            validate_adopt_binary_path(req.target, req.paths.home_dir.as_deref())?;
        let (source, manifest_name, uri) =
            resolve_binary_identity(&abs_target, req.name_override, req.github_repo)?;
        let store = StateStore::with_paths(
            req.paths.state.user_db.clone(),
            req.paths.state.system_db.clone(),
        );
        ensure_not_already_tracked(&store, &manifest_name, &abs_target, &canon_target)?;
        let sha = compute_sha256(runner, &abs_target)?;
        let prefix =
            resolve_binary_manifest_prefix(&abs_target, &canon_target, &req.paths.user_prefix);
        let row = build_adopted_tarball_row(source, &manifest_name, prefix, &sha, uri);
        let target_str = abs_target.to_string_lossy().into_owned();
        if !req.dry_run {
            persist_adopted_binary(&store, &row, &target_str, sha)?;
        }
        Ok(build_adopted_binary_outcome(
            source,
            manifest_name,
            &target_str,
            req.dry_run,
        ))
    }
    #[cfg(not(feature = "provider-tarball"))]
    {
        let _ = (req, runner);
        Err(BackendError::UnsupportedOp(
            "`tarball` provider feature is disabled".to_owned(),
        ))
    }
}

#[cfg(feature = "provider-tarball")]
fn build_adopted_tarball_row(
    source: &str,
    name: &str,
    prefix: String,
    sha: &str,
    uri: String,
) -> InstalledTarball {
    InstalledTarball {
        scope: StateScope::User,
        source: source.to_owned(),
        name: name.to_owned(),
        version: "adopted".to_owned(),
        prefix,
        sha256: Some(sha.to_owned()),
        uri: Some(uri),
        installed_at: unix_now_secs(),
    }
}

#[cfg(feature = "provider-tarball")]
fn persist_adopted_binary(
    store: &StateStore,
    row: &InstalledTarball,
    target_str: &str,
    sha: String,
) -> Result<(), BackendError> {
    let files = [InstalledFileEntry {
        path: target_str.to_owned(),
        sha256: sha,
    }];
    store.record_tarball(row, &files)?;
    let _ = store.record_history(
        StateScope::User,
        &row.source,
        row.installed_at,
        &format!("adopt {}", row.name),
        Some(target_str),
    );
    Ok(())
}

#[cfg(feature = "provider-tarball")]
fn build_adopted_binary_outcome(
    source: &str,
    manifest_name: String,
    target_str: &str,
    dry_run: bool,
) -> ActionOutcome {
    let verb = if dry_run { "Adopt" } else { "Adopted" };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary: format!("{verb} {source} binary {manifest_name} ({target_str})"),
        changes: vec![PlannedChange {
            action: "adopt".to_owned(),
            name: manifest_name,
            version: Some("adopted".to_owned()),
            source: source.to_owned(),
        }],
    }
}

#[cfg(feature = "provider-tarball")]
fn validate_adopt_binary_path(
    target: &Path,
    home_opt: Option<&Path>,
) -> Result<(PathBuf, PathBuf), BackendError> {
    let abs_target = normalize_user_local_target(target)?;
    if !regular_file_exists(&abs_target)? {
        return Err(BackendError::NotFound(abs_target.display().to_string()));
    }
    let home = home_opt.ok_or_else(|| {
        BackendError::UnsupportedOp("cannot resolve `$HOME` for adoption".to_owned())
    })?;
    let canon_home = canonical_non_symlink_dir(home).ok_or_else(|| {
        BackendError::UnsupportedOp(format!("refusing invalid `$HOME` `{}`", home.display()))
    })?;
    let roots = [(Some(home.to_path_buf()), canon_home)];
    let canon_target =
        verify_path_strictly_inside_roots(&abs_target, &roots, "refusing target outside `$HOME`")?;
    Ok((abs_target, canon_target))
}

#[cfg(feature = "provider-tarball")]
fn resolve_binary_identity(
    abs_target: &Path,
    name_override: Option<&str>,
    github_repo: Option<&str>,
) -> Result<(&'static str, String, String), BackendError> {
    if let Some(raw_repo) = github_repo {
        if name_override.is_some() {
            return Err(BackendError::UnsupportedOp(
                "`--name` cannot be combined with `--github`".to_owned(),
            ));
        }
        #[cfg(feature = "provider-github-releases")]
        {
            let repo = normalize_github_repo(raw_repo)?;
            return Ok((
                "github-releases",
                repo.clone(),
                format!("https://github.com/{repo}"),
            ));
        }
        #[cfg(not(feature = "provider-github-releases"))]
        {
            let _ = raw_repo;
            return Err(BackendError::UnsupportedOp(
                "`github-releases` provider feature is disabled".to_owned(),
            ));
        }
    }
    let name = match name_override {
        Some(raw) => sanitize_binary_name(raw)?,
        None => derive_binary_name_from_path(abs_target)?,
    };
    Ok(("tarball", name, abs_target.to_string_lossy().into_owned()))
}

#[cfg(feature = "provider-tarball")]
fn derive_binary_name_from_path(abs_target: &Path) -> Result<String, BackendError> {
    let fname = abs_target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "cannot derive package name from `{}`",
                abs_target.display()
            ))
        })?;
    let stem = match fname.rsplit_once('.') {
        Some((head, ext))
            if !head.is_empty() && !ext.is_empty() && !ext.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => fname,
    };
    sanitize_binary_name(stem)
}

#[cfg(feature = "provider-tarball")]
fn sanitize_binary_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    safe_single_component(trimmed, "adopted package name")?;
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "cannot derive valid package ID from `{raw}`"
        )));
    }
    Ok(cleaned)
}

#[cfg(feature = "provider-tarball")]
fn collect_tracked_user_paths(store: &StateStore) -> Result<HashSet<PathBuf>, BackendError> {
    let mut tracked = HashSet::new();
    for src in ["tarball", "github-releases", "appimage"] {
        for row in store.list_manifests_for_source(Some(StateScope::User), src)? {
            if let Some((_, files)) =
                store.find_manifest_for_source(StateScope::User, src, &row.name)?
            {
                for f in files {
                    let p = PathBuf::from(&f.path);
                    if let Ok(cp) = fs::canonicalize(&p) {
                        tracked.insert(cp);
                    }
                    tracked.insert(p);
                }
            }
        }
    }
    Ok(tracked)
}

#[cfg(feature = "provider-tarball")]
fn ensure_not_already_tracked(
    store: &StateStore,
    manifest_name: &str,
    abs_target: &Path,
    canon_target: &Path,
) -> Result<(), BackendError> {
    for src in ["tarball", "github-releases"] {
        if store
            .find_manifest_for_source(StateScope::User, src, manifest_name)?
            .is_some()
        {
            return Err(BackendError::UnsupportedOp(format!(
                "package `{manifest_name}` is already tracked under `{src}`"
            )));
        }
    }
    let tracked = collect_tracked_user_paths(store)?;
    if tracked.contains(canon_target) {
        return Err(BackendError::UnsupportedOp(format!(
            "binary `{}` is already tracked in user state",
            abs_target.display()
        )));
    }
    Ok(())
}

#[cfg(feature = "provider-tarball")]
fn resolve_binary_manifest_prefix(
    abs_target: &Path,
    canon_target: &Path,
    user_prefix: &Path,
) -> String {
    let under_raw = abs_target.starts_with(user_prefix);
    let under_canon = fs::canonicalize(user_prefix).is_ok_and(|cp| canon_target.starts_with(cp));
    if under_raw || under_canon {
        return user_prefix.to_string_lossy().into_owned();
    }
    abs_target
        .parent()
        .map_or_else(String::new, |p| p.to_string_lossy().into_owned())
}

#[cfg(all(test, unix, feature = "provider-tarball"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static ADOPT_UNIT_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn resolve_binary_manifest_prefix_matches_canonical_symlink_prefix() {
        let seq = ADOPT_UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("adopt-unit-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real_prefix = root.join("real-local");
        let bin_dir = real_prefix.join("bin");
        let sym_prefix = root.join("sym-local");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let abs_target = bin_dir.join("tool");
        std::fs::write(&abs_target, b"x").expect("write tool");
        std::os::unix::fs::symlink(&real_prefix, &sym_prefix).expect("symlink prefix");
        let canon_target = std::fs::canonicalize(&abs_target).expect("canon target");
        assert_eq!(
            resolve_binary_manifest_prefix(&abs_target, &canon_target, &sym_prefix),
            sym_prefix.to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_binary_identity_rejects_name_override_with_github() {
        let err = resolve_binary_identity(
            Path::new("/home/user/bin/tool"),
            Some("custom"),
            Some("owner/repo"),
        )
        .unwrap_err();
        assert!(matches!(err, BackendError::UnsupportedOp(_)));
    }

    #[cfg(feature = "provider-appimage")]
    #[test]
    fn adopt_paths_from_env_loads_external_appimage_dirs() {
        let ext = "/tmp/rpmx-adopt-ext-root";
        let paths = AdoptPaths::from_env_with(|k| match k {
            "RPMX_EXTERNAL_APPIMAGE_DIRS" => Some(std::ffi::OsString::from(ext)),
            _ => None,
        });
        assert_eq!(paths.external_appimage_dirs, vec![PathBuf::from(ext)]);
        assert_eq!(
            AdoptPaths::from_env_with(|_| None).external_appimage_dirs,
            Vec::<PathBuf>::new()
        );
    }
}
