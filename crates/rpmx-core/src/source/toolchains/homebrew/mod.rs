//! User-scoped `Homebrew` on `Linux` [`SourceProvider`] for `Fedora` and `openSUSE`.

/// Mutating operation translation and argument construction.
mod ops;
/// `Homebrew` `CLI` and formulas `API` `JSON` output parsing.
mod parse;
/// Binary, `Cellar`, formula cache, and `API` path resolution.
mod paths;
/// Input validation helpers for formulas, taps, and tap `URL`s.
mod validate;

#[cfg(test)]
#[path = "tests/ops_tests.rs"]
/// Unit tests for `ops` translation and `validate` input guards.
mod ops_tests;
#[cfg(test)]
#[path = "tests/parse_tests.rs"]
/// Unit tests for `Cellar`, `API` `JSON`, and `CLI` output parsers.
mod parse_tests;
#[cfg(test)]
#[path = "tests/paths_tests.rs"]
/// Unit tests for `paths`, environment wrappers, and cache limits.
mod paths_tests;
#[cfg(test)]
#[path = "tests/provider_tests.rs"]
/// Unit tests for [`HomebrewProvider`] online, offline, `plan`, and `apply` flows.
mod provider_tests;

use std::collections::HashMap;

use crate::adapter::{
    ActionOutcome, BackendError, CommandOptions, CommandOutput, CommandRunner, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, run_checked_with_options,
    validate_op, validate_query,
};
use crate::events::unix_now_secs;
use crate::source::{SourceProvider, encode_query_component};
use crate::state::{StateScope, StateStore};

use ops::{homebrew_outcome, prepare_homebrew_op, run_brew_checked, verify_tap_plan};
use parse::{
    build_installed_search_map, filter_formula_index_json, find_installed_for_spec,
    homebrew_summary, is_curl_http_404, merge_tap_search_hits, offline_formula_details,
    parse_brew_info_v2, parse_brew_list_versions, parse_brew_outdated_v2, parse_brew_search_lines,
    parse_brew_taps, parse_single_formula_api_json,
};
use paths::{
    homebrew_api_base, read_fresh_formula_index_cache, scan_cellar_formulae,
    write_formula_index_cache,
};
use validate::short_formula_name;

pub use paths::{HomebrewPaths, resolve_homebrew_paths};
#[allow(unused_imports)] // Preserved public module re-exports per PR #14 API.
pub use validate::{validate_formula_name, validate_optional_tap_url, validate_tap_name};

/// Fetches a `Homebrew` `JSON` `API` endpoint via `curl` allowing long single-line payloads.
fn run_curl_json(runner: &dyn CommandRunner, url: String) -> Result<CommandOutput, BackendError> {
    let opts = CommandOptions {
        allow_long_stdout_lines: true,
        ..CommandOptions::default()
    };
    run_checked_with_options(runner, "curl", &["-fsSL".to_owned(), url], false, &opts)
}

/// Origin of core search candidates before merging optional third-party tap matches.
enum CoreSearchOutcome {
    /// Results came from `formula_cache` or upstream `formula.json` and may merge third-party taps.
    Index(Vec<PackageSummary>),
    /// Results came from `brew search` fallback, which already includes all tapped repositories.
    CliFallback(Vec<PackageSummary>),
}

/// User-scoped `Homebrew` on `Linux` provider (`brew --formula` and `formulae.brew.sh` index).
pub struct HomebrewProvider<'r> {
    /// Resolved `Homebrew` binary, `Cellar`, cache, and `SQLite` state paths.
    paths: HomebrewPaths,
    /// When `true`, disables network queries and restricts inspection to local `Cellar`.
    offline: bool,
    /// Subprocess runner used for `brew` and `curl` invocations.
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

    /// Invokes `brew` with `args` using `HOMEBREW_NO_ANALYTICS=1`.
    fn run_brew(&self, brew: &str, args: &[&str]) -> Result<CommandOutput, BackendError> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        run_brew_checked(self.runner, brew, &owned)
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
        let out = self.run_brew(brew, &["list", "--formula", "--versions"])?;
        Ok(parse_brew_list_versions(&out.stdout))
    }

    /// Searches using the `brew` `CLI` fallback when the `JSON` formula index is unavailable.
    fn search_via_brew_cli(
        &self,
        brew: &str,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        let out = self.run_brew(brew, &["search", "--formula", "--", query.trim()])?;
        Ok(parse_brew_search_lines(&out.stdout, installed))
    }

    /// Fetches `formula.json` via `curl`, parses first, then updates cache or falls back to `brew search`.
    fn fetch_core_index_or_fallback(
        &self,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<CoreSearchOutcome, BackendError> {
        if let Some(cached) = self
            .paths
            .formula_cache
            .as_deref()
            .and_then(read_fresh_formula_index_cache)
            && let Ok(hits) = filter_formula_index_json(&cached, query, installed)
        {
            return Ok(CoreSearchOutcome::Index(hits));
        }
        let url = format!("{}/formula.json", homebrew_api_base().trim_end_matches('/'));
        match run_curl_json(self.runner, url).and_then(|out| {
            filter_formula_index_json(&out.stdout, query, installed).map(|h| (out.stdout, h))
        }) {
            Ok((stdout, hits)) => {
                if let Some(p) = self.paths.formula_cache.as_deref() {
                    write_formula_index_cache(p, &stdout);
                }
                Ok(CoreSearchOutcome::Index(hits))
            }
            Err(err) => self
                .search_cli_fallback(err, query, installed)
                .map(CoreSearchOutcome::CliFallback),
        }
    }

    /// Merges third-party tap search results when `brew tap` lists any non-core repository.
    fn merge_configured_tap_hits(
        &self,
        core_hits: &mut Vec<PackageSummary>,
        query: &str,
        installed: &HashMap<String, String>,
    ) {
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return;
        };
        let Ok(tap_out) = self.run_brew(brew, &["tap"]) else {
            return;
        };
        let has_third_party = parse_brew_taps(&tap_out.stdout)
            .into_iter()
            .any(|t| t.id != "homebrew/core");
        if has_third_party && let Ok(tap_hits) = self.search_via_brew_cli(brew, query, installed) {
            merge_tap_search_hits(core_hits, tap_hits);
        }
    }

    /// Queries the `Homebrew` formulas `JSON` index, merging configured third-party taps when active.
    fn search_online(
        &self,
        query: &str,
        installed: &HashMap<String, String>,
    ) -> Result<Vec<PackageSummary>, BackendError> {
        match self.fetch_core_index_or_fallback(query, installed)? {
            CoreSearchOutcome::Index(mut core_hits) => {
                self.merge_configured_tap_hits(&mut core_hits, query, installed);
                Ok(core_hits)
            }
            CoreSearchOutcome::CliFallback(hits) => Ok(hits),
        }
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
        let Ok(out) = self.run_brew(brew, &["info", "--json=v2", "--formula", "--", spec]) else {
            return Ok(None);
        };
        parse_brew_info_v2(&out.stdout, installed_local)
    }

    /// Fetches core formula metadata via `curl`, mapping `HTTP 404` to [`BackendError::NotFound`].
    fn fetch_single_formula_api(
        &self,
        spec: &str,
        short: &str,
        installed_local: bool,
    ) -> Result<PackageDetails, BackendError> {
        let url = format!(
            "{}/formula/{}.json",
            homebrew_api_base().trim_end_matches('/'),
            encode_query_component(short)
        );
        let out = match run_curl_json(self.runner, url) {
            Ok(out) => out,
            Err(BackendError::CommandFailed {
                exit_code: 22,
                ref stderr,
                ..
            }) if is_curl_http_404(stderr) => {
                return Err(BackendError::NotFound(spec.to_owned()));
            }
            Err(err) => return Err(err),
        };
        parse_single_formula_api_json(&out.stdout, spec, installed_local)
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
        if self.offline {
            let needle = query.trim().to_ascii_lowercase();
            return Ok(installed_pairs
                .into_iter()
                .filter(|(name, _)| name.to_ascii_lowercase().contains(&needle))
                .map(|(name, ver)| homebrew_summary(name, Some(ver), true, None))
                .collect());
        }
        let installed_map =
            build_installed_search_map(&installed_pairs, self.paths.cellar_dir.as_deref());
        self.search_online(query, &installed_map)
    }

    /// Fetches formula details from `brew info --json=v2`, local `Cellar`, or formulas `API` `JSON`.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let spec = validate_formula_name(pkg)?;
        let short = short_formula_name(&spec);
        let pairs = self.installed_formulae()?;
        let installed_match =
            find_installed_for_spec(&spec, &pairs, self.paths.cellar_dir.as_deref());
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
        if spec.contains('/') {
            return Err(BackendError::UnsupportedOp(format!(
                "cannot fetch metadata for qualified Homebrew formula `{spec}` without `brew`"
            )));
        }
        self.fetch_single_formula_api(&spec, short, installed_match.is_some())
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
        let out = self.run_brew(brew, &["outdated", "--json=v2", "--formula"])?;
        parse_brew_outdated_v2(&out.stdout)
    }

    /// Lists active `Homebrew` taps (`homebrew/core` plus custom tapped repositories).
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let Some(brew) = self.paths.brew_bin.as_deref() else {
            return Ok(Vec::new());
        };
        let out = self.run_brew(brew, &["tap"])?;
        Ok(parse_brew_taps(&out.stdout))
    }

    /// Reads user-scoped `Homebrew` transaction history from `SQLite`.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.state_store().read_source_history("homebrew")
    }

    /// Validates and runs non-destructive `--dry-run` or tap/formula pre-checks before committing `op`.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let brew = self.require_brew()?;
        let prepared = prepare_homebrew_op(op, self.offline, &self.installed_formulae()?)?;
        if let Some(args) = prepared.dry_run_args() {
            let _ = run_brew_checked(self.runner, brew, &args)?;
        } else {
            verify_tap_plan(self.runner, brew, &prepared.kind)?;
        }
        Ok(homebrew_outcome(op))
    }

    /// Executes `op` via `brew` and records the transaction in user `SQLite` history.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let brew = self.require_brew()?;
        let prepared = prepare_homebrew_op(op, self.offline, &self.installed_formulae()?)?;
        let _ = run_brew_checked(self.runner, brew, &prepared.apply_args())?;
        let _ = self.state_store().record_history(
            StateScope::User,
            "homebrew",
            unix_now_secs(),
            &prepared.history_cmd,
            Some("Homebrew Linux formula operation"),
        );
        Ok(homebrew_outcome(op))
    }
}
