//! Pure-Rust formatting helpers for package row subtitles, source/scope subtext, and scope labels.

use std::borrow::Cow;

use super::source_badge_label;

const ROW_META_SEPARATOR: &str = " · ";

/// Normalizes an optional package scope string into a canonical human-readable label.
#[must_use]
pub fn normalize_scope_label(scope: Option<&str>) -> Option<Cow<'static, str>> {
    let trimmed = scope?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(known) = known_scope_label(trimmed) {
        return Some(Cow::Borrowed(known));
    }
    Some(Cow::Owned(title_case_first_ascii(trimmed)))
}

fn known_scope_label(trimmed: &str) -> Option<&'static str> {
    if trimmed.eq_ignore_ascii_case("user") {
        Some("User")
    } else if trimmed.eq_ignore_ascii_case("system") {
        Some("System")
    } else if trimmed.eq_ignore_ascii_case("external") {
        Some("External")
    } else if trimmed.eq_ignore_ascii_case("base") || trimmed.eq_ignore_ascii_case("base-image") {
        Some("Base Image")
    } else if trimmed.eq_ignore_ascii_case("layered") {
        Some("Layered")
    } else {
        None
    }
}

fn title_case_first_ascii(trimmed: &str) -> String {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(trimmed.len());
    out.push(first.to_ascii_uppercase());
    out.push_str(chars.as_str());
    out
}

/// Formats the center-column provider/scope subtext for desktop package rows.
#[must_use]
pub fn format_package_source_subtext(source: &str, scope: Option<&str>) -> String {
    let provider = source_badge_label(source);
    match normalize_scope_label(scope) {
        Some(scope_label) => format!("{provider}{ROW_META_SEPARATOR}{scope_label}"),
        None => provider.to_owned(),
    }
}

fn push_non_empty_segment(out: &mut String, segment: Option<&str>) {
    let Some(clean) = segment.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if !out.is_empty() {
        out.push_str(ROW_META_SEPARATOR);
    }
    out.push_str(clean);
}

/// Formats the collapsed package row subtitle for desktop or compact inline mode without fabricating placeholders.
#[must_use]
pub fn format_package_row_subtitle(
    version: Option<&str>,
    source: &str,
    scope: Option<&str>,
    description: Option<&str>,
    compact: bool,
) -> String {
    let mut out = String::new();
    push_non_empty_segment(&mut out, version);
    if compact {
        push_non_empty_segment(&mut out, Some(source_badge_label(source)));
        let scope_label = normalize_scope_label(scope);
        push_non_empty_segment(&mut out, scope_label.as_deref());
    }
    push_non_empty_segment(&mut out, description);
    out
}
