//! Pure deployment-status parsing and base-RPM query helpers for `rpm-ostree`.

use std::collections::HashSet;

use serde_json::Value;

use crate::adapter::protection::{ensure_all_unprotected, normalize_rpm_package_name};
use crate::adapter::{
    BackendError, CommandRequest, CommandRunner, MutatingOp, PackageDetails, PackageSummary,
    op_action_and_changes, strip_rpm_arch, validate_non_flag,
};
use crate::events::PlannedChange;

const REQUESTED_FIELDS: [&str; 3] = [
    "requested-packages",
    "requested-local-packages",
    "requested-local-fileoverride-packages",
];

pub(super) fn is_ostree_upgrade_op(op: &MutatingOp) -> bool {
    matches!(op, MutatingOp::Update { pkg: None } | MutatingOp::Upgrade)
        || matches!(op, MutatingOp::Update { pkg: Some(p) } if p == "ostree-deployment")
}

pub(super) fn validate_ostree_remove_targets(pkgs: &[String]) -> Result<(), BackendError> {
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

pub(super) fn deployment_chain_has_pkg(deployments: &[Value], pkg: &str) -> bool {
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

pub(super) fn staged_ostree_remove_outcome(pkgs: &[String]) -> crate::adapter::ActionOutcome {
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
    crate::adapter::ActionOutcome {
        staged: true,
        reboot_required: true,
        summary,
        changes,
    }
}

pub(super) fn deployment_package_details(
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

pub(super) fn staged_ostree_outcome(op: &MutatingOp) -> crate::adapter::ActionOutcome {
    let (_action, summary, changes) = op_action_and_changes(op, "native");
    crate::adapter::ActionOutcome {
        staged: true,
        reboot_required: true,
        summary: format!("{summary} (staged; reboot required)"),
        changes,
    }
}

pub(super) fn collect_deployment_packages(deployment: &Value) -> Vec<PackageSummary> {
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

pub(super) fn find_requested_pkg(
    deployment: &Value,
    pkg: &str,
) -> Option<(String, Option<String>)> {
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

pub(super) fn validate_rollback_target(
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

fn non_empty_col<'a>(cols: &mut impl Iterator<Item = &'a str>) -> Option<String> {
    cols.next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_rpm_base_info_stdout(stdout: &str) -> Option<PackageDetails> {
    let mut lines = stdout.lines();
    let mut cols = lines.next()?.splitn(5, '\t');
    let name = non_empty_col(&mut cols)?;
    let version = non_empty_col(&mut cols).unwrap_or_default();
    let arch = non_empty_col(&mut cols);
    let license = non_empty_col(&mut cols);
    let summary = non_empty_col(&mut cols);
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

pub(super) fn query_rpm_base_info(runner: &dyn CommandRunner, pkg: &str) -> Option<PackageDetails> {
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
    parse_rpm_base_info_stdout(&out.stdout)
}

fn decode_pkg_object(map: &serde_json::Map<String, Value>) -> Option<String> {
    map.get("nevra")
        .or_else(|| map.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn decode_pkg_variant(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Object(map) => decode_pkg_object(map),
        Value::Array(arr) => arr.first().and_then(decode_pkg_variant),
        _ => None,
    }
}

fn push_unique_label(label: Option<String>, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    if let Some(s) = label
        && seen.insert(s.clone())
    {
        out.push(s);
    }
}

fn decode_override_item(
    item: &Value,
    include_pair_orig: bool,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    push_unique_label(decode_pkg_variant(item), out, seen);
    if include_pair_orig
        && let Value::Array(pair) = item
        && pair.len() == 2
        && matches!(&pair[0], Value::Array(_) | Value::Object(_))
        && matches!(&pair[1], Value::Array(_) | Value::Object(_))
    {
        push_unique_label(decode_pkg_variant(&pair[1]), out, seen);
    }
}

fn decode_override_value(
    val: &Value,
    include_pair_orig: bool,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    match val {
        Value::Array(items) => {
            for item in items {
                decode_override_item(item, include_pair_orig, out, seen);
            }
        }
        Value::Object(map) => {
            if let Some(label) = decode_pkg_object(map) {
                push_unique_label(Some(label), out, seen);
                return;
            }
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys {
                decode_override_value(&map[key], include_pair_orig, out, seen);
            }
        }
        _ => push_unique_label(decode_pkg_variant(val), out, seen),
    }
}

pub(super) fn extract_ostree_str_list(
    deployment: &Value,
    key: &str,
    include_pair_orig: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    decode_override_value(&deployment[key], include_pair_orig, &mut out, &mut seen);
    out
}

fn parse_rpm_qa_entry(line: &str) -> Option<(String, Option<String>, Option<String>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cols = trimmed.splitn(3, '\t');
    let raw_name = cols.next().map(str::trim).filter(|s| !s.is_empty())?;
    let name = strip_rpm_arch(raw_name);
    Some((name, non_empty_col(&mut cols), non_empty_col(&mut cols)))
}

pub(super) fn append_rpm_base_packages(runner: &dyn CommandRunner, pkgs: &mut Vec<PackageSummary>) {
    let Ok(out) = runner.run(&CommandRequest {
        program: "rpm".to_owned(),
        args: vec![
            "-qa".to_owned(),
            "--qf".to_owned(),
            "%{NAME}\t%{VERSION}-%{RELEASE}\t%{SUMMARY}\n".to_owned(),
        ],
        elevate: false,
    }) else {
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
