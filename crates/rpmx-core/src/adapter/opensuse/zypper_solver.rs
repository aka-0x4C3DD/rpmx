//! Parsing and fallback helpers for `zypper` removal previews, user-installed queries, and unneeded packages.

use std::collections::HashSet;

use crate::adapter::protection::ensure_cascade_unprotected;
use crate::adapter::zypper::{extract_xml_tags, xml_attr};
use crate::adapter::{
    BackendError, CommandRequest, CommandRunner, strip_rpm_arch, validate_non_flag,
};
use crate::events::PlannedChange;

/// Parsed dry-run removal transaction plan from `zypper --xmlout rm --dry-run`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZypperRemovePlan {
    /// All packages scheduled for removal (`action: "remove"`, `source: "native"`).
    pub changes: Vec<PlannedChange>,
    /// Human-readable freed disk space summary, if reported.
    pub freed_space: Option<String>,
}

fn format_scaled_iec(bytes: u64, unit: u64, suffix: &str) -> String {
    let tenths = (u128::from(bytes) * 10 + u128::from(unit / 2)) / u128::from(unit);
    format!("{}.{} {suffix}", tenths / 10, tenths % 10)
}

/// Formats a byte count using binary IEC units (`B`, `KiB`, `MiB`, `GiB`).
#[must_use]
pub fn format_bytes_iec(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format_scaled_iec(bytes, GIB, "GiB")
    } else if bytes >= MIB {
        format_scaled_iec(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_scaled_iec(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn is_package_solvable(tag: &str) -> bool {
    xml_attr(tag, "type")
        .or_else(|| xml_attr(tag, "kind"))
        .is_none_or(|kind| kind == "package")
}

fn parse_summary_freed_bytes(xml: &str) -> Option<u64> {
    for tag in extract_xml_tags(xml, "install-summary") {
        if let Some(diff_raw) = xml_attr(tag, "space-usage-diff")
            && let Ok(diff) = diff_raw.trim().parse::<i64>()
            && diff < 0
        {
            return Some(diff.unsigned_abs());
        }
    }
    None
}

fn extract_to_remove_blocks(xml: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut cursor = xml;
    while let Some(pos) = crate::adapter::zypper::find_xml_tag_start(cursor, "to-remove") {
        let after = &cursor[pos..];
        let Some((tag_head, body)) = after.split_once('>') else {
            break;
        };
        if tag_head.ends_with('/') {
            cursor = body;
            continue;
        }
        let Some((inner, rest)) = body.split_once("</to-remove>") else {
            blocks.push(body);
            break;
        };
        blocks.push(inner);
        cursor = rest;
    }
    blocks
}

fn parse_solvable_size_bytes(tag: &str) -> u64 {
    xml_attr(tag, "size")
        .or_else(|| xml_attr(tag, "install-size"))
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Parses `zypper --non-interactive --xmlout rm --dry-run` XML into [`ZypperRemovePlan`].
#[must_use]
pub fn parse_zypper_remove_xml(xml: &str) -> ZypperRemovePlan {
    let mut changes = Vec::new();
    let mut seen = HashSet::new();
    let mut sum_bytes = 0u64;

    for block in extract_to_remove_blocks(xml) {
        for tag in extract_xml_tags(block, "solvable") {
            if !is_package_solvable(tag) {
                continue;
            }
            let Some(raw_name) = xml_attr(tag, "name") else {
                continue;
            };
            let name = strip_rpm_arch(raw_name.trim());
            if validate_non_flag(&name, "package name").is_err() || !seen.insert(name.clone()) {
                continue;
            }
            sum_bytes = sum_bytes.saturating_add(parse_solvable_size_bytes(tag));
            changes.push(PlannedChange {
                action: "remove".to_owned(),
                name,
                version: xml_attr(tag, "edition").filter(|s| !s.is_empty()),
                source: "native".to_owned(),
            });
        }
    }

    let freed_bytes = parse_summary_freed_bytes(xml).or((sum_bytes > 0).then_some(sum_bytes));
    ZypperRemovePlan {
        changes,
        freed_space: freed_bytes.map(format_bytes_iec),
    }
}

fn is_non_package_solvable_name(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    ["pattern:", "product:", "patch:", "srcpackage:"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn parse_zypper_package_cell(raw_name: &str) -> Option<String> {
    if raw_name.eq_ignore_ascii_case("name")
        || raw_name.starts_with('<')
        || is_non_package_solvable_name(raw_name)
        || raw_name.contains(char::is_whitespace)
    {
        return None;
    }
    let name = strip_rpm_arch(raw_name);
    validate_non_flag(&name, "package name")
        .is_ok()
        .then_some(name)
}

fn parse_zypper_user_installed_row(line: &str) -> Option<String> {
    let cols: Vec<&str> = line.split('|').map(str::trim).collect();
    if cols.len() < 5 || cols[0] != "i+" {
        return None;
    }
    parse_zypper_package_cell(cols[2])
}

/// Parses `zypper --non-interactive --no-refresh packages --installed-only` table rows for `i+` entries.
#[must_use]
pub fn parse_zypper_user_installed(stdout: &str) -> Option<HashSet<String>> {
    let set: HashSet<String> = stdout
        .lines()
        .filter_map(parse_zypper_user_installed_row)
        .collect();
    (!set.is_empty()).then_some(set)
}

fn parse_zypper_unneeded_table_row(line: &str) -> Option<PlannedChange> {
    let cols: Vec<&str> = line.split('|').map(str::trim).collect();
    if cols.len() < 5 || !cols[0].starts_with('i') {
        return None;
    }
    let name = parse_zypper_package_cell(cols[2])?;
    let version = cols
        .get(3)
        .copied()
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("version"))
        .map(str::to_owned);
    Some(PlannedChange {
        action: "remove".to_owned(),
        name,
        version,
        source: "native".to_owned(),
    })
}

fn collect_unneeded_table_rows(
    text: &str,
    out: &mut Vec<PlannedChange>,
    seen: &mut HashSet<String>,
) {
    for change in text.lines().filter_map(parse_zypper_unneeded_table_row) {
        if seen.insert(change.name.clone()) {
            out.push(change);
        }
    }
}

fn collect_unneeded_tags(
    xml: &str,
    tag_name: &str,
    out: &mut Vec<PlannedChange>,
    seen: &mut HashSet<String>,
) {
    for tag in extract_xml_tags(xml, tag_name) {
        if !is_package_solvable(tag) {
            continue;
        }
        let Some(raw_name) = xml_attr(tag, "name") else {
            continue;
        };
        let name = strip_rpm_arch(raw_name.trim());
        if validate_non_flag(&name, "package name").is_ok() && seen.insert(name.clone()) {
            out.push(PlannedChange {
                action: "remove".to_owned(),
                name,
                version: xml_attr(tag, "edition").filter(|s| !s.is_empty()),
                source: "native".to_owned(),
            });
        }
    }
}

/// Parses `zypper --non-interactive [--xmlout] packages --unneeded` table/XML output into [`PlannedChange`] rows.
#[must_use]
pub fn parse_zypper_unneeded_xml(xml: &str) -> Vec<PlannedChange> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_unneeded_tags(xml, "package", &mut out, &mut seen);
    collect_unneeded_tags(xml, "solvable", &mut out, &mut seen);
    collect_unneeded_table_rows(xml, &mut out, &mut seen);
    out
}

fn parse_rpm_size_line(line: &str) -> Option<(String, Option<String>, u64)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cols = trimmed.splitn(3, '\t');
    let name = strip_rpm_arch(cols.next()?.trim());
    if validate_non_flag(&name, "package name").is_err() {
        return None;
    }
    let version = cols
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let size = cols
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Some((name, version, size))
}

struct RpmCascadeAccum {
    changes: Vec<PlannedChange>,
    seen: HashSet<String>,
    total_bytes: u64,
}

fn run_rpm_size_query(
    runner: &dyn CommandRunner,
    args: Vec<String>,
    acc: &mut RpmCascadeAccum,
) -> Option<()> {
    let out = runner
        .run(&CommandRequest {
            program: "rpm".to_owned(),
            args,
            elevate: false,
        })
        .ok()?;
    if out.exit_code != 0 {
        return Some(());
    }
    for line in out.stdout.lines() {
        if let Some((name, version, size)) = parse_rpm_size_line(line)
            && acc.seen.insert(name.clone())
        {
            acc.total_bytes = acc.total_bytes.saturating_add(size);
            acc.changes.push(PlannedChange {
                action: "remove".to_owned(),
                name,
                version,
                source: "native".to_owned(),
            });
        }
    }
    Some(())
}

fn query_rpm_pkg_and_deps(
    runner: &dyn CommandRunner,
    pkg: &str,
    acc: &mut RpmCascadeAccum,
) -> Option<()> {
    let qf = "%{NAME}\t%{VERSION}-%{RELEASE}\t%{SIZE}\n".to_owned();
    run_rpm_size_query(
        runner,
        vec![
            "-q".to_owned(),
            "--qf".to_owned(),
            qf.clone(),
            "--".to_owned(),
            pkg.to_owned(),
        ],
        acc,
    )?;
    run_rpm_size_query(
        runner,
        vec![
            "-q".to_owned(),
            "--whatrequires".to_owned(),
            "--qf".to_owned(),
            qf,
            "--".to_owned(),
            pkg.to_owned(),
        ],
        acc,
    )
}

/// Best-effort local `rpm` reverse-dependency and size fallback when unprivileged `zypper rm --dry-run` exits `5`.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any local reverse-dependent matches a protected package.
pub(crate) fn rpm_fallback_remove_plan(
    runner: &dyn CommandRunner,
    pkgs: &[String],
) -> Result<Option<ZypperRemovePlan>, BackendError> {
    let mut acc = RpmCascadeAccum {
        changes: Vec::new(),
        seen: HashSet::new(),
        total_bytes: 0,
    };
    for pkg in pkgs {
        if query_rpm_pkg_and_deps(runner, pkg, &mut acc).is_none() {
            return Ok(None);
        }
    }
    if acc.changes.is_empty() {
        return Ok(None);
    }
    ensure_cascade_unprotected(pkgs, &acc.changes)?;
    Ok(Some(ZypperRemovePlan {
        changes: acc.changes,
        freed_space: (acc.total_bytes > 0).then(|| format_bytes_iec(acc.total_bytes)),
    }))
}

/// Formats a human-readable summary for a single or batch `zypper` removal plan.
#[must_use]
pub fn format_zypper_remove_summary(targets: &[String], plan: &ZypperRemovePlan) -> String {
    let base = if targets.len() == 1 {
        format!("Remove {}", targets[0])
    } else {
        format!("Remove {} packages ({})", targets.len(), targets.join(", "))
    };
    let extra_deps = plan.changes.len().saturating_sub(targets.len());
    let mut notes = Vec::new();
    if extra_deps > 0 {
        notes.push(format!("{extra_deps} dependent"));
    }
    if let Some(space) = &plan.freed_space {
        notes.push(format!("frees {space}"));
    }
    if notes.is_empty() {
        base
    } else {
        format!("{base} ({})", notes.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zypper_to_remove_xml_and_user_installed() {
        let rm_xml = r#"<?xml version='1.0'?>
<stream>
<install-summary download-size="0" space-usage-diff="-2097152">
<to-remove>
<solvable type="package" name="ripgrep" edition="14.1.1-1.1" size="1048576"/>
<solvable type="package" name="ripgrep-bash-completion" edition="14.1.1-1.1"/>
<solvable type="pattern" name="ignored-pattern"/>
</to-remove>
</install-summary>
</stream>"#;
        let plan = parse_zypper_remove_xml(rm_xml);
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.freed_space.as_deref(), Some("2.0 MiB"));
        assert_eq!(
            format_zypper_remove_summary(&["ripgrep".to_owned()], &plan),
            "Remove ripgrep (1 dependent, frees 2.0 MiB)"
        );

        let table = "\
S  | Repository              | Name                              | Version                        | Arch
---+-------------------------+-----------------------------------+--------------------------------+-------
i+ | @System                 | aaa_base                          | 84.87+git20260924.144354a1-2.1 | x86_64
v  | openSUSE-Tumbleweed-Oss | aaa_base                          | 84.87+git20260924.144354a1-2.1 | x86_64
i+ | openSUSE-Tumbleweed-Oss | bat                               | 0.24.0-1.1                     | x86_64
i  | openSUSE-Tumbleweed-Oss | libgit2                           | 1.8.0-1.1                      | x86_64
i+ | openSUSE-Tumbleweed-Oss | pattern:devel                     | 1.0-1.1                        | x86_64
";
        let user_set = parse_zypper_user_installed(table).expect("i+ set");
        assert!(user_set.contains("aaa_base") && user_set.contains("bat"));
        assert!(
            !user_set.contains("libgit2")
                && !user_set.contains("@System")
                && !user_set.contains("openSUSE-Tumbleweed-Oss")
                && !user_set.contains("pattern:devel")
        );
    }

    #[test]
    fn parses_zypper_unneeded_table_and_xml() {
        let unneeded_live = "\
<?xml version='1.0'?>
<stream>
<message type=\"info\">Loading repository data...</message>
<message type=\"info\">Reading installed packages...</message>
S  | Repository              | Name     | Version   | Arch
---+-------------------------+----------+-----------+-------
i  | openSUSE-Tumbleweed-Oss | libjq1   | 1.8.2-3.2 | x86_64
i  | @System                 | stray    | 1.0
i  | @System                 | emptyv   |           | x86_64
i  | @System                 | hdrver   | Version   | x86_64
</stream>
";
        let orphans = parse_zypper_unneeded_xml(unneeded_live);
        assert_eq!(orphans.len(), 3);
        assert_eq!(orphans[0].name, "libjq1");
        assert_eq!(orphans[0].version.as_deref(), Some("1.8.2-3.2"));
        assert_eq!(
            (orphans[1].name.as_str(), &orphans[1].version),
            ("emptyv", &None)
        );
        assert_eq!(
            (orphans[2].name.as_str(), &orphans[2].version),
            ("hdrver", &None)
        );

        let xml_orphans = parse_zypper_unneeded_xml(
            r#"<stream><package-list><package name="liborphan" edition="1.0-1.1"/></package-list></stream>"#,
        );
        assert_eq!(xml_orphans.len(), 1);
        assert_eq!(xml_orphans[0].name, "liborphan");
    }
}
