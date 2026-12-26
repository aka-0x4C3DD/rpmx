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
    use crate::source::ScriptedRunner;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_paths(label: &str) -> (PathBuf, CargoBinstallPaths) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("binstall-{label}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cargo_home = base.join("cargo");
        fs::create_dir_all(&cargo_home).expect("mkdir cargo_home");
        let paths = CargoBinstallPaths {
            cargo_home,
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        };
        (base, paths)
    }

    #[test]
    fn offline_search_info_list_sources_and_json_edge_cases() {
        let (base, paths) = test_paths("offline");
        fs::write(
            paths.cargo_home.join(".crates2.json"),
            r#"{"installs":{"bat 0.25.0 (registry+https://github.com/rust-lang/crates.io-index)":{},"malformed":{}}}"#,
        )
        .expect("write .crates2.json");

        let runner = ScriptedRunner::from_ok(&[]);
        let provider = CargoBinstallProvider::with_paths(paths.clone(), &runner).with_offline(true);
        assert_eq!(provider.id(), "cargo-binstall");
        assert!(!provider.requires_elevation_for(&MutatingOp::Upgrade));

        assert_eq!(provider.search("bat").expect("offline search").len(), 1);
        assert_eq!(provider.search("nonexistent").expect("miss"), Vec::new());
        assert_eq!(
            provider.info("bat").expect("offline info").version,
            "0.25.0"
        );
        assert!(matches!(
            provider.info("missing"),
            Err(BackendError::NotFound(_))
        ));
        assert_eq!(
            provider
                .list(ListFilter::Installed)
                .expect("installed")
                .len(),
            1
        );
        assert_eq!(
            provider.list(ListFilter::Updates).expect("updates"),
            Vec::new()
        );

        let sources = provider.sources_list().expect("sources");
        assert_eq!(sources[0].id, "crates-io");

        assert_eq!(
            parse_crates_search_json("{}", &HashSet::new()).expect("empty"),
            Vec::new()
        );
        assert!(parse_crates_search_json("{bad", &HashSet::new()).is_err());
        assert!(parse_crates_info_json("{}", "bat", false).is_err());
        assert_eq!(parse_crates2_json(&base.join("bad.json")), Vec::new());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn online_search_and_info_parse_crates_io_metadata() {
        let (base, paths) = test_paths("ops-query");
        fs::write(
            paths.cargo_home.join(".crates2.json"),
            r#"{"installs":{"fd-find 10.0.0":{}}}"#,
        )
        .expect("write .crates2.json");

        let search_json = r#"{"crates":[{"id":"fd-find","max_version":"10.2.0","description":" fast finder "},{"no_id":1}]}"#;
        let info_json = r#"{"crate":{"id":"ripgrep","max_version":"14.1.0","homepage":"https://example.invalid/rg","description":" grep "},"versions":[{"license":"MIT"}]}"#;
        let runner = ScriptedRunner::from_ok(&[search_json, info_json]);
        let provider = CargoBinstallProvider::with_paths(paths, &runner);

        let found = provider.search("fd").expect("online search");
        assert_eq!(found.len(), 1);
        assert!(found[0].installed);
        let details = provider.info("ripgrep").expect("online info");
        assert_eq!(details.version, "14.1.0");
        assert_eq!(details.license.as_deref(), Some("MIT"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn online_apply_and_plan_cover_supported_mutations_and_reject_unsupported() {
        let (base, paths) = test_paths("ops-mutate");
        fs::write(
            paths.cargo_home.join(".crates2.json"),
            r#"{"installs":{"fd-find 10.0.0":{}}}"#,
        )
        .expect("write .crates2.json");
        let runner = ScriptedRunner::from_ok(&["", "", "", "", ""]);
        let provider = CargoBinstallProvider::with_paths(paths, &runner);

        let plan = provider
            .plan(&MutatingOp::Install {
                target: "ripgrep".into(),
            })
            .expect("plan install");
        assert!(plan.summary.contains("cargo-binstall"));
        for op in [
            MutatingOp::Install {
                target: "ripgrep".into(),
            },
            MutatingOp::Update { pkg: None },
            MutatingOp::Update {
                pkg: Some("fd-find".into()),
            },
            MutatingOp::Remove {
                pkg: "fd-find".into(),
                delete_data: false,
            },
        ] {
            provider.apply(&op).expect("apply supported op");
        }
        assert!(matches!(
            provider.apply(&MutatingOp::Remove {
                pkg: "fd-find".into(),
                delete_data: true,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            provider.apply(&MutatingOp::Upgrade),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert_ne!(provider.history().expect("history"), Vec::new());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_installed_update_none_and_invalid_names_return_errors() {
        let (base, paths) = test_paths("empty");
        let runner = ScriptedRunner::from_ok(&[]);
        let provider = CargoBinstallProvider::with_paths(paths, &runner);
        assert!(matches!(
            provider.plan(&MutatingOp::Update { pkg: None }),
            Err(BackendError::NotFound(_))
        ));
        assert!(validate_crate_name("-bad").is_err());
        assert!(validate_crate_name("bad/name").is_err());
        assert!(validate_crate_name("bad.name").is_err());
        assert!(validate_crate_name("bad name").is_err());
        assert!(validate_crate_name("").is_err());
        assert_eq!(
            validate_crate_name(" ripgrep_1 ").ok().as_deref(),
            Some("ripgrep_1")
        );
        assert_ne!(crates_api_base(), "");
        let _ = fs::remove_dir_all(&base);
    }
}
