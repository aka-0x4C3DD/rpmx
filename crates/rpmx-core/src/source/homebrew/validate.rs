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

/// Validates an optional custom tap git `HTTPS` `URL`.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] when a provided `URL` is empty or not `https://`.
pub fn validate_optional_tap_url(uri: Option<&str>) -> Result<Option<String>, BackendError> {
    let Some(raw) = uri.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let rest = raw.strip_prefix("https://").unwrap_or("");
    let has_bad_char = raw.chars().any(|c| c.is_whitespace() || c.is_control());
    if rest.is_empty() || has_bad_char {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid Homebrew tap URL `{raw}` (expected https:// URL)"
        )));
    }
    Ok(Some(raw.to_owned()))
}
