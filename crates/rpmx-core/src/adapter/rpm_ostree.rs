//! Fedora immutable/atomic package adapter (`rpm-ostree`).

use std::collections::HashSet;

use serde_json::Value;

use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, DistroAdapter, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty,
    op_action_and_changes, query_rpm_whatprovides, reject_delete_data_if_requested, run_checked,
    validate_non_flag, validate_op, validate_query,
};
use crate::distro::PackageManager;

/// Adapter for Fedora Atomic variants (`rpm-ostree`).
pub struct RpmOstreeAdapter<'r> {
    runner: &'r dyn CommandRunner,
}

impl<'r> RpmOstreeAdapter<'r> {
    #[must_use]
    pub const fn new(runner: &'r dyn CommandRunner) -> Self {
        Self { runner }
    }

    fn status_json(&self) -> Result<Value, BackendError> {
        let args = vec!["status".to_owned(), "--json".to_owned()];
        let out = run_checked(self.runner, "rpm-ostree", &args, false)?;
        serde_json::from_str(&out.stdout)
            .map_err(|e| BackendError::Io(format!("invalid rpm-ostree JSON: {e}")))
    }

    fn build_mutating_args(op: &MutatingOp, preview: bool) -> Result<Vec<String>, BackendError> {
        let args = match op {
            MutatingOp::Install { target } => {
                vec!["install".to_owned(), "-y".to_owned(), target.clone()]
            }
            MutatingOp::Remove { pkg, .. } => {
                vec!["uninstall".to_owned(), "-y".to_owned(), pkg.clone()]
            }
            MutatingOp::Update { pkg: Some(pkg) } => {
                return Err(BackendError::UnsupportedOp(format!(
                    "rpm-ostree upgrades the whole deployment rather than single package `{pkg}`; run `rpmx upgrade`"
                )));
            }
            MutatingOp::Update { pkg: None } | MutatingOp::Upgrade => {
                let mut v = vec!["upgrade".to_owned()];
                if preview {
                    v.push("--preview".to_owned());
                }
                v
            }
            MutatingOp::Rollback { .. } => vec!["rollback".to_owned()],
            MutatingOp::SourceAdd { .. }
            | MutatingOp::SourceDisable { .. }
            | MutatingOp::SourceRemove { .. } => {
                return Err(BackendError::UnsupportedOp(
                    "repository management is not handled directly by rpm-ostree".to_owned(),
                ));
            }
        };
        Ok(args)
    }

    fn run_allow_unchanged(
        &self,
        args: Vec<String>,
    ) -> Result<crate::adapter::CommandOutput, BackendError> {
        let out = self.runner.run(&CommandRequest {
            program: "rpm-ostree".to_owned(),
            args,
            elevate: false,
        })?;
        if out.exit_code == 0 || out.exit_code == 77 {
            return Ok(out);
        }
        Err(BackendError::CommandFailed {
            program: "rpm-ostree".to_owned(),
            exit_code: out.exit_code,
            stderr: first_non_empty(&out.stderr, &out.stdout),
        })
    }
}

impl DistroAdapter for RpmOstreeAdapter<'_> {
    fn backend(&self) -> PackageManager {
        PackageManager::RpmOstree
    }

    fn is_immutable(&self) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_query(query)?;
        Err(BackendError::UnsupportedOp(
            "remote native search is not supported by rpm-ostree; use `rpmx list --installed` or Flatpak/Phase 2 providers"
                .to_owned(),
        ))
    }

    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        validate_non_flag(target, "provides target")?;
        query_rpm_whatprovides(self.runner, target).ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "rpm-ostree `--provides` only queries locally installed RPMs (`rpm` lookup failed for `{target}`)"
            ))
        })
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        validate_non_flag(pkg, "package name")?;
        let installed = self.list(ListFilter::Installed)?;
        if let Some(found) = installed.into_iter().find(|p| p.name == pkg) {
            return Ok(PackageDetails {
                name: found.name,
                version: found.version.unwrap_or_else(|| "layered".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: Some("Layered package in rpm-ostree deployment".to_owned()),
                description: None,
                arch: None,
                repo: Some("rpm-ostree".to_owned()),
                license: None,
            });
        }
        Err(BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => {
                let status = self.status_json()?;
                let Some(deployments) = status["deployments"].as_array() else {
                    return Ok(Vec::new());
                };
                let target = deployments
                    .iter()
                    .find(|d| d["booted"].as_bool() == Some(true))
                    .or_else(|| deployments.first());
                let Some(deployment) = target else {
                    return Ok(Vec::new());
                };
                let version = deployment["version"].as_str().map(str::to_owned);
                let mut seen = HashSet::new();
                let mut pkgs = Vec::new();
                for field in [
                    "requested-packages",
                    "requested-local-packages",
                    "requested-local-fileoverride-packages",
                ] {
                    if let Some(arr) = deployment[field].as_array() {
                        for name in arr.iter().filter_map(Value::as_str) {
                            if seen.insert(name.to_owned()) {
                                pkgs.push(PackageSummary {
                                    name: name.to_owned(),
                                    version: version.clone(),
                                    source: "native".to_owned(),
                                    installed: true,
                                    summary: Some("Layered rpm-ostree package".to_owned()),
                                });
                            }
                        }
                    }
                }
                Ok(pkgs)
            }
            ListFilter::Updates => {
                let out =
                    self.run_allow_unchanged(vec!["upgrade".to_owned(), "--check".to_owned()])?;
                if out.exit_code == 77 {
                    return Ok(Vec::new());
                }
                let mut items = Vec::new();
                for line in out.stdout.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix("Version:") {
                        items.push(PackageSummary {
                            name: "ostree-deployment".to_owned(),
                            version: Some(rest.trim().to_owned()),
                            source: "native".to_owned(),
                            installed: false,
                            summary: Some("Available rpm-ostree deployment upgrade".to_owned()),
                        });
                    }
                }
                Ok(items)
            }
        }
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Err(BackendError::UnsupportedOp(
            "repository listing is not exposed by rpm-ostree".to_owned(),
        ))
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        let status = self.status_json()?;
        let Some(deployments) = status["deployments"].as_array() else {
            return Ok(Vec::new());
        };
        let records = deployments
            .iter()
            .filter_map(|d| {
                let id = d["id"].as_str()?.to_owned();
                let version = d["version"].as_str().unwrap_or("unknown");
                let booted = d["booted"].as_bool() == Some(true);
                let timestamp = d["timestamp"].as_i64().map(|t| t.to_string());
                Some(HistoryRecord {
                    id,
                    timestamp,
                    command: if booted {
                        "deployment (booted)".to_owned()
                    } else {
                        "deployment".to_owned()
                    },
                    summary: Some(format!("OSTree version {version}")),
                    source: Some("rpm-ostree".to_owned()),
                    rollback_id: None,
                })
            })
            .collect();
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        let args = Self::build_mutating_args(op, true)?;
        // `rpm-ostree install/uninstall --dry-run` requires privileged D-Bus `UpdateDeployment`;
        // keep phase-1 planning unprivileged like `Rollback` and run `upgrade --preview` only for upgrades.
        if matches!(op, MutatingOp::Update { pkg: None } | MutatingOp::Upgrade) {
            let _ = self.run_allow_unchanged(args)?;
        }
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(ActionOutcome {
            staged: true,
            reboot_required: true,
            summary: format!("{summary} (staged; reboot required)"),
            changes,
        })
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        let args = Self::build_mutating_args(op, false)?;
        let _ = run_checked(self.runner, "rpm-ostree", &args, true)?;
        let (_action, summary, changes) = op_action_and_changes(op, "native");
        Ok(ActionOutcome {
            staged: true,
            reboot_required: true,
            summary: format!("{summary} (staged; reboot required)"),
            changes,
        })
    }
}
