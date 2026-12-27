//! User-scoped `crates.io` binary [`SourceProvider`] powered by `cargo-binstall`.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked, validate_op,
    validate_query,
};
use crate::events::unix_now_secs;
use crate::source::{SourceProvider, encode_query_component};
use crate::state::{StatePaths, StateScope, StateStore, resolve_state_paths};

const DEFAULT_CRATES_API: &str = "https://crates.io/api/v1";
const CRATES_USER_AGENT: &str = concat!(
    "rpmx/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/aka-0x4C3DD/rpmx)"
);

/// Resolved Cargo binary metadata paths and split `SQLite` state storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoBinstallPaths {
    pub cargo_home: PathBuf,
    pub state: StatePaths,
}

/// Resolves Cargo metadata directory (`$RPMX_CARGO_HOME`, `$CARGO_HOME`, or `~/.cargo`) and state DB paths.
#[must_use]
pub fn resolve_cargo_binstall_paths() -> CargoBinstallPaths {
    let cargo_home = env::var_os("RPMX_CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("CARGO_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cargo"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp/.cargo"));

    CargoBinstallPaths {
        cargo_home,
        state: resolve_state_paths(),
    }
}

/// Validates a `crates.io` package identifier safely before API calls or subprocess invocation.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] for empty, flag-like, path-like, or invalid crate names.
pub fn validate_crate_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    let valid_chars = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains(['/', '\\'])
        || !valid_chars
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid crate identifier `{raw}`"
        )));
    }
    Ok(trimmed.to_owned())
}

/// User-scoped `crates.io` binary provider wrapping `cargo-binstall` and `cargo uninstall`.
pub struct CargoBinstallProvider<'r> {
    paths: CargoBinstallPaths,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> CargoBinstallProvider<'r> {
    /// Creates a provider configured from the active `CARGO_HOME` and state paths.
    #[must_use]
    pub fn from_env(runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths: resolve_cargo_binstall_paths(),
            offline: false,
            runner,
        }
    }

    /// Creates a provider with explicit storage paths and command runner (used in tests).
    #[must_use]
    pub const fn with_paths(paths: CargoBinstallPaths, runner: &'r dyn CommandRunner) -> Self {
        Self {
            paths,
            offline: false,
            runner,
        }
    }

    /// Skips remote `crates.io` API queries when running offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    fn state_store(&self) -> StateStore {
        StateStore::with_paths(
            self.paths.state.user_db.clone(),
            self.paths.state.system_db.clone(),
        )
    }

    fn installed_crates(&self) -> Vec<(String, String)> {
        parse_crates2_json(&self.paths.cargo_home.join(".crates2.json"))
    }
}

impl SourceProvider for CargoBinstallProvider<'_> {
    fn id(&self) -> &'static str {
        "cargo-binstall"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        false
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        if self.offline {
            let needle = query.trim().to_ascii_lowercase();
            return Ok(self
                .installed_crates()
                .into_iter()
                .filter(|(name, _)| {
                    needle.is_empty() || name.to_ascii_lowercase().contains(&needle)
                })
                .map(|(name, version)| PackageSummary {
                    name,
                    version: Some(version),
                    source: "cargo-binstall".to_owned(),
                    installed: true,
                    summary: Some("Installed Cargo binary (~/.cargo/bin)".to_owned()),
                    verified: Some(false),
                    scope: None,
                })
                .collect());
        }
        let installed: HashSet<String> = self
            .installed_crates()
            .into_iter()
            .map(|(n, _)| n.to_ascii_lowercase())
            .collect();
        let url = format!(
            "{}/crates?q={}&per_page=15",
            crates_api_base().trim_end_matches('/'),
            encode_query_component(query.trim())
        );
        let out = run_checked(
            self.runner,
            "curl",
            &[
                "-fsSL".to_owned(),
                "-A".to_owned(),
                CRATES_USER_AGENT.to_owned(),
                url,
            ],
            false,
        )?;
        parse_crates_search_json(&out.stdout, &installed)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let name = validate_crate_name(pkg)?;
        let installed_match = self
            .installed_crates()
            .into_iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&name));
        if self.offline {
            return match installed_match {
                Some((installed_name, version)) => Ok(PackageDetails {
                    name: installed_name,
                    version,
                    source: "cargo-binstall".to_owned(),
                    installed: true,
                    summary: Some("Installed Cargo binary (~/.cargo/bin)".to_owned()),
                    description: None,
                    arch: None,
                    repo: Some("https://crates.io".to_owned()),
                    license: None,
                }),
                None => Err(BackendError::NotFound(name)),
            };
        }
        let url = format!(
            "{}/crates/{}",
            crates_api_base().trim_end_matches('/'),
            encode_query_component(&name)
        );
        let out = run_checked(
            self.runner,
            "curl",
            &[
                "-fsSL".to_owned(),
                "-A".to_owned(),
                CRATES_USER_AGENT.to_owned(),
                url,
            ],
            false,
        )?;
        parse_crates_info_json(&out.stdout, &name, installed_match.is_some())
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        if filter == ListFilter::Updates {
            return Ok(Vec::new());
        }
        Ok(self
            .installed_crates()
            .into_iter()
            .map(|(name, version)| PackageSummary {
                name,
                version: Some(version),
                source: "cargo-binstall".to_owned(),
                installed: true,
                summary: Some("Installed Cargo binary (~/.cargo/bin)".to_owned()),
                verified: Some(false),
                scope: None,
            })
            .collect())
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(vec![RepoSource {
            id: "crates-io".to_owned(),
            name: "crates.io (cargo-binstall)".to_owned(),
            enabled: true,
            uri: Some("https://crates.io".to_owned()),
            source: Some("cargo-binstall".to_owned()),
        }])
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.state_store().read_source_history("cargo-binstall")
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let targets = extract_validated_targets(op, &self.installed_crates())?;
        if matches!(op, MutatingOp::Install { .. } | MutatingOp::Update { .. })
            && let Some(first) = targets.first()
        {
            let _ = run_checked(
                self.runner,
                "cargo-binstall",
                &[
                    "--no-confirm".to_owned(),
                    "--dry-run".to_owned(),
                    first.clone(),
                ],
                false,
            )?;
        }
        let (_action, base_summary, changes) = op_action_and_changes(op, "cargo-binstall");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (cargo-binstall)"),
            changes,
        })
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        let targets = extract_validated_targets(op, &self.installed_crates())?;
        let history_cmd = match op {
            MutatingOp::Install { .. } => {
                let pkg = &targets[0];
                let _ = run_checked(
                    self.runner,
                    "cargo-binstall",
                    &["--no-confirm".to_owned(), pkg.clone()],
                    false,
                )?;
                format!("install {pkg}")
            }
            MutatingOp::Update { .. } => {
                for pkg in &targets {
                    let _ = run_checked(
                        self.runner,
                        "cargo-binstall",
                        &["--no-confirm".to_owned(), pkg.clone()],
                        false,
                    )?;
                }
                format!("update {}", targets.join(" "))
            }
            MutatingOp::Remove { .. } => {
                let pkg = &targets[0];
                let _ = run_checked(
                    self.runner,
                    "cargo",
                    &["uninstall".to_owned(), pkg.clone()],
                    false,
                )?;
                format!("remove {pkg}")
            }
            _ => {
                return Err(BackendError::UnsupportedOp(format!(
                    "operation not supported on `cargo-binstall`: {op:?}"
                )));
            }
        };

        let store = self.state_store();
        let _ = store.record_history(
            StateScope::User,
            "cargo-binstall",
            unix_now_secs(),
            &history_cmd,
            Some("cargo-binstall user binary operation"),
        );

        let (_action, base_summary, changes) = op_action_and_changes(op, "cargo-binstall");
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("{base_summary} (cargo-binstall)"),
            changes,
        })
    }
}

fn crates_api_base() -> String {
    env::var("RPMX_CRATES_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CRATES_API.to_owned())
}

fn extract_validated_targets(
    op: &MutatingOp,
    installed: &[(String, String)],
) -> Result<Vec<String>, BackendError> {
    match op {
        MutatingOp::Remove {
            delete_data: true, ..
        } => Err(BackendError::UnsupportedOp(
            "`cargo-binstall` does not support `--delete-data` user data/cache removal".to_owned(),
        )),
        MutatingOp::Install { target: pkg }
        | MutatingOp::Remove { pkg, .. }
        | MutatingOp::Update { pkg: Some(pkg) } => Ok(vec![validate_crate_name(pkg)?]),
        MutatingOp::Update { pkg: None } => {
            if installed.is_empty() {
                return Err(BackendError::NotFound(
                    "no Cargo crates installed to update".to_owned(),
                ));
            }
            installed
                .iter()
                .map(|(n, _)| validate_crate_name(n))
                .collect()
        }
        _ => Err(BackendError::UnsupportedOp(format!(
            "operation not supported on `cargo-binstall`: {op:?}"
        ))),
    }
}

fn parse_crates2_json(path: &Path) -> Vec<(String, String)> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(installs) = json.get("installs").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in installs.keys() {
        let mut parts = key.split_whitespace();
        if let (Some(name), Some(ver)) = (parts.next(), parts.next()) {
            out.push((name.to_owned(), ver.to_owned()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn parse_crates_search_json(
    stdout: &str,
    installed: &HashSet<String>,
) -> Result<Vec<PackageSummary>, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid crates.io JSON: {e}")))?;
    let Some(items) = val.get("crates").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let Some(name) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let version = item
            .get("max_stable_version")
            .and_then(Value::as_str)
            .or_else(|| item.get("max_version").and_then(Value::as_str))
            .map(str::to_owned);
        let summary = item
            .get("description")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned());
        out.push(PackageSummary {
            name: name.to_owned(),
            version,
            source: "cargo-binstall".to_owned(),
            installed: installed.contains(&name.to_ascii_lowercase()),
            summary,
            verified: Some(false),
            scope: None,
        });
    }
    Ok(out)
}

fn parse_crates_info_json(
    stdout: &str,
    fallback_name: &str,
    installed: bool,
) -> Result<PackageDetails, BackendError> {
    let val: Value = serde_json::from_str(stdout)
        .map_err(|e| BackendError::Io(format!("invalid crates.io crate info JSON: {e}")))?;
    let crate_obj = val
        .get("crate")
        .ok_or_else(|| BackendError::NotFound(fallback_name.to_owned()))?;
    let name = crate_obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(fallback_name)
        .to_owned();
    let version = crate_obj
        .get("max_stable_version")
        .and_then(Value::as_str)
        .or_else(|| crate_obj.get("max_version").and_then(Value::as_str))
        .unwrap_or("latest")
        .to_owned();
    let desc = crate_obj
        .get("description")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned());
    let repo = crate_obj
        .get("repository")
        .and_then(Value::as_str)
        .or_else(|| crate_obj.get("homepage").and_then(Value::as_str))
        .map(str::to_owned);
    let license = val
        .get("versions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|v| v.get("license"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(PackageDetails {
        name,
        version,
        source: "cargo-binstall".to_owned(),
        installed,
        summary: desc.clone(),
        description: desc,
        arch: None,
        repo,
        license,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_json_parsers_and_crate_name_helpers_cover_edges() {
        let empty = HashSet::new();
        assert_eq!(parse_crates_search_json("{}", &empty).unwrap(), Vec::new());
        assert!(parse_crates_search_json("{bad", &empty).is_err());
        assert!(parse_crates_info_json("{}", "bat", false).is_err());
        assert_eq!(
            parse_crates2_json(Path::new("/nonexistent/rpmx-bad-crates2.json")),
            Vec::new()
        );
        for bad in ["-bad", "bad/name", "bad.name", "bad name", ""] {
            assert!(validate_crate_name(bad).is_err(), "expected err: {bad}");
        }
        assert_eq!(
            validate_crate_name(" ripgrep_1 ").ok().as_deref(),
            Some("ripgrep_1")
        );
        assert_ne!(crates_api_base(), "");
    }
}
