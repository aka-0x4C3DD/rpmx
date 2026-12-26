//! Fedora COPR [`SourceProvider`] wrapping `dnf copr` and COPR API v3 search.

use std::collections::HashSet;
use std::env;

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource, op_action_and_changes, run_checked, validate_query,
};
use crate::source::{SourceProvider, encode_query_component};

const DEFAULT_COPR_API: &str = "https://copr.fedorainfracloud.org/api_3";

/// Fedora COPR repository provider (`dnf copr` + COPR API v3).
pub struct CoprProvider<'r> {
    use_dnf5: bool,
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> CoprProvider<'r> {
    /// Creates a new COPR source provider backed by `runner`.
    #[must_use]
    pub const fn new(use_dnf5: bool, runner: &'r dyn CommandRunner) -> Self {
        Self {
            use_dnf5,
            offline: false,
            runner,
        }
    }

    /// Skips remote COPR API queries when running offline.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    const fn dnf_program(&self) -> &'static str {
        if self.use_dnf5 { "dnf5" } else { "dnf" }
    }
}

impl SourceProvider for CoprProvider<'_> {
    fn id(&self) -> &'static str {
        "copr"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        if self.offline {
            return Ok(Vec::new());
        }
        let enabled_ids: HashSet<String> = self
            .sources_list()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.to_ascii_lowercase())
            .collect();

        let base = copr_api_base();
        let url = format!(
            "{}/project/search?query={}",
            base.trim_end_matches('/'),
            encode_query_component(query.trim())
        );

        let out = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false)?;
        parse_copr_search_json(&out.stdout, &enabled_ids)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        let spec = normalize_copr_spec(pkg)?;

        if let Some(local) = self
            .sources_list()?
            .into_iter()
            .find(|r| r.id.eq_ignore_ascii_case(&spec) || r.name.eq_ignore_ascii_case(&spec))
        {
            let pkg_note = self.project_packages_note(&spec);
            let hub = local.name.split('/').next().map(str::to_owned);
            let base_desc = format!("Fedora COPR repository ({})", local.name);
            let description = Some(match pkg_note {
                Some(pkgs) => format!("{base_desc} — {pkgs}"),
                None => base_desc,
            });
            return Ok(PackageDetails {
                name: local.id,
                version: if local.enabled {
                    "enabled".to_owned()
                } else {
                    "disabled".to_owned()
                },
                source: "copr".to_owned(),
                installed: local.enabled,
                summary: local.uri,
                description,
                arch: None,
                repo: hub,
                license: None,
            });
        }

        let hits = self.search(&spec)?;
        if let Some(hit) = hits
            .into_iter()
            .find(|h| h.name.eq_ignore_ascii_case(&spec))
        {
            let pkg_note = self.project_packages_note(&spec);
            return Ok(PackageDetails {
                name: hit.name,
                version: hit.version.unwrap_or_else(|| "available".to_owned()),
                source: "copr".to_owned(),
                installed: hit.installed,
                summary: hit.summary,
                description: pkg_note,
                arch: None,
                repo: Some("copr.fedorainfracloud.org".to_owned()),
                license: None,
            });
        }
        Err(BackendError::NotFound(spec))
    }

    fn list(&self, _filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "use `rpmx sources list --from copr` to list configured COPR repositories; COPR RPM packages appear in `native`"
                .to_owned(),
        ))
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        let out = run_checked(
            self.runner,
            self.dnf_program(),
            &["copr".to_owned(), "list".to_owned()],
            false,
        )?;
        Ok(parse_copr_list(&out.stdout))
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "COPR repository transactions appear in native dnf history".to_owned(),
        ))
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let name = validate_copr_mutating_op(op)?;
        let _ = self.sources_list()?;
        Ok(copr_outcome(op, &name, false))
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let name = validate_copr_mutating_op(op)?;
        let subcmd = match op {
            MutatingOp::SourceAdd { .. } => "enable",
            MutatingOp::SourceDisable { .. } => "disable",
            MutatingOp::SourceRemove { .. } => "remove",
            _ => unreachable!("validated above"),
        };
        let args = vec![
            "-y".to_owned(),
            "copr".to_owned(),
            subcmd.to_owned(),
            name.clone(),
        ];
        let _ = run_checked(self.runner, self.dnf_program(), &args, true)?;
        Ok(copr_outcome(op, &name, true))
    }
}

fn copr_api_base() -> String {
    env::var("RPMX_COPR_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_COPR_API.to_owned())
}

fn copr_outcome(op: &MutatingOp, name: &str, applied: bool) -> ActionOutcome {
    let (_action, base_summary, changes) = op_action_and_changes(op, "copr");
    let (add_verb, dis_verb, rem_verb) = if applied {
        ("Enabled", "Disabled", "Removed")
    } else {
        ("Enable", "Disable", "Remove")
    };
    let summary = match op {
        MutatingOp::SourceAdd { .. } => format!("{add_verb} COPR repository {name}"),
        MutatingOp::SourceDisable { .. } => format!("{dis_verb} COPR repository {name}"),
        MutatingOp::SourceRemove { .. } => format!("{rem_verb} COPR repository {name}"),
        _ => base_summary,
    };
    ActionOutcome {
        staged: false,
        reboot_required: false,
        summary,
        changes,
    }
}

impl CoprProvider<'_> {
    fn project_packages_note(&self, spec: &str) -> Option<String> {
        let api_packages = self.fetch_project_packages(spec);
        (!api_packages.is_empty()).then(|| format!("Packages: {}", api_packages.join(", ")))
    }

    fn fetch_project_packages(&self, spec: &str) -> Vec<String> {
        if self.offline {
            return Vec::new();
        }
        let parts: Vec<&str> = spec.split('/').collect();
        let (owner, project) = match parts.as_slice() {
            [o, p] => (*o, *p),
            [_hub, o, p] => (*o, *p),
            _ => return Vec::new(),
        };
        let base = copr_api_base();
        let url = format!(
            "{}/package/list?ownername={}&projectname={}",
            base.trim_end_matches('/'),
            encode_query_component(owner),
            encode_query_component(project)
        );
        let Ok(out) = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false) else {
            return Vec::new();
        };
        parse_copr_packages_json(&out.stdout)
    }
}

fn parse_copr_packages_json(raw: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = parsed.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn validate_copr_mutating_op(op: &MutatingOp) -> Result<String, BackendError> {
    match op {
        MutatingOp::SourceAdd { name, .. }
        | MutatingOp::SourceDisable { name }
        | MutatingOp::SourceRemove { name } => normalize_copr_spec(name),
        _ => Err(BackendError::UnsupportedOp(
            "COPR manages repositories (`rpmx sources add|disable|remove --from copr`); manage RPM packages via `native`"
                .to_owned(),
        )),
    }
}

/// Normalizes shorthand (`owner/project`, `hub/owner/project`) or browser COPR links
/// into canonical `dnf copr` spec strings.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if the input is malformed, uses non-HTTPS URLs, or traverses paths.
pub fn normalize_copr_spec(spec: &str) -> Result<String, BackendError> {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let clean = rest.split(['?', '#']).next().unwrap_or(rest);
        let (hub, tail) = clean.split_once('/').ok_or_else(|| {
            BackendError::UnsupportedOp(format!("invalid COPR browser URL `{spec}`"))
        })?;
        let copr_path = tail.strip_prefix("coprs/").ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "invalid COPR browser URL `{spec}` (expected `/coprs/<owner>/<project>`)"
            ))
        })?;
        let segs: Vec<&str> = copr_path
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let (owner, project) = if segs.len() >= 3 && segs[0] == "g" {
            (format!("@{}", segs[1]), segs[2].to_owned())
        } else if segs.len() >= 2 && segs[0] != "g" {
            (segs[0].to_owned(), segs[1].to_owned())
        } else {
            return Err(BackendError::UnsupportedOp(format!(
                "invalid COPR browser URL `{spec}`"
            )));
        };
        let normalized = if hub.eq_ignore_ascii_case("copr.fedorainfracloud.org") {
            format!("{owner}/{project}")
        } else {
            format!("{hub}/{owner}/{project}")
        };
        validate_copr_spec(&normalized)?;
        return Ok(normalized);
    }
    if trimmed.starts_with("http://") {
        return Err(BackendError::UnsupportedOp(format!(
            "insecure HTTP COPR URL rejected `{spec}` (use HTTPS or `owner/project`)"
        )));
    }
    validate_copr_spec(trimmed)?;
    Ok(trimmed.to_owned())
}

fn validate_copr_spec(spec: &str) -> Result<(), BackendError> {
    let err = || {
        BackendError::UnsupportedOp(format!(
            "invalid COPR project spec `{spec}` (expected `owner/project` or `hub/owner/project`)"
        ))
    };
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed != spec || trimmed.starts_with('-') {
        return Err(err());
    }
    if trimmed.contains(char::is_whitespace) || trimmed.contains('\0') {
        return Err(err());
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if !matches!(parts.len(), 2 | 3)
        || parts
            .iter()
            .any(|p| p.is_empty() || matches!(*p, "." | ".."))
    {
        return Err(err());
    }
    Ok(())
}

fn parse_copr_list(stdout: &str) -> Vec<RepoSource> {
    let mut repos = Vec::new();
    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (slug, enabled) = if let Some(prefix) = trimmed.strip_suffix("(disabled)") {
            (prefix.trim(), false)
        } else {
            (trimmed, true)
        };
        let parts: Vec<&str> = slug.split('/').collect();
        let (id, uri) = if parts.len() >= 3 {
            let hub = parts[0];
            let owner = parts[1];
            let project = parts[2..].join("/");
            let short = if hub == "copr.fedorainfracloud.org" {
                format!("{owner}/{project}")
            } else {
                slug.to_owned()
            };
            (
                short,
                Some(format!("https://{hub}/coprs/{owner}/{project}/")),
            )
        } else {
            (slug.to_owned(), None)
        };
        repos.push(RepoSource {
            id,
            name: slug.to_owned(),
            enabled,
            uri,
            source: Some("copr".to_owned()),
        });
    }
    repos
}

fn parse_copr_search_json(
    raw: &str,
    enabled_ids: &HashSet<String>,
) -> Result<Vec<PackageSummary>, BackendError> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|e| BackendError::Io(format!("invalid JSON from COPR API: {e}")))?;
    let Some(items) = parsed.get("items").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .get("full_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                let owner = item.get("ownername").and_then(Value::as_str)?;
                let proj = item.get("name").and_then(Value::as_str)?;
                Some(format!("{owner}/{proj}"))
            });
        let Some(name) = name else {
            continue;
        };
        let summary = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let installed = enabled_ids.contains(&name.to_ascii_lowercase());
        out.push(PackageSummary {
            name,
            version: None,
            source: "copr".to_owned(),
            installed,
            summary,
            verified: Some(false),
            scope: None,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::ScriptedRunner;

    #[test]
    fn normalize_copr_spec_and_parsers_cover_hub_group_and_error_cases() {
        assert_eq!(
            normalize_copr_spec("https://copr.fedorainfracloud.org/coprs/g/sig/proj/").unwrap(),
            "@sig/proj"
        );
        assert_eq!(
            normalize_copr_spec("https://my.copr.example/coprs/owner/pkg/?foo=1").unwrap(),
            "my.copr.example/owner/pkg"
        );
        assert!(normalize_copr_spec("http://copr.fedorainfracloud.org/coprs/a/b").is_err());
        assert!(normalize_copr_spec("https://copr.fedorainfracloud.org").is_err());
        assert!(normalize_copr_spec("https://copr.fedorainfracloud.org/about").is_err());
        assert!(normalize_copr_spec("https://copr.fedorainfracloud.org/coprs/onlyone").is_err());
        assert!(normalize_copr_spec("owner/..").is_err());

        let repos = parse_copr_list("\nmy.hub.org/alice/tool (disabled)\nshort-slug\n");
        assert_eq!(repos.len(), 2);
        assert!(!repos[0].enabled);
        assert_eq!(
            repos[0].uri.as_deref(),
            Some("https://my.hub.org/coprs/alice/tool/")
        );
        assert_eq!(repos[1].id, "short-slug");
        assert!(repos[1].uri.is_none());

        assert!(parse_copr_search_json("not-json", &HashSet::new()).is_err());
        assert_eq!(
            parse_copr_search_json("{}", &HashSet::new()).unwrap(),
            Vec::new()
        );
        let parsed = parse_copr_search_json(
            r#"{"items":[{"ownername":"bob","name":"app","description":""},{}]}"#,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "bob/app");
        assert_eq!(parsed[0].summary, None);
    }

    #[test]
    fn copr_provider_handles_disabled_info_fallback_search_list_history_and_plan() {
        let runner = ScriptedRunner::from_ok(&[
            "copr.fedorainfracloud.org/alice/tool (disabled)\n",
            r#"{"items":[{"name":"tool-bin"}]}"#,
        ]);
        let provider = CoprProvider::new(false, &runner);
        assert!(provider.requires_elevation_for(&MutatingOp::SourceDisable {
            name: "alice/tool".into(),
        }));
        assert!(matches!(
            provider.list(ListFilter::Installed),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            provider.history(),
            Err(BackendError::UnsupportedOp(_))
        ));

        let info = provider.info("alice/tool").expect("disabled repo info");
        assert_eq!(info.version, "disabled");
        assert!(!info.installed);
        assert!(info.description.unwrap_or_default().contains("tool-bin"));

        let offline = CoprProvider::new(true, &runner).with_offline(true);
        assert_eq!(
            offline.search("alice").expect("offline search empty"),
            Vec::new()
        );

        let runner_plan = ScriptedRunner::from_ok(&["", ""]);
        let p2 = CoprProvider::new(true, &runner_plan);
        let dis = p2
            .plan(&MutatingOp::SourceDisable {
                name: "alice/tool".into(),
            })
            .expect("plan disable");
        assert!(dis.summary.contains("Disable"));
        let rem = p2
            .plan(&MutatingOp::SourceRemove {
                name: "alice/tool".into(),
            })
            .expect("plan remove");
        assert!(rem.summary.contains("Remove"));
    }

    #[test]
    fn copr_api_base_and_outcome_cover_env_and_all_ops() {
        if let Ok(mode) = env::var("RPMX_COPR_API_CHILD") {
            match mode.as_str() {
                "default" | "blank" => assert_eq!(copr_api_base(), DEFAULT_COPR_API),
                "custom" => {
                    assert_eq!(copr_api_base(), "https://custom.copr.example/api_3");
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let exe = env::current_exe().expect("current test binary");
        let test_name = "source::copr::tests::copr_api_base_and_outcome_cover_env_and_all_ops";
        for (mode, val) in [
            ("default", None),
            ("custom", Some("https://custom.copr.example/api_3")),
            ("blank", Some("   ")),
        ] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["--exact", test_name, "--nocapture"])
                .env("RPMX_COPR_API_CHILD", mode);
            match val {
                Some(v) => {
                    cmd.env("RPMX_COPR_API", v);
                }
                None => {
                    cmd.env_remove("RPMX_COPR_API");
                }
            }
            let out = cmd.output().expect("spawn copr_api_base child");
            assert!(
                out.status.success(),
                "child {mode} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let add = copr_outcome(
            &MutatingOp::SourceAdd {
                name: "alice/tool".into(),
                uri: None,
            },
            "alice/tool",
            false,
        );
        assert_eq!(add.summary, "Enable COPR repository alice/tool");
        assert_eq!(
            copr_outcome(
                &MutatingOp::SourceAdd {
                    name: "alice/tool".into(),
                    uri: None,
                },
                "alice/tool",
                true,
            )
            .summary,
            "Enabled COPR repository alice/tool"
        );
        assert_eq!(
            copr_outcome(
                &MutatingOp::SourceDisable {
                    name: "alice/tool".into(),
                },
                "alice/tool",
                true,
            )
            .summary,
            "Disabled COPR repository alice/tool"
        );
        assert_eq!(
            copr_outcome(
                &MutatingOp::SourceRemove {
                    name: "alice/tool".into(),
                },
                "alice/tool",
                true,
            )
            .summary,
            "Removed COPR repository alice/tool"
        );

        assert!(validate_copr_spec("owner/project").is_ok());
        assert!(validate_copr_spec("hub/owner/project").is_ok());
        for bad in [
            "", " a/b", "a/b ", "-a/b", "a b/c", "a\0/b", "a/b/c/d", "a//b", "a/.", "a/..",
        ] {
            assert!(validate_copr_spec(bad).is_err(), "expected err for {bad:?}");
        }
    }
}
