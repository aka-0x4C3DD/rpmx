//! Offline `AppStream` directory scanning, gzip ingestion, and XDG `.desktop` indexing.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::xml::parse_appstream_xml;
use super::yaml::parse_appstream_yaml;
use super::{AppStreamCatalog, DesktopIconEntry, enter_dir_once};

const MAX_XML_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DESKTOP_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
enum CatalogFormat {
    PlainXml,
    GzXml,
    PlainYaml,
    GzYaml,
}

/// Scans standard offline native `AppStream`, Flatpak `AppStream`, and XDG `.desktop` directories.
#[must_use]
pub fn load_default_catalog() -> AppStreamCatalog {
    load_catalog_from_env(
        env::var_os("MOCK_BACKEND").as_deref(),
        env::var("XDG_DATA_HOME").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
    )
}

/// Scans `AppStream` and `.desktop` directories from explicit environment values.
#[must_use]
pub fn load_catalog_from_env(
    mock_backend: Option<&OsStr>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> AppStreamCatalog {
    let (dirs, desktop_dirs) = resolve_catalog_search_dirs(mock_backend, xdg_data_home, home);
    let mut catalog = load_catalog_from_dirs(&dirs);
    catalog.load_desktop_icons_from_dirs(&desktop_dirs);
    catalog
}

fn trim_non_empty_path(raw: Option<&str>) -> Option<PathBuf> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn resolve_catalog_search_dirs(
    mock_backend: Option<&OsStr>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let xdg = trim_non_empty_path(xdg_data_home);
    if let Some(mock_dir) = mock_backend.filter(|v| !v.is_empty()) {
        return resolve_mock_search_dirs(Path::new(mock_dir), xdg.as_deref());
    }
    let mut dirs = system_appstream_dirs();
    let mut desktop_dirs = system_desktop_dirs();
    let local_share = xdg.or_else(|| trim_non_empty_path(home).map(|h| h.join(".local/share")));
    if let Some(base) = local_share {
        dirs.push(base.join("flatpak/appstream"));
        desktop_dirs.push(base.join("applications"));
        desktop_dirs.push(base.join("flatpak/exports/share/applications"));
    }
    (dirs, desktop_dirs)
}

fn resolve_mock_search_dirs(mock: &Path, xdg: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = vec![mock.join("appstream")];
    let mut desktop_dirs = vec![mock.join("applications")];
    if let Some(xdg_dir) = xdg {
        dirs.push(xdg_dir.join("flatpak/appstream"));
        desktop_dirs.push(xdg_dir.join("applications"));
    }
    (dirs, desktop_dirs)
}

fn system_appstream_dirs() -> Vec<PathBuf> {
    [
        "/var/cache/swcatalog/xml",
        "/var/cache/swcatalog/yaml",
        "/var/cache/app-info/xmls",
        "/var/cache/app-info/yaml",
        "/usr/share/swcatalog/xml",
        "/usr/share/swcatalog/yaml",
        "/usr/share/app-info/xmls",
        "/usr/share/app-info/yaml",
        "/var/lib/flatpak/appstream",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

fn system_desktop_dirs() -> Vec<PathBuf> {
    [
        "/usr/share/applications",
        "/usr/local/share/applications",
        "/var/lib/flatpak/exports/share/applications",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// Loads `AppStream` XML and DEP-11 YAML files (uncompressed and `.gz`) from `dirs`.
#[must_use]
pub fn load_catalog_from_dirs(dirs: &[PathBuf]) -> AppStreamCatalog {
    let mut catalog = AppStreamCatalog::default();
    let mut visited_dirs = HashSet::new();
    for dir in dirs {
        collect_catalog_in_dir(dir, 0, &mut visited_dirs, &mut catalog);
    }
    catalog
}

fn collect_catalog_in_dir(
    dir: &Path,
    depth: u8,
    visited_dirs: &mut HashSet<PathBuf>,
    catalog: &mut AppStreamCatalog,
) {
    if !enter_dir_once(dir, depth, 4, visited_dirs) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let (subdirs, files, uncompressed_names) = classify_catalog_entries(entries);
    for (path, lower) in files {
        ingest_catalog_file(catalog, &path, &lower, &uncompressed_names);
    }
    for sub in subdirs {
        collect_catalog_in_dir(&sub, depth + 1, visited_dirs, catalog);
    }
}

fn classify_catalog_entries(
    entries: fs::ReadDir,
) -> (Vec<PathBuf>, Vec<(PathBuf, String)>, HashSet<String>) {
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    let mut uncompressed_names = HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_plain = Path::new(&lower)
            .extension()
            .is_some_and(|e| matches!(e.to_str(), Some("xml" | "yml" | "yaml")));
        if is_plain {
            uncompressed_names.insert(lower.clone());
        }
        files.push((path, lower));
    }
    (subdirs, files, uncompressed_names)
}

fn detect_catalog_format(lower: &str) -> Option<CatalogFormat> {
    let ext = Path::new(lower).extension().and_then(|e| e.to_str());
    match ext {
        Some("xml") => Some(CatalogFormat::PlainXml),
        Some("yml" | "yaml") => Some(CatalogFormat::PlainYaml),
        _ if lower.ends_with(".xml.gz") => Some(CatalogFormat::GzXml),
        _ if lower.ends_with(".yml.gz") || lower.ends_with(".yaml.gz") => {
            Some(CatalogFormat::GzYaml)
        }
        _ => None,
    }
}

fn read_catalog_text(
    path: &Path,
    lower: &str,
    fmt: CatalogFormat,
    uncompressed_names: &HashSet<String>,
) -> Option<String> {
    match fmt {
        CatalogFormat::PlainXml | CatalogFormat::PlainYaml => fs::read_to_string(path).ok(),
        CatalogFormat::GzXml | CatalogFormat::GzYaml => {
            let plain_name = lower.strip_suffix(".gz").unwrap_or("");
            (!uncompressed_names.contains(plain_name))
                .then(|| read_gzip_bounded(path))
                .flatten()
        }
    }
}

fn ingest_catalog_file(
    catalog: &mut AppStreamCatalog,
    path: &Path,
    lower: &str,
    uncompressed_names: &HashSet<String>,
) {
    if !path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES) {
        return;
    }
    let Some(fmt) = detect_catalog_format(lower) else {
        return;
    };
    let Some(text) = read_catalog_text(path, lower, fmt, uncompressed_names) else {
        return;
    };
    let parsed = match fmt {
        CatalogFormat::PlainXml | CatalogFormat::GzXml => parse_appstream_xml(&text),
        CatalogFormat::PlainYaml | CatalogFormat::GzYaml => parse_appstream_yaml(&text),
    };
    catalog.insert_components(parsed);
}

fn read_gzip_bounded(path: &Path) -> Option<String> {
    read_gzip_bounded_with_max(path, MAX_XML_BYTES)
}

fn read_gzip_bounded_with_max(path: &Path, max_bytes: u64) -> Option<String> {
    let mut child = Command::new("gzip")
        .arg("-dc")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    let max_plus_one = max_bytes + 1;
    let read_ok = stdout.take(max_plus_one).read_to_end(&mut buf).is_ok();
    let status = child.wait().ok()?;
    if !read_ok || !status.success() || (buf.len() as u64) > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

pub(super) fn collect_desktop_in_dir(
    dir: &Path,
    depth: u8,
    visited_dirs: &mut HashSet<PathBuf>,
    catalog: &mut AppStreamCatalog,
) {
    if !enter_dir_once(dir, depth, 2, visited_dirs) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_in_dir(&path, depth + 1, visited_dirs, catalog);
        } else {
            index_desktop_file(catalog, &path);
        }
    }
}

fn index_desktop_file(catalog: &mut AppStreamCatalog, path: &Path) {
    if !is_indexable_desktop_file(path) {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let Some((desktop_entry, x_flatpak, exec_bin)) = parse_desktop_entry(&content) else {
        return;
    };
    index_desktop_file_name(catalog, path, &desktop_entry);
    if let Some(flatpak_id) = x_flatpak {
        let lower_id = flatpak_id.to_ascii_lowercase();
        catalog.insert_desktop_icon(&lower_id, desktop_entry.clone());
        catalog.insert_desktop_icon(&format!("{lower_id}.desktop"), desktop_entry.clone());
    }
    if let Some(bin_name) = exec_bin {
        catalog.insert_desktop_exec_icon(&bin_name, desktop_entry);
    }
}

fn is_indexable_desktop_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
        && path.metadata().is_ok_and(|m| m.len() <= MAX_DESKTOP_BYTES)
}

pub(super) fn index_desktop_file_name(
    catalog: &mut AppStreamCatalog,
    path: &Path,
    desktop_entry: &DesktopIconEntry,
) {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let lower_file = file_name.to_ascii_lowercase();
    catalog.insert_desktop_icon(&lower_file, desktop_entry.clone());
    if let Some(stem) = lower_file.strip_suffix(".desktop")
        && !stem.is_empty()
    {
        catalog.insert_desktop_icon(stem, desktop_entry.clone());
    }
}

pub(super) fn insert_desktop_icon_entry(
    map: &mut HashMap<String, DesktopIconEntry>,
    key: &str,
    entry: DesktopIconEntry,
) {
    match map.get_mut(key) {
        Some(existing) => {
            if existing.no_display && !entry.no_display {
                *existing = entry;
            }
        }
        None => {
            map.insert(key.to_owned(), entry);
        }
    }
}

#[derive(Default)]
struct DesktopEntryAcc {
    in_entry: bool,
    entry_type: Option<String>,
    hidden: bool,
    no_display: bool,
    icon: Option<String>,
    x_flatpak: Option<String>,
    exec_raw: Option<String>,
}

impl DesktopEntryAcc {
    fn set_non_empty(slot: &mut Option<String>, val: &str) {
        if !val.is_empty() {
            *slot = Some(val.to_owned());
        }
    }

    fn apply_kv(&mut self, line: &str) {
        let Some((key, val)) = line.split_once('=') else {
            return;
        };
        let val = val.trim();
        match key.trim() {
            "Type" => self.entry_type = Some(val.to_owned()),
            "Hidden" => self.hidden = val.eq_ignore_ascii_case("true"),
            "NoDisplay" => self.no_display = val.eq_ignore_ascii_case("true"),
            "Icon" => Self::set_non_empty(&mut self.icon, val),
            "X-Flatpak" => Self::set_non_empty(&mut self.x_flatpak, val),
            "Exec" => Self::set_non_empty(&mut self.exec_raw, val),
            _ => {}
        }
    }

    fn finish(self) -> Option<(DesktopIconEntry, Option<String>, Option<String>)> {
        if self.hidden {
            return None;
        }
        if self
            .entry_type
            .as_deref()
            .is_some_and(|ty| !ty.eq_ignore_ascii_case("Application"))
        {
            return None;
        }
        let icon = self.icon?;
        let is_path = icon.contains('/');
        let exec_bin = self.exec_raw.and_then(|e| safe_exec_basename(&e));
        Some((
            DesktopIconEntry {
                icon,
                is_path,
                no_display: self.no_display,
            },
            self.x_flatpak,
            exec_bin,
        ))
    }
}

fn parse_desktop_entry(
    content: &str,
) -> Option<(DesktopIconEntry, Option<String>, Option<String>)> {
    let mut acc = DesktopEntryAcc::default();
    for line in content
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
    {
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                acc.in_entry = true;
            } else if acc.in_entry {
                break;
            }
        } else if acc.in_entry {
            acc.apply_kv(line);
        }
    }
    acc.finish()
}

fn safe_exec_basename(exec_line: &str) -> Option<String> {
    let first = exec_line.split_whitespace().next()?;
    let trimmed = first.trim_matches('"').trim_matches('\'');
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())?
        .to_ascii_lowercase();
    if base.is_empty()
        || matches!(
            base.as_str(),
            "env"
                | "sh"
                | "bash"
                | "dash"
                | "zsh"
                | "flatpak"
                | "python"
                | "python3"
                | "java"
                | "gio"
                | "xdg-open"
                | "pkexec"
                | "sudo"
                | "gtk-launch"
        )
    {
        return None;
    }
    Some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_desktop_entry_skips_empty_fields_and_action_sections() {
        let (entry, fp, exec) = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nName=App [Beta]\nComment=[unclosed\n\
             NoDisplay=true\nIcon=keep-ico\nIcon=   \nX-Flatpak=org.example.KeepFp\nX-Flatpak=\n\
             Exec=/usr/bin/keep-bin %u\nExec=  \n[Desktop Action New]\nIcon=wrong\n",
        )
        .expect("parsed desktop entry");
        assert_eq!(entry.icon, "keep-ico");
        assert!(entry.no_display);
        assert_eq!(fp.as_deref(), Some("org.example.KeepFp"));
        assert_eq!(exec.as_deref(), Some("keep-bin"));
        assert!(parse_desktop_entry("[Desktop Entry]\nType=Application\nIcon=\n").is_none());
    }

    #[test]
    fn resolve_catalog_search_dirs_honors_mock_xdg_and_home_precedence() {
        let mock = Path::new("/tmp/mock-cat");
        let (m_dirs, m_desk) =
            resolve_catalog_search_dirs(Some(mock.as_os_str()), Some("   "), Some("/home/ignored"));
        assert_eq!(m_dirs, vec![mock.join("appstream")]);
        assert_eq!(m_desk, vec![mock.join("applications")]);

        let (h_dirs, h_desk) =
            resolve_catalog_search_dirs(None, Some("   "), Some(" /home/tester "));
        assert!(h_dirs.contains(&PathBuf::from(
            "/home/tester/.local/share/flatpak/appstream"
        )));
        assert!(h_desk.contains(&PathBuf::from("/home/tester/.local/share/applications")));
        assert!(h_desk.contains(&PathBuf::from(
            "/home/tester/.local/share/flatpak/exports/share/applications"
        )));

        let (e_dirs, e_desk) =
            resolve_catalog_search_dirs(Some(OsStr::new("")), Some("   "), Some("   "));
        assert_eq!(e_dirs.len(), 9);
        assert_eq!(e_desk.len(), 3);
    }

    #[test]
    fn detect_catalog_format_and_bounds_cover_extensions() {
        assert!(matches!(
            detect_catalog_format("app.xml"),
            Some(CatalogFormat::PlainXml)
        ));
        assert!(matches!(
            detect_catalog_format("app.xml.gz"),
            Some(CatalogFormat::GzXml)
        ));
        assert!(matches!(
            detect_catalog_format("app.yml.gz"),
            Some(CatalogFormat::GzYaml)
        ));
        assert!(detect_catalog_format("notes.txt.gz").is_none());
        assert_eq!(safe_exec_basename("env FOO=1"), None);
        assert_eq!(
            safe_exec_basename("\"/usr/bin/my-app\" %u").as_deref(),
            Some("my-app")
        );
        assert_eq!((MAX_XML_BYTES, MAX_DESKTOP_BYTES), (128 << 20, 1 << 20));
    }

    #[test]
    fn read_gzip_bounded_and_classify_entries_enforce_limits() {
        let dir = crate::catalog::scratch_test_dir("loader-gzip-classify");
        fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        let plain = dir.join("App.XML");
        fs::write(&plain, b"<components/>").expect("write xml");
        let gz_ok = Command::new("gzip").arg("-kf").arg(&plain).status();
        assert!(gz_ok.expect("run gzip").success());
        let gz = dir.join("App.XML.gz");
        let xml = Some("<components/>");
        assert_eq!(read_gzip_bounded(&gz).as_deref(), xml);
        assert_eq!(read_gzip_bounded_with_max(&gz, 13).as_deref(), xml);
        assert_eq!(read_gzip_bounded_with_max(&gz, 12), None);
        let bad_gz = dir.join("bad.xml.gz");
        fs::write(&bad_gz, b"not-gzip").expect("write bad");
        assert_eq!(read_gzip_bounded(&bad_gz), None);
        let (subs, files, names) = classify_catalog_entries(fs::read_dir(&dir).expect("read_dir"));
        assert!(subs == [dir.join("sub")] && files.len() == 3);
        assert!(names.contains("app.xml") && !names.contains("app.xml.gz"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn insert_desktop_icon_entry_prefers_visible_without_overwriting_same_visibility() {
        let mut map = HashMap::new();
        let entry = |icon: &str, no_display| DesktopIconEntry {
            icon: icon.to_owned(),
            is_path: false,
            no_display,
        };
        for (key, first_hidden, second_hidden, expected) in [
            ("ff", false, false, "a"),
            ("tt", true, true, "a"),
            ("ft", false, true, "a"),
            ("tf", true, false, "b"),
        ] {
            insert_desktop_icon_entry(&mut map, key, entry("a", first_hidden));
            insert_desktop_icon_entry(&mut map, key, entry("b", second_hidden));
            assert_eq!(map[key].icon, expected);
        }
    }
}
