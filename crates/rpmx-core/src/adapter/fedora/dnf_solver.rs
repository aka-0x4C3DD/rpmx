//! Parsing helpers for `dnf`/`dnf5` removal transaction previews and user-installed queries.

use std::collections::HashSet;

use crate::adapter::{strip_rpm_arch, validate_non_flag};
use crate::events::PlannedChange;

/// Parsed dry-run removal transaction plan from `dnf`/`dnf5`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnfRemovePlan {
    /// All packages scheduled for removal (`action: "remove"`, `source: "native"`).
    pub changes: Vec<PlannedChange>,
    /// Count of packages under `Removing dependent packages:`.
    pub dependent_count: usize,
    /// Count of packages under `Removing unused dependencies:`.
    pub unused_count: usize,
    /// Human-readable freed disk space summary, if reported.
    pub freed_space: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveSection {
    None,
    Requested,
    Dependent,
    Unused,
}

fn is_section_boundary(trimmed: &str, lower: &str) -> bool {
    trimmed.ends_with(':')
        || lower.starts_with("nothing to do")
        || lower.starts_with("operation aborted")
        || trimmed.starts_with("===")
        || trimmed.starts_with("---")
}

fn classify_dnf_remove_section(trimmed: &str) -> Option<(RemoveSection, bool)> {
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "removing:" => Some((RemoveSection::Requested, false)),
        "removing dependent packages:" => Some((RemoveSection::Dependent, false)),
        "removing unused dependencies:" => Some((RemoveSection::Unused, false)),
        _ if lower.starts_with("transaction summary") => Some((RemoveSection::None, true)),
        _ if is_section_boundary(trimmed, &lower) => Some((RemoveSection::None, false)),
        _ => None,
    }
}

/// Extracts freed disk space from `dnf4` (`Freed space: ...`) or `dnf5` (`After this operation, ... will be freed`).
#[must_use]
pub fn parse_dnf_freed_space_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(pos) = lower.find("freed space:") {
        let val = trimmed[pos + "freed space:".len()..].trim();
        return (!val.is_empty()).then(|| val.to_owned());
    }
    let start_marker = "after this operation,";
    let start = lower.find(start_marker)?;
    let after = &trimmed[start + start_marker.len()..];
    let after_lower = after.to_ascii_lowercase();
    let end = after_lower.find("will be freed")?;
    let raw = after[..end].trim();
    let raw_lower = raw.to_ascii_lowercase();
    let stripped = if raw_lower.ends_with("of disk space") {
        raw[..raw.len() - "of disk space".len()].trim()
    } else {
        raw
    };
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

fn is_wrapped_name_candidate(cand: &str) -> bool {
    validate_non_flag(cand, "package name").is_ok()
        && !cand.contains(':')
        && !cand.chars().all(|c| c.is_ascii_digit())
}

fn parse_dnf_remove_row(
    trimmed: &str,
    pending_name: &mut Option<String>,
) -> Option<(String, Option<String>)> {
    let cols: Vec<&str> = trimmed.split_whitespace().collect();
    if let Some(wrapped) = pending_name.take() {
        return (cols.len() >= 2).then(|| (strip_rpm_arch(&wrapped), Some(cols[1].to_owned())));
    }
    if cols.len() == 1 {
        *pending_name = is_wrapped_name_candidate(cols[0]).then(|| cols[0].to_owned());
        return None;
    }
    let name = strip_rpm_arch(cols.first()?);
    if name.eq_ignore_ascii_case("package") || validate_non_flag(&name, "package name").is_err() {
        return None;
    }
    Some((name, Some((*cols.get(2).unwrap_or(&cols[1])).to_owned())))
}

fn record_parsed_change(
    plan: &mut DnfRemovePlan,
    seen: &mut HashSet<String>,
    section: RemoveSection,
    name: String,
    version: Option<String>,
) {
    if !seen.insert(name.clone()) {
        return;
    }
    match section {
        RemoveSection::Dependent => plan.dependent_count += 1,
        RemoveSection::Unused => plan.unused_count += 1,
        RemoveSection::Requested | RemoveSection::None => {}
    }
    plan.changes.push(PlannedChange {
        action: "remove".to_owned(),
        name,
        version,
        source: "native".to_owned(),
    });
}

/// Parses `dnf` / `dnf5 remove --assumeno` or `autoremove --assumeno` output into [`DnfRemovePlan`].
#[must_use]
pub fn parse_dnf_remove_output(output: &str) -> DnfRemovePlan {
    let mut plan = DnfRemovePlan::default();
    let mut seen = HashSet::new();
    let mut section = RemoveSection::None;
    let mut reached_summary = false;
    let mut pending_name: Option<String> = None;

    for raw_line in output.lines() {
        if let Some(space) = parse_dnf_freed_space_line(raw_line) {
            plan.freed_space = Some(space);
        }
        if reached_summary {
            continue;
        }
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((next_section, is_summary)) = classify_dnf_remove_section(trimmed) {
            section = next_section;
            reached_summary = is_summary;
            pending_name = None;
            continue;
        }
        if section != RemoveSection::None
            && let Some((name, version)) = parse_dnf_remove_row(trimmed, &mut pending_name)
        {
            record_parsed_change(&mut plan, &mut seen, section, name, version);
        }
    }
    plan
}

/// Formats a human-readable summary for a single or batch DNF removal plan.
#[must_use]
pub fn format_dnf_remove_summary(targets: &[String], plan: &DnfRemovePlan) -> String {
    let base = if targets.len() == 1 {
        format!("Remove {}", targets[0])
    } else {
        format!("Remove {} packages ({})", targets.len(), targets.join(", "))
    };
    let mut notes = Vec::new();
    if plan.dependent_count > 0 {
        notes.push(format!("{} dependent", plan.dependent_count));
    }
    if plan.unused_count > 0 {
        notes.push(format!("{} unused", plan.unused_count));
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

/// Parses `dnf`/`dnf5 repoquery --userinstalled --qf "%{name}\n"` stdout into a set of package names.
#[must_use]
pub fn parse_dnf_userinstalled(stdout: &str) -> Option<HashSet<String>> {
    let mut set = HashSet::new();
    for raw in stdout.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Last metadata")
            || trimmed.contains(char::is_whitespace)
            || validate_non_flag(trimmed, "package name").is_err()
        {
            continue;
        }
        set.insert(strip_rpm_arch(trimmed));
    }
    (!set.is_empty()).then_some(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dnf4_and_dnf5_remove_tables_wrapped_lines_and_freed_space() {
        let dnf5 = "\
Package                      Arch   Version        Repository Size
Removing:
 foo                         x86_64 1.2.3-1.fc41   updates    1.2 MiB
Removing dependent packages:
 bar-plugin                  noarch 0.5.0-2.fc41   fedora     45.0 KiB
Removing unused dependencies:
 libfoo-very-long-package-name
                             x86_64 1.2.3-1.fc41   updates    300.0 KiB

Transaction Summary:
 Removing:           3 packages

After this operation, 2 MiB will be freed (install 0 B, remove 2 MiB).
Operation aborted by the user.
";
        let plan = parse_dnf_remove_output(dnf5);
        assert_eq!(plan.changes.len(), 3);
        assert_eq!(plan.dependent_count, 1);
        assert_eq!(plan.unused_count, 1);
        assert_eq!(plan.freed_space.as_deref(), Some("2 MiB"));
        assert_eq!(plan.changes[2].name, "libfoo-very-long-package-name");
        assert_eq!(
            format_dnf_remove_summary(&["foo".to_owned()], &plan),
            "Remove foo (1 dependent, 1 unused, frees 2 MiB)"
        );

        assert_eq!(
            parse_dnf_freed_space_line("Freed space: 1.5 M").as_deref(),
            Some("1.5 M")
        );
        assert_eq!(
            parse_dnf_freed_space_line(
                "After this operation, 420 KiB of disk space will be freed."
            )
            .as_deref(),
            Some("420 KiB")
        );
    }

    #[test]
    fn parses_userinstalled_lines_and_rejects_empty_or_metadata_noise() {
        assert_eq!(parse_dnf_userinstalled(""), None);
        assert_eq!(
            parse_dnf_userinstalled("Last metadata expiration check: 0:05:00 ago.\n"),
            None
        );
        let parsed = parse_dnf_userinstalled(
            "ripgrep.x86_64\nfd-find\nLast metadata note\nfoo bar\n-flag\n",
        )
        .expect("valid userinstalled set");
        assert!(parsed.contains("ripgrep"));
        assert!(parsed.contains("fd-find"));
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parser_rejects_boundaries_invalid_wrapped_names_and_headers() {
        let noisy = "\
Removing:
 package x86_64 1.0 repo 1K
 epoch:1
 999
 -badflag
 validpkg x86_64 1.0 repo 2K
=== Banner
 skipped_after_banner x86_64 1.0 repo 1K
Removing dependent packages:
--- Separator
 skipped_after_dashes x86_64 1.0 repo 1K
Removing unused dependencies:
Custom Header:
 skipped_after_colon x86_64 1.0 repo 1K
Removing:
Operation aborted before summary
";
        let plan = parse_dnf_remove_output(noisy);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].name, "validpkg");
        assert!(!is_section_boundary("plain line", "plain line"));
        assert!(is_section_boundary("Nothing to do.", "nothing to do."));
    }
}
