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
    runner: &'r dyn CommandRunner,
}

impl<'r> CoprProvider<'r> {
    #[must_use]
    pub const fn new(use_dnf5: bool, runner: &'r dyn CommandRunner) -> Self {
        Self { use_dnf5, runner }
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
        let enabled_ids: HashSet<String> = self
            .sources_list()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.to_ascii_lowercase())
            .collect();

        let base = env::var("RPMX_COPR_API")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_COPR_API.to_owned());
        let url = format!(
            "{}/project/search?query={}",
            base.trim_end_matches('/'),
            encode_query_component(query.trim())
        );

        let out = run_checked(self.runner, "curl", &["-fsSL".to_owned(), url], false)?;
        parse_copr_search_json(&out.stdout, &enabled_ids)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_copr_spec(pkg)?;
        if let Some(local) = self
            .sources_list()?
            .into_iter()
            .find(|r| r.id.eq_ignore_ascii_case(pkg) || r.name.eq_ignore_ascii_case(pkg))
        {
            let hub = local.name.split('/').next().map(str::to_owned);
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
                description: Some(format!("Fedora COPR repository ({})", local.name)),
                arch: None,
                repo: hub,
                license: None,
            });
        }

        let hits = self.search(pkg)?;
        if let Some(hit) = hits.into_iter().find(|h| h.name.eq_ignore_ascii_case(pkg)) {
            return Ok(PackageDetails {
                name: hit.name,
                version: hit.version.unwrap_or_else(|| "available".to_owned()),
                source: "copr".to_owned(),
                installed: hit.installed,
                summary: hit.summary,
                description: None,
                arch: None,
                repo: Some("copr.fedorainfracloud.org".to_owned()),
                license: None,
            });
        }
        Err(BackendError::NotFound(pkg.to_owned()))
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
        let (_action, base_summary, changes) = op_action_and_changes(op, "copr");
        let summary = match op {
            MutatingOp::SourceAdd { .. } => format!("Enable COPR repository {name}"),
            MutatingOp::SourceDisable { .. } => format!("Disable COPR repository {name}"),
            MutatingOp::SourceRemove { .. } => format!("Remove COPR repository {name}"),
            _ => base_summary,
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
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
            name.to_owned(),
        ];
        let _ = run_checked(self.runner, self.dnf_program(), &args, true)?;
        let (_action, _base, changes) = op_action_and_changes(op, "copr");
        let summary = match op {
            MutatingOp::SourceAdd { .. } => format!("Enabled COPR repository {name}"),
            MutatingOp::SourceDisable { .. } => format!("Disabled COPR repository {name}"),
            MutatingOp::SourceRemove { .. } => format!("Removed COPR repository {name}"),
            _ => unreachable!("validated above"),
        };
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary,
            changes,
        })
    }
}

fn validate_copr_mutating_op(op: &MutatingOp) -> Result<&str, BackendError> {
    match op {
        MutatingOp::SourceAdd { name, .. }
        | MutatingOp::SourceDisable { name }
        | MutatingOp::SourceRemove { name } => {
            validate_copr_spec(name)?;
            Ok(name.as_str())
        }
        _ => Err(BackendError::UnsupportedOp(
            "COPR manages repositories (`rpmx sources add|disable|remove --from copr`); manage RPM packages via `native`"
                .to_owned(),
        )),
    }
}

fn validate_copr_spec(spec: &str) -> Result<(), BackendError> {
    let trimmed = spec.trim();
    if trimmed.is_empty()
        || trimmed != spec
        || trimmed.starts_with('-')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains('\0')
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid COPR project spec `{spec}` (expected `owner/project` or `hub/owner/project`)"
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if !matches!(parts.len(), 2 | 3)
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid COPR project spec `{spec}` (expected `owner/project` or `hub/owner/project`)"
        )));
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
        });
    }
    Ok(out)
}
