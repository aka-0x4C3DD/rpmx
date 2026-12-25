//! Binary, `Cellar`, formula cache, and `API` path resolution for `Homebrew` on `Linux`.

use std::cmp::Ordering;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::state::{StatePaths, resolve_state_paths};

/// Default upstream `Homebrew` formulas `JSON` `API` base `URL`.
pub(super) const DEFAULT_HOMEBREW_API: &str = "https://formulae.brew.sh/api";
/// Maximum accepted payload size (`32 MiB`) for cached or fetched `formula.json` indices.
pub(super) const MAX_FORMULA_INDEX_BYTES: usize = 33_554_432;
/// Maximum cache freshness window (`1 hour`) in seconds for `formula.json`.
const FORMULA_CACHE_TTL_SECS: u64 = 3600;

/// Standard `Linuxbrew` installation prefixes across `Fedora`, `Fedora Atomic`, and `openSUSE`.
const LINUXBREW_PREFIXES: [&str; 2] = [
    "/home/linuxbrew/.linuxbrew",
    "/var/home/linuxbrew/.linuxbrew",
];

/// Resolved `Homebrew` binary, `Cellar` directory, and split `SQLite` state storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomebrewPaths {
    /// Executable program name or path used to invoke `brew`, when installed.
    pub brew_bin: Option<String>,
    /// Optional local `Homebrew` `Cellar` directory for fast offline inspection.
    pub cellar_dir: Option<PathBuf>,
    /// Optional user cache file storing the `formulae.brew.sh` formula index.
    pub formula_cache: Option<PathBuf>,
    /// Split user/system `SQLite` state database paths.
    pub state: StatePaths,
}

/// Returns `Some(value)` when `env_get(key)` resolves to a non-empty [`OsString`].
pub(super) fn non_empty_env(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    key: &str,
) -> Option<OsString> {
    env_get(key).filter(|v| !v.is_empty())
}

/// Returns `true` when `path` is a regular file with executable permissions (on `Unix`).
pub(super) fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|meta| (meta.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Searches `PATH` entries for an executable `brew` binary, returning its resolved path when found.
fn find_brew_in_path(path_var: &OsStr) -> Option<String> {
    env::split_paths(path_var)
        .map(|dir| dir.join("brew"))
        .find(|candidate| is_executable_file(candidate))
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

/// Returns `Some("<prefix>/bin/brew")` when that path points to an executable file.
fn executable_brew_in_prefix(prefix: &Path) -> Option<String> {
    let candidate = prefix.join("bin/brew");
    is_executable_file(&candidate).then(|| candidate.to_string_lossy().into_owned())
}

/// Searches `MOCK_BACKEND`, `RPMX_BREW_BIN`, `PATH`, and `Linuxbrew` prefixes for `brew`.
pub(super) fn find_system_brew_bin(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    prefixes: &[&str],
) -> Option<String> {
    if let Some(mock_dir) = non_empty_env(env_get, "MOCK_BACKEND") {
        let candidate = PathBuf::from(mock_dir).join("brew");
        return is_executable_file(&candidate).then(|| "brew".to_owned());
    }
    non_empty_env(env_get, "RPMX_BREW_BIN")
        .map(PathBuf::from)
        .filter(|p| is_executable_file(p))
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| env_get("PATH").as_deref().and_then(find_brew_in_path))
        .or_else(|| find_prefixed_brew_bin(env_get, prefixes))
}

/// Probes explicit prefix environment overrides and standard `Linuxbrew` system/user paths.
pub(super) fn find_prefixed_brew_bin(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    prefixes: &[&str],
) -> Option<String> {
    ["RPMX_HOMEBREW_PREFIX", "HOMEBREW_PREFIX"]
        .into_iter()
        .filter_map(|var| non_empty_env(env_get, var).map(PathBuf::from))
        .chain(prefixes.iter().map(PathBuf::from))
        .chain(non_empty_env(env_get, "HOME").map(|h| PathBuf::from(h).join(".linuxbrew")))
        .find_map(|prefix| executable_brew_in_prefix(&prefix))
}

/// Resolves `<prefix>/Cellar` strictly from a path-qualified `brew` binary or its symlink target.
fn resolve_cellar_from_brew_bin(bin: &str) -> Option<PathBuf> {
    let direct = Path::new(bin)
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("Cellar"))
        .filter(|c| c.is_dir());
    direct.or_else(|| {
        fs::canonicalize(bin)
            .ok()
            .and_then(|canon| {
                canon
                    .parent()
                    .and_then(Path::parent)
                    .map(|p| p.join("Cellar"))
            })
            .filter(|c| c.is_dir())
    })
}

/// Probes `RPMX_HOMEBREW_CELLAR` and `HOMEBREW_CELLAR` environment directory overrides.
fn resolve_env_cellar_dir(env_get: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    ["RPMX_HOMEBREW_CELLAR", "HOMEBREW_CELLAR"]
        .into_iter()
        .filter_map(|var| non_empty_env(env_get, var).map(PathBuf::from))
        .find(|p| p.is_dir())
}

/// Probes standard `Linuxbrew` prefix and `$HOME/.linuxbrew` `Cellar` directories.
fn resolve_default_cellar_dir(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    prefixes: &[&str],
) -> Option<PathBuf> {
    prefixes
        .iter()
        .map(|p| Path::new(p).join("Cellar"))
        .chain(non_empty_env(env_get, "HOME").map(|h| PathBuf::from(h).join(".linuxbrew/Cellar")))
        .find(|p| p.is_dir())
}

/// Resolves the local `Homebrew` `Cellar` directory from environment overrides, `brew` prefix, or defaults.
pub(super) fn resolve_cellar_dir(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    brew_bin: Option<&str>,
    prefixes: &[&str],
) -> Option<PathBuf> {
    if let Some(env_dir) = resolve_env_cellar_dir(env_get) {
        return Some(env_dir);
    }
    if non_empty_env(env_get, "MOCK_BACKEND").is_some() {
        return None;
    }
    if let Some(bin) = brew_bin.filter(|b| Path::new(b).components().count() > 1) {
        return resolve_cellar_from_brew_bin(bin);
    }
    resolve_default_cellar_dir(env_get, prefixes)
}

/// Resolves [`HomebrewPaths`] using injected environment lookups, prefix list, `StatePaths`, and root status.
pub(super) fn resolve_homebrew_paths_with(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    prefixes: &[&str],
    state: StatePaths,
    effective_root: bool,
) -> HomebrewPaths {
    let brew_bin = find_system_brew_bin(env_get, prefixes);
    let cellar_dir = resolve_cellar_dir(env_get, brew_bin.as_deref(), prefixes);
    let has_override = non_empty_env(env_get, "MOCK_BACKEND").is_some()
        || non_empty_env(env_get, "RPMX_HOMEBREW_API").is_some();
    HomebrewPaths {
        brew_bin,
        cellar_dir,
        formula_cache: (!has_override)
            .then(|| formula_index_cache_path_with(env_get, effective_root))
            .flatten(),
        state,
    }
}

/// Resolves `Homebrew` binary, `Cellar`, and split `SQLite` paths from environment variables.
#[must_use]
pub fn resolve_homebrew_paths() -> HomebrewPaths {
    resolve_homebrew_paths_with(
        &|key| env::var_os(key),
        &LINUXBREW_PREFIXES,
        resolve_state_paths(),
        crate::adapter::is_effective_root(),
    )
}

/// Resolves the `Homebrew` formulas `JSON` `API` base `URL` using `env_get`.
pub(super) fn homebrew_api_base_with(env_get: &dyn Fn(&str) -> Option<OsString>) -> String {
    env_get("RPMX_HOMEBREW_API")
        .and_then(|v| v.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOMEBREW_API.to_owned())
}

/// Resolves the `Homebrew` formulas `JSON` `API` base `URL` from the process environment.
pub(super) fn homebrew_api_base() -> String {
    homebrew_api_base_with(&|key| env::var_os(key))
}

/// Resolves the unprivileged user cache path for `formula.json`, returning `None` when elevated.
pub(super) fn formula_index_cache_path_with(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    effective_root: bool,
) -> Option<PathBuf> {
    if effective_root
        || non_empty_env(env_get, "PKEXEC_UID").is_some()
        || non_empty_env(env_get, "SUDO_UID").is_some()
    {
        return None;
    }
    let base = non_empty_env(env_get, "XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty_env(env_get, "HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("rpmx/homebrew-formulae.json"))
}

/// Reads a cached `formula.json` payload when within `max_bytes` and `max_age_secs` relative to `now`.
pub(super) fn read_fresh_formula_index_cache_with(
    path: &Path,
    max_bytes: usize,
    max_age_secs: u64,
    now: SystemTime,
) -> Option<String> {
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let meta = fs::metadata(path)
        .ok()
        .filter(|m| m.is_file() && m.len() <= limit)?;
    let age = now.duration_since(meta.modified().ok()?).ok()?;
    (age.as_secs() <= max_age_secs)
        .then(|| fs::read_to_string(path).ok())
        .flatten()
}

/// Reads a non-expired (< 1 hour old, <= 32 MiB) cached `formula.json` payload when available.
pub(super) fn read_fresh_formula_index_cache(path: &Path) -> Option<String> {
    read_fresh_formula_index_cache_with(
        path,
        MAX_FORMULA_INDEX_BYTES,
        FORMULA_CACHE_TTL_SECS,
        SystemTime::now(),
    )
}

/// Writes `payload` to a temporary file next to `path` and renames it atomically.
pub(super) fn rename_atomic_cache(path: &Path, payload: &str) {
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if fs::write(&tmp, payload).is_err() {
        return;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Persists `payload` atomically to `path` when its byte length does not exceed `max_bytes`.
pub(super) fn write_formula_index_cache_with(path: &Path, payload: &str, max_bytes: usize) {
    if payload.len() > max_bytes
        || path
            .parent()
            .is_some_and(|p| fs::create_dir_all(p).is_err())
    {
        return;
    }
    rename_atomic_cache(path, payload);
}

/// Persists `payload` atomically to the user `Homebrew` formula index cache when within size limits.
pub(super) fn write_formula_index_cache(path: &Path, payload: &str) {
    write_formula_index_cache_with(path, payload, MAX_FORMULA_INDEX_BYTES);
}

/// Splits `s` into its leading digit-run or non-digit-run token and the remaining suffix.
fn next_version_token(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let is_digit = bytes.first().is_some_and(u8::is_ascii_digit);
    let end = bytes
        .iter()
        .position(|b| b.is_ascii_digit() != is_digit)
        .unwrap_or(s.len());
    s.split_at(end)
}

/// Compares two single version tokens numerically for digit runs and in lexical order otherwise.
fn cmp_version_tokens(a: &str, b: &str) -> Ordering {
    let a_num = a.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let b_num = b.as_bytes().first().is_some_and(u8::is_ascii_digit);
    if a_num && b_num {
        if let (Ok(na), Ok(nb)) = (a.parse::<u64>(), b.parse::<u64>()) {
            return na.cmp(&nb);
        }
        let ta = a.trim_start_matches('0');
        let tb = b.trim_start_matches('0');
        return ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
    }
    a.cmp(b)
}

/// Compares two `Homebrew` version strings using numeric `u64` segments with lexical tiebreak.
pub(super) fn cmp_brew_versions(a: &str, b: &str) -> Ordering {
    let (mut rem_a, mut rem_b) = (a, b);
    for _ in 0..=a.len().max(b.len()) {
        if rem_a.is_empty() && rem_b.is_empty() {
            break;
        }
        let (tok_a, next_a) = next_version_token(rem_a);
        let (tok_b, next_b) = next_version_token(rem_b);
        let ord = cmp_version_tokens(tok_a, tok_b);
        if ord != Ordering::Equal {
            return ord;
        }
        rem_a = next_a;
        rem_b = next_b;
    }
    a.cmp(b)
}

/// Extracts `(formula, newest_version)` from a non-hidden directory inside `Cellar`.
fn cellar_entry_pair(entry: &fs::DirEntry) -> Option<(String, String)> {
    let path = entry.path();
    let name = path
        .is_dir()
        .then(|| entry.file_name().into_string().ok())??;
    if name.starts_with('.') {
        return None;
    }
    newest_cellar_version(&path).map(|ver| (name, ver))
}

/// Scans `<Cellar>/<formula>/<version>` directories to discover installed formulas offline.
pub(super) fn scan_cellar_formulae(cellar: &Path) -> Vec<(String, String)> {
    let Ok(entries) = fs::read_dir(cellar) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|e| cellar_entry_pair(&e))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Picks the newest version subdirectory inside `<Cellar>/<formula>`.
fn newest_cellar_version(formula_dir: &Path) -> Option<String> {
    fs::read_dir(formula_dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|v| !v.starts_with('.'))
        .max_by(|a, b| cmp_brew_versions(a, b))
}
