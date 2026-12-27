//! Safe `tar -tvf` / `tar -tf` archive listing parser and traversal/quota validator.

use std::path::{Component, Path};

use super::tarball::{
    MAX_TARBALL_ENTRIES, MAX_TARBALL_SINGLE_FILE_BYTES, MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES,
};
use crate::adapter::{BackendError, is_hm_time, is_hms_time, is_iso_date};

fn reject_disallowed_tar_kind(kind: char, line: &str) -> Result<(), BackendError> {
    let reason = match kind {
        'h' => "disallowed hardlink entry",
        'l' => "disallowed symlink entry",
        'b' | 'c' | 'p' | 's' | 'D' | 'S' => "unsupported special file entry",
        _ => return Ok(()),
    };
    Err(BackendError::UnsupportedOp(format!(
        "tarball contains {reason} `{line}`"
    )))
}

fn record_tar_entry_bytes(
    size: u64,
    line: &str,
    total_uncompressed_bytes: &mut u64,
) -> Result<(), BackendError> {
    if size > MAX_TARBALL_SINGLE_FILE_BYTES {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball entry exceeds maximum size limit ({size} > {MAX_TARBALL_SINGLE_FILE_BYTES} bytes): `{line}`"
        )));
    }
    *total_uncompressed_bytes = total_uncompressed_bytes
        .checked_add(size)
        .filter(|&total| total <= MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES)
        .ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "tarball exceeds maximum cumulative uncompressed size limit ({MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES} bytes)"
            ))
        })?;
    Ok(())
}

/// Validates a `tar -tf` or `tar -tvf` archive listing item before extracting anything.
fn validate_tar_verbose_item(
    kind: char,
    parsed_size: Option<u64>,
    payload: &str,
    line: &str,
    total_uncompressed_bytes: &mut u64,
) -> Result<(), BackendError> {
    reject_disallowed_tar_kind(kind, line)?;
    let size_opt = if kind == '-' {
        Some(parsed_size.ok_or_else(|| {
            BackendError::UnsupportedOp(format!(
                "tarball regular file entry has unparseable size `{line}`"
            ))
        })?)
    } else {
        parsed_size
    };
    if let Some(size) = size_opt {
        record_tar_entry_bytes(size, line, total_uncompressed_bytes)?;
    }
    validate_archive_entry_path(payload, line)
}

fn validate_tar_listing_line(
    line: &str,
    entry_count: &mut usize,
    total_uncompressed_bytes: &mut u64,
) -> Result<(), BackendError> {
    *entry_count += 1;
    if *entry_count > MAX_TARBALL_ENTRIES {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball exceeds maximum entry count limit ({MAX_TARBALL_ENTRIES})"
        )));
    }
    if let Some((kind, parsed_size, payload)) = parse_tar_verbose_entry(line) {
        validate_tar_verbose_item(kind, parsed_size, payload, line, total_uncompressed_bytes)
    } else {
        validate_archive_entry_path(line, line)
    }
}

/// Validates every line emitted by `tar -tvf` against path, link, count, and size safety rules.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] if any archive entry is a traversal path,
/// hardlink, special file, symlink, unparseable regular-file size, or exceeds archive
/// entry-count or uncompressed-size limits.
pub fn validate_tar_listing_text(stdout: &str) -> Result<(), BackendError> {
    let mut entry_count: usize = 0;
    let mut total_uncompressed_bytes: u64 = 0;
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if !line.is_empty() {
            validate_tar_listing_line(line, &mut entry_count, &mut total_uncompressed_bytes)?;
        }
    }
    if entry_count == 0 {
        return Err(BackendError::UnsupportedOp(
            "tarball archive is empty".to_owned(),
        ));
    }
    Ok(())
}

/// Parses a non-empty `ASCII` digit token as `u64`.
fn parse_ascii_u64(tok: &str) -> Option<u64> {
    tok.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| tok.parse::<u64>().ok())
        .flatten()
}

/// Returns `true` when `tok` matches `HH:MM` or `HH:MM:SS`.
fn is_tar_time(tok: &str) -> bool {
    is_hm_time(tok) || is_hms_time(tok)
}

/// Returns `true` when `tok` is a three-letter `ASCII` month abbreviation.
fn is_bsd_month(tok: &str) -> bool {
    tok.len() == 3 && tok.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Returns `true` when `tok` is a one- or two-digit `ASCII` day number.
fn is_bsd_day(tok: &str) -> bool {
    (1..=2).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` when `tok` is a four-digit `ASCII` year.
fn is_ascii_year(tok: &str) -> bool {
    tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit())
}

fn is_tar_mode_prefix(mode: &str) -> Option<char> {
    let bytes = mode.as_bytes();
    let mode_ok =
        bytes.len() == 10 || (bytes.len() == 11 && matches!(bytes[10], b'.' | b'+' | b'@'));
    if !mode_ok {
        return None;
    }
    let kind = char::from(bytes[0]);
    let valid_kind = matches!(
        kind,
        '-' | 'd' | 'l' | 'h' | 'b' | 'c' | 'p' | 's' | 'D' | 'S'
    );
    let valid_perms = bytes[1..10]
        .iter()
        .all(|b| matches!(*b, b'r' | b'w' | b'x' | b's' | b't' | b'S' | b'T' | b'-'));
    (valid_kind && valid_perms).then_some(kind)
}

fn tokenize_tar_prefix(line: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::with_capacity(16);
    let mut idx = 0usize;
    for tok in line.split_ascii_whitespace().take(16) {
        let ws = line.as_bytes()[idx..]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        idx += ws + tok.len();
        tokens.push((idx, tok));
    }
    tokens
}

fn is_iso_tar_stamp(date_tok: &str, time_tok: &str) -> bool {
    is_iso_date(date_tok) && is_tar_time(time_tok)
}

fn is_bsd_tar_stamp(mon: &str, day: &str, time_or_year: &str) -> bool {
    is_bsd_month(mon)
        && is_bsd_day(day)
        && (is_tar_time(time_or_year) || is_ascii_year(time_or_year))
}

fn tar_fallback_timestamp_tail<'a>(
    line: &'a str,
    tokens: &[(usize, &'a str)],
    size_idx: usize,
) -> Option<&'a str> {
    if size_idx + 3 < tokens.len()
        && is_iso_tar_stamp(tokens[size_idx + 1].1, tokens[size_idx + 2].1)
    {
        return Some(line[tokens[size_idx + 2].0..].trim_start());
    }
    let has_bsd = size_idx >= 4
        && size_idx + 4 < tokens.len()
        && is_bsd_tar_stamp(
            tokens[size_idx + 1].1,
            tokens[size_idx + 2].1,
            tokens[size_idx + 3].1,
        );
    has_bsd.then(|| line[tokens[size_idx + 3].0..].trim_start())
}

fn match_tar_fallback_size_and_path<'a>(
    line: &'a str,
    tokens: &[(usize, &'a str)],
) -> (Option<u64>, &'a str) {
    let mut matched: Option<(Option<u64>, &str)> = None;
    for size_idx in 2..tokens.len() {
        let Some(size) = parse_ascii_u64(tokens[size_idx].1) else {
            continue;
        };
        if let Some(rest) = tar_fallback_timestamp_tail(line, tokens, size_idx) {
            if matched.is_some() {
                return (None, "");
            }
            matched = Some((Some(size), rest));
        }
    }
    matched.unwrap_or((None, ""))
}

fn is_all_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_numeric_bsd_tar_line(tokens: &[(usize, &str)]) -> bool {
    tokens.len() >= 9
        && [1, 2, 3]
            .into_iter()
            .all(|i| is_all_ascii_digits(tokens[i].1))
        && is_bsd_tar_stamp(tokens[5].1, tokens[6].1, tokens[7].1)
}

fn parse_numeric_iso_tar_line<'a>(
    kind: char,
    line: &'a str,
    tokens: &[(usize, &'a str)],
) -> Option<(char, Option<u64>, &'a str)> {
    if tokens.len() < 6 {
        return None;
    }
    let (u, g) = tokens[1].1.split_once('/')?;
    if !is_all_ascii_digits(u) || !is_all_ascii_digits(g) {
        return None;
    }
    Some(if is_iso_tar_stamp(tokens[3].1, tokens[4].1) {
        (
            kind,
            parse_ascii_u64(tokens[2].1),
            line[tokens[4].0..].trim_start(),
        )
    } else {
        (kind, None, "")
    })
}

/// Parses a `tar -tvf` verbose listing line into `(entry_kind, byte_size, entry_path)`.
fn parse_tar_verbose_entry(line: &str) -> Option<(char, Option<u64>, &str)> {
    let first_space = line.find(char::is_whitespace)?;
    let kind = is_tar_mode_prefix(&line[..first_space])?;
    let tokens = tokenize_tar_prefix(line);
    if let Some(parsed) = parse_numeric_iso_tar_line(kind, line, &tokens) {
        return Some(parsed);
    }
    if is_numeric_bsd_tar_line(&tokens) {
        return Some((
            kind,
            parse_ascii_u64(tokens[4].1),
            line[tokens[7].0..].trim_start(),
        ));
    }
    let (size, rest) = match_tar_fallback_size_and_path(line, &tokens);
    Some((kind, size, rest))
}

/// Rejects empty, absolute, backslash, `NUL`, or parent-traversal archive entry paths.
fn validate_archive_entry_path(entry: &str, raw_line: &str) -> Result<(), BackendError> {
    if entry.is_empty() || entry.starts_with('/') || entry.contains('\\') || entry.contains('\0') {
        return Err(BackendError::UnsupportedOp(format!(
            "tarball contains unsafe path entry `{raw_line}`"
        )));
    }
    for comp in Path::new(entry).components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(BackendError::UnsupportedOp(format!(
                "tarball contains path-traversal entry `{raw_line}`"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_verbose_listing_validator_checks_exact_size_bounds() {
        let mut total = 0u64;
        assert!(
            validate_tar_verbose_item(
                '-',
                Some(MAX_TARBALL_SINGLE_FILE_BYTES),
                "max.bin",
                "max.bin",
                &mut total,
            )
            .is_ok()
        );
        assert!(
            validate_tar_verbose_item(
                '-',
                Some(MAX_TARBALL_SINGLE_FILE_BYTES + 1),
                "big.bin",
                "big.bin",
                &mut total,
            )
            .is_err()
        );
        assert!(validate_tar_verbose_item('d', None, "bin/", "bin/", &mut 0).is_ok());
        assert!(validate_tar_verbose_item('-', None, "nosize.bin", "nosize.bin", &mut 0).is_err());
        let mut cap_total = MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES - 16;
        assert!(
            validate_tar_verbose_item('-', Some(16), "fit.bin", "fit.bin", &mut cap_total).is_ok()
        );
        assert_eq!(cap_total, MAX_TARBALL_TOTAL_UNCOMPRESSED_BYTES);
    }

    #[test]
    fn tar_verbose_entry_parser_covers_mode_prefixes_iso_and_bsd_formats() {
        assert!(is_iso_tar_stamp("2025-01-05", "12:00"));
        assert!(!is_iso_tar_stamp("bad-date", "12:00"));
        assert!(!is_iso_tar_stamp("2025-01-05", "bad-time"));
        assert_eq!(is_tar_mode_prefix("-rwxr-xr-x"), Some('-'));
        assert_eq!(is_tar_mode_prefix("-rwxr-xr-x."), Some('-'));
        assert!(is_tar_mode_prefix("-rwxr-xr-xx").is_none());
        assert!(is_tar_mode_prefix("-rwxr-xr-x.x").is_none());
        assert!(is_tar_mode_prefix("Zrwxr-xr-x").is_none());
        assert!(is_tar_mode_prefix("-rwxZxr-xr").is_none());
        for (line, expected) in [
            (
                "-rwxr-xr-x user group 2048 2025-01-05 12:00 bin/iso_tool",
                Some(('-', Some(2048), "bin/iso_tool")),
            ),
            (
                "-rwxr-xr-x user group 2048 2025-01-05 12:00",
                Some(('-', None, "")),
            ),
            (
                "-rwxr-xr-x 1 user group 4096 Jan 5 2025 bin/bsd_tool",
                Some(('-', Some(4096), "bin/bsd_tool")),
            ),
            (
                "-rwxr-xr-x 1 user group 4096 Jan 5 2025",
                Some(('-', None, "")),
            ),
            (
                "-rwxr-xr-x 1 user group 4096 Janu 5 2025 bin/bsd_tool",
                Some(('-', None, "")),
            ),
            (
                "-rwxr-xr-x 1 user group 4096 J1n 5 2025 bin/bsd_tool",
                Some(('-', None, "")),
            ),
            (
                "-rwxr-xr-x user group 1024 2025-01-05 12:00 2048 2025-01-05 12:00 bin/ambig",
                Some(('-', None, "")),
            ),
        ] {
            assert_eq!(parse_tar_verbose_entry(line), expected);
        }
    }

    #[test]
    fn tar_verbose_entry_parser_covers_numeric_uid_and_spacing_edges() {
        for (line, expected) in [
            (
                "-rwxr-xr-x  user  group  2048  2025-01-05  12:00  bin/spaced",
                Some(('-', Some(2048), "bin/spaced")),
            ),
            ("-rwxr-xr-x 1 2 3", Some(('-', None, ""))),
            (
                "-rwxr-xr-x 1 1000 1000 4096 Jan 5 2025 999 Jan 5 2025 bin/tool",
                Some(('-', Some(4096), "999 Jan 5 2025 bin/tool")),
            ),
            (
                "-rwxr-xr-x 1000/1000 4096 2025-01-05",
                Some(('-', None, "")),
            ),
            (
                "-rwxr-xr-x 1000/1000 badsz 2025-01-05 12:00 bin/x",
                Some(('-', None, "bin/x")),
            ),
            (
                "-rwxr-xr-x 1000/group 4096 2025-01-05 12:00 1024 2025-01-05 12:00 bin/x",
                Some(('-', None, "")),
            ),
        ] {
            assert_eq!(parse_tar_verbose_entry(line), expected);
        }
    }

    #[test]
    fn tar_listing_helpers_cover_bounds_tokens_and_unsafe_paths() {
        assert!(is_bsd_day("5") && is_bsd_day("12"));
        assert!(!is_bsd_day("") && !is_bsd_day("123") && !is_bsd_day("ab"));
        assert!(is_ascii_year("2025") && !is_ascii_year("") && !is_ascii_year("123"));
        assert!(!is_ascii_year("20255") && !is_ascii_year("abcd"));
        assert_eq!(
            tokenize_tar_prefix("1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17").len(),
            16
        );

        let (mut count, mut bytes) = (MAX_TARBALL_ENTRIES - 1, 0u64);
        assert!(validate_tar_listing_line("bin/ok", &mut count, &mut bytes).is_ok());
        assert_eq!(count, MAX_TARBALL_ENTRIES);
        assert!(validate_tar_listing_line("bin/over1", &mut count, &mut bytes).is_err());
        assert!(validate_tar_listing_line("bin/over2", &mut count, &mut bytes).is_err());
        assert!(validate_archive_entry_path("bin\\evil", "bin\\evil").is_err());
        assert!(validate_archive_entry_path("bin/nul\0x", "bin/nul\0x").is_err());
    }
}
