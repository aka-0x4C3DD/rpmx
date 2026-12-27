//! `.desktop` launcher `Exec=` parser and matching for external `AppImage` discovery/adoption.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::source::appimage::has_appimage_ext;
use crate::source::appimage_external::{
    ExternalAppImage, ExternalExclusions, RootPair, verified_external_appimage,
};
use crate::source::{canonical_non_symlink_dir, regular_file_exists};

const MAX_DESKTOP_ENTRY_BYTES: u64 = 256 * 1024;

fn is_third_party_desktop_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| !n.starts_with("rpmx-appimage-") && n.ends_with(".desktop"))
        && regular_file_exists(path) == Ok(true)
}

/// Scans `apps_dir` for non-`rpmx` `.desktop` files targeting valid external `.AppImage`s.
pub(super) fn scan_applications_for_external(
    apps_dir: &Path,
    roots: &[RootPair],
    excl: &ExternalExclusions,
    by_canon: &mut BTreeMap<PathBuf, ExternalAppImage>,
) {
    let Some(entries) =
        canonical_non_symlink_dir(apps_dir).and_then(|_| fs::read_dir(apps_dir).ok())
    else {
        return;
    };
    for desktop_path in entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_third_party_desktop_file(p))
    {
        if let Some(bin_target) = parse_desktop_exec_appimage(&desktop_path)
            && let Some((canon_bin, id)) = verified_external_appimage(&bin_target, roots, excl)
        {
            let item = by_canon
                .entry(canon_bin)
                .or_insert_with(|| ExternalAppImage {
                    id,
                    binary_path: bin_target,
                    desktop_paths: Vec::new(),
                });
            item.desktop_paths.push(desktop_path);
        }
    }
}

fn desktop_targets_canon_bin(path: &Path, canon_bin: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
        && regular_file_exists(path) == Ok(true)
        && parse_desktop_exec_appimage(path).is_some_and(|t| {
            regular_file_exists(&t) == Ok(true)
                && fs::canonicalize(&t).ok().as_deref() == Some(canon_bin)
        })
}

/// Collects regular non-symlink `.desktop` files in `apps_dir` whose `Exec=` targets `canon_bin`.
pub(super) fn collect_matching_desktop_launchers(
    apps_dir: &Path,
    canon_bin: &Path,
) -> Vec<PathBuf> {
    let Some(entries) =
        canonical_non_symlink_dir(apps_dir).and_then(|_| fs::read_dir(apps_dir).ok())
    else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| desktop_targets_canon_bin(p, canon_bin))
        .collect();
    matched.sort();
    matched
}

fn parse_desktop_exec_appimage(path: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.len() > MAX_DESKTOP_ENTRY_BYTES {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    extract_appimage_exec_path(find_desktop_entry_exec_value(&raw)?)
}

fn find_desktop_entry_exec_value(raw: &str) -> Option<&str> {
    let (mut in_entry, mut exec_val) = (false, None);
    for line in raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if line.starts_with('[') && line.ends_with(']') {
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && !consume_desktop_entry_line(line, &mut exec_val) {
            return None;
        }
    }
    exec_val
}

fn consume_desktop_entry_line<'a>(line: &'a str, exec_val: &mut Option<&'a str>) -> bool {
    if line
        .strip_prefix("Type=")
        .is_some_and(|k| !k.trim().eq_ignore_ascii_case("Application"))
    {
        return false;
    }
    *exec_val = line.strip_prefix("Exec=").map(str::trim).or(*exec_val);
    true
}

fn extract_appimage_exec_path(raw: &str) -> Option<PathBuf> {
    let tokens = split_desktop_exec_args(raw);
    let mut idx = usize::from(
        tokens
            .first()
            .is_some_and(|t| matches!(t.as_str(), "env" | "/usr/bin/env" | "/bin/env")),
    );
    if idx > 0 {
        while tokens
            .get(idx)
            .is_some_and(|t| !t.starts_with('/') && t.contains('='))
        {
            idx += 1;
        }
    }
    let p = Path::new(tokens.get(idx)?);
    let ok = p.is_absolute()
        && !p.components().any(|c| matches!(c, Component::ParentDir))
        && p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(has_appimage_ext);
    ok.then(|| p.to_path_buf())
}

fn split_desktop_exec_args(raw: &str) -> Vec<String> {
    let (mut args, mut cur, mut quote, mut escaped) = (Vec::new(), String::new(), None, false);
    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
        } else {
            step_exec_char(ch, &mut quote, &mut escaped, &mut cur, &mut args);
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn step_exec_char(
    ch: char,
    quote: &mut Option<char>,
    escaped: &mut bool,
    cur: &mut String,
    args: &mut Vec<String>,
) {
    if matches!((*quote, ch), (Some('"') | None, '\\')) {
        *escaped = true;
    } else if let Some(q) = *quote {
        if ch == q {
            *quote = None;
        } else {
            cur.push(ch);
        }
    } else if matches!(ch, '"' | '\'') {
        *quote = Some(ch);
    } else if ch.is_ascii_whitespace() && !cur.is_empty() {
        args.push(std::mem::take(cur));
    } else if !ch.is_ascii_whitespace() {
        cur.push(ch);
    }
}
