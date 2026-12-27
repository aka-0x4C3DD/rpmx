//! Fedora immutable/atomic package adapter (`rpm-ostree`).

use std::collections::HashSet;

use serde_json::Value;

use crate::adapter::ostree_overrides::{
    OstreeOverrideOp, OstreeOverridesSummary, append_rpm_base_packages, apply_override,
    build_ostree_overrides_summary, check_layered_reverse_deps, plan_override,
};
use crate::adapter::protection::ensure_all_unprotected;
use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, DistroAdapter, HistoryRecord,
    ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource, first_non_empty,
    op_action_and_changes, query_rpm_whatprovides, reject_delete_data_if_requested, run_checked,
    strip_rpm_arch, validate_non_flag, validate_op, validate_query,
};
use crate::distro::PackageManager;
use crate::events::PlannedChange;

const REQUESTED_FIELDS: [&str; 3] = [
    "requested-packages",
    "requested-local-packages",
    "requested-local-fileoverride-packages",
];

/// Adapter for Fedora Atomic variants (`rpm-ostree`).
pub struct RpmOstreeAdapter<'r> {
    offline: bool,
    runner: &'r dyn CommandRunner,
}

impl<'r> RpmOstreeAdapter<'r> {
    /// Creates a new `rpm-ostree` adapter backed by `runner`.
    #[must_use]
    pub const fn new(runner: &'r dyn CommandRunner) -> Self {
        Self {
            offline: false,
            runner,
        }
    }

    /// Enables cache-only (`-C`) flags on `install` and `upgrade` where `rpm-ostree` supports them.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Returns layered packages, active base overrides, and deployment staging state.
    ///
    /// # Errors
    /// Returns [`BackendError`] if `rpm-ostree status --json` fails or emits invalid JSON.
    pub fn ostree_overrides_summary(&self) -> Result<OstreeOverridesSummary, BackendError> {
        let status = self.status_json()?;
        Ok(build_ostree_overrides_summary(&status))
    }

    /// Validates and plans a Fedora Atomic `rpm-ostree override` operation.
    ///
    /// # Errors
    /// Returns [`BackendError`] on invalid/protected operands, missing targets, or command failure.
    pub fn plan_ostree_override(
        &self,
        op: &OstreeOverrideOp,
    ) -> Result<ActionOutcome, BackendError> {
        let status = if matches!(op, OstreeOverrideOp::Reset(_)) {
            self.status_json()?
        } else {
            Value::Null
        };
        plan_override(self.runner, &status, op)
    }

    /// Validates and executes a Fedora Atomic `rpm-ostree override` operation.
    ///
    /// # Errors
    /// Returns [`BackendError`] on validation failure, protection refusal, or backend error.
    pub fn apply_ostree_override(
        &self,
        op: &OstreeOverrideOp,
    ) -> Result<ActionOutcome, BackendError> {
        let status = if matches!(op, OstreeOverrideOp::Reset(_)) {
            self.status_json()?
        } else {
            Value::Null
        };
        apply_override(self.runner, &status, op)
    }

    fn plan_non_remove(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        let args = self.build_mutating_args(op, true)?;
        if matches!(op, MutatingOp::Rollback { .. }) {
            self.ensure_valid_rollback_if_requested(op)?;
        } else if is_ostree_upgrade_op(op) {
            let _ = self.run_allow_unchanged(args)?;
        }
        Ok(staged_ostree_outcome(op))
    }

    fn status_json(&self) -> Result<Value, BackendError> {
        let args = vec!["status".to_owned(), "--json".to_owned()];
        let out = run_checked(self.runner, "rpm-ostree", &args, false)?;
        serde_json::from_str(&out.stdout)
            .map_err(|e| BackendError::Io(format!("invalid rpm-ostree JSON: {e}")))
    }

    fn build_mutating_args(
        &self,
        op: &MutatingOp,
        preview: bool,
    ) -> Result<Vec<String>, BackendError> {
        let args = match op {
            MutatingOp::Install { target } => {
                let mut v = vec!["install".to_owned()];
                if self.offline {
                    v.push("-C".to_owned());
                }
                v.push("-y".to_owned());
                v.push(target.clone());
                v
            }
            MutatingOp::Remove { pkg, .. } => {
                vec!["uninstall".to_owned(), "-y".to_owned(), pkg.clone()]
            }
            MutatingOp::Update { pkg: Some(pkg) } if pkg != "ostree-deployment" => {
                return Err(BackendError::UnsupportedOp(format!(
                    "rpm-ostree upgrades the whole deployment rather than single package `{pkg}`; run `rpmx upgrade`"
                )));
            }
            MutatingOp::Update { .. } | MutatingOp::Upgrade => {
                let mut v = vec!["upgrade".to_owned()];
                if self.offline {
                    v.push("-C".to_owned());
                }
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

    fn ensure_valid_rollback_if_requested(&self, op: &MutatingOp) -> Result<(), BackendError> {
        if let MutatingOp::Rollback { tx_id } = op {
            let status = self.status_json()?;
            let deployments = status["deployments"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            let _ = validate_rollback_target(deployments, tx_id.as_deref())?;
        }
        Ok(())
    }

    fn list_installed(&self) -> Result<Vec<PackageSummary>, BackendError> {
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
        let mut pkgs = collect_deployment_packages(deployment);
        append_rpm_base_packages(self.runner, &mut pkgs);
        Ok(pkgs)
    }

    fn list_updates(&self) -> Result<Vec<PackageSummary>, BackendError> {
        let mut args = vec!["upgrade".to_owned()];
        if self.offline {
            args.push("-C".to_owned());
        }
        args.push("--check".to_owned());
        let out = self.run_allow_unchanged(args)?;
        if out.exit_code == 77 {
            return Ok(Vec::new());
        }
        Ok(out
            .stdout
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("Version:")
                    .map(|rest| PackageSummary {
                        name: "ostree-deployment".to_owned(),
                        version: Some(rest.trim().to_owned()),
                        source: "native".to_owned(),
                        installed: false,
                        summary: Some("Available rpm-ostree deployment upgrade".to_owned()),
                        verified: None,
                        scope: None,
                    })
            })
            .collect())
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
        let status = self.status_json()?;
        let deployments = status["deployments"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);

        let booted = deployments
            .iter()
            .find(|d| d["booted"].as_bool() == Some(true))
            .or_else(|| {
                deployments
                    .iter()
                    .find(|d| d["staged"].as_bool() != Some(true))
            });
        if let Some(dep) = booted
            && let Some((name, ver)) = find_requested_pkg(dep, pkg)
        {
            return Ok(deployment_package_details(dep, name, ver, false));
        }

        if let Some(staged) = deployments
            .iter()
            .find(|d| d["staged"].as_bool() == Some(true))
            && let Some((name, ver)) = find_requested_pkg(staged, pkg)
        {
            return Ok(deployment_package_details(staged, name, ver, true));
        }

        if let Some(base) = query_rpm_base_info(self.runner, pkg) {
            return Ok(base);
        }
        Err(BackendError::NotFound(pkg.to_owned()))
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        match filter {
            ListFilter::Installed => self.list_installed(),
            ListFilter::Updates => self.list_updates(),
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
        let mut seen_rollback_target = false;
        let records = deployments
            .iter()
            .filter_map(|d| {
                let id = d["id"].as_str()?.to_owned();
                let version = d["version"].as_str().unwrap_or("unknown");
                let booted = d["booted"].as_bool() == Some(true);
                let staged = d["staged"].as_bool() == Some(true);
                let timestamp = d["timestamp"].as_i64().map(|t| t.to_string());
                let command = if booted {
                    "deployment (booted)".to_owned()
                } else if staged {
                    "deployment (staged)".to_owned()
                } else {
                    "deployment".to_owned()
                };
                let rollback_id = if !booted && !staged && !seen_rollback_target {
                    seen_rollback_target = true;
                    Some(id.clone())
                } else {
                    None
                };
                Some(HistoryRecord {
                    rollback_id,
                    id,
                    timestamp,
                    command,
                    summary: Some(format!("OSTree version {version}")),
                    source: Some("rpm-ostree".to_owned()),
                })
            })
            .collect();
        Ok(records)
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.plan_remove_many(std::slice::from_ref(pkg));
        }
        self.plan_non_remove(op)
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        validate_op(op)?;
        reject_delete_data_if_requested(op, self.backend().as_str())?;
        if let MutatingOp::Remove { pkg, .. } = op {
            return self.apply_remove_many(std::slice::from_ref(pkg));
        }
        self.ensure_valid_rollback_if_requested(op)?;
        let args = self.build_mutating_args(op, false)?;
        let _ = run_checked(self.runner, "rpm-ostree", &args, true)?;
        Ok(staged_ostree_outcome(op))
    }

    fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        validate_ostree_remove_targets(pkgs)?;
        let status = self.status_json()?;
        let deployments = status["deployments"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for pkg in pkgs {
            if !deployment_chain_has_pkg(deployments, pkg) {
                return Err(BackendError::NotFound(format!(
                    "package `{pkg}` is not currently requested in rpm-ostree"
                )));
            }
        }
        check_layered_reverse_deps(self.runner, pkgs)?;
        Ok(staged_ostree_remove_outcome(pkgs))
    }

    fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        validate_ostree_remove_targets(pkgs)?;
        check_layered_reverse_deps(self.runner, pkgs)?;
        let mut args = vec!["uninstall".to_owned(), "-y".to_owned()];
        args.extend(pkgs.iter().cloned());
        let _ = run_checked(self.runner, "rpm-ostree", &args, true)?;
        Ok(staged_ostree_remove_outcome(pkgs))
    }

    fn ostree_overrides_summary(&self) -> Option<OstreeOverridesSummary> {
        self.ostree_overrides_summary().ok()
    }

    fn plan_ostree_override(&self, op: &OstreeOverrideOp) -> Result<ActionOutcome, BackendError> {
        Self::plan_ostree_override(self, op)
    }

    fn apply_ostree_override(&self, op: &OstreeOverrideOp) -> Result<ActionOutcome, BackendError> {
        Self::apply_ostree_override(self, op)
    }
}

fn is_ostree_upgrade_op(op: &MutatingOp) -> bool {
    matches!(op, MutatingOp::Update { pkg: None } | MutatingOp::Upgrade)
        || matches!(op, MutatingOp::Update { pkg: Some(p) } if p == "ostree-deployment")
}

fn validate_ostree_remove_targets(pkgs: &[String]) -> Result<(), BackendError> {
    if pkgs.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "remove requires at least one package name".to_owned(),
        ));
    }
    for pkg in pkgs {
        validate_non_flag(pkg, "package name")?;
    }
    ensure_all_unprotected(pkgs)
}

fn deployment_chain_has_pkg(deployments: &[Value], pkg: &str) -> bool {
    let has_active_or_staged = deployments
        .iter()
        .any(|d| d["booted"].as_bool() == Some(true) || d["staged"].as_bool() == Some(true));
    if has_active_or_staged {
        return deployments
            .iter()
            .filter(|d| d["booted"].as_bool() == Some(true) || d["staged"].as_bool() == Some(true))
            .any(|d| deployment_has_requested_pkg(d, pkg));
    }
    deployments
        .first()
        .is_some_and(|d| deployment_has_requested_pkg(d, pkg))
}

fn staged_ostree_remove_outcome(pkgs: &[String]) -> ActionOutcome {
    let summary = if pkgs.len() == 1 {
        format!("Remove {} (staged; reboot required)", pkgs[0])
    } else {
        format!(
            "Remove {} packages ({}) (staged; reboot required)",
            pkgs.len(),
            pkgs.join(", ")
        )
    };
    let changes = pkgs
        .iter()
        .map(|name| PlannedChange {
            action: "remove".to_owned(),
            name: name.clone(),
            version: None,
            source: "native".to_owned(),
        })
        .collect();
    ActionOutcome {
        staged: true,
        reboot_required: true,
        summary,
        changes,
    }
}

fn deployment_package_details(
    dep: &Value,
    name: String,
    ver: Option<String>,
    staged: bool,
) -> PackageDetails {
    let (default_ver, installed, summary, repo) = if staged {
        (
            "staged",
            false,
            "Staged package in pending rpm-ostree deployment (reboot required)",
            "rpm-ostree (staged)",
        )
    } else {
        (
            "layered",
            true,
            "Layered package in rpm-ostree deployment",
            "rpm-ostree",
        )
    };
    PackageDetails {
        name,
        version: ver
            .or_else(|| dep["version"].as_str().map(str::to_owned))
            .unwrap_or_else(|| default_ver.to_owned()),
        source: "native".to_owned(),
        installed,
        summary: Some(summary.to_owned()),
        description: None,
        arch: None,
        repo: Some(repo.to_owned()),
        license: None,
    }
}

fn staged_ostree_outcome(op: &MutatingOp) -> ActionOutcome {
    let (_action, summary, changes) = op_action_and_changes(op, "native");
    ActionOutcome {
        staged: true,
        reboot_required: true,
        summary: format!("{summary} (staged; reboot required)"),
        changes,
    }
}

fn collect_deployment_packages(deployment: &Value) -> Vec<PackageSummary> {
    let version = deployment["version"].as_str().map(str::to_owned);
    let mut seen = HashSet::new();
    let mut pkgs = Vec::new();
    for field in REQUESTED_FIELDS {
        if let Some(arr) = deployment[field].as_array() {
            for name in arr.iter().filter_map(Value::as_str) {
                if seen.insert(name.to_owned()) {
                    pkgs.push(PackageSummary {
                        name: name.to_owned(),
                        version: version.clone(),
                        source: "native".to_owned(),
                        installed: true,
                        summary: Some("Layered rpm-ostree package".to_owned()),
                        verified: None,
                        scope: None,
                    });
                }
            }
        }
    }
    pkgs
}

fn split_rpm_nvra(nevra: &str) -> (String, Option<String>) {
    let without_arch = strip_rpm_arch(nevra);
    if let Some((nv, rel)) = without_arch.rsplit_once('-')
        && let Some((name, ver)) = nv.rsplit_once('-')
        && ver.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return (name.to_owned(), Some(format!("{ver}-{rel}")));
    }
    (without_arch, None)
}

fn entry_matches_pkg(entry: &str, pkg: &str) -> bool {
    entry == pkg || split_rpm_nvra(entry).0 == pkg
}

fn deployment_has_requested_pkg(deployment: &Value, pkg: &str) -> bool {
    REQUESTED_FIELDS.iter().any(|field| {
        deployment[field].as_array().is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|e| entry_matches_pkg(e, pkg))
        })
    })
}

fn find_requested_pkg(deployment: &Value, pkg: &str) -> Option<(String, Option<String>)> {
    for field in REQUESTED_FIELDS {
        if let Some(arr) = deployment[field].as_array() {
            for entry in arr.iter().filter_map(Value::as_str) {
                if entry == pkg {
                    let (_, ver) = split_rpm_nvra(entry);
                    return Some((entry.to_owned(), ver));
                }
                let (name, ver) = split_rpm_nvra(entry);
                if name == pkg {
                    return Some((name, ver));
                }
            }
        }
    }
    None
}

fn validate_rollback_target(
    deployments: &[Value],
    tx_id: Option<&str>,
) -> Result<String, BackendError> {
    let candidates: Vec<&Value> = deployments
        .iter()
        .filter(|d| d["booted"].as_bool() != Some(true) && d["staged"].as_bool() != Some(true))
        .collect();
    let Some(first) = candidates.first() else {
        return Err(BackendError::NotFound(
            "no rollback deployment available in rpm-ostree status".to_owned(),
        ));
    };
    let target_id = first["id"].as_str().unwrap_or("previous").to_owned();
    if let Some(req) = tx_id {
        let matches_dep =
            |d: &Value| d["id"].as_str() == Some(req) || d["checksum"].as_str() == Some(req);
        if matches_dep(first) {
            return Ok(target_id);
        }
        if candidates.iter().skip(1).any(|d| matches_dep(d)) {
            return Err(BackendError::UnsupportedOp(format!(
                "rpm-ostree rollback can only switch to the next rollback deployment `{target_id}`, not `{req}`"
            )));
        }
        return Err(BackendError::NotFound(format!(
            "rpm-ostree rollback deployment `{req}` not found"
        )));
    }
    Ok(target_id)
}

fn query_rpm_base_info(runner: &dyn CommandRunner, pkg: &str) -> Option<PackageDetails> {
    let out = runner
        .run(&CommandRequest {
            program: "rpm".to_owned(),
            args: vec![
                "-q".to_owned(),
                "--qf".to_owned(),
                "%{NAME}\t%{VERSION}-%{RELEASE}\t%{ARCH}\t%{LICENSE}\t%{SUMMARY}\n%{DESCRIPTION}"
                    .to_owned(),
                "--".to_owned(),
                pkg.to_owned(),
            ],
            elevate: false,
        })
        .ok()?;
    if out.exit_code != 0 {
        return None;
    }
    let mut lines = out.stdout.lines();
    let header = lines.next()?;
    let mut cols = header.splitn(5, '\t');
    let name = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let version = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
        .to_owned();
    let arch = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let license = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let summary = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let desc_raw = lines.collect::<Vec<_>>().join("\n");
    let desc_trimmed = desc_raw.trim();
    let description = (!desc_trimmed.is_empty()).then(|| desc_trimmed.to_owned());

    Some(PackageDetails {
        name,
        version,
        source: "native".to_owned(),
        installed: true,
        summary,
        description,
        arch,
        repo: Some("rpm-ostree (base)".to_owned()),
        license,
    })
}
