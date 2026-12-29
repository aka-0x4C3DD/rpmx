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

pub(super) fn desktop_targets_canon_bin(path: &Path, canon_bin: &Path) -> bool {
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
    for line in raw.lines().map(str::trim) {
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
    let is_env = tokens
        .first()
        .is_some_and(|t| matches!(t.as_str(), "env" | "/usr/bin/env" | "/bin/env"));
    let cmd = if is_env {
        tokens
            .iter()
            .skip(1)
            .find(|t| t.starts_with('/') || !t.contains('='))?
    } else {
        tokens.first()?
    };
    let p = Path::new(cmd);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DESKTOP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_desktop_dir(tag: &str) -> PathBuf {
        let seq = DESKTOP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("ai-desk-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn desktop_parser_handles_env_vars_sections_size_limit_and_quotes() {
        assert_eq!(MAX_DESKTOP_ENTRY_BYTES, 256 * 1024);
        let dir = temp_desktop_dir("parse");
        let exact = dir.join("exact.desktop");
        let exact_head = b"[Desktop Entry]\n# comment\n# Type=Link\n\nType=Application\nName=[My App\nComment=Bracket]\nExec=/usr/bin/env FOO=1 BAR=2 /opt/ext/App.AppImage --flag\n[Desktop Action Alt]\nExec=/opt/Other.AppImage\n";
        let mut padded = exact_head.to_vec();
        padded.resize(
            usize::try_from(MAX_DESKTOP_ENTRY_BYTES).expect("fits usize"),
            b' ',
        );
        fs::write(&exact, &padded).expect("write exact limit");
        assert_eq!(
            parse_desktop_exec_appimage(&exact),
            Some(PathBuf::from("/opt/ext/App.AppImage"))
        );

        let too_big = dir.join("toobig.desktop");
        padded.push(b' ');
        fs::write(&too_big, &padded).expect("write oversize");
        assert_eq!(parse_desktop_exec_appimage(&too_big), None);

        let rpmx_managed = dir.join("rpmx-appimage-mine.desktop");
        let not_desk = dir.join("notes.txt");
        fs::write(&rpmx_managed, b"[Desktop Entry]\n").expect("write managed");
        fs::write(&not_desk, b"[Desktop Entry]\n").expect("write txt");
        assert!(is_third_party_desktop_file(&exact));
        assert!(!is_third_party_desktop_file(&rpmx_managed));
        assert!(!is_third_party_desktop_file(&not_desk));
        assert_eq!(
            extract_appimage_exec_path("env FOO=1 rel/My.AppImage"),
            None
        );
        assert_eq!(extract_appimage_exec_path("/opt/../bad/My.AppImage"), None);
        assert_eq!(extract_appimage_exec_path("/opt/bin/notapp"), None);
        assert_eq!(
            extract_appimage_exec_path("env FOO=1 /opt/v=1/App.AppImage"),
            Some(PathBuf::from("/opt/v=1/App.AppImage"))
        );
        assert_eq!(
            extract_appimage_exec_path("FOO=1 /opt/ext/App.AppImage"),
            None
        );
        assert_eq!(
            split_desktop_exec_args("\"/opt/One.AppImage\" \"/opt/Two"),
            vec!["/opt/One.AppImage", "/opt/Two"]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
