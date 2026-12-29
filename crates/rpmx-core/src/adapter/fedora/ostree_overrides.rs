//! Fedora Atomic (`rpm-ostree`) base package listing and `override` lifecycle operations.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::protection::{
    ensure_not_protected_package, is_protected_system_package, normalize_rpm_package_name,
};
use crate::adapter::{
    ActionOutcome, BackendError, CommandRequest, CommandRunner, PackageSummary, first_non_empty,
    run_checked, strip_rpm_arch, validate_non_flag,
};
use crate::events::PlannedChange;

const REQUESTED_KEYS: [&str; 3] = [
    "requested-packages",
    "requested-local-packages",
    "requested-local-fileoverride-packages",
];

/// Active `rpm-ostree` layered packages, base overrides, and deployment staging state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OstreeOverridesSummary {
    /// Requested layered RPM packages (`requested-packages`, local, and file-override).
    pub layered_packages: Vec<String>,
    /// Base image packages removed via `rpm-ostree override remove`.
    pub base_removals: Vec<String>,
    /// Base image packages replaced with local RPMs via `rpm-ostree override replace`.
    pub base_local_replacements: Vec<String>,
    /// Base image packages replaced from remote repos via `rpm-ostree override replace`.
    pub base_remote_replacements: Vec<String>,
    /// Whether a non-booted staged deployment is awaiting reboot.
    pub staged_pending: bool,
    /// Optional description of the pending staged deployment.
    pub staged_summary: Option<String>,
    /// Whether a non-booted, non-staged deployment is available for rollback.
    pub rollback_available: bool,
}

/// Supported `rpm-ostree override` mutations for Fedora Atomic base packages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OstreeOverrideOp {
    /// Removes one or more base-image packages (`rpm-ostree override remove <pkgs...>`).
    Remove(Vec<String>),
    /// Replaces a base-image package with a local `.rpm` file (`rpm-ostree override replace <path>`).
    Replace(String),
    /// Resets active base removals or replacements (`rpm-ostree override reset <pkgs...>`).
    Reset(Vec<String>),
}

fn extract_str_list(deployment: &Value, key: &str) -> Vec<String> {
    let Some(arr) = deployment[key].as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| {
            v.as_str()
                .or_else(|| v["nevra"].as_str())
                .or_else(|| v["name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn primary_deployment(deployments: &[Value]) -> Option<&Value> {
    deployments
        .iter()
        .find(|d| d["booted"].as_bool() == Some(true))
        .or_else(|| {
            deployments
                .iter()
                .find(|d| d["staged"].as_bool() != Some(true))
        })
        .or_else(|| deployments.first())
}

/// Extracts [`OstreeOverridesSummary`] from `rpm-ostree status --json` payload.
#[must_use]
pub fn build_ostree_overrides_summary(status: &Value) -> OstreeOverridesSummary {
    let deployments = status["deployments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let Some(primary) = primary_deployment(deployments) else {
        return OstreeOverridesSummary::default();
    };

    let mut layered_packages = Vec::new();
    let mut seen_layered = HashSet::new();
    for key in REQUESTED_KEYS {
        for item in extract_str_list(primary, key) {
            if seen_layered.insert(item.clone()) {
                layered_packages.push(item);
            }
        }
    }

    let staged_dep = deployments
        .iter()
        .find(|d| d["staged"].as_bool() == Some(true));
    let staged_summary = staged_dep.map(|d| {
        let ver = d["version"].as_str().unwrap_or("pending");
        format!("Pending staged deployment {ver} (reboot required)")
    });
    let rollback_available = deployments
        .iter()
        .any(|d| d["booted"].as_bool() != Some(true) && d["staged"].as_bool() != Some(true));

    OstreeOverridesSummary {
        layered_packages,
        base_removals: extract_str_list(primary, "base-removals"),
        base_local_replacements: extract_str_list(primary, "base-local-replacements"),
        base_remote_replacements: extract_str_list(primary, "base-remote-replacements"),
        staged_pending: staged_dep.is_some(),
        staged_summary,
        rollback_available,
    }
}

fn parse_rpm_qa_entry(line: &str) -> Option<(String, Option<String>, Option<String>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cols = trimmed.splitn(3, '\t');
    let raw_name = cols.next().map(str::trim).filter(|s| !s.is_empty())?;
    let name = strip_rpm_arch(raw_name);
    let col_val = |opt: Option<&str>| {
        opt.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some((name, col_val(cols.next()), col_val(cols.next())))
}

fn run_rpm_unpriv(
    runner: &dyn CommandRunner,
    args: &[&str],
) -> Option<crate::adapter::CommandOutput> {
    runner
        .run(&CommandRequest {
            program: "rpm".to_owned(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            elevate: false,
        })
        .ok()
}

fn override_changes(action: &str, names: &[String]) -> Vec<PlannedChange> {
    names
        .iter()
        .map(|name| PlannedChange {
            action: action.to_owned(),
            name: name.clone(),
            version: None,
            source: "native".to_owned(),
        })
        .collect()
}

/// Appends non-layered base RPM packages with `scope: Some("base")` when `rpm -qa` succeeds.
pub(crate) fn append_rpm_base_packages(runner: &dyn CommandRunner, pkgs: &mut Vec<PackageSummary>) {
    let Some(out) = run_rpm_unpriv(
        runner,
        &[
            "-qa",
            "--qf",
            "%{NAME}\t%{VERSION}-%{RELEASE}\t%{SUMMARY}\n",
        ],
    ) else {
        return;
    };
    if out.exit_code != 0 || out.stdout.trim().is_empty() {
        return;
    }

    let mut seen: HashSet<String> = pkgs
        .iter()
        .flat_map(|p| {
            [
                p.name.to_ascii_lowercase(),
                normalize_rpm_package_name(&p.name),
            ]
        })
        .collect();
    for line in out.stdout.lines() {
        let Some((name, version, summary)) = parse_rpm_qa_entry(line) else {
            continue;
        };
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        pkgs.push(PackageSummary {
            name,
            version,
            source: "native".to_owned(),
            installed: true,
            summary,
            verified: None,
            scope: Some("base".to_owned()),
        });
    }
}

fn query_rpm_dependents(runner: &dyn CommandRunner, pkg: &str) -> Option<Vec<String>> {
    let out = run_rpm_unpriv(
        runner,
        &["-q", "--whatrequires", "--qf", "%{NAME}\n", "--", pkg],
    )?;
    if out.exit_code != 0 {
        return None;
    }
    let mut deps = Vec::new();
    let mut seen = HashSet::new();
    for line in out.stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed
                .to_ascii_lowercase()
                .starts_with("no package requires")
        {
            continue;
        }
        let dep = strip_rpm_arch(trimmed);
        if validate_non_flag(&dep, "package name").is_ok() && seen.insert(dep.clone()) {
            deps.push(dep);
        }
    }
    Some(deps)
}

/// Best-effort `rpm -q --whatrequires` guard for layered `rpm-ostree uninstall`.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any local reverse-dependent is protected.
pub(crate) fn check_layered_reverse_deps(
    runner: &dyn CommandRunner,
    pkgs: &[String],
) -> Result<(), BackendError> {
    for pkg in pkgs {
        if let Some(deps) = query_rpm_dependents(runner, pkg) {
            for dep in deps {
                if is_protected_system_package(&dep) {
                    let norm = normalize_rpm_package_name(&dep);
                    return Err(BackendError::UnsupportedOp(format!(
                        "refusing to remove `{pkg}`: required by protected critical system package `{norm}`"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn verify_base_pkg_installed(runner: &dyn CommandRunner, pkg: &str) -> Result<(), BackendError> {
    let out = runner.run(&CommandRequest {
        program: "rpm".to_owned(),
        args: vec!["-q".to_owned(), "--".to_owned(), pkg.to_owned()],
        elevate: false,
    })?;
    if out.exit_code != 0 {
        return Err(BackendError::NotFound(format!(
            "base package `{pkg}` is not installed: {}",
            first_non_empty(&out.stderr, &out.stdout)
        )));
    }
    Ok(())
}

fn collect_override_remove_deps(
    runner: &dyn CommandRunner,
    pkg: &str,
    all_deps: &mut Vec<String>,
    seen_deps: &mut HashSet<String>,
) -> Result<(), BackendError> {
    let Some(deps) = query_rpm_dependents(runner, pkg) else {
        return Ok(());
    };
    for dep in deps {
        if is_protected_system_package(&dep) {
            let norm = normalize_rpm_package_name(&dep);
            return Err(BackendError::UnsupportedOp(format!(
                "refusing to override-remove `{pkg}`: required by protected critical system package `{norm}`"
            )));
        }
        if seen_deps.insert(dep.clone()) {
            all_deps.push(dep);
        }
    }
    Ok(())
}

fn plan_override_remove(
    runner: &dyn CommandRunner,
    pkgs: &[String],
) -> Result<ActionOutcome, BackendError> {
    if pkgs.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "override remove requires at least one package name".to_owned(),
        ));
    }
    let mut all_deps = Vec::new();
    let mut seen_deps = HashSet::new();
    for pkg in pkgs {
        validate_non_flag(pkg, "package name")?;
        ensure_not_protected_package(pkg)?;
        verify_base_pkg_installed(runner, pkg)?;
        collect_override_remove_deps(runner, pkg, &mut all_deps, &mut seen_deps)?;
    }
    let dep_note = if all_deps.is_empty() {
        String::new()
    } else {
        format!("; dependents: {}", all_deps.join(", "))
    };
    Ok(ActionOutcome {
        staged: true,
        reboot_required: true,
        summary: format!(
            "Override remove base package(s) {}{dep_note} (staged; reboot required)",
            pkgs.join(", ")
        ),
        changes: override_changes("override-remove", pkgs),
    })
}

fn verify_local_rpm_package_name(
    runner: &dyn CommandRunner,
    rpm_path: &str,
) -> Result<(), BackendError> {
    let Some(out) = run_rpm_unpriv(runner, &["-qp", "--qf", "%{NAME}\n", "--", rpm_path]) else {
        return Err(BackendError::UnsupportedOp(
            "cannot inspect local RPM package header (`rpm -qp` unavailable)".to_owned(),
        ));
    };
    let names: Vec<&str> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if out.exit_code != 0 || names.is_empty() {
        return Err(BackendError::UnsupportedOp(format!(
            "failed inspecting local RPM package `{rpm_path}` (`rpm -qp` exit {})",
            out.exit_code
        )));
    }
    for pkg_name in names {
        ensure_not_protected_package(pkg_name)?;
    }
    Ok(())
}

fn check_rpm_path_shape(rpm_path: &str) -> Result<(&Path, String), BackendError> {
    validate_non_flag(rpm_path, "override replace RPM path")?;
    let path = Path::new(rpm_path);
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing parent traversal in `{rpm_path}`"
        )));
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rpm"))
    {
        return Err(BackendError::UnsupportedOp(format!(
            "override replace requires a local `.rpm` file path, got `{rpm_path}`"
        )));
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        ensure_not_protected_package(stem)?;
    }
    Ok((path, rpm_path.to_owned()))
}

fn verify_regular_canon_rpm(path: &Path, raw: &str) -> Result<std::path::PathBuf, BackendError> {
    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::NotFound(format!("local RPM file not found: {raw}"))
        } else {
            BackendError::Io(format!("failed inspecting local RPM `{raw}`: {err}"))
        }
    })?;
    // `symlink_metadata` uses `lstat`, so `is_file()` is false for symlinks.
    if !meta.is_file() {
        return Err(BackendError::UnsupportedOp(format!(
            "refusing symlink or non-regular file `{raw}`"
        )));
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|err| BackendError::Io(format!("failed resolving `{raw}`: {err}")))?;
    if let Some(stem) = canon.file_stem().and_then(|s| s.to_str()) {
        ensure_not_protected_package(stem)?;
    }
    Ok(canon)
}

fn validate_override_replace_rpm(
    runner: &dyn CommandRunner,
    rpm_path: &str,
) -> Result<std::path::PathBuf, BackendError> {
    let (path, raw) = check_rpm_path_shape(rpm_path)?;
    let canon = verify_regular_canon_rpm(path, &raw)?;
    verify_local_rpm_package_name(runner, &canon.to_string_lossy())?;
    Ok(canon)
}

fn plan_override_replace(
    runner: &dyn CommandRunner,
    rpm_path: &str,
) -> Result<(ActionOutcome, String), BackendError> {
    let canon = validate_override_replace_rpm(runner, rpm_path)?;
    let canon_s = canon.to_string_lossy().into_owned();
    let outcome = ActionOutcome {
        staged: true,
        reboot_required: true,
        summary: format!("Override replace base package with {canon_s} (staged; reboot required)"),
        changes: vec![PlannedChange {
            action: "override-replace".to_owned(),
            name: canon_s.clone(),
            version: None,
            source: "native".to_owned(),
        }],
    };
    Ok((outcome, canon_s))
}

const OVERRIDE_KEYS: [&str; 6] = [
    "base-removals",
    "base-local-replacements",
    "base-remote-replacements",
    "requested-base-removals",
    "requested-base-local-replacements",
    "requested-base-remote-replacements",
];

fn collect_active_override_entries(status: &Value) -> Vec<String> {
    let mut entries = Vec::new();
    let Some(deployments) = status["deployments"].as_array() else {
        return entries;
    };
    for dep in deployments {
        if dep["booted"].as_bool() == Some(true) || dep["staged"].as_bool() == Some(true) {
            for key in OVERRIDE_KEYS {
                entries.extend(extract_str_list(dep, key));
            }
        }
    }
    entries
}

fn plan_override_reset(status: &Value, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
    if pkgs.is_empty() {
        return Err(BackendError::UnsupportedOp(
            "override reset requires at least one package name".to_owned(),
        ));
    }
    let active = collect_active_override_entries(status);
    for pkg in pkgs {
        validate_non_flag(pkg, "package name")?;
        let norm_target = normalize_rpm_package_name(pkg);
        let found = active
            .iter()
            .any(|entry| entry == pkg || normalize_rpm_package_name(entry) == norm_target);
        if !found {
            return Err(BackendError::NotFound(format!(
                "package `{pkg}` has no active rpm-ostree base override"
            )));
        }
    }
    Ok(ActionOutcome {
        staged: true,
        reboot_required: true,
        summary: format!(
            "Reset rpm-ostree base override(s) {} (staged; reboot required)",
            pkgs.join(", ")
        ),
        changes: override_changes("override-reset", pkgs),
    })
}

/// Validates and previews an [`OstreeOverrideOp`] without mutating state.
///
/// # Errors
/// Returns [`BackendError`] on invalid/protected operands, missing targets, or command failure.
pub(crate) fn plan_override(
    runner: &dyn CommandRunner,
    status: &Value,
    op: &OstreeOverrideOp,
) -> Result<ActionOutcome, BackendError> {
    match op {
        OstreeOverrideOp::Remove(pkgs) => plan_override_remove(runner, pkgs),
        OstreeOverrideOp::Replace(rpm_path) => Ok(plan_override_replace(runner, rpm_path)?.0),
        OstreeOverrideOp::Reset(pkgs) => plan_override_reset(status, pkgs),
    }
}

/// Validates and executes an [`OstreeOverrideOp`] via elevated `rpm-ostree override`.
///
/// # Errors
/// Returns [`BackendError`] on validation failure, protection refusal, or backend error.
pub(crate) fn apply_override(
    runner: &dyn CommandRunner,
    status: &Value,
    op: &OstreeOverrideOp,
) -> Result<ActionOutcome, BackendError> {
    let mut args = vec!["override".to_owned()];
    let outcome = match op {
        OstreeOverrideOp::Remove(pkgs) => {
            let out = plan_override_remove(runner, pkgs)?;
            args.push("remove".to_owned());
            args.extend(pkgs.iter().cloned());
            out
        }
        OstreeOverrideOp::Replace(rpm_path) => {
            let (out, canon_s) = plan_override_replace(runner, rpm_path)?;
            args.push("replace".to_owned());
            args.push(canon_s);
            out
        }
        OstreeOverrideOp::Reset(pkgs) => {
            let out = plan_override_reset(status, pkgs)?;
            args.push("reset".to_owned());
            args.extend(pkgs.iter().cloned());
            out
        }
    };
    let _ = run_checked(runner, "rpm-ostree", &args, true)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{CommandOutput, CommandRequest};
    use serde_json::json;

    struct NoopRunner;
    impl CommandRunner for NoopRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn plan_override_reset_allows_inactive_requested_overrides_and_rejects_unknown() {
        let status = json!({
            "deployments": [{
                "booted": true,
                "staged": false,
                "base-removals": [],
                "base-local-replacements": [],
                "base-remote-replacements": [],
                "requested-base-local-replacements": ["foo-1.2-1.fc41.x86_64"],
                "requested-base-remote-replacements": ["bar"],
                "requested-base-removals": ["baz"]
            }]
        });
        for pkg in ["foo", "bar", "baz"] {
            let out = plan_override(
                &NoopRunner,
                &status,
                &OstreeOverrideOp::Reset(vec![pkg.into()]),
            )
            .expect("inactive requested override should be resettable");
            assert_eq!(out.changes[0].action, "override-reset");
            assert_eq!(out.changes[0].name, pkg);
        }
        let err = plan_override(
            &NoopRunner,
            &status,
            &OstreeOverrideOp::Reset(vec!["missing-pkg".into()]),
        )
        .expect_err("unknown package must still fail");
        assert!(matches!(err, BackendError::NotFound(_)));
    }
}
