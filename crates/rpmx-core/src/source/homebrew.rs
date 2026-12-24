//! User-scoped `Homebrew` on `Linux` [`SourceProvider`] for `Fedora` and `openSUSE`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked, validate_op,
    validate_query,
};
use crate::events::unix_now_secs;
use crate::source::{SourceProvider, encode_query_component};
use crate::state::{StatePaths, StateScope, StateStore, resolve_state_paths};

/// Default upstream `Homebrew` formulas `JSON` `API` base `URL`.
const DEFAULT_HOMEBREW_API: &str = "https://formulae.brew.sh/api";
/// Maximum accepted payload size (`32 MiB`) for cached or fetched `formula.json` indices.
const MAX_FORMULA_INDEX_BYTES: usize = 33_554_432;
/// Maximum cache freshness window (`1 hour`) in seconds for `formula.json`.
const FORMULA_CACHE_TTL_SECS: u64 = 3600;
/// Maximum formula candidates returned per `search` query.
const SEARCH_RESULT_LIMIT: usize = 50;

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
fn non_empty_env(env_get: &dyn Fn(&str) -> Option<OsString>, key: &str) -> Option<OsString> {
    env_get(key).filter(|v| !v.is_empty())
}

/// Returns `true` when `path` is a regular file with executable permissions (on Unix).
fn is_executable_file(path: &Path) -> bool {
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

/// Searches `PATH` entries for an executable `brew` binary, returning `"brew"` when found.
fn find_brew_in_path(path_var: &OsStr) -> Option<String> {
    env::split_paths(path_var)
        .any(|dir| is_executable_file(&dir.join("brew")))
        .then(|| "brew".to_owned())
}

/// Returns `Some("<prefix>/bin/brew")` when that path points to an executable file.
fn executable_brew_in_prefix(prefix: &Path) -> Option<String> {
    let candidate = prefix.join("bin/brew");
    is_executable_file(&candidate).then(|| candidate.to_string_lossy().into_owned())
}

/// Searches `MOCK_BACKEND`, `RPMX_BREW_BIN`, `PATH`, and `Linuxbrew` prefixes for `brew`.
fn find_system_brew_bin(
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
fn find_prefixed_brew_bin(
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

/// Resolves the active `brew` binary program or path across `Fedora` and `openSUSE` prefixes.
#[must_use]
pub fn resolve_brew_bin() -> Option<String> {
    find_system_brew_bin(&|key| env::var_os(key), &LINUXBREW_PREFIXES)
}

/// Resolves the local `Homebrew` `Cellar` directory from environment overrides or `brew` prefix.
fn resolve_cellar_dir(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    brew_bin: Option<&str>,
    prefixes: &[&str],
) -> Option<PathBuf> {
    let env_cellars = ["RPMX_HOMEBREW_CELLAR", "HOMEBREW_CELLAR"]
        .into_iter()
        .filter_map(|var| non_empty_env(env_get, var).map(PathBuf::from));
    let bin_cellar = brew_bin
        .map(Path::new)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|prefix| prefix.join("Cellar"));
    let prefix_cellars = prefixes
        .iter()
        .map(|p| Path::new(p).join("Cellar"))
        .chain(non_empty_env(env_get, "HOME").map(|h| PathBuf::from(h).join(".linuxbrew/Cellar")));
    env_cellars
        .chain(bin_cellar)
        .chain(prefix_cellars)
        .find(|p| p.is_dir())
}

/// Resolves [`HomebrewPaths`] using injected environment lookups, prefix list, and `StatePaths`.
fn resolve_homebrew_paths_with(
    env_get: &dyn Fn(&str) -> Option<OsString>,
    prefixes: &[&str],
    state: StatePaths,
) -> HomebrewPaths {
    let brew_bin = find_system_brew_bin(env_get, prefixes);
    let cellar_dir = resolve_cellar_dir(env_get, brew_bin.as_deref(), prefixes);
    let has_override = non_empty_env(env_get, "MOCK_BACKEND").is_some()
        || non_empty_env(env_get, "RPMX_HOMEBREW_API").is_some();
    HomebrewPaths {
        brew_bin,
        cellar_dir,
        formula_cache: (!has_override)
            .then(|| formula_index_cache_path(env_get))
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
    )
}

/// Returns `true` when `c` is allowed inside a non-initial `Homebrew` segment character.
const fn is_valid_brew_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '@' | '-')
}

/// Validates a single segment of a `Homebrew` formula or tap specification.
fn is_valid_brew_segment(seg: &str) -> bool {
    let Some(first) = seg.chars().next() else {
        return false;
    };
    first.is_ascii_alphanumeric() && seg.chars().all(is_valid_brew_char) && !seg.contains("..")
}

/// Returns `true` when every slash-delimited segment passes [`is_valid_brew_segment`].
fn all_valid_brew_segments(parts: &[&str]) -> bool {
    parts.iter().all(|seg| is_valid_brew_segment(seg))
}

/// Validates a `Homebrew` formula name (`formula`, `formula@ver`, or `owner/tap/formula`).
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on empty, flag-like, cask, tap-only, or unsafe names.
pub fn validate_formula_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    if trimmed.len() > 128 {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew formula identifier `{raw}`"
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    match parts.as_slice() {
        [formula] if is_valid_brew_segment(formula) => Ok((*formula).to_owned()),
        [_, _, _] if all_valid_brew_segments(&parts) => Ok(trimmed.to_owned()),
        [_, _] if all_valid_brew_segments(&parts) => Err(BackendError::UnsupportedOp(format!(
            "`{trimmed}` looks like a tap; use `rpmx sources add --from homebrew {trimmed}` or `owner/tap/formula`"
        ))),
        _ => Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew formula identifier `{raw}`"
        ))),
    }
}

/// Validates a two-segment `Homebrew` tap identifier (`owner/repo`).
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on malformed tap identifiers.
pub fn validate_tap_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    let Some((owner, repo)) = trimmed
        .split_once('/')
        .filter(|(o, r)| is_valid_brew_segment(o) && is_valid_brew_segment(r))
    else {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew tap `{raw}` (expected `owner/repo`)"
        )));
    };
    Ok(format!(
        "{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

/// Validates an optional custom tap git `HTTPS` URL.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] when a provided URL is empty or not `https://`.
pub fn validate_optional_tap_url(uri: Option<&str>) -> Result<Option<String>, BackendError> {
    let Some(raw) = uri.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let rest = raw.strip_prefix("https://").unwrap_or("");
    let has_bad_char = raw.chars().any(|c| c.is_whitespace() || c.is_control());
    if rest.is_empty() || has_bad_char {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew tap URL `{raw}` (expected https:// URL)"
        )));
    }
    Ok(Some(raw.to_owned()))
}

/// User-scoped `Homebrew` on `Linux` provider (`brew --formula` and `formulae.brew.sh` index).
pub struct HomebrewProvider<'r> {
    paths: HomebrewPaths,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> HomebrewProvider<'r> {
    /// Creates a [`HomebrewProvider`] using runtime paths resolved from environment variables.
    #[must_use]
    pub fn from_env(runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths: resolve_homebrew_paths(),
            offline: false,
            runner,
        }
    }

    /// Creates a [`HomebrewProvider`] bound to explicit [`HomebrewPaths`] for testing.
    #[must_use]
    pub const fn with_paths(paths: HomebrewPaths, runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths,
            offline: false,
            runner,
        }
    }

    /// Skips network queries and blocks online-only operations when running offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Builds a scoped [`StateStore`] handle matching the configured paths.
    fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.state.user_db.clone(),
            self.paths.state.system_db.clone(),
        )
    }

    /// Returns the configured `brew` program or returns [`BackendError::NotFound`].
    fn require_brew(&self) -> Result<&str, BackendError> {
        self.paths.brew_bin.as_deref().ok_or_else(|| {
            BackendError::NotFound(
                "Homebrew (`brew`) is not installed (expected in PATH, /home/linuxbrew/.linuxbrew, or /var/home/linuxbrew/.linuxbrew)".to_owned(),
            )
        })
    }

    /// Returns installed `(formula, version)` pairs from `Cellar` or `brew list`.
    fn installed_formulae(&self) -> Result<Vec<(String, String)>, BackendError> {
        if let Some(ref cellar) = self.paths.cellar_dir
            && cellar.is_dir()
        {
            return Ok(scan_cellar_formulae(cellar));
        }
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Ok(Vec::new());
        };
        let out = run_checked(
            self.runner,
            brew,
            &[
                "list".to_owned(),
                "--formula".to_owned(),
                "--versions".to_owned(),
            ],
            false,
        )?;
        Ok(parse_brew_list_versions(&out.stdout))
    }

    /// Searches using the `brew` CLI fallback when the JSON formula index is unavailable.
    fn search_via_brew_cli(
        &self,
        brew: &str,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        let out = run_checked(
            self.runner,
            brew,
            &[
                "search".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                query.trim().to_owned(),
            ],
            false,
        )?;
        Ok(parse_brew_search_lines(&out.stdout, installed))
    }

    /// Queries the `Homebrew` formulas JSON index (using a 1-hour cache for default upstream queries),
    /// falling back to `brew search` on error.
    fn search_online(
        &self,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        if let Some(cached) = self
            .paths
            .formula_cache
            .as_deref()
            .and_then(read_fresh_formula_index_cache)
        {
            return filter_formula_index_json(&cached, query, installed);
        }
        let url = format!("{}/formula.json", homebrew_api_base().trim_end_matches('/'));
        let out = match run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false) {
            Ok(out) => out,
            Err(err) => return self.search_cli_fallback(err, query, installed),
        };
        if let Some(cache_path) = self.paths.formula_cache.as_deref() {
            write_formula_index_cache(cache_path, &out.stdout);
        }
        filter_formula_index_json(&out.stdout, query, installed)
    }

    /// Falls back to `brew search` when `curl` fails and a `brew` binary is configured.
    fn search_cli_fallback(
        &self,
        err: BackendError,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Err(err);
        };
        self.search_via_brew_cli(brew, query, installed)
    }

    /// Attempts to fetch formula metadata via `brew info --json=v2 --formula` when `brew` is configured.
    fn try_brew_info_v2(
        &self,
        spec: &str,
        installed_local: bool,
    ) -> Result<Option<PackageDetails>, BackendError> {
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Ok(None);
        };
        let Ok(out) = run_checked(
            self.runner,
            brew,
            &[
                "info".to_owned(),
                "--json=v2".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                spec.to_owned(),
            ],
            false,
        ) else {
            return Ok(None);
        };
        parse_brew_info_v2(&out.stdout, installed_local)
    }
}

impl SourceProvider for HomebrewProvider<'_> {
    /// Returns `"homebrew"`.
    fn id(&self) -> &'static str {
        "homebrew"
    }

    /// Returns `false` because `Homebrew` manages user-scoped prefixes without `pkexec`.
    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        false
    }

    /// Searches `Homebrew` formulas matching `query` across cached/online `APIs` or offline `Cellar`.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        let installed_pairs = self.installed_formulae().unwrap_or_default();
        let installed_map: HashMap<String, String> = installed_pairs
            .iter()
            .map(|(n, v)| (n.to_ascii_lowercase(), v.clone()))
            .collect();
        if self.offline {
            let needle = query.trim().to_ascii_lowercase();
            return Ok(installed_pairs
                .into_iter()
                .filter(|(name, _)| name.to_ascii_lowercase().contains(&needle))
                .map(|(name, ver)| homebrew_summary(name, Some(ver), true, None))
                .collect());
        }
        self.search_online(query, &installed_map)
    }

    /// Fetches formula details from `brew info --json=v2`, local `Cellar`, or formulas `API` `JSON`.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let spec = validate_formula_name(pkg)?;
        let short = short_formula_name(&spec);
        let installed_match = self
            .installed_formulae()?
            .into_iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(short));
        if self.offline {
            return offline_formula_details(
                &spec,
                installed_match,
                self.paths.cellar_dir.as_deref(),
            );
        }
        if let Some(details) = self.try_brew_info_v2(&spec, installed_match.is_some())? {
            return Ok(details);
        }
        let url = format!(
            "{}/formula/{}.json",
            homebrew_api_base().trim_end_matches('/'),
            encode_query_component(short)
        );
        let out = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false)?;
        parse_single_formula_api_json(&out.stdout, &spec, installed_match.is_some())
    }

    /// Lists installed `Homebrew` formulas or pending outdated updates.
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        if filter == ListFilter::Installed {
            return Ok(self
                .installed_formulae()?
                .into_iter()
                .map(|(name, ver)| homebrew_summary(name, Some(ver), true, None))
                .collect());
        }
        if self.offline {
            return Ok(Vec::new());
        }
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Ok(Vec::new());
        };
        let out = run_checked(
            self.runner,
            brew,
            &[
                "outdated".to_owned(),
                "--json=v2".to_owned(),
                "--formula".to_owned(),
            ],
            false,
        )?;
        parse_brew_outdated_v2(&out.stdout)
    }

    /// Lists active `Homebrew` taps (`homebrew/core` plus custom tapped repositories).
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Ok(Vec::new());
        };
        let out = run_checked(self.runner, brew, &["tap".to_owned()], false)?;
        Ok(parse_brew_taps(&out.stdout))
    }

    /// Reads user-scoped `Homebrew` transaction history from `SQLite`.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.state_store().read_source_history("homebrew")
    }

    /// Validates and runs non-destructive `--dry-run` planning before committing `op`.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let brew = self.require_brew()?;
        let prepared = prepare_homebrew_op(op, self.offline, &self.installed_formulae()?)?;
        if let Some(args) = prepared.dry_run_args() {
            let _ = run_checked(self.runner, brew, &args, false)?;
        }
        Ok(homebrew_outcome(op))
    }

    /// Executes `op` via `brew` and records the transaction in user `SQLite` history.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let brew = self.require_brew()?;
        let prepared = prepare_homebrew_op(op, self.offline, &self.installed_formulae()?)?;
        let _ = run_checked(self.runner, brew, &prepared.apply_args(), false)?;
        let store = self.state_store();
        let _ = store.record_history(
            StateScope::User,
            "homebrew",
            unix_now_secs(),
            &prepared.history_cmd,
            Some("Homebrew Linux formula operation"),
        );
        Ok(homebrew_outcome(op))
    }
}

/// Builds a standardized unprivileged [`ActionOutcome`] for a `Homebrew` operation.
fn homebrew_outcome(op: &MutatingOp) -> ActionOutcome {
    let (_action, base_summary, changes) = op_action_and_changes(op, "homebrew");
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary: format!("{base_summary} (homebrew)"),
        changes,
    }
}

/// Validated `Homebrew` operation ready for two-phase planning or application.
#[derive(Debug)]
enum PreparedOp {
    /// Install a validated formula target.
    Install(String),
    /// Upgrade one or more validated installed formulas.
    Update(Vec<String>),
    /// Uninstall a validated formula target.
    Remove(String),
    /// Tap a custom `Homebrew` repository with optional `HTTPS` `URL`.
    Tap {
        /// Canonical lowercase `owner/repo` tap identifier.
        name: String,
        /// Optional custom `https://` git clone `URL`.
        url: Option<String>,
    },
    /// Remove (`untap`) a validated non-core `Homebrew` repository.
    Untap(String),
}

impl PreparedOp {
    /// Returns dry-run CLI arguments for `brew` operations supporting `--dry-run`.
    fn dry_run_args(&self) -> Option<Vec<String>> {
        match self {
            Self::Install(pkg) => Some(vec![
                "install".to_owned(),
                "--dry-run".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ]),
            Self::Update(pkgs) => {
                let mut args = vec![
                    "upgrade".to_owned(),
                    "--dry-run".to_owned(),
                    "--formula".to_owned(),
                    "--".to_owned(),
                ];
                args.extend(pkgs.iter().cloned());
                Some(args)
            }
            Self::Remove(_) | Self::Tap { .. } | Self::Untap(_) => None,
        }
    }

    /// Returns concrete CLI arguments for applying this operation via `brew`.
    fn apply_args(&self) -> Vec<String> {
        match self {
            Self::Install(pkg) => vec![
                "install".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ],
            Self::Update(pkgs) => {
                let mut args = vec![
                    "upgrade".to_owned(),
                    "--formula".to_owned(),
                    "--".to_owned(),
                ];
                args.extend(pkgs.iter().cloned());
                args
            }
            Self::Remove(pkg) => vec![
                "uninstall".to_owned(),
                "--formula".to_owned(),
                "--".to_owned(),
                pkg.clone(),
            ],
            Self::Tap { name, url } => {
                let mut args = vec!["tap".to_owned(), name.clone()];
                args.extend(url.iter().cloned());
                args
            }
            Self::Untap(name) => vec!["untap".to_owned(), name.clone()],
        }
    }
}

/// Validated container combining the planned `PreparedOp` and redacted `SQLite` history command.
#[derive(Debug)]
struct PreparedAction {
    /// Concrete validated operation to dry-run or apply.
    kind: PreparedOp,
    /// Summary command stored in the user `SQLite` history table.
    history_cmd: String,
}

impl PreparedAction {
    /// Delegates to [`PreparedOp::dry_run_args`].
    fn dry_run_args(&self) -> Option<Vec<String>> {
        self.kind.dry_run_args()
    }

    /// Delegates to [`PreparedOp::apply_args`].
    fn apply_args(&self) -> Vec<String> {
        self.kind.apply_args()
    }
}

/// Returns `true` when `op` requires network access while `offline` mode is enabled.
const fn is_offline_blocked(offline: bool, op: &MutatingOp) -> bool {
    offline
        && matches!(
            op,
            MutatingOp::Install { .. } | MutatingOp::Update { .. } | MutatingOp::SourceAdd { .. }
        )
}

/// Validates and translates a `Homebrew` update operation (`Update { pkg }` or bulk update).
fn prepare_update_op(
    pkg: Option<&str>,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    let Some(target) = pkg else {
        return prepare_bulk_update(installed);
    };
    let clean = validate_formula_name(target)?;
    Ok(PreparedAction {
        history_cmd: format!("update {clean}"),
        kind: PreparedOp::Update(vec![clean]),
    })
}

/// Validates and translates a package-scoped [`MutatingOp`] into a [`PreparedAction`].
fn prepare_homebrew_op(
    op: &MutatingOp,
    offline: bool,
    installed: &[(String, String)],
) -> Result<PreparedAction, BackendError> {
    if is_offline_blocked(offline, op) {
        return Err(BackendError::UnsupportedOp(
            "Homebrew network operation blocked while offline mode is enabled".to_owned(),
        ));
    }
    match op {
        MutatingOp::Install { target } => {
            let pkg = validate_formula_name(target)?;
            Ok(PreparedAction {
                history_cmd: format!("install {pkg}"),
                kind: PreparedOp::Install(pkg),
            })
        }
        MutatingOp::Update { pkg } => prepare_update_op(pkg.as_deref(), installed),
        _ => prepare_remove_or_source_op(op),
    }
}

/// Validates a `Homebrew` tap addition with optional custom `HTTPS` `URL`.
fn prepare_tap_add(name: &str, uri: Option<&str>) -> Result<PreparedAction, BackendError> {
    let tap = validate_tap_name(name)?;
    let url = validate_optional_tap_url(uri)?;
    Ok(PreparedAction {
        history_cmd: format!("tap {tap}"),
        kind: PreparedOp::Tap { name: tap, url },
    })
}

/// Validates removal and tap operations, delegating unsupported variants cleanly.
fn prepare_remove_or_source_op(op: &MutatingOp) -> Result<PreparedAction, BackendError> {
    match op {
        MutatingOp::Remove {
            pkg,
            delete_data: false,
        } => {
            let clean = validate_formula_name(pkg)?;
            Ok(PreparedAction {
                history_cmd: format!("remove {clean}"),
                kind: PreparedOp::Remove(clean),
            })
        }
        MutatingOp::Remove {
            pkg,
            delete_data: true,
        } => Err(BackendError::UnsupportedOp(format!(
            "`homebrew` does not support `--delete-data` removal for `{pkg}`"
        ))),
        MutatingOp::SourceAdd { name, uri } => prepare_tap_add(name, uri.as_deref()),
        MutatingOp::SourceRemove { name } => prepare_untap(name),
        _ => Err(unsupported_homebrew_op_error(op)),
    }
}

/// Maps unsupported [`MutatingOp`] variants to descriptive [`BackendError::UnsupportedOp`] errors.
fn unsupported_homebrew_op_error(op: &MutatingOp) -> BackendError {
    match op {
        MutatingOp::Upgrade => BackendError::UnsupportedOp(
            "system upgrade does not target `homebrew`; use `rpmx update --from homebrew`"
                .to_owned(),
        ),
        MutatingOp::SourceDisable { .. } => BackendError::UnsupportedOp(
            "Homebrew taps cannot be disabled in place; use `rpmx sources remove --from homebrew <tap>`"
                .to_owned(),
        ),
        MutatingOp::Rollback { .. } => BackendError::UnsupportedOp(
            "Homebrew does not support automatic version rollback".to_owned(),
        ),
        _ => BackendError::UnsupportedOp(format!("unsupported Homebrew operation: {op:?}")),
    }
}

/// Validates and builds a [`PreparedAction`] for updating all installed formulas.
fn prepare_bulk_update(installed: &[(String, String)]) -> Result<PreparedAction, BackendError> {
    if installed.is_empty() {
        return Err(BackendError::NotFound(
            "no Homebrew formulae installed to update".to_owned(),
        ));
    }
    let pkgs: Result<Vec<String>, BackendError> = installed
        .iter()
        .map(|(n, _)| validate_formula_name(n))
        .collect();
    let list = pkgs?;
    Ok(PreparedAction {
        history_cmd: format!("update {}", list.join(" ")),
        kind: PreparedOp::Update(list),
    })
}

/// Validates tap removal while guarding the built-in `homebrew/core` index.
fn prepare_untap(name: &str) -> Result<PreparedAction, BackendError> {
    let tap = validate_tap_name(name)?;
    if tap == "homebrew/core" {
        return Err(BackendError::UnsupportedOp(
            "cannot remove core `homebrew/core` formula index".to_owned(),
        ));
    }
    Ok(PreparedAction {
        history_cmd: format!("untap {tap}"),
        kind: PreparedOp::Untap(tap),
    })
}

/// Resolves the `Homebrew` formulas `JSON` `API` base `URL` using `env_get`.
fn homebrew_api_base_with(env_get: &dyn Fn(&str) -> Option<OsString>) -> String {
    env_get("RPMX_HOMEBREW_API")
        .and_then(|v| v.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOMEBREW_API.to_owned())
}

/// Resolves the `Homebrew` formulas `JSON` `API` base `URL` from the process environment.
fn homebrew_api_base() -> String {
    homebrew_api_base_with(&|key| env::var_os(key))
}

/// Resolves the user cache path for the `Homebrew` formula `JSON` index using `env_get`.
fn formula_index_cache_path(env_get: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let base = non_empty_env(env_get, "XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty_env(env_get, "HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("rpmx/homebrew-formulae.json"))
}

/// Reads a cached `formula.json` payload when within `max_bytes` and `max_age_secs` relative to `now`.
fn read_fresh_formula_index_cache_with(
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
fn read_fresh_formula_index_cache(path: &Path) -> Option<String> {
    read_fresh_formula_index_cache_with(
        path,
        MAX_FORMULA_INDEX_BYTES,
        FORMULA_CACHE_TTL_SECS,
        SystemTime::now(),
    )
}

/// Writes `payload` to a temporary file next to `path` and renames it atomically.
fn rename_atomic_cache(path: &Path, payload: &str) {
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if fs::write(&tmp, payload).is_err() {
        return;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Persists `payload` atomically to `path` when its byte length does not exceed `max_bytes`.
fn write_formula_index_cache_with(path: &Path, payload: &str, max_bytes: usize) {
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
fn write_formula_index_cache(path: &Path, payload: &str) {
    write_formula_index_cache_with(path, payload, MAX_FORMULA_INDEX_BYTES);
}

/// Extracts the leaf formula name from an optional `owner/tap/formula` string.
fn short_formula_name(spec: &str) -> &str {
    spec.rsplit('/').next().unwrap_or(spec)
}

/// Constructs a standardized [`PackageSummary`] for a `Homebrew` formula.
fn homebrew_summary(
    name: String,
    version: Option<String>,
    installed: bool,
    summary: Option<String>,
) -> PackageSummary {
    PackageSummary {
        name,
        version,
        source: "homebrew".to_owned(),
        installed,
        summary,
        verified: Some(false),
        scope: installed.then(|| "user".to_owned()),
    }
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
fn scan_cellar_formulae(cellar: &Path) -> Vec<(String, String)> {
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
    let entries = fs::read_dir(formula_dir).ok()?;
    let mut versions: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|v| !v.starts_with('.'))
        .collect();
    versions.sort();
    versions.pop()
}

/// Parses one `brew list --formula --versions` output line into `(formula, version)`.
fn parse_list_version_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    let name = parts.next()?;
    let ver = parts.last()?;
    Some((name.to_owned(), ver.to_owned()))
}

/// Parses `brew list --formula --versions` output into `(formula, version)` pairs.
fn parse_brew_list_versions(stdout: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> =
        stdout.lines().filter_map(parse_list_version_line).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Yields non-header formula tokens from `brew search --formula` text output.
fn search_tokens(stdout: &str) -> impl Iterator<Item = &str> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("==>"))
        .flat_map(str::split_whitespace)
        .filter(|tok| !tok.starts_with("==>") && !tok.starts_with('('))
}

/// Parses `brew search --formula` text lines while skipping section headers.
fn parse_brew_search_lines(
    stdout: &str,
    installed: &HashMap<String, String>,
) -> Vec<PackageSummary> {
    search_tokens(stdout)
        .take(SEARCH_RESULT_LIMIT)
        .map(|tok| {
            let inst_ver = installed.get(&tok.to_ascii_lowercase()).cloned();
            let is_inst = inst_ver.is_some();
            homebrew_summary(tok.to_owned(), inst_ver, is_inst, None)
        })
        .collect()
}

/// Computes match rank (`0` = exact/empty, `1` = prefix, `2` = name or description substring).
fn rank_formula_match(lc_name: &str, desc: Option<&str>, needle: &str) -> Option<u8> {
    (needle.is_empty() || lc_name == needle)
        .then_some(0)
        .or_else(|| lc_name.starts_with(needle).then_some(1))
        .or_else(|| {
            let in_desc = desc.is_some_and(|d| d.to_ascii_lowercase().contains(needle));
            (lc_name.contains(needle) || in_desc).then_some(2)
        })
}

/// Scores and extracts one `formula.json` object against `needle` (`0`=exact, `1`=prefix, `2`=contains).
fn match_formula_index_entry(
    item: &Value,
    needle: &str,
    installed: &HashMap<String, String>,
) -> Option<(u8, PackageSummary)> {
    if item.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let name = item.get("name").and_then(Value::as_str)?;
    let lc_name = name.to_ascii_lowercase();
    let desc = item
        .get("desc")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned());
    let rank = rank_formula_match(&lc_name, desc.as_deref(), needle)?;
    let inst_ver = installed.get(&lc_name).cloned();
    let ver = inst_ver.clone().or_else(|| {
        item.get("versions")
            .and_then(|v| v.get("stable"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    Some((
        rank,
        homebrew_summary(name.to_owned(), ver, inst_ver.is_some(), desc),
    ))
}

/// Filters `formulae.brew.sh/api/formula.json` entries against `query` cleanly and deterministically.
fn filter_formula_index_json(
    stdout: &str,
    query: &str,
    installed: &HashMap<String, String>,
) -> Result<Vec<PackageSummary>, BackendError> {
    if stdout.len() > MAX_FORMULA_INDEX_BYTES {
        return Err(BackendError::Io(
            "Homebrew formula index exceeds maximum 32 MiB safety cap".to_owned(),
        ));
    }
    let arr: Vec<Value> = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid Homebrew formula index JSON: {e}")))?;
    let needle = query.trim().to_ascii_lowercase();
    let mut ranked: Vec<(u8, PackageSummary)> = arr
        .iter()
        .filter_map(|item| match_formula_index_entry(item, &needle, installed))
        .collect();
    ranked.sort_by_key(|a| a.0);
    Ok(ranked
        .into_iter()
        .take(SEARCH_RESULT_LIMIT)
        .map(|(_, pkg)| pkg)
        .collect())
}

/// Builds offline [`PackageDetails`] from `Cellar` or returns [`BackendError::NotFound`].
fn offline_formula_details(
    spec: &str,
    installed: Option<(String, String)>,
    cellar: Option<&Path>,
) -> Result<PackageDetails, BackendError> {
    let Some((inst_name, version)) = installed else {
        return Err(BackendError::NotFound(spec.to_owned()));
    };
    let receipt_source = cellar
        .and_then(|c| read_cellar_tap(&c.join(&inst_name).join(&version)))
        .unwrap_or_else(|| "homebrew/core".to_owned());
    Ok(PackageDetails {
        name: inst_name,
        version,
        source: "homebrew".to_owned(),
        installed: true,
        summary: Some("Installed Homebrew formula".to_owned()),
        description: None,
        arch: None,
        repo: Some(receipt_source),
        license: None,
    })
}

/// Reads the `source.tap` field from a formula's `INSTALL_RECEIPT.json` when present.
fn read_cellar_tap(version_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(version_dir.join("INSTALL_RECEIPT.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("source")
        .and_then(|s| s.get("tap"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Extracts [`PackageDetails`] from one formula JSON object (`brew info --json=v2` or API).
fn formula_value_to_details(obj: &Value, installed_local: bool) -> Option<PackageDetails> {
    let name = obj.get("name").and_then(Value::as_str)?.to_owned();
    let version = obj
        .get("versions")
        .and_then(|v| v.get("stable"))
        .and_then(Value::as_str)
        .or_else(|| {
            obj.get("installed")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|e| e.get("version"))
                .and_then(Value::as_str)
        })
        .unwrap_or("latest")
        .to_owned();
    let installed_in_json = obj
        .get("installed")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let desc = obj
        .get("desc")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned());
    let repo = obj
        .get("homepage")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| obj.get("tap").and_then(Value::as_str).map(str::to_owned));
    let license = obj
        .get("license")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(PackageDetails {
        name,
        version,
        source: "homebrew".to_owned(),
        installed: installed_local || installed_in_json,
        summary: desc.clone(),
        description: desc,
        arch: None,
        repo,
        license,
    })
}

/// Parses `brew info --json=v2 --formula` output into [`PackageDetails`].
fn parse_brew_info_v2(
    stdout: &str,
    installed_local: bool,
) -> Result<Option<PackageDetails>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid brew info JSON: {e}")))?;
    let first = val
        .get("formulae")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    Ok(first.and_then(|obj| formula_value_to_details(obj, installed_local)))
}

/// Parses `https://formulae.brew.sh/api/formula/<pkg>.json` output into [`PackageDetails`].
fn parse_single_formula_api_json(
    stdout: &str,
    spec: &str,
    installed_local: bool,
) -> Result<PackageDetails, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid Homebrew formula JSON: {e}")))?;
    formula_value_to_details(&val, installed_local)
        .ok_or_else(|| BackendError::NotFound(spec.to_owned()))
}

/// Parses one element from `brew outdated --json=v2 --formula` into a [`PackageSummary`].
fn parse_outdated_entry(item: &Value) -> Option<PackageSummary> {
    let name = item.get("name").and_then(Value::as_str)?;
    let current = item
        .get("installed_versions")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(Value::as_str);
    let latest = item.get("current_version").and_then(Value::as_str);
    let ver = match (current, latest) {
        (Some(c), Some(l)) => Some(format!("{c} -> {l}")),
        (None, Some(l)) => Some(l.to_owned()),
        _ => None,
    };
    Some(homebrew_summary(
        name.to_owned(),
        ver,
        true,
        Some("Homebrew formula update available".to_owned()),
    ))
}

/// Parses `brew outdated --json=v2 --formula` output into update [`PackageSummary`] rows.
fn parse_brew_outdated_v2(stdout: &str) -> Result<Vec<PackageSummary>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid brew outdated JSON: {e}")))?;
    let Some(items) = val.get("formulae").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    Ok(items.iter().filter_map(parse_outdated_entry).collect())
}

/// Maps a normalized tap name to its canonical repository URL.
fn tap_uri(tap: &str) -> String {
    if tap == "homebrew/core" {
        return "https://formulae.brew.sh".to_owned();
    }
    let Some((owner, repo)) = tap.split_once('/') else {
        return "https://formulae.brew.sh".to_owned();
    };
    let trimmed = repo.strip_prefix("homebrew-").unwrap_or(repo);
    format!("https://github.com/{owner}/homebrew-{trimmed}")
}

/// Constructs an enabled [`RepoSource`] entry from a normalized tap name.
fn brew_tap_source(norm: String) -> RepoSource {
    let uri = tap_uri(&norm);
    RepoSource {
        id: norm.clone(),
        name: norm,
        enabled: true,
        uri: Some(uri),
        source: Some("homebrew".to_owned()),
    }
}

/// Parses `brew tap` output while ensuring `homebrew/core` is always surfaced first.
fn parse_brew_taps(stdout: &str) -> Vec<RepoSource> {
    let mut seen: HashSet<String> = HashSet::new();
    std::iter::once("homebrew/core")
        .chain(stdout.lines())
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|norm| !norm.is_empty() && seen.insert(norm.clone()))
        .map(brew_tap_source)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::env;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{self, Command};
    use std::time::Duration;

    use crate::adapter::{CommandOutput, CommandRequest, CommandRunner};
    use crate::source::SourceProvider;

    use super::*;

    /// Recorded stub subprocess response paired with its expected executable name.
    struct MockCall {
        /// Expected command executable string.
        program: &'static str,
        /// Canned output returned to the provider.
        output: Result<CommandOutput, BackendError>,
    }

    /// Minimal sequential [`CommandRunner`] double for unit-testing [`HomebrewProvider`].
    struct StubRunner {
        /// Remaining canned responses popped in FIFO order.
        queue: RefCell<VecDeque<MockCall>>,
        /// Captured subprocess invocation descriptors.
        calls: RefCell<Vec<CommandRequest>>,
    }

    impl StubRunner {
        /// Creates a new [`StubRunner`] seeded with expected calls.
        fn new(calls: Vec<MockCall>) -> Self {
            Self {
                queue: RefCell::new(VecDeque::from(calls)),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for StubRunner {
        /// Asserts zero elevation, records the call, and replays the next stubbed output.
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            assert!(!req.elevate, "Homebrew must never request pkexec elevation");
            self.calls.borrow_mut().push(req.clone());
            let next = self
                .queue
                .borrow_mut()
                .pop_front()
                .expect("unexpected subprocess invocation");
            assert_eq!(req.program, next.program);
            next.output
        }
    }

    /// Creates an isolated temporary fixture root and returns `(root, HomebrewPaths)`.
    fn test_paths(suffix: &str, with_brew: bool) -> (PathBuf, HomebrewPaths) {
        let root = env::temp_dir().join(format!("rpmx-brew-unit-{}-{suffix}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let cellar = root.join("Cellar");
        fs::create_dir_all(&cellar).expect("create mock cellar");
        let state = StatePaths {
            user_db: root.join("user.db"),
            system_db: root.join("system.db"),
        };
        let paths = HomebrewPaths {
            brew_bin: with_brew.then(|| "brew".to_owned()),
            cellar_dir: Some(cellar),
            formula_cache: None,
            state,
        };
        (root, paths)
    }

    /// Builds a zero-exit [`MockCall`] carrying `stdout`.
    fn ok_call(program: &'static str, stdout: &str) -> MockCall {
        MockCall {
            program,
            output: Ok(CommandOutput {
                exit_code: 0,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            }),
        }
    }

    /// Builds a failing [`MockCall`] carrying `exit_code` and `stderr`.
    fn fail_call(program: &'static str, exit_code: i32, stderr: &str) -> MockCall {
        MockCall {
            program,
            output: Ok(CommandOutput {
                exit_code,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            }),
        }
    }

    /// Creates a file at `path` with the given Unix mode bits.
    fn write_mode_file(path: &Path, body: &str, mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(path, body).expect("write fixture file");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod fixture");
    }

    /// Builds a closure resolving environment keys from `pairs`.
    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |key| map.get(key).cloned()
    }

    /// Verifies `is_executable_file` rejects missing paths, directories, and `0o644` files.
    #[test]
    fn checks_executable_file_permissions_and_non_files() {
        let (root, _) = test_paths("exec-perms", false);
        let dir_exec = root.join("exec_dir");
        fs::create_dir_all(&dir_exec).unwrap();
        fs::set_permissions(&dir_exec, fs::Permissions::from_mode(0o755)).unwrap();
        let file_ro = root.join("brew-ro");
        let file_exec = root.join("brew-exec");
        write_mode_file(&file_ro, "#!/bin/sh\n", 0o644);
        write_mode_file(&file_exec, "#!/bin/sh\n", 0o755);

        assert!(!is_executable_file(&root.join("missing")));
        assert!(!is_executable_file(&dir_exec));
        assert!(!is_executable_file(&file_ro));
        assert!(is_executable_file(&file_exec));
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `brew` discovery honors `MOCK_BACKEND`, `RPMX_BREW_BIN`, `PATH`, and prefix fallbacks.
    #[test]
    fn resolves_brew_bin_across_mock_explicit_and_path() {
        let (root, _) = test_paths("brew-bin-1", false);
        let mock_dir = root.join("mock");
        let explicit = root.join("explicit/brew");
        let path_ro = root.join("path_ro");
        let path_ok = root.join("path_ok");
        fs::create_dir_all(&mock_dir).unwrap();
        write_mode_file(&explicit, "", 0o755);
        write_mode_file(&path_ro.join("brew"), "", 0o644);
        write_mode_file(&path_ok.join("brew"), "", 0o755);

        let exp_s = explicit.to_string_lossy().into_owned();
        let mock_s = mock_dir.to_string_lossy().into_owned();
        let path_s = format!("{}:{}", path_ro.display(), path_ok.display());

        assert_eq!(
            find_system_brew_bin(
                &map_env(&[("MOCK_BACKEND", &mock_s), ("RPMX_BREW_BIN", &exp_s)]),
                &[]
            ),
            None
        );
        write_mode_file(&mock_dir.join("brew"), "", 0o755);
        assert_eq!(
            find_system_brew_bin(&map_env(&[("MOCK_BACKEND", &mock_s)]), &[]).as_deref(),
            Some("brew")
        );
        assert_eq!(
            find_system_brew_bin(
                &map_env(&[("MOCK_BACKEND", ""), ("RPMX_BREW_BIN", &exp_s)]),
                &[]
            )
            .as_deref(),
            Some(exp_s.as_str())
        );
        let ro_brew = path_ro.join("brew").to_string_lossy().into_owned();
        assert_eq!(
            find_system_brew_bin(
                &map_env(&[("RPMX_BREW_BIN", &ro_brew), ("PATH", &path_s)]),
                &[]
            )
            .as_deref(),
            Some("brew")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `find_prefixed_brew_bin` order across env prefixes, `LINUXBREW_PREFIXES`, and `$HOME`.
    #[test]
    fn resolves_prefixed_brew_bin_priority_order() {
        let (root, _) = test_paths("brew-bin-2", false);
        let (rpmx_p, brew_p, sys_p, home_p) = (
            root.join("rpmx_p"),
            root.join("brew_p"),
            root.join("sys_p"),
            root.join("home"),
        );
        write_mode_file(&rpmx_p.join("bin/brew"), "", 0o755);
        write_mode_file(&brew_p.join("bin/brew"), "", 0o755);
        write_mode_file(&sys_p.join("bin/brew"), "", 0o755);
        write_mode_file(&home_p.join(".linuxbrew/bin/brew"), "", 0o755);
        let (sys_s, home_s) = (
            sys_p.to_string_lossy().into_owned(),
            home_p.to_string_lossy().into_owned(),
        );
        let prefixes = [sys_s.as_str()];
        let check = |pairs: &[(&str, &str)], prefs: &[&str], exp: Option<PathBuf>| {
            assert_eq!(
                find_prefixed_brew_bin(&map_env(pairs), prefs),
                exp.map(|p| p.join("bin/brew").to_string_lossy().into_owned())
            );
        };
        check(&[("HOME", &home_s)], &[], Some(home_p.join(".linuxbrew")));
        check(&[("HOME", &home_s)], &prefixes, Some(sys_p));
        check(
            &[("HOMEBREW_PREFIX", &brew_p.to_string_lossy())],
            &prefixes,
            Some(brew_p.clone()),
        );
        check(
            &[
                ("RPMX_HOMEBREW_PREFIX", &rpmx_p.to_string_lossy()),
                ("HOMEBREW_PREFIX", &brew_p.to_string_lossy()),
            ],
            &prefixes,
            Some(rpmx_p.clone()),
        );
        check(&[], &[], None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `resolve_cellar_dir` prefers `RPMX_HOMEBREW_CELLAR`, `HOMEBREW_CELLAR`, and `brew` prefix.
    #[test]
    fn resolves_cellar_dir_env_and_bin_precedence() {
        let (root, _) = test_paths("cellar-env", false);
        let (c1, c2) = (root.join("c1"), root.join("c2"));
        let bin_dir = root.join("bin_prefix/bin/brew");
        let bin_cellar = root.join("bin_prefix/Cellar");
        fs::create_dir_all(&c1).unwrap();
        fs::create_dir_all(&c2).unwrap();
        fs::create_dir_all(&bin_cellar).unwrap();
        write_mode_file(&bin_dir, "", 0o755);
        let (c1_s, c2_s) = (
            c1.to_string_lossy().into_owned(),
            c2.to_string_lossy().into_owned(),
        );
        assert_eq!(
            resolve_cellar_dir(&map_env(&[("RPMX_HOMEBREW_CELLAR", &c1_s)]), None, &[]),
            Some(c1)
        );
        assert_eq!(
            resolve_cellar_dir(&map_env(&[("HOMEBREW_CELLAR", &c2_s)]), None, &[]),
            Some(c2)
        );
        assert_eq!(
            resolve_cellar_dir(&map_env(&[]), Some(&bin_dir.to_string_lossy()), &[]),
            Some(bin_cellar)
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `resolve_cellar_dir` falls back across `LINUXBREW_PREFIXES` and `$HOME/.linuxbrew`.
    #[test]
    fn resolves_cellar_dir_prefix_and_home_fallbacks() {
        let (root, _) = test_paths("cellar-pref", false);
        let (sys_p, home_d) = (root.join("sys"), root.join("home"));
        fs::create_dir_all(sys_p.join("Cellar")).unwrap();
        fs::create_dir_all(home_d.join(".linuxbrew/Cellar")).unwrap();
        let sys_s = sys_p.to_string_lossy().into_owned();
        let home_s = home_d.to_string_lossy().into_owned();
        assert_eq!(
            resolve_cellar_dir(&map_env(&[("HOME", &home_s)]), None, &[&sys_s]),
            Some(sys_p.join("Cellar"))
        );
        assert_eq!(
            resolve_cellar_dir(&map_env(&[("HOME", &home_s)]), None, &[]),
            Some(home_d.join(".linuxbrew/Cellar"))
        );
        assert_eq!(resolve_cellar_dir(&map_env(&[]), None, &[]), None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `resolve_homebrew_paths_with` disables formula caching when overrides are set.
    #[test]
    fn resolves_homebrew_paths_cache_toggle_on_overrides() {
        let (root, paths) = test_paths("path-overrides", false);
        let xdg = root.join("xdg");
        let xdg_s = xdg.to_string_lossy().into_owned();
        let resolved = resolve_homebrew_paths_with(
            &map_env(&[("XDG_CACHE_HOME", &xdg_s)]),
            &[],
            paths.state.clone(),
        );
        assert_eq!(
            resolved.formula_cache,
            Some(xdg.join("rpmx/homebrew-formulae.json"))
        );
        let api_ov = resolve_homebrew_paths_with(
            &map_env(&[
                ("XDG_CACHE_HOME", &xdg_s),
                ("RPMX_HOMEBREW_API", "https://x"),
            ]),
            &[],
            paths.state.clone(),
        );
        assert_eq!(api_ov.formula_cache, None);
        let mock_ov = resolve_homebrew_paths_with(
            &map_env(&[("XDG_CACHE_HOME", &xdg_s), ("MOCK_BACKEND", "/tmp/m")]),
            &[],
            paths.state,
        );
        assert_eq!(mock_ov.formula_cache, None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `homebrew_api_base_with` and `formula_index_cache_path` edge cases.
    #[test]
    fn resolves_api_base_and_cache_paths() {
        assert_eq!(homebrew_api_base_with(&map_env(&[])), DEFAULT_HOMEBREW_API);
        assert_eq!(
            homebrew_api_base_with(&map_env(&[("RPMX_HOMEBREW_API", "   ")])),
            DEFAULT_HOMEBREW_API
        );
        assert_eq!(
            homebrew_api_base_with(&map_env(&[(
                "RPMX_HOMEBREW_API",
                "https://mirror.test/api"
            )])),
            "https://mirror.test/api"
        );
        assert_eq!(
            formula_index_cache_path(&map_env(&[("XDG_CACHE_HOME", "/tmp/xc")])),
            Some(PathBuf::from("/tmp/xc/rpmx/homebrew-formulae.json"))
        );
        assert_eq!(
            formula_index_cache_path(&map_env(&[("XDG_CACHE_HOME", ""), ("HOME", "/tmp/h")])),
            Some(PathBuf::from("/tmp/h/.cache/rpmx/homebrew-formulae.json"))
        );
        assert_eq!(formula_index_cache_path(&map_env(&[])), None);
    }

    /// Asserts process-env wrapper behavior inside the isolated child-test process.
    fn assert_env_wrapper_child(mode: &str) {
        let api = homebrew_api_base();
        let paths = resolve_homebrew_paths();
        if mode == "override" {
            assert_eq!(api, "https://mirror.example/api");
            assert_eq!(paths.formula_cache, None);
            return;
        }
        assert_eq!(api, DEFAULT_HOMEBREW_API);
        assert_eq!(resolve_brew_bin(), env::var("RPMX_BREW_BIN").ok());
        assert!(paths.formula_cache.is_some());
        let runner = StubRunner::new(Vec::new());
        let installed = HomebrewProvider::from_env(&runner)
            .list(ListFilter::Installed)
            .unwrap();
        assert_eq!(installed[0].name, "bat");
    }

    /// Verifies child-process wrappers (`resolve_brew_bin`, `resolve_homebrew_paths`, `from_env`).
    #[test]
    fn env_wrappers_read_process_environment() {
        if let Ok(mode) = env::var("RPMX_BREW_ENV_CHILD") {
            assert_env_wrapper_child(&mode);
            return;
        }
        let (root, _) = test_paths("env-child", false);
        let (brew, cellar) = (root.join("bin/brew"), root.join("Cellar"));
        write_mode_file(&brew, "#!/bin/sh\n", 0o755);
        fs::create_dir_all(cellar.join("bat/0.24.0")).unwrap();
        spawn_env_child(&root, &brew, &cellar, "default", None);
        spawn_env_child(
            &root,
            &brew,
            &cellar,
            "override",
            Some("https://mirror.example/api"),
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Executes one isolated child-test subprocess for `env_wrappers_read_process_environment`.
    fn spawn_env_child(root: &Path, brew: &Path, cellar: &Path, mode: &str, api: Option<&str>) {
        let exe = env::current_exe().expect("current_exe");
        let mut cmd = Command::new(&exe);
        cmd.args([
            "--exact",
            "source::homebrew::tests::env_wrappers_read_process_environment",
            "--nocapture",
        ])
        .env("RPMX_BREW_ENV_CHILD", mode)
        .env("RPMX_BREW_BIN", brew)
        .env("RPMX_HOMEBREW_CELLAR", cellar)
        .env("XDG_CACHE_HOME", root.join("xdg"))
        .env("RPMX_USER_STATE_DB", root.join("user.db"))
        .env("RPMX_SYSTEM_STATE_DB", root.join("sys.db"))
        .env_remove("MOCK_BACKEND")
        .env_remove("RPMX_HOMEBREW_API");
        if let Some(v) = api {
            let _ = cmd.env("RPMX_HOMEBREW_API", v);
        }
        assert!(cmd.output().expect("child").status.success());
    }

    /// Verifies `validate_formula_name` enforces length, character, tap, and flag guards.
    #[test]
    fn validates_formula_identifiers() {
        let goods = [
            "  ripgrep  ",
            "python@3.13",
            "gtk+3",
            "foo_bar",
            "oven-sh/bun/bun",
        ];
        assert!(
            goods
                .into_iter()
                .all(|g| validate_formula_name(g).as_deref() == Ok(g.trim()))
        );
        let bads = [
            "",
            "   ",
            "-f",
            "--cask",
            "../jq",
            "a..b",
            "foo bar",
            "homebrew/core",
            "-bad/tap/pkg",
            "owner/-bad/pkg",
            "owner/tap/-bad",
        ];
        assert!(bads.into_iter().all(|b| validate_formula_name(b).is_err()));
        assert!(validate_formula_name(&"a".repeat(128)).is_ok());
        assert!(validate_formula_name(&"a".repeat(129)).is_err());
        assert!(
            validate_formula_name("homebrew/core")
                .unwrap_err()
                .to_string()
                .contains("looks like a tap")
        );
        assert!(
            validate_formula_name("-bad/tap")
                .unwrap_err()
                .to_string()
                .contains("invalid Homebrew formula")
        );
    }

    /// Verifies `validate_tap_name` normalizes `owner/repo` and rejects malformed tap specs.
    #[test]
    fn validates_tap_names() {
        assert_eq!(validate_tap_name("  Oven-Sh/Bun  ").unwrap(), "oven-sh/bun");
        let bads = ["", "noslash", "-bad/tap", "owner/-bad", "a/b/c", "../x"];
        assert!(bads.into_iter().all(|b| validate_tap_name(b).is_err()));
    }

    /// Verifies custom tap `HTTPS` URL validation rejects empty, insecure, control, and spaced inputs.
    #[test]
    fn validates_optional_tap_urls() {
        assert_eq!(validate_optional_tap_url(None).unwrap(), None);
        assert_eq!(validate_optional_tap_url(Some("   ")).unwrap(), None);
        assert!(validate_optional_tap_url(Some("https://")).is_err());
        assert!(validate_optional_tap_url(Some("https://example.com/a b")).is_err());
        assert!(validate_optional_tap_url(Some("https://example.com/a\x00b")).is_err());
        assert!(validate_optional_tap_url(Some("http://insecure.invalid/repo")).is_err());
        assert_eq!(
            validate_optional_tap_url(Some("  https://github.com/oven-sh/homebrew-bun  "))
                .unwrap()
                .as_deref(),
            Some("https://github.com/oven-sh/homebrew-bun")
        );
    }

    /// Verifies cache reads and writes enforce size caps, `TTL` expiry boundaries, and cleanup.
    #[test]
    fn reads_and_writes_formula_cache_with_expiry_and_size_caps() {
        let (root, _) = test_paths("cache-limits", false);
        let cache = root.join("sub/formulae.json");
        assert_eq!(read_fresh_formula_index_cache(&root), None);
        assert_eq!(read_fresh_formula_index_cache(&cache), None);

        write_formula_index_cache_with(&cache, "123456", 5);
        assert!(!cache.exists());
        write_formula_index_cache_with(&cache, "12345", 5);
        assert_eq!(fs::read_to_string(&cache).unwrap(), "12345");

        let mtime = fs::metadata(&cache).unwrap().modified().unwrap();
        assert_eq!(
            read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime + Duration::from_secs(3600))
                .as_deref(),
            Some("12345")
        );
        assert_eq!(
            read_fresh_formula_index_cache_with(&cache, 4, 3600, mtime),
            None
        );
        assert_eq!(
            read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime + Duration::from_secs(3601)),
            None
        );
        assert_eq!(
            read_fresh_formula_index_cache_with(&cache, 5, 3600, mtime - Duration::from_secs(10)),
            None
        );
        assert_eq!(
            read_fresh_formula_index_cache(&cache).as_deref(),
            Some("12345")
        );

        let dir_target = root.join("dir_target");
        fs::create_dir_all(&dir_target).unwrap();
        write_formula_index_cache(&dir_target, "[]");
        assert!(
            !root
                .join(format!("dir_target.json.tmp.{}", process::id()))
                .exists()
        );
        write_formula_index_cache(&cache.join("child"), "[]");
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies CLI list, search lines, tap URI mapping, and unique tap parsers.
    #[test]
    fn parses_list_versions_search_lines_and_taps() {
        let versions = parse_brew_list_versions("\norp\npython@3.13 3.13.0 3.13.2\nbat 0.24.0\n");
        assert_eq!(
            versions,
            vec![
                ("bat".into(), "0.24.0".into()),
                ("python@3.13".into(), "3.13.2".into())
            ]
        );

        let installed = HashMap::from([("jq".to_owned(), "1.7.1".to_owned())]);
        let search =
            parse_brew_search_lines("==> Formulae\n\njq (installed) bat ==> tail\n", &installed);
        assert_eq!(search.len(), 3);
        assert!(search[0].installed);
        assert_eq!(search[0].version.as_deref(), Some("1.7.1"));
        assert!(!search[1].installed);
        assert_eq!(search[2].name, "tail");

        let fifty_five = (0..55)
            .map(|i| format!("pkg{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(parse_brew_search_lines(&fifty_five, &installed).len(), 50);

        assert_eq!(tap_uri("homebrew/core"), "https://formulae.brew.sh");
        assert_eq!(
            tap_uri("owner/homebrew-foo"),
            "https://github.com/owner/homebrew-foo"
        );
        assert_eq!(
            tap_uri("owner/foo"),
            "https://github.com/owner/homebrew-foo"
        );
        assert_eq!(tap_uri("plain"), "https://formulae.brew.sh");

        let taps = parse_brew_taps("\nHomebrew/Core\noven-sh/bun\nOVEN-SH/BUN\n");
        assert_eq!(taps.len(), 2);
        assert_eq!(taps[0].id, "homebrew/core");
        assert_eq!(
            taps[1].uri.as_deref(),
            Some("https://github.com/oven-sh/homebrew-bun")
        );
        assert_eq!(taps[1].source.as_deref(), Some("homebrew"));
    }

    /// Verifies formula index ranking, disabled filtering, result limits, and 32 MiB byte cap.
    #[test]
    fn matches_and_filters_formula_index_entries() {
        let installed = HashMap::from([("bat".to_owned(), "0.24.0".to_owned())]);
        let json = r#"[
            {"name":"skip","disabled":true,"versions":{"stable":"1.0"}},
            {"versions":{"stable":"1.0"}},
            {"name":"libbat","versions":{"stable":"0.1"},"desc":" unrelated "},
            {"name":"other","versions":{"stable":"0.2"},"desc":" Bat helper "},
            {"name":"bat-extras","versions":{"stable":"0.3"}},
            {"name":"bat","versions":{"stable":"0.25"}}
        ]"#;
        let hits = filter_formula_index_json(json, "BAT", &installed).unwrap();
        let names: Vec<&str> = hits.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["bat", "bat-extras", "libbat", "other"]);
        assert_eq!(hits[0].version.as_deref(), Some("0.24.0"));
        assert!(hits[0].installed);
        assert_eq!(hits[1].version.as_deref(), Some("0.3"));

        assert_eq!(
            filter_formula_index_json(json, "", &installed)
                .unwrap()
                .len(),
            4
        );
        assert!(filter_formula_index_json("{bad", "bat", &installed).is_err());

        let many: Vec<String> = (0..55)
            .map(|i| format!(r#"{{"name":"bat{i}","versions":{{"stable":"1"}}}}"#))
            .collect();
        let arr_json = format!("[{}]", many.join(","));
        assert_eq!(
            filter_formula_index_json(&arr_json, "bat", &installed)
                .unwrap()
                .len(),
            50
        );

        let exact_cap = format!("{}[]", " ".repeat(MAX_FORMULA_INDEX_BYTES - 2));
        assert_eq!(
            filter_formula_index_json(&exact_cap, "bat", &installed).unwrap(),
            Vec::new()
        );
        let over_cap = " ".repeat(MAX_FORMULA_INDEX_BYTES + 1);
        assert!(filter_formula_index_json(&over_cap, "bat", &installed).is_err());
    }

    /// Verifies `offline_formula_details` and `formula_value_to_details` metadata extraction.
    #[test]
    fn parses_offline_and_formula_value_details() {
        assert!(offline_formula_details("jq", None, None).is_err());
        let off = offline_formula_details("jq", Some(("jq".into(), "1.7".into())), None).unwrap();
        assert_eq!(off.repo.as_deref(), Some("homebrew/core"));
        assert!(formula_value_to_details(&serde_json::json!({}), false).is_none());

        let d1 = formula_value_to_details(
            &serde_json::json!({"name":"jq","desc":" Json ","installed":[{"version":"1.6"}],"tap":"homebrew/core","license":"MIT"}),
            false,
        )
        .unwrap();
        assert_eq!(d1.version, "1.6");
        assert!(d1.installed);
        assert_eq!(d1.summary.as_deref(), Some("Json"));
        assert_eq!(d1.repo.as_deref(), Some("homebrew/core"));
        assert_eq!(d1.license.as_deref(), Some("MIT"));

        let d2 = formula_value_to_details(
            &serde_json::json!({"name":"bat","homepage":"https://bat.dev"}),
            true,
        )
        .unwrap();
        assert_eq!(d2.version, "latest");
        assert!(d2.installed);
        assert_eq!(d2.repo.as_deref(), Some("https://bat.dev"));
    }

    /// Verifies `parse_brew_info_v2`, `parse_single_formula_api_json`, and `parse_brew_outdated_v2`.
    #[test]
    fn parses_brew_info_v2_single_api_and_outdated_v2() {
        assert!(parse_brew_info_v2("{", false).is_err());
        assert!(
            parse_brew_info_v2(r#"{"formulae":[]}"#, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            parse_brew_info_v2(r#"{"formulae":[{"name":"jq"}]}"#, false)
                .unwrap()
                .unwrap()
                .name,
            "jq"
        );
        assert!(parse_single_formula_api_json("{", "jq", false).is_err());
        assert!(parse_single_formula_api_json("{}", "jq", false).is_err());
        assert_eq!(
            parse_single_formula_api_json(r#"{"name":"jq"}"#, "jq", true)
                .unwrap()
                .name,
            "jq"
        );

        assert!(parse_brew_outdated_v2("{").is_err());
        assert_eq!(parse_brew_outdated_v2("{}").unwrap(), Vec::new());
        let outdated = parse_brew_outdated_v2(
            r#"{"formulae":[{},{"name":"a","installed_versions":["1","2"],"current_version":"3"},{"name":"b","installed_versions":[],"current_version":"4"},{"name":"c"}]}"#,
        )
        .unwrap();
        assert_eq!(outdated.len(), 3);
        assert_eq!(outdated[0].version.as_deref(), Some("2 -> 3"));
        assert_eq!(outdated[1].version.as_deref(), Some("4"));
        assert_eq!(outdated[2].version, None);
    }

    /// Verifies `Cellar` scanning skips hidden/empty/file entries and powers offline search/list/info.
    #[test]
    fn scans_cellar_offline_for_list_search_and_info() {
        let (root, paths) = test_paths("cellar-offline", true);
        let cellar = paths.cellar_dir.as_ref().unwrap();
        fs::create_dir_all(cellar.join(".hidden/1.0")).unwrap();
        fs::create_dir_all(cellar.join("empty_pkg")).unwrap();
        fs::write(cellar.join("stray_file"), "x").unwrap();
        let jq_old = cellar.join("jq/1.7.0");
        let jq_new = cellar.join("jq/1.7.1");
        fs::create_dir_all(&jq_old).unwrap();
        fs::create_dir_all(&jq_new).unwrap();
        fs::create_dir_all(cellar.join("jq/.meta")).unwrap();
        fs::write(cellar.join("jq/README"), "x").unwrap();
        fs::write(
            jq_new.join("INSTALL_RECEIPT.json"),
            r#"{"source":{"tap":"oven-sh/bun"}}"#,
        )
        .unwrap();
        fs::create_dir_all(cellar.join("bat/0.24.0")).unwrap();

        let runner = StubRunner::new(Vec::new());
        let provider = HomebrewProvider::with_paths(paths, &runner).with_offline(true);
        let installed = provider.list(ListFilter::Installed).unwrap();
        assert_eq!(
            installed
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["bat", "jq"]
        );
        assert_eq!(installed[1].version.as_deref(), Some("1.7.1"));
        assert_eq!(provider.list(ListFilter::Updates).unwrap(), Vec::new());
        assert_eq!(provider.search("JQ").unwrap().len(), 1);
        assert_eq!(provider.search("").unwrap().len(), 2);
        assert_eq!(provider.search("zzz").unwrap(), Vec::new());
        assert!(provider.search("-flag").is_err());
        let details = provider.info("oven-sh/bun/JQ").unwrap();
        assert_eq!(details.repo.as_deref(), Some("oven-sh/bun"));
        assert!(provider.info("missing").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `HomebrewProvider` without `brew` binary returns empty lists and propagates `curl` errors.
    #[test]
    fn online_provider_without_brew_handles_empty_lists_and_curl_errors() {
        let (root, mut paths) = test_paths("online-nobrew", false);
        paths.cellar_dir = None;
        let runner = StubRunner::new(vec![
            fail_call("curl", 22, "err"),
            fail_call("curl", 22, "err"),
        ]);
        let provider = HomebrewProvider::with_paths(paths, &runner);
        assert_eq!(provider.id(), "homebrew");
        assert!(!provider.requires_elevation_for(&MutatingOp::Install {
            target: "bat".to_owned(),
        }));
        assert_eq!(provider.list(ListFilter::Installed).unwrap(), Vec::new());
        assert_eq!(provider.list(ListFilter::Updates).unwrap(), Vec::new());
        assert_eq!(provider.sources_list().unwrap(), Vec::new());
        assert!(provider.search("jq").is_err());
        assert!(provider.info("jq").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies online `search` and `info` exact CLI arguments and `curl` fallback paths.
    #[test]
    fn online_search_and_info_cover_brew_and_curl_fallbacks() {
        let (root, mut paths) = test_paths("online-search-info", true);
        paths.cellar_dir = None;
        let runner = StubRunner::new(vec![
            ok_call("brew", "jq 1.7.1\n"),
            ok_call(
                "curl",
                r#"[{"name":"jq","versions":{"stable":"1.7.1"},"desc":"JSON"}]"#,
            ),
            ok_call("brew", "jq 1.7.1\n"),
            ok_call(
                "brew",
                r#"{"formulae":[{"name":"jq","versions":{"stable":"1.7.1"}}]}"#,
            ),
            ok_call("brew", "jq 1.7.1\n"),
            fail_call("brew", 1, "no formula"),
            ok_call("curl", r#"{"name":"bat","versions":{"stable":"0.25"}}"#),
        ]);
        let p = HomebrewProvider::with_paths(paths, &runner);
        assert_eq!(p.search("jq").unwrap().len(), 1);
        assert_eq!(p.info("jq").unwrap().name, "jq");
        assert_eq!(p.info("bat").unwrap().name, "bat");
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].args, vec!["list", "--formula", "--versions"]);
        assert_eq!(
            calls[1].args,
            vec!["-fsSL", "https://formulae.brew.sh/api/formula.json"]
        );
        assert_eq!(
            calls[3].args,
            vec!["info", "--json=v2", "--formula", "--", "jq"]
        );
        assert_eq!(
            calls[6].args,
            vec!["-fsSL", "https://formulae.brew.sh/api/formula/bat.json"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies online `list(Updates)` and `sources_list` issue exact `brew` CLI arguments.
    #[test]
    fn online_list_updates_and_sources_list_verify_exact_args() {
        let (root, mut paths) = test_paths("online-list-tap", true);
        paths.cellar_dir = None;
        let runner = StubRunner::new(vec![
            ok_call(
                "brew",
                r#"{"formulae":[{"name":"jq","installed_versions":["1.7"],"current_version":"1.7.1"}]}"#,
            ),
            ok_call("brew", "oven-sh/bun\n"),
        ]);
        let p = HomebrewProvider::with_paths(paths, &runner);
        assert_eq!(
            p.list(ListFilter::Updates).unwrap()[0].version.as_deref(),
            Some("1.7 -> 1.7.1")
        );
        assert_eq!(p.sources_list().unwrap().len(), 2);
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].args, vec!["outdated", "--json=v2", "--formula"]);
        assert_eq!(calls[1].args, vec!["tap"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `prepare_homebrew_op` builds valid package CLI arguments and enforces offline mode.
    #[test]
    fn prepares_valid_package_ops_and_offline_blocks() {
        let inst = vec![("bat".into(), "0.24".into()), ("jq".into(), "1.7".into())];
        let blocked = [
            MutatingOp::Install {
                target: "jq".into(),
            },
            MutatingOp::Update { pkg: None },
            MutatingOp::SourceAdd {
                name: "a/b".into(),
                uri: None,
            },
        ];
        assert!(
            blocked
                .into_iter()
                .all(|op| prepare_homebrew_op(&op, true, &inst).is_err())
        );
        let bulk = prepare_homebrew_op(&MutatingOp::Update { pkg: None }, false, &inst).unwrap();
        assert_eq!(
            bulk.dry_run_args().unwrap(),
            vec!["upgrade", "--dry-run", "--formula", "--", "bat", "jq"]
        );
        assert_eq!(
            bulk.apply_args(),
            vec!["upgrade", "--formula", "--", "bat", "jq"]
        );
        let rm = prepare_homebrew_op(
            &MutatingOp::Remove {
                pkg: "jq".into(),
                delete_data: false,
            },
            true,
            &[],
        )
        .unwrap();
        assert_eq!(rm.dry_run_args(), None);
        assert_eq!(rm.apply_args(), vec!["uninstall", "--formula", "--", "jq"]);
    }

    /// Verifies `prepare_homebrew_op` builds valid `tap` and `untap` CLI arguments.
    #[test]
    fn prepares_valid_tap_and_untap_ops() {
        let tap_op = MutatingOp::SourceAdd {
            name: "A/B".into(),
            uri: Some("https://x.y/z".into()),
        };
        let tap = prepare_homebrew_op(&tap_op, false, &[]).unwrap();
        assert_eq!(tap.dry_run_args(), None);
        assert_eq!(tap.apply_args(), vec!["tap", "a/b", "https://x.y/z"]);
        let untap =
            prepare_homebrew_op(&MutatingOp::SourceRemove { name: "A/B".into() }, true, &[])
                .unwrap();
        assert_eq!(untap.dry_run_args(), None);
        assert_eq!(untap.apply_args(), vec!["untap", "a/b"]);
    }

    /// Verifies `prepare_homebrew_op` rejects empty bulk update, `homebrew/core` `untap`, and unsupported ops.
    #[test]
    fn rejects_unsupported_ops_and_core_untap() {
        assert!(prepare_homebrew_op(&MutatingOp::Update { pkg: None }, false, &[]).is_err());
        assert!(
            prepare_homebrew_op(
                &MutatingOp::SourceRemove {
                    name: "homebrew/core".into()
                },
                false,
                &[]
            )
            .is_err()
        );
        let del_data = MutatingOp::Remove {
            pkg: "jq".into(),
            delete_data: true,
        };
        assert!(
            prepare_homebrew_op(&del_data, false, &[])
                .unwrap_err()
                .to_string()
                .contains("--delete-data")
        );
        assert!(
            prepare_homebrew_op(&MutatingOp::Upgrade, false, &[])
                .unwrap_err()
                .to_string()
                .contains("update --from homebrew")
        );
        let dis = MutatingOp::SourceDisable { name: "a/b".into() };
        assert!(
            prepare_homebrew_op(&dis, false, &[])
                .unwrap_err()
                .to_string()
                .contains("disabled in place")
        );
        let rb = MutatingOp::Rollback { tx_id: None };
        assert!(
            prepare_homebrew_op(&rb, false, &[])
                .unwrap_err()
                .to_string()
                .contains("rollback")
        );
    }

    /// Verifies `plan` and `apply` fail when `brew` is missing and `plan` passes `--dry-run`.
    #[test]
    fn plan_and_apply_reject_missing_brew_and_verify_dry_run() {
        let (root, mut paths) = test_paths("plan-only", false);
        let install = MutatingOp::Install {
            target: "bat".to_owned(),
        };
        let missing_runner = StubRunner::new(Vec::new());
        let missing = HomebrewProvider::with_paths(paths.clone(), &missing_runner);
        assert!(missing.plan(&install).is_err() && missing.apply(&install).is_err());

        paths.brew_bin = Some("brew".to_owned());
        let runner = StubRunner::new(vec![
            ok_call("brew", "Would install bat"),
            ok_call("brew", "Would upgrade jq"),
        ]);
        let p = HomebrewProvider::with_paths(paths, &runner);
        let out = p.plan(&install).unwrap();
        assert!(!out.staged && !out.reboot_required);
        assert!(out.summary.ends_with("(homebrew)") && out.changes.len() == 1);
        let _ = p
            .plan(&MutatingOp::Update {
                pkg: Some("jq".into()),
            })
            .unwrap();
        let _ = p
            .plan(&MutatingOp::Remove {
                pkg: "jq".into(),
                delete_data: false,
            })
            .unwrap();
        let _ = p
            .plan(&MutatingOp::SourceAdd {
                name: "oven-sh/bun".into(),
                uri: None,
            })
            .unwrap();
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].args,
            vec!["install", "--dry-run", "--formula", "--", "bat"]
        );
        assert_eq!(
            calls[1].args,
            vec!["upgrade", "--dry-run", "--formula", "--", "jq"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `apply` executes package and tap lifecycle ops and records `SQLite` history.
    #[test]
    fn apply_executes_all_ops_and_records_sqlite_history() {
        let (root, paths) = test_paths("apply-hist", true);
        let runner = StubRunner::new(vec![
            ok_call("brew", "Installed bat"),
            ok_call("brew", "Upgraded jq"),
            ok_call("brew", "Uninstalled jq"),
            ok_call("brew", "Tapped"),
            ok_call("brew", "Untapped"),
        ]);
        let p = HomebrewProvider::with_paths(paths, &runner);
        assert_eq!(p.history().unwrap(), Vec::new());
        let inst = MutatingOp::Install {
            target: "bat".into(),
        };
        let upd = MutatingOp::Update {
            pkg: Some("jq".into()),
        };
        let rm = MutatingOp::Remove {
            pkg: "jq".into(),
            delete_data: false,
        };
        let add = MutatingOp::SourceAdd {
            name: "oven-sh/bun".into(),
            uri: None,
        };
        let rem = MutatingOp::SourceRemove {
            name: "oven-sh/bun".into(),
        };
        assert!(!p.apply(&inst).unwrap().staged);
        let _ = (
            p.apply(&upd).unwrap(),
            p.apply(&rm).unwrap(),
            p.apply(&add).unwrap(),
            p.apply(&rem).unwrap(),
        );
        assert_eq!(p.history().unwrap().len(), 5);
        assert_eq!(runner.calls.borrow().len(), 5);
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies custom API search handles index HTTP failure gracefully by falling back to `brew search`.
    #[test]
    fn falls_back_to_brew_search_when_formula_api_curl_fails() {
        let (root, paths) = test_paths("fallback", true);
        let runner = StubRunner::new(vec![
            fail_call("curl", 22, "404"),
            ok_call("brew", "==> Formulae\nripgrep\n"),
        ]);
        let provider = HomebrewProvider::with_paths(paths, &runner);
        let res = provider.search(" ripgrep ").unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].name, "ripgrep");
        assert_eq!(res[0].source, "homebrew");
        assert_eq!(
            runner.calls.borrow()[1].args,
            vec!["search", "--formula", "--", "ripgrep"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Verifies `formula_cache` persists formula index results and avoids redundant `curl` calls.
    #[test]
    fn caches_formula_index_into_explicit_temp_path() {
        let (root, mut paths) = test_paths("cache", false);
        let cache = root.join("cache/homebrew-formulae.json");
        paths.formula_cache = Some(cache.clone());
        let index = r#"[{"name":"fd","versions":{"stable":"10.2.0"},"desc":"Fast find"}]"#;
        let runner = StubRunner::new(vec![ok_call("curl", index)]);
        let provider = HomebrewProvider::with_paths(paths, &runner);

        let first = provider.search("fd").unwrap();
        assert_eq!(first.len(), 1);
        assert!(cache.is_file());
        let second = provider.search("fd").unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(runner.calls.borrow().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }
}
