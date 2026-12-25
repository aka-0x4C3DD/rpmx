//! Input validation helpers for `Homebrew` formulas, taps, and custom tap `URL`s.

use crate::adapter::BackendError;

/// Maximum character length allowed for a validated `Homebrew` formula specification.
const MAX_FORMULA_NAME_LEN: usize = 128;

/// Returns `true` when `c` is allowed inside a non-initial `Homebrew` segment character.
const fn is_valid_brew_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '@' | '-')
}

/// Validates a single segment of a `Homebrew` formula or tap specification.
pub(super) fn is_valid_brew_segment(seg: &str) -> bool {
    let Some(first) = seg.chars().next() else {
        return false;
    };
    first.is_ascii_alphanumeric() && seg.chars().all(is_valid_brew_char) && !seg.contains("..")
}

/// Returns `true` when every slash-delimited segment passes [`is_valid_brew_segment`].
fn all_valid_brew_segments(parts: &[&str]) -> bool {
    parts.iter().all(|seg| is_valid_brew_segment(seg))
}

/// Extracts the leaf formula name from an optional `owner/tap/formula` string.
pub(super) fn short_formula_name(spec: &str) -> &str {
    spec.rsplit('/').next().unwrap_or(spec)
}

/// Normalizes a `Homebrew` tap identifier by trimming, lowercasing, and stripping `homebrew-`.
pub(super) fn canonical_tap_id(tap: &str) -> String {
    let lc = tap.trim().to_ascii_lowercase();
    let Some((owner, repo)) = lc.split_once('/') else {
        return lc;
    };
    let short_repo = repo.strip_prefix("homebrew-").unwrap_or(repo);
    format!("{owner}/{short_repo}")
}

/// Normalizes a formula identifier to `leaf` for `homebrew/core` or `{tap}/{leaf}` for taps.
pub(super) fn canonical_formula_key(name: &str) -> String {
    let lc = name.trim().to_ascii_lowercase();
    let Some((tap, leaf)) = lc.rsplit_once('/') else {
        return lc;
    };
    let norm_tap = canonical_tap_id(tap);
    if norm_tap == "homebrew/core" {
        leaf.to_owned()
    } else {
        format!("{norm_tap}/{leaf}")
    }
}

/// Validates a `Homebrew` formula name (`formula`, `formula@ver`, or `owner/tap/formula`).
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on empty, flag-like, cask, tap-only, or unsafe names.
pub fn validate_formula_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_FORMULA_NAME_LEN {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew formula identifier `{raw}`"
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    match parts.as_slice() {
        [formula] if is_valid_brew_segment(formula) => Ok((*formula).to_owned()),
        [_, _, _] if all_valid_brew_segments(&parts) => Ok(trimmed.to_owned()),
        [_, _] if all_valid_brew_segments(&parts) => Err(BackendError::UnsupportedOp(format!(
            "`{trimmed}` looks like a tap; use `rpmx sources add --from homebrew {trimmed}` or `owner/tap/formula`"
        ))),
        _ => Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew formula identifier `{raw}`"
        ))),
    }
}

/// Validates a two-segment `Homebrew` tap identifier (`owner/repo`).
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on malformed tap identifiers.
pub fn validate_tap_name(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim();
    let Some((owner, repo)) = trimmed
        .split_once('/')
        .filter(|(o, r)| is_valid_brew_segment(o) && is_valid_brew_segment(r))
    else {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew tap `{raw}` (expected `owner/repo`)"
        )));
    };
    Ok(format!(
        "{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

/// Returns `true` when `raw` is an `https://` `URL` with a valid host and no credentials.
fn is_valid_https_tap_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if authority.starts_with('-') {
        return false;
    }
    !raw.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Validates an optional custom tap git `HTTPS` `URL`.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] when a provided `URL` is empty, malformed, or uses credentials.
pub fn validate_optional_tap_url(uri: Option<&str>) -> Result<Option<String>, BackendError> {
    let Some(raw) = uri.map(str::trim) else {
        return Ok(None);
    };
    if !is_valid_https_tap_url(raw) {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew tap URL `{raw}` (expected https:// URL without credentials)"
        )));
    }
    Ok(Some(raw.to_owned()))
}
