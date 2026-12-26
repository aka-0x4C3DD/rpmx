//! Offline-first `AppStream` metadata parser and icon resolution policy.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use rpmx_core::config::RpmxConfig;

const MAX_XML_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ICON_BYTES: &str = "2097152";
const MAX_FLATHUB_JSON_BYTES: &str = "524288";

/// Parsed `AppStream` component metadata used to enrich package cards with icons and summaries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AppStreamComponent {
    pub id: String,
    pub pkgname: Option<String>,
    pub name: String,
    pub summary: Option<String>,
    pub stock_icon: Option<String>,
    pub cached_icon: Option<String>,
    pub remote_icon: Option<String>,
    pub categories: Vec<String>,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub launchables: Vec<String>,
}

/// Parsed XDG `.desktop` `[Desktop Entry]` icon metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopIconEntry {
    pub icon: String,
    pub is_path: bool,
    pub no_display: bool,
}

/// Resolution result indicating where to load a package icon from under current policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconResolution {
    CachedFile(PathBuf),
    ThemeIcon(String),
    RemoteDownload(String),
    FallbackIcon(String),
}

/// In-memory index of locally discovered `AppStream` components and `.desktop` icon entries.
#[derive(Debug, Default, Clone)]
pub struct AppStreamCatalog {
    by_pkgname: HashMap<String, AppStreamComponent>,
    by_id: HashMap<String, AppStreamComponent>,
    by_stem: HashMap<String, AppStreamComponent>,
    by_launchable: HashMap<String, AppStreamComponent>,
    desktop_icons: HashMap<String, DesktopIconEntry>,
    desktop_exec_icons: HashMap<String, DesktopIconEntry>,
}

impl AppStreamCatalog {
    /// Inserts parsed components into package-name, component-ID, stem, and launchable indices.
    pub fn insert_components(&mut self, items: Vec<AppStreamComponent>) {
        for item in items {
            self.index_single_component(item);
        }
    }

    fn index_single_component(&mut self, item: AppStreamComponent) {
        if let Some(ref pkg) = item.pkgname {
            let pkg_key = pkg.trim().to_ascii_lowercase();
            if !pkg_key.is_empty() {
                self.by_pkgname
                    .entry(pkg_key)
                    .or_insert_with(|| item.clone());
            }
        }
        for launchable in &item.launchables {
            let l_lower = launchable.trim().to_ascii_lowercase();
            if l_lower.is_empty() {
                continue;
            }
            self.by_launchable
                .entry(l_lower.clone())
                .or_insert_with(|| item.clone());
            if let Some(stem) = l_lower.strip_suffix(".desktop")
                && !stem.is_empty()
            {
                self.by_launchable
                    .entry(stem.to_owned())
                    .or_insert_with(|| item.clone());
            }
        }
        if !item.id.is_empty() {
            let id_lower = item.id.trim().to_ascii_lowercase();
            if let Some(stem) = id_lower.strip_suffix(".desktop")
                && !stem.is_empty()
            {
                self.by_stem
                    .entry(stem.to_owned())
                    .or_insert_with(|| item.clone());
            }
            self.by_id.entry(id_lower).or_insert(item);
        }
    }

    /// Scans XDG `.desktop` directories and indexes `[Desktop Entry]` `Icon=` metadata.
    pub fn load_desktop_icons_from_dirs(&mut self, dirs: &[PathBuf]) {
        let mut visited_dirs = HashSet::new();
        for dir in dirs {
            collect_desktop_in_dir(dir, 0, &mut visited_dirs, self);
        }
    }

    /// Looks up `.desktop` `Icon=` metadata by package identifier or desktop ID.
    #[must_use]
    pub fn find_desktop_icon(&self, name_or_id: &str) -> Option<&DesktopIconEntry> {
        let key = name_or_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        let stripped = key.strip_suffix(".desktop").unwrap_or(&key);
        let with_desktop = (!key.ends_with(".desktop")).then(|| format!("{key}.desktop"));
        self.desktop_icons
            .get(&key)
            .or_else(|| self.desktop_icons.get(stripped))
            .or_else(|| {
                with_desktop
                    .as_deref()
                    .and_then(|k| self.desktop_icons.get(k))
            })
            .or_else(|| self.desktop_exec_icons.get(&key))
            .or_else(|| self.desktop_exec_icons.get(stripped))
    }

    /// Looks up component metadata by package identifier (`rpm` name, Flatpak app ID, or `.desktop` ID).
    #[must_use]
    pub fn find_for_package(&self, name_or_id: &str) -> Option<&AppStreamComponent> {
        let key = name_or_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        let stripped = key.strip_suffix(".desktop").unwrap_or(&key);
        let with_desktop = (!key.ends_with(".desktop")).then(|| format!("{key}.desktop"));
        self.by_pkgname
            .get(&key)
            .or_else(|| self.by_pkgname.get(stripped))
            .or_else(|| self.by_id.get(&key))
            .or_else(|| with_desktop.as_deref().and_then(|k| self.by_id.get(k)))
            .or_else(|| self.by_id.get(stripped))
            .or_else(|| self.by_stem.get(&key))
            .or_else(|| self.by_stem.get(stripped))
            .or_else(|| self.by_launchable.get(&key))
            .or_else(|| self.by_launchable.get(stripped))
            .or_else(|| {
                with_desktop
                    .as_deref()
                    .and_then(|k| self.by_launchable.get(k))
            })
    }

    /// Number of distinct package entries indexed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_id.len().max(self.by_pkgname.len())
    }

    /// Returns `true` when no `AppStream` entries were loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty() && self.by_pkgname.is_empty()
    }

    /// Returns distinct `AppStream` category labels paired with component counts, sorted descending.
    #[must_use]
    pub fn category_chips(&self) -> Vec<(String, usize)> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for comp in self.by_id.values() {
            for cat in &comp.categories {
                *counts.entry(cat.clone()).or_insert(0) += 1;
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        list
    }

    /// Returns indexed `AppStream` components tagged with `category` (case-insensitive).
    #[must_use]
    pub fn components_in_category(&self, category: &str) -> Vec<&AppStreamComponent> {
        let mut items: Vec<&AppStreamComponent> = self
            .by_id
            .values()
            .filter(|c| {
                c.categories
                    .iter()
                    .any(|cat| cat.eq_ignore_ascii_case(category))
            })
            .collect();
        items.sort_by_key(|a| a.name.to_ascii_lowercase());
        items
    }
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

fn resolve_catalog_search_dirs(
    mock_backend: Option<&OsStr>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let xdg = xdg_data_home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(mock_dir) = mock_backend.filter(|v| !v.is_empty()) {
        let mock_path = PathBuf::from(mock_dir);
        let mut mock_dirs = vec![mock_path.join("appstream")];
        let mut desktop_dirs = vec![mock_path.join("applications")];
        if let Some(ref xdg_dir) = xdg {
            mock_dirs.push(xdg_dir.join("flatpak/appstream"));
            desktop_dirs.push(xdg_dir.join("applications"));
        }
        return (mock_dirs, desktop_dirs);
    }
    let mut dirs = vec![
        PathBuf::from("/var/cache/swcatalog/xml"),
        PathBuf::from("/var/cache/swcatalog/yaml"),
        PathBuf::from("/var/cache/app-info/xmls"),
        PathBuf::from("/var/cache/app-info/yaml"),
        PathBuf::from("/usr/share/swcatalog/xml"),
        PathBuf::from("/usr/share/swcatalog/yaml"),
        PathBuf::from("/usr/share/app-info/xmls"),
        PathBuf::from("/usr/share/app-info/yaml"),
        PathBuf::from("/var/lib/flatpak/appstream"),
    ];
    let mut desktop_dirs = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
    ];
    let local_share = xdg.or_else(|| {
        home.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| PathBuf::from(h).join(".local/share"))
    });
    if let Some(base) = local_share {
        dirs.push(base.join("flatpak/appstream"));
        desktop_dirs.push(base.join("applications"));
        desktop_dirs.push(base.join("flatpak/exports/share/applications"));
    }
    (dirs, desktop_dirs)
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
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited_dirs.insert(canonical) {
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

fn ingest_catalog_file(
    catalog: &mut AppStreamCatalog,
    path: &Path,
    lower: &str,
    uncompressed_names: &HashSet<String>,
) {
    if !path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES) {
        return;
    }
    let ext = Path::new(lower).extension().and_then(|e| e.to_str());
    let plain_xml = ext == Some("xml");
    let gz_xml = lower.ends_with(".xml.gz");
    let plain_yaml = matches!(ext, Some("yml" | "yaml"));
    let gz_yaml = lower.ends_with(".yml.gz") || lower.ends_with(".yaml.gz");

    let content = if plain_xml || plain_yaml {
        fs::read_to_string(path).ok()
    } else if (gz_xml || gz_yaml)
        && !uncompressed_names.contains(lower.strip_suffix(".gz").unwrap_or(""))
    {
        read_gzip_bounded(path)
    } else {
        None
    };

    let Some(text) = content else {
        return;
    };
    let parsed = if plain_xml || gz_xml {
        parse_appstream_xml(&text)
    } else {
        parse_appstream_yaml(&text)
    };
    catalog.insert_components(parsed);
}

fn read_gzip_bounded(path: &Path) -> Option<String> {
    let mut child = Command::new("gzip")
        .arg("-dc")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    let max_plus_one = MAX_XML_BYTES + 1;
    let read_ok = stdout.take(max_plus_one).read_to_end(&mut buf).is_ok();
    let status = child.wait().ok()?;
    if !read_ok || !status.success() || (buf.len() as u64) > MAX_XML_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn collect_desktop_in_dir(
    dir: &Path,
    depth: u8,
    visited_dirs: &mut HashSet<PathBuf>,
    catalog: &mut AppStreamCatalog,
) {
    if depth > 2 || !dir.is_dir() {
        return;
    }
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited_dirs.insert(canonical) {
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
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
        || !path.metadata().is_ok_and(|m| m.len() <= 1024 * 1024)
    {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let Some((desktop_entry, x_flatpak, exec_bin)) = parse_desktop_entry(&content) else {
        return;
    };
    if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
        let lower_file = file_name.to_ascii_lowercase();
        insert_desktop_icon_entry(
            &mut catalog.desktop_icons,
            &lower_file,
            desktop_entry.clone(),
        );
        if let Some(stem) = lower_file.strip_suffix(".desktop")
            && !stem.is_empty()
        {
            insert_desktop_icon_entry(&mut catalog.desktop_icons, stem, desktop_entry.clone());
        }
    }
    if let Some(flatpak_id) = x_flatpak {
        let lower_id = flatpak_id.to_ascii_lowercase();
        insert_desktop_icon_entry(&mut catalog.desktop_icons, &lower_id, desktop_entry.clone());
        insert_desktop_icon_entry(
            &mut catalog.desktop_icons,
            &format!("{lower_id}.desktop"),
            desktop_entry.clone(),
        );
    }
    if let Some(bin_name) = exec_bin {
        insert_desktop_icon_entry(&mut catalog.desktop_exec_icons, &bin_name, desktop_entry);
    }
}

fn insert_desktop_icon_entry(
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
    fn apply_kv(&mut self, line: &str) {
        let Some((key, val)) = line.split_once('=') else {
            return;
        };
        let val = val.trim();
        match key.trim() {
            "Type" => self.entry_type = Some(val.to_owned()),
            "Hidden" => self.hidden = val.eq_ignore_ascii_case("true"),
            "NoDisplay" => self.no_display = val.eq_ignore_ascii_case("true"),
            "Icon" if !val.is_empty() => self.icon = Some(val.to_owned()),
            "X-Flatpak" if !val.is_empty() => self.x_flatpak = Some(val.to_owned()),
            "Exec" if !val.is_empty() => self.exec_raw = Some(val.to_owned()),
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

/// Extracts `<component>` metadata entries from uncompressed `AppStream` XML safely.
#[must_use]
pub fn parse_appstream_xml(xml: &str) -> Vec<AppStreamComponent> {
    let mut components = Vec::new();
    let mut rest = xml;
    while let Some(start_idx) = rest.find("<component") {
        let after_start = &rest[start_idx..];
        let Some(tag_end) = after_start.find('>') else {
            break;
        };
        let body_start = &after_start[tag_end + 1..];
        let Some(close_idx) = body_start.find("</component>") else {
            break;
        };
        let block = &body_start[..close_idx];
        rest = &body_start[close_idx + "</component>".len()..];

        let id = extract_first_tag_text(block, "id").unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let pkgname = extract_first_tag_text(block, "pkgname");
        let name = extract_first_tag_text(block, "name").unwrap_or_else(|| id.clone());
        let summary = extract_first_tag_text(block, "summary");
        let (stock_icon, cached_icon, remote_icon) = extract_icons(block);
        let categories = extract_all_tag_text(block, "category");
        let homepage = extract_homepage_url(block);
        let license = extract_first_tag_text(block, "project_license");
        let launchables = extract_desktop_launchables(block);

        components.push(AppStreamComponent {
            id,
            pkgname,
            name,
            summary,
            stock_icon,
            cached_icon,
            remote_icon,
            categories,
            homepage,
            license,
            launchables,
        });
    }
    components
}

fn extract_desktop_launchables(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(idx) = rest.find("<launchable") {
        let after = &rest[idx + "<launchable".len()..];
        let Some(gt_idx) = after.find('>') else {
            break;
        };
        let attrs = &after[..gt_idx];
        let body = &after[gt_idx + 1..];
        let Some(end_idx) = body.find("</launchable>") else {
            break;
        };
        let val = decode_basic_entities(body[..end_idx].trim());
        rest = &body[end_idx + "</launchable>".len()..];
        let ty = extract_xml_attr(attrs, "type");
        if ty.as_deref() == Some("desktop-id")
            && !val.is_empty()
            && !out.iter().any(|existing: &String| existing == &val)
        {
            out.push(val);
        }
    }
    out
}

fn extract_xml_attr(attrs: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(idx) = attrs.find(&needle) {
            let after = &attrs[idx + needle.len()..];
            if let Some(end) = after.find(quote) {
                return Some(after[..end].trim().to_owned());
            }
        }
    }
    None
}

fn icon_size_score(width: Option<u32>, height: Option<u32>, scale: Option<u32>) -> u32 {
    let dim = width.unwrap_or(0).max(height.unwrap_or(0));
    let s = scale.unwrap_or(1);
    match (dim, s) {
        (128, 1) => 1000,
        (64, 1) => 900,
        (128, _) => 850,
        (64, _) => 800,
        (96, 1) => 750,
        (96, _) => 700,
        (d, 1) if d >= 64 => 600 + d.min(300),
        (d, _) if d >= 64 => 500 + d.min(200),
        (48, 1) => 400,
        (48, _) => 350,
        (d, _) if d > 0 => 100 + d.min(200),
        _ => 1,
    }
}

fn extract_first_tag_text(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut cursor = block;
    while let Some(idx) = cursor.find(&open) {
        let after = &cursor[idx + open.len()..];
        let first_ch = after.chars().next()?;
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            cursor = after;
            continue;
        }
        let gt_idx = after.find('>')?;
        let attrs = &after[..gt_idx];
        let body = &after[gt_idx + 1..];
        let end_idx = body.find(&close)?;
        if attrs.contains("xml:lang=") {
            cursor = &body[end_idx + close.len()..];
            continue;
        }
        let text = decode_basic_entities(body[..end_idx].trim());
        if !text.is_empty() {
            return Some(text);
        }
        cursor = &body[end_idx + close.len()..];
    }
    None
}

fn extract_icons(block: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut stock = None;
    let mut cached = None;
    let mut cached_score = 0_u32;
    let mut remote = None;
    let mut remote_score = 0_u32;
    let mut rest = block;

    while let Some(idx) = rest.find("<icon") {
        let after = &rest[idx + "<icon".len()..];
        let Some(gt_idx) = after.find('>') else {
            break;
        };
        let attrs = &after[..gt_idx];
        let body = &after[gt_idx + 1..];
        let Some(end_idx) = body.find("</icon>") else {
            break;
        };
        let val = decode_basic_entities(body[..end_idx].trim());
        rest = &body[end_idx + "</icon>".len()..];
        if val.is_empty() {
            continue;
        }
        let icon_type = extract_xml_attr(attrs, "type");
        let width = extract_xml_attr(attrs, "width").and_then(|s| s.parse::<u32>().ok());
        let height = extract_xml_attr(attrs, "height").and_then(|s| s.parse::<u32>().ok());
        let scale = extract_xml_attr(attrs, "scale").and_then(|s| s.parse::<u32>().ok());
        let score = icon_size_score(width, height, scale);
        match icon_type.as_deref() {
            Some("stock") if stock.is_none() => {
                stock = Some(val);
            }
            Some("cached") if score > cached_score => {
                cached_score = score;
                cached = Some(val);
            }
            Some("remote") if score > remote_score => {
                remote_score = score;
                remote = Some(val);
            }
            _ => {}
        }
    }
    (stock, cached, remote)
}

/// Extracts `AppStream` components from a DEP-11 YAML document stream.
#[must_use]
pub fn parse_appstream_yaml(yaml: &str) -> Vec<AppStreamComponent> {
    let docs = split_yaml_docs(yaml);
    let mut media_base_url: Option<String> = None;
    let mut components = Vec::new();
    for doc_lines in docs {
        if let Some(updated) = extract_header_media_base_url(&doc_lines) {
            media_base_url = Some(updated);
        }
        if let Some(comp) = parse_yaml_component(&doc_lines, media_base_url.as_deref()) {
            components.push(comp);
        }
    }
    components
}

fn split_yaml_docs(yaml: &str) -> Vec<Vec<&str>> {
    let mut docs = Vec::new();
    let mut current = Vec::new();
    for line in yaml.lines() {
        let trimmed = line.trim();
        let is_sep = trimmed == "---" || trimmed.starts_with("--- ") || trimmed == "...";
        if is_sep {
            if !current.is_empty() {
                docs.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        docs.push(current);
    }
    docs
}

fn extract_header_media_base_url(doc_lines: &[&str]) -> Option<String> {
    for line in doc_lines {
        if line.starts_with("ID:") {
            return None;
        }
        if let Some(raw) = line.trim().strip_prefix("MediaBaseUrl:") {
            let candidate = unquote_yaml(raw.trim());
            if candidate.starts_with("https://") {
                return Some(candidate.trim_end_matches('/').to_owned());
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum TopSection {
    #[default]
    None,
    Packages,
    Name,
    Summary,
    Categories,
    Url,
    Launchable,
    Icon,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum IconSub {
    #[default]
    None,
    Cached,
    Remote,
}

#[derive(Default)]
struct YamlIconItem {
    is_remote: bool,
    value: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    scale: Option<u32>,
}

#[derive(Default)]
struct YamlComponentAcc<'a> {
    media_base_url: Option<&'a str>,
    id: Option<String>,
    pkgname: Option<String>,
    name: Option<String>,
    name_rank: u8,
    summary: Option<String>,
    summary_rank: u8,
    stock_icon: Option<String>,
    cached_icon: Option<String>,
    cached_score: u32,
    remote_icon: Option<String>,
    remote_score: u32,
    categories: Vec<String>,
    homepage: Option<String>,
    license: Option<String>,
    launchables: Vec<String>,
    top: TopSection,
    icon_sub: IconSub,
    launchable_desktop: bool,
    pending_icon: Option<YamlIconItem>,
}

impl<'a> YamlComponentAcc<'a> {
    fn new(media_base_url: Option<&'a str>) -> Self {
        Self {
            media_base_url,
            ..Self::default()
        }
    }

    fn flush_pending_icon(&mut self) {
        let Some(item) = self.pending_icon.take() else {
            return;
        };
        let Some(val) = item.value.filter(|v| !v.is_empty()) else {
            return;
        };
        let score = icon_size_score(item.width, item.height, item.scale);
        if item.is_remote {
            let full_url = if val.starts_with("https://") || val.starts_with("http://") {
                val
            } else if let Some(base) = self.media_base_url {
                format!("{base}/{}", val.trim_start_matches('/'))
            } else {
                return;
            };
            if full_url.starts_with("https://") && score > self.remote_score {
                self.remote_score = score;
                self.remote_icon = Some(full_url);
            }
        } else if score > self.cached_score {
            self.cached_score = score;
            self.cached_icon = Some(val);
        }
    }

    fn push_unique_string(target: &mut Vec<String>, value: String) {
        if !value.is_empty() && !target.contains(&value) {
            target.push(value);
        }
    }

    fn apply_localized_line(slot: &mut Option<String>, best_rank: &mut u8, line: &str) {
        let Some((lang, raw_val)) = line.split_once(':') else {
            return;
        };
        let rank = yaml_locale_rank(lang.trim());
        let val = unquote_yaml(raw_val.trim());
        if !val.is_empty() && rank > *best_rank {
            *slot = Some(val);
            *best_rank = rank;
        }
    }

    fn handle_top_line(&mut self, trimmed: &str) {
        self.flush_pending_icon();
        self.icon_sub = IconSub::None;
        self.launchable_desktop = false;
        self.top = TopSection::None;

        let Some((key, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        let val = raw_val.trim();
        match key.trim() {
            "ID" if !val.is_empty() => self.id = Some(unquote_yaml(val)),
            "Package" if !val.is_empty() => self.pkgname = Some(unquote_yaml(val)),
            "Packages" => self.handle_top_packages(val),
            "Name" => {
                if val.is_empty() {
                    self.top = TopSection::Name;
                } else {
                    self.name = Some(unquote_yaml(val));
                    self.name_rank = 3;
                }
            }
            "Summary" => {
                if val.is_empty() {
                    self.top = TopSection::Summary;
                } else {
                    self.summary = Some(unquote_yaml(val));
                    self.summary_rank = 3;
                }
            }
            "ProjectLicense" | "License" if !val.is_empty() => {
                self.license = Some(unquote_yaml(val));
            }
            "Categories" => self.handle_top_categories(val),
            "Url" => self.top = TopSection::Url,
            "Launchable" => self.top = TopSection::Launchable,
            "Icon" => self.top = TopSection::Icon,
            _ => {}
        }
    }

    fn handle_top_packages(&mut self, val: &str) {
        if let Some(first) = parse_inline_yaml_list(val).into_iter().next() {
            self.pkgname = Some(first);
        } else {
            self.top = TopSection::Packages;
        }
    }

    fn handle_top_categories(&mut self, val: &str) {
        let inline = parse_inline_yaml_list(val);
        if inline.is_empty() && val.is_empty() {
            self.top = TopSection::Categories;
            return;
        }
        for cat in inline {
            Self::push_unique_string(&mut self.categories, cat);
        }
    }

    fn handle_nested_line(&mut self, trimmed: &str) {
        match self.top {
            TopSection::Packages => {
                if let Some(item) = trimmed.strip_prefix("- ")
                    && self.pkgname.is_none()
                {
                    let pkg = unquote_yaml(item.trim());
                    if !pkg.is_empty() {
                        self.pkgname = Some(pkg);
                    }
                }
            }
            TopSection::Name => {
                Self::apply_localized_line(&mut self.name, &mut self.name_rank, trimmed);
            }
            TopSection::Summary => {
                Self::apply_localized_line(&mut self.summary, &mut self.summary_rank, trimmed);
            }
            TopSection::Categories => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    Self::push_unique_string(&mut self.categories, unquote_yaml(item.trim()));
                }
            }
            TopSection::Url => self.handle_url_line(trimmed),
            TopSection::Launchable => self.handle_launchable_line(trimmed),
            TopSection::Icon => self.handle_icon_line(trimmed),
            TopSection::None => {}
        }
    }

    fn handle_url_line(&mut self, trimmed: &str) {
        if let Some((k, raw_val)) = trimmed.split_once(':')
            && k.trim() == "homepage"
        {
            let url = unquote_yaml(raw_val.trim());
            if url.starts_with("https://") || url.starts_with("http://") {
                self.homepage = Some(url);
            }
        }
    }

    fn handle_launchable_line(&mut self, trimmed: &str) {
        if let Some(item) = trimmed.strip_prefix("- ") {
            if self.launchable_desktop {
                Self::push_unique_string(&mut self.launchables, unquote_yaml(item.trim()));
            }
            return;
        }
        let Some((k, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        if k.trim() == "desktop-id" {
            self.launchable_desktop = true;
            for item in parse_inline_yaml_list(raw_val.trim()) {
                Self::push_unique_string(&mut self.launchables, item);
            }
        } else {
            self.launchable_desktop = false;
        }
    }

    fn handle_icon_line(&mut self, trimmed: &str) {
        if let Some(item_rest) = trimmed.strip_prefix("- ") {
            self.flush_pending_icon();
            if self.icon_sub != IconSub::None {
                let mut item = YamlIconItem {
                    is_remote: self.icon_sub == IconSub::Remote,
                    ..YamlIconItem::default()
                };
                apply_yaml_icon_kv(&mut item, item_rest.trim());
                self.pending_icon = Some(item);
            }
            return;
        }
        let Some((k, raw_val)) = trimmed.split_once(':') else {
            return;
        };
        let val = raw_val.trim();
        match k.trim() {
            "stock" => {
                self.flush_pending_icon();
                self.icon_sub = IconSub::None;
                let s = unquote_yaml(val);
                if !s.is_empty() {
                    self.stock_icon = Some(s);
                }
            }
            "cached" => {
                self.flush_pending_icon();
                self.icon_sub = IconSub::Cached;
            }
            "remote" => {
                self.flush_pending_icon();
                self.icon_sub = IconSub::Remote;
            }
            "local" => {
                self.flush_pending_icon();
                self.icon_sub = IconSub::None;
            }
            _ => {
                if let Some(ref mut item) = self.pending_icon {
                    apply_yaml_icon_kv(item, trimmed);
                }
            }
        }
    }

    fn finish(mut self) -> Option<AppStreamComponent> {
        self.flush_pending_icon();
        let id = self.id.filter(|s| !s.is_empty())?;
        let name = self.name.unwrap_or_else(|| id.clone());
        Some(AppStreamComponent {
            id,
            pkgname: self.pkgname,
            name,
            summary: self.summary,
            stock_icon: self.stock_icon,
            cached_icon: self.cached_icon,
            remote_icon: self.remote_icon,
            categories: self.categories,
            homepage: self.homepage,
            license: self.license,
            launchables: self.launchables,
        })
    }
}

fn parse_yaml_component(
    lines: &[&str],
    media_base_url: Option<&str>,
) -> Option<AppStreamComponent> {
    let mut acc = YamlComponentAcc::new(media_base_url);
    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        if indent == 0 {
            acc.handle_top_line(trimmed);
        } else {
            acc.handle_nested_line(trimmed);
        }
    }
    acc.finish()
}

fn apply_yaml_icon_kv(item: &mut YamlIconItem, line: &str) {
    let Some((k, raw_val)) = line.split_once(':') else {
        return;
    };
    let val = unquote_yaml(raw_val.trim());
    match k.trim() {
        "name" if !item.is_remote => item.value = Some(val),
        "url" if item.is_remote => item.value = Some(val),
        "width" => item.width = val.parse::<u32>().ok(),
        "height" => item.height = val.parse::<u32>().ok(),
        "scale" => item.scale = val.parse::<u32>().ok(),
        _ => {}
    }
}

fn yaml_locale_rank(lang: &str) -> u8 {
    if lang == "C" {
        3
    } else if lang == "en" || lang.starts_with("en_") || lang.starts_with("en-") {
        2
    } else {
        1
    }
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    trimmed.to_owned()
}

fn parse_inline_yaml_list(val: &str) -> Vec<String> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    inner
        .split(',')
        .map(unquote_yaml)
        .filter(|s| !s.is_empty())
        .collect()
}

fn extract_all_tag_text(block: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut cursor = block;
    while let Some(idx) = cursor.find(&open) {
        let after = &cursor[idx + open.len()..];
        let Some(first_ch) = after.chars().next() else {
            break;
        };
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            cursor = after;
            continue;
        }
        let Some(gt_idx) = after.find('>') else {
            break;
        };
        let body = &after[gt_idx + 1..];
        let Some(end_idx) = body.find(&close) else {
            break;
        };
        let text = decode_basic_entities(body[..end_idx].trim());
        if !text.is_empty() && !out.iter().any(|existing: &String| existing == &text) {
            out.push(text);
        }
        cursor = &body[end_idx + close.len()..];
    }
    out
}

fn extract_homepage_url(block: &str) -> Option<String> {
    let mut rest = block;
    while let Some(idx) = rest.find("<url") {
        let after = &rest[idx + "<url".len()..];
        let gt_idx = after.find('>')?;
        let attrs = &after[..gt_idx];
        let body = &after[gt_idx + 1..];
        let end_idx = body.find("</url>")?;
        let raw = decode_basic_entities(body[..end_idx].trim());
        rest = &body[end_idx + "</url>".len()..];
        if (attrs.contains("type=\"homepage\"") || attrs.contains("type='homepage'"))
            && (raw.starts_with("https://") || raw.starts_with("http://"))
        {
            return Some(raw);
        }
    }
    None
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Resolves the best icon source offline-first, gating remote HTTP(S) downloads on config policy.
#[must_use]
pub fn resolve_icon_policy(
    comp: &AppStreamComponent,
    cached_dirs: &[PathBuf],
    config: &RpmxConfig,
) -> IconResolution {
    if let Some(ref cached_name) = comp.cached_icon
        && !cached_name.contains("..")
        && !cached_name.contains('/')
    {
        for dir in cached_dirs {
            let candidate = dir.join(cached_name);
            if candidate.is_file() {
                return IconResolution::CachedFile(candidate);
            }
        }
    }

    if let Some(ref stock) = comp.stock_icon {
        return IconResolution::ThemeIcon(stock.clone());
    }

    if config.downloads.icons
        && !config.offline
        && let Some(ref remote) = comp.remote_icon
        && remote.starts_with("https://")
    {
        return IconResolution::RemoteDownload(remote.clone());
    }

    IconResolution::FallbackIcon("package-x-generic".to_owned())
}

/// Returns standard offline `AppStream` and local `rpmx` icon cache leaf directories,
/// ordered deterministically by resolution (`scalable` > `128x128` > `64x64` > `48x48`).
#[must_use]
pub fn default_icon_cache_dirs() -> Vec<PathBuf> {
    let user_cache = user_icon_cache_dir();
    let mut roots = vec![
        user_cache.clone(),
        PathBuf::from("/var/cache/swcatalog/icons"),
        PathBuf::from("/var/cache/app-info/icons"),
        PathBuf::from("/usr/share/swcatalog/icons"),
        PathBuf::from("/usr/share/app-info/icons"),
        PathBuf::from("/var/lib/flatpak/appstream"),
    ];
    if let Ok(xdg_data) = env::var("XDG_DATA_HOME")
        && !xdg_data.trim().is_empty()
    {
        roots.push(PathBuf::from(xdg_data).join("flatpak/appstream"));
    } else if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        roots.push(PathBuf::from(home).join(".local/share/flatpak/appstream"));
    }

    collect_icon_cache_dirs_with_user(&roots, &user_cache)
}

/// Collects and sorts `AppStream` and local icon cache directories from `roots` up to depth 6.
#[must_use]
pub fn collect_icon_cache_dirs_from_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    collect_icon_cache_dirs_with_user(roots, &user_icon_cache_dir())
}

fn collect_icon_cache_dirs_with_user(roots: &[PathBuf], user_cache: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut visited = HashSet::new();
    for root in roots {
        collect_subdirs(root, 0, &mut visited, &mut dirs);
    }
    dirs.sort_by_key(|p| {
        let is_user = u8::from(!p.starts_with(user_cache));
        (is_user, dir_resolution_rank(p))
    });
    dirs
}

fn is_appstream_size_subdir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name == "scalable" {
        return true;
    }
    let base = name.split('@').next().unwrap_or(name);
    let Some((w, h)) = base.split_once('x') else {
        return false;
    };
    !w.is_empty()
        && !h.is_empty()
        && w.bytes().all(|b| b.is_ascii_digit())
        && h.bytes().all(|b| b.is_ascii_digit())
}

const DIR_RANK_TABLE: &[(&str, u8)] = &[
    ("scalable", 1),
    ("128x128", 2),
    ("128x128@2", 3),
    ("96x96", 4),
    ("64x64", 5),
    ("64x64@2", 6),
    ("48x48", 7),
    ("32x32", 8),
];

fn dir_resolution_rank(path: &Path) -> u8 {
    path.components()
        .rev()
        .find_map(|comp| {
            let s = comp.as_os_str().to_string_lossy();
            DIR_RANK_TABLE
                .iter()
                .find_map(|&(name, rank)| (s.as_ref() == name).then_some(rank))
        })
        .unwrap_or(9)
}

fn collect_subdirs(dir: &Path, depth: u8, visited: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    if depth > 6 || !dir.is_dir() {
        return;
    }
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    out.push(dir.to_path_buf());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();
    for p in subdirs {
        collect_subdirs(&p, depth + 1, visited, out);
    }
}

/// Path to the user icon cache directory (`$XDG_CACHE_HOME/rpmx/icons`).
#[must_use]
pub fn user_icon_cache_dir() -> PathBuf {
    let base = env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map_or_else(
            || {
                env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(env::temp_dir, |h| PathBuf::from(h).join(".cache"))
            },
            PathBuf::from,
        );
    base.join("rpmx").join("icons")
}

fn extract_image_ext(url: &str) -> String {
    let path_part = url.split('?').next().unwrap_or(url);
    Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| matches!(e.as_str(), "png" | "svg" | "jpg" | "jpeg" | "webp" | "jxl"))
        .unwrap_or_else(|| "png".to_owned())
}

/// Maps an HTTPS icon URL to a safe single-segment cache filename (`icon-<hash>.<ext>`).
#[must_use]
pub fn cached_icon_filename(url: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("icon-{hash:016x}.{}", extract_image_ext(url))
}

fn has_valid_app_id_chars(s: &str) -> bool {
    s.contains('.')
        && s.split('.').all(|seg| !seg.is_empty())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates a reverse-DNS Flatpak application identifier before constructing API/cache paths.
#[must_use]
pub fn is_valid_flatpak_app_id(app_id: &str) -> bool {
    let s = app_id.trim();
    let valid_edges =
        !s.is_empty() && !s.starts_with('-') && !s.starts_with('.') && !s.ends_with('.');
    valid_edges && !s.contains("..") && has_valid_app_id_chars(s)
}

/// Returns ordered candidate local cache paths for a Flathub API v2 downloaded icon.
#[must_use]
pub fn cached_flathub_icon_candidates(cache_dir: &Path, app_id: &str) -> Vec<PathBuf> {
    if !is_valid_flatpak_app_id(app_id) {
        return Vec::new();
    }
    let lower = app_id.trim().to_ascii_lowercase();
    ["png", "svg", "webp", "jpg", "jpeg", "jxl"]
        .into_iter()
        .map(|ext| cache_dir.join(format!("flathub-{lower}.{ext}")))
        .collect()
}

/// Resolves an icon offline-first and checks the local downloaded remote-icon cache before
/// scheduling a background fetch.
#[must_use]
pub fn resolve_cached_or_policy(
    comp: &AppStreamComponent,
    cached_dirs: &[PathBuf],
    config: &RpmxConfig,
) -> IconResolution {
    resolve_cached_or_effective(comp, cached_dirs, config, false)
}

/// Resolves an icon offline-first like [`resolve_cached_or_policy`], additionally honoring a
/// transient session `force_offline` override (`--offline`) to block remote icon downloads.
#[must_use]
pub fn resolve_cached_or_effective(
    candidate: &AppStreamComponent,
    icon_dirs: &[PathBuf],
    config: &RpmxConfig,
    force_offline: bool,
) -> IconResolution {
    match resolve_icon_policy(candidate, icon_dirs, config) {
        IconResolution::RemoteDownload(url) => {
            let local = user_icon_cache_dir().join(cached_icon_filename(&url));
            if local.is_file() {
                IconResolution::CachedFile(local)
            } else if force_offline {
                IconResolution::FallbackIcon("package-x-generic".to_owned())
            } else {
                IconResolution::RemoteDownload(url)
            }
        }
        other => other,
    }
}

/// Input query parameters for [`resolve_package_icon_with`].
#[derive(Clone, Copy)]
pub struct IconResolveQuery<'a> {
    pub catalog: &'a AppStreamCatalog,
    pub pkg_name: &'a str,
    pub icon_dirs: &'a [PathBuf],
    pub config: &'a RpmxConfig,
    pub force_offline: bool,
}

/// Full-color package icon resolver honoring `AppStream` caches, Flathub cache, `.desktop` `Icon=`,
/// non-symbolic `IconTheme` probes, and bounded remote fetching.
pub fn resolve_package_icon_with<F, G>(
    query: IconResolveQuery<'_>,
    mut can_load_file: F,
    mut resolve_theme_icon: G,
) -> IconResolution
where
    F: FnMut(&Path) -> bool,
    G: FnMut(&str) -> Option<String>,
{
    let comp = query.catalog.find_for_package(query.pkg_name);
    let mut ordered_dirs: Vec<PathBuf> = query.icon_dirs.to_vec();
    ordered_dirs.sort_by_key(|p| dir_resolution_rank(p));
    let user_dir = user_icon_cache_dir();

    resolve_appstream_cached_icon(comp, &ordered_dirs, &mut can_load_file)
        .or_else(|| {
            resolve_cached_flathub_icon(
                query.pkg_name,
                comp,
                &user_dir,
                query.icon_dirs,
                &mut can_load_file,
            )
            .map(IconResolution::CachedFile)
        })
        .or_else(|| {
            resolve_desktop_entry_icon(
                query.catalog,
                query.pkg_name,
                comp,
                &mut can_load_file,
                &mut resolve_theme_icon,
            )
        })
        .or_else(|| {
            comp.and_then(|c| c.stock_icon.as_deref())
                .and_then(&mut resolve_theme_icon)
                .map(IconResolution::ThemeIcon)
        })
        .or_else(|| resolve_theme_probe_icon(query.pkg_name, comp, &mut resolve_theme_icon))
        .or_else(|| {
            resolve_remote_cached_or_download(
                comp,
                &user_dir,
                &ordered_dirs,
                &query,
                &mut can_load_file,
            )
        })
        .unwrap_or_else(|| IconResolution::FallbackIcon("package-x-generic".to_owned()))
}

fn resolve_appstream_cached_icon<F>(
    comp: Option<&AppStreamComponent>,
    ordered_dirs: &[PathBuf],
    can_load_file: &mut F,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
{
    let cached_name = comp?.cached_icon.as_deref()?;
    if cached_name.contains("..") || cached_name.contains('/') {
        return None;
    }
    ordered_dirs
        .iter()
        .map(|dir| dir.join(cached_name))
        .find(|cand| cand.is_file() && can_load_file(cand))
        .map(IconResolution::CachedFile)
}

fn resolve_desktop_entry_icon<F, G>(
    catalog: &AppStreamCatalog,
    pkg_name: &str,
    comp: Option<&AppStreamComponent>,
    can_load_file: &mut F,
    resolve_theme_icon: &mut G,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
    G: FnMut(&str) -> Option<String>,
{
    let entry = catalog.find_desktop_icon(pkg_name).or_else(|| {
        comp.and_then(|c| {
            catalog.find_desktop_icon(&c.id).or_else(|| {
                c.launchables
                    .iter()
                    .find_map(|l| catalog.find_desktop_icon(l))
            })
        })
    })?;
    if entry.is_path {
        let path = PathBuf::from(&entry.icon);
        return (path.is_file() && can_load_file(&path))
            .then_some(IconResolution::CachedFile(path));
    }
    if let Some(resolved) = resolve_theme_icon(&entry.icon) {
        return Some(IconResolution::ThemeIcon(resolved));
    }
    pixmap_candidates(&entry.icon)
        .into_iter()
        .find(|p| p.is_file() && can_load_file(p))
        .map(IconResolution::CachedFile)
}

fn resolve_theme_probe_icon<G>(
    pkg_name: &str,
    comp: Option<&AppStreamComponent>,
    resolve_theme_icon: &mut G,
) -> Option<IconResolution>
where
    G: FnMut(&str) -> Option<String>,
{
    let mut probe_names = Vec::new();
    push_probe_variants(&mut probe_names, pkg_name);
    if let Some(c) = comp {
        push_probe_variants(&mut probe_names, &c.id);
        for launchable in &c.launchables {
            push_probe_variants(&mut probe_names, launchable);
        }
    }
    probe_names
        .into_iter()
        .find_map(|name| resolve_theme_icon(&name))
        .map(IconResolution::ThemeIcon)
}

fn resolve_remote_cached_or_download<F>(
    comp: Option<&AppStreamComponent>,
    user_dir: &Path,
    ordered_dirs: &[PathBuf],
    query: &IconResolveQuery<'_>,
    can_load_file: &mut F,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
{
    let remote = comp?.remote_icon.as_deref()?;
    if !remote.starts_with("https://") {
        return None;
    }
    let file_name = cached_icon_filename(remote);
    if let Some(local) = std::iter::once(user_dir)
        .chain(ordered_dirs.iter().map(PathBuf::as_path))
        .map(|dir| dir.join(&file_name))
        .find(|cand| cand.is_file() && can_load_file(cand))
    {
        return Some(IconResolution::CachedFile(local));
    }
    (!query.force_offline && !query.config.offline && query.config.downloads.icons)
        .then(|| IconResolution::RemoteDownload(remote.to_owned()))
}

fn collect_flathub_app_ids<'a>(
    pkg_name: &'a str,
    comp: Option<&'a AppStreamComponent>,
) -> Vec<&'a str> {
    let mut flathub_ids = Vec::new();
    let trimmed_pkg = pkg_name.trim();
    if is_valid_flatpak_app_id(trimmed_pkg) {
        flathub_ids.push(trimmed_pkg);
    }
    if let Some(c) = comp {
        let stripped_id = c.id.trim().strip_suffix(".desktop").unwrap_or(c.id.trim());
        if is_valid_flatpak_app_id(stripped_id) && !flathub_ids.contains(&stripped_id) {
            flathub_ids.push(stripped_id);
        }
    }
    flathub_ids
}

fn resolve_cached_flathub_icon<F>(
    pkg_name: &str,
    comp: Option<&AppStreamComponent>,
    user_dir: &Path,
    icon_dirs: &[PathBuf],
    can_load_file: &mut F,
) -> Option<PathBuf>
where
    F: FnMut(&Path) -> bool,
{
    let flathub_ids = collect_flathub_app_ids(pkg_name, comp);
    if flathub_ids.is_empty() {
        return None;
    }
    let mut flathub_dirs: Vec<&Path> = vec![user_dir];
    for dir in icon_dirs {
        if !is_appstream_size_subdir(dir) && !flathub_dirs.contains(&dir.as_path()) {
            flathub_dirs.push(dir.as_path());
        }
    }
    flathub_ids
        .into_iter()
        .flat_map(|app_id| {
            flathub_dirs
                .iter()
                .flat_map(move |dir| cached_flathub_icon_candidates(dir, app_id))
        })
        .find(|cand| cand.is_file() && can_load_file(cand))
}

fn pixmap_candidates(icon_name: &str) -> Vec<PathBuf> {
    let base = Path::new("/usr/share/pixmaps");
    let mut out = vec![base.join(icon_name)];
    if Path::new(icon_name).extension().is_none() {
        for ext in ["png", "svg", "xpm"] {
            out.push(base.join(format!("{icon_name}.{ext}")));
        }
    }
    out
}

fn push_probe_variants(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let stripped = trimmed.strip_suffix(".desktop").unwrap_or(trimmed);
    for cand in [
        trimmed.to_owned(),
        stripped.to_owned(),
        stripped.to_ascii_lowercase(),
    ] {
        if !cand.is_empty() && !out.contains(&cand) {
            out.push(cand);
        }
    }
}

/// Downloads up to `max_concurrent` remote HTTPS icons into `cache_dir` atomically using `curl`.
pub fn spawn_remote_icon_downloads<F>(
    urls: Vec<String>,
    cache_dir: PathBuf,
    max_concurrent: usize,
    on_complete: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    spawn_remote_and_flathub_icon_downloads(
        urls,
        Vec::new(),
        cache_dir,
        max_concurrent,
        on_complete,
    );
}

#[derive(Clone)]
enum FetchJob {
    Url(String),
    Flathub(String),
}

fn run_fetch_job(job: &FetchJob, dir: &Path) -> bool {
    match job {
        FetchJob::Url(url) => fetch_https_icon(url, dir).is_some(),
        FetchJob::Flathub(app_id) => fetch_flathub_appstream_icon(app_id, dir).is_some(),
    }
}

/// Downloads direct HTTPS icons and Flathub API v2 icons into `cache_dir` atomically.
pub fn spawn_remote_and_flathub_icon_downloads<F>(
    urls: Vec<String>,
    flathub_app_ids: Vec<String>,
    cache_dir: PathBuf,
    max_concurrent: usize,
    on_complete: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    let workers = max_concurrent.clamp(1, 4);
    thread::spawn(move || {
        let mut jobs: Vec<FetchJob> = urls.into_iter().map(FetchJob::Url).collect();
        jobs.extend(flathub_app_ids.into_iter().map(FetchJob::Flathub));

        let mut downloaded = 0_usize;
        for chunk in jobs.chunks(workers) {
            thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|job| {
                        let dir = &cache_dir;
                        scope.spawn(move || run_fetch_job(job, dir))
                    })
                    .collect();
                downloaded += handles
                    .into_iter()
                    .filter_map(|h| h.join().ok())
                    .filter(|&ok| ok)
                    .count();
            });
        }
        on_complete(downloaded);
    });
}

fn has_binary_image_magic(head: &[u8]) -> bool {
    const JXL_BOX: [u8; 12] = [
        0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
    ];
    let is_png_or_jpeg =
        head.starts_with(b"\x89PNG\r\n\x1a\n") || head.starts_with(&[0xFF, 0xD8, 0xFF]);
    let is_webp = head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP";
    let is_jxl =
        head.starts_with(&[0xFF, 0x0A]) || (head.len() >= 12 && head.starts_with(&JXL_BOX));
    is_png_or_jpeg || is_webp || is_jxl
}

fn looks_like_svg_header(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let lower = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if lower.contains("<html") {
        return false;
    }
    let has_xml_lead = lower.starts_with("<?xml")
        || lower.starts_with("<!--")
        || lower.starts_with("<!doctype svg");
    lower.starts_with("<svg") || (has_xml_lead && lower.contains("<svg"))
}

/// Validates that `path` is a non-empty file beginning with a recognized image signature
/// (`PNG`, `JPEG`, `WebP`, `JXL`, or `SVG`), rejecting HTML error pages, plain text, and
/// truncated `<8`-byte files.
#[must_use]
pub fn looks_like_valid_cached_image(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0_u8; 512];
    let mut total = 0_usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    if total < 8 {
        return false;
    }
    let head = &buf[..total];
    has_binary_image_magic(head) || looks_like_svg_header(head)
}

/// Fetches a Flatpak app icon from Flathub API v2 into `cache_dir` atomically.
#[must_use]
pub fn fetch_flathub_appstream_icon(app_id: &str, cache_dir: &Path) -> Option<PathBuf> {
    fetch_flathub_appstream_icon_with_program(
        "curl",
        "https://flathub.org/api/v2/appstream",
        app_id,
        cache_dir,
    )
}

fn is_valid_curl_program(curl_program: &str) -> bool {
    !curl_program.trim().is_empty()
        && !curl_program.starts_with('-')
        && !curl_program.bytes().any(|b| b.is_ascii_control())
}

fn is_safe_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && !url.starts_with('-')
        && !url.bytes().any(|b| b.is_ascii_control())
}

fn run_curl_with_retry(
    curl_program: &str,
    base_args: &[&str],
    extra_args: &[&OsStr],
) -> Option<std::process::Output> {
    if !is_valid_curl_program(curl_program) {
        return None;
    }
    let mut attempts = 0_u8;
    loop {
        // nosemgrep: AIK_Rust-command-injection
        match Command::new(curl_program)
            .args(base_args)
            .args(extra_args)
            .output()
        {
            Ok(out) => return Some(out),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 3 => {
                attempts += 1;
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// Fetches a Flatpak app icon from `api_base/<app_id>` using `curl_program` into `cache_dir`.
#[must_use]
pub fn fetch_flathub_appstream_icon_with_program(
    curl_program: &str,
    api_base: &str,
    app_id: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    if !is_valid_flatpak_app_id(app_id) || !is_safe_https_url(api_base) {
        return None;
    }
    if let Some(existing) = cached_flathub_icon_candidates(cache_dir, app_id)
        .into_iter()
        .find(|cand| looks_like_valid_cached_image(cand))
    {
        return Some(existing);
    }
    let api_url = format!("{}/{}", api_base.trim_end_matches('/'), app_id.trim());
    let output = run_curl_with_retry(
        curl_program,
        &[
            "-fsSL",
            "--connect-timeout",
            "4",
            "--max-time",
            "6",
            "--max-filesize",
            MAX_FLATHUB_JSON_BYTES,
            "--proto",
            "=https",
        ],
        &[OsStr::new(&api_url)],
    )?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let icon_url = parsed
        .get("icon")
        .and_then(serde_json::Value::as_str)
        .filter(|u| is_safe_https_url(u))?;
    let ext = extract_image_ext(icon_url);
    fs::create_dir_all(cache_dir).ok()?;
    let filename = format!("flathub-{}.{ext}", app_id.trim().to_ascii_lowercase());
    let dest = cache_dir.join(&filename);
    if looks_like_valid_cached_image(&dest) {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{filename}"));
    fetch_https_to_atomic_path(curl_program, icon_url, &tmp, &dest)
}

/// Downloads a single HTTPS icon URL via `curl` into `cache_dir` atomically.
#[must_use]
pub fn fetch_https_icon(url: &str, cache_dir: &Path) -> Option<PathBuf> {
    fetch_https_icon_with_program("curl", url, cache_dir)
}

/// Downloads a single HTTPS icon URL using `curl_program` into `cache_dir` atomically.
#[must_use]
pub fn fetch_https_icon_with_program(
    curl_program: &str,
    url: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    if !is_safe_https_url(url) {
        return None;
    }
    fs::create_dir_all(cache_dir).ok()?;
    let file_name = cached_icon_filename(url);
    let dest = cache_dir.join(&file_name);
    if looks_like_valid_cached_image(&dest) {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{file_name}"));
    fetch_https_to_atomic_path(curl_program, url, &tmp, &dest)
}

fn fetch_https_to_atomic_path(
    curl_program: &str,
    url: &str,
    tmp: &Path,
    dest: &Path,
) -> Option<PathBuf> {
    // shortcut: uses curl rather than adding a pure-Rust HTTP/TLS crate tree; replace if offline sandboxing ever strips curl.
    let output = run_curl_with_retry(
        curl_program,
        &[
            "-fsSL",
            "--max-time",
            "8",
            "--max-filesize",
            MAX_ICON_BYTES,
            "--proto",
            "=https",
            "--output",
        ],
        &[tmp.as_os_str(), OsStr::new(url)],
    )?;
    if !output.status.success() || !tmp.is_file() {
        let _ = fs::remove_file(tmp);
        return None;
    }
    if fs::metadata(tmp).is_ok_and(|meta| meta.len() == 0) {
        let _ = fs::remove_file(tmp);
        return None;
    }
    fs::rename(tmp, dest).ok()?;
    Some(dest.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::process;

    use rpmx_core::config::DownloadsConfig;

    use super::*;

    #[test]
    fn force_offline_blocks_remote_icon_downloads_even_when_config_allows_icons() {
        let cfg = RpmxConfig {
            offline: false,
            downloads: DownloadsConfig {
                icons: true,
                ..DownloadsConfig::default()
            },
            ..RpmxConfig::default()
        };

        let url = format!(
            "https://example.invalid/rpmx-transient-offline-{}.png",
            process::id()
        );
        let comp = AppStreamComponent {
            id: "io.example.TransientOffline".to_owned(),
            name: "Transient Offline App".to_owned(),
            remote_icon: Some(url.clone()),
            ..AppStreamComponent::default()
        };

        assert_eq!(
            resolve_cached_or_policy(&comp, &[], &cfg),
            IconResolution::RemoteDownload(url.clone())
        );
        assert_eq!(
            resolve_cached_or_effective(&comp, &[], &cfg, false),
            IconResolution::RemoteDownload(url)
        );
        assert_eq!(
            resolve_cached_or_effective(&comp, &[], &cfg, true),
            IconResolution::FallbackIcon("package-x-generic".to_owned())
        );

        let icon_dir = env::temp_dir().join(format!("rpmx-cat-test-{}", process::id()));
        let _ = fs::remove_dir_all(&icon_dir);
        fs::create_dir_all(&icon_dir).expect("create temp icon dir");
        let cached_file = icon_dir.join("local.png");
        fs::write(&cached_file, b"PNG").expect("write cached icon");
        let cached_comp = AppStreamComponent {
            cached_icon: Some("local.png".to_owned()),
            ..comp
        };
        assert_eq!(
            resolve_cached_or_effective(&cached_comp, std::slice::from_ref(&icon_dir), &cfg, true),
            IconResolution::CachedFile(cached_file)
        );
        let _ = fs::remove_dir_all(&icon_dir);
    }

    #[test]
    fn collect_subdirs_discovers_depth_5_and_6_flatpak_appstream_icon_dirs() {
        let root = env::temp_dir().join(format!("rpmx-flatpak-depth-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let depth5 = root.join("flathub/x86_64/abc123commit/icons/128x128");
        let depth6 = root.join("flathub/x86_64/abc123commit/icons/flatpak/128x128");
        fs::create_dir_all(&depth5).expect("create depth 5 dir");
        fs::create_dir_all(&depth6).expect("create depth 6 dir");

        let mut visited = HashSet::new();
        let mut out = Vec::new();
        collect_subdirs(&root, 0, &mut visited, &mut out);

        assert!(
            out.contains(&depth5),
            "expected depth-5 Flatpak icons/128x128 dir in {out:?}"
        );
        assert!(
            out.contains(&depth6),
            "expected depth-6 Flatpak icons/flatpak/128x128 dir in {out:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn write_fake_curl_pair(dir: &Path) -> (String, String) {
        let fake_curl = dir.join("fake-curl.sh");
        let lines = [
            "#!/bin/sh",
            "out=\"\"",
            "while [ \"$#\" -gt 0 ]; do",
            "  if [ \"$1\" = \"--output\" ]; then shift; out=\"$1\"; fi",
            "  shift",
            "done",
            "if [ -n \"$out\" ]; then",
            "  printf '%s' '<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>' > \"$out\"",
            "else",
            "  printf '%s' '{\"icon\":\"https://dl.flathub.org/media/icon.svg\"}'",
            "fi",
        ];
        fs::write(&fake_curl, format!("{}\n", lines.join("\n"))).expect("write fake curl");
        let bad_tab_curl = dir.join("curl\tbad");
        fs::copy(&fake_curl, &bad_tab_curl).expect("copy bad tab curl");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(&fake_curl, perms.clone()).expect("chmod fake curl");
            fs::set_permissions(&bad_tab_curl, perms).expect("chmod bad tab curl");
        }
        (
            fake_curl.to_string_lossy().into_owned(),
            bad_tab_curl.to_string_lossy().into_owned(),
        )
    }

    fn catalog_test_dir(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("rpmx-curl-{tag}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create catalog test dir");
        dir
    }

    #[test]
    fn curl_program_validation_checks_and_blocks_flathub_fetch() {
        assert!(!is_valid_curl_program(""));
        assert!(!is_valid_curl_program("   "));
        assert!(!is_valid_curl_program("-s"));
        assert!(!is_valid_curl_program("/usr/bin/curl\n"));
        assert!(!is_valid_curl_program("/usr/bin/curl\0"));
        assert!(is_valid_curl_program("/usr/bin/curl"));

        let dir = catalog_test_dir("flathub");
        let (fake_curl, bad_tab_curl) = write_fake_curl_pair(&dir);
        let cache_ok = dir.join("cache-ok");
        let cache_bad = dir.join("cache-bad");
        fs::create_dir_all(&cache_ok).expect("create cache-ok");
        fs::create_dir_all(&cache_bad).expect("create cache-bad");
        assert!(
            fetch_flathub_appstream_icon_with_program(
                &fake_curl,
                "https://flathub.org/api/v2/appstream",
                "org.example.Demo",
                &cache_ok,
            )
            .is_some()
        );
        assert!(
            fetch_flathub_appstream_icon_with_program(
                &fake_curl,
                "https://flathub.org/api/v2/appstream",
                "invalid_id",
                &cache_bad,
            )
            .is_none()
        );
        assert!(
            fetch_flathub_appstream_icon_with_program(
                &bad_tab_curl,
                "https://flathub.org/api/v2/appstream",
                "org.example.Demo",
                &cache_bad,
            )
            .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn curl_program_validation_blocks_invalid_atomic_fetch() {
        let dir = catalog_test_dir("atomic");
        let (fake_curl, bad_tab_curl) = write_fake_curl_pair(&dir);
        assert!(
            fetch_https_to_atomic_path(
                &bad_tab_curl,
                "https://dl.flathub.org/media/icon.svg",
                &dir.join("tmp.svg"),
                &dir.join("dest.svg"),
            )
            .is_none()
        );
        assert!(
            fetch_https_to_atomic_path(
                &fake_curl,
                "https://dl.flathub.org/media/icon.svg",
                &dir.join("tmp2.svg"),
                &dir.join("dest2.svg"),
            )
            .is_some()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_catalog_from_env_scans_mock_and_xdg_dirs() {
        let dir = catalog_test_dir("env-scan");
        let mock = dir.join("mock");
        let appstream_dir = mock.join("appstream");
        let desktop_dir = mock.join("applications");
        let xdg = dir.join("xdg");
        let xdg_appstream = xdg.join("flatpak/appstream");
        let xdg_desktop = xdg.join("applications");
        for sub in [&appstream_dir, &desktop_dir, &xdg_appstream, &xdg_desktop] {
            fs::create_dir_all(sub).expect("mkdir sub");
        }
        fs::write(
            appstream_dir.join("mock.xml"),
            r#"<components version="0.12">
  <component type="desktop-application">
    <id>org.example.MockXml</id>
    <pkgname>mock-xml</pkgname>
    <name>Mock XML</name>
    <icon type="stock">mock-xml-icon</icon>
  </component>
</components>"#,
        )
        .expect("write mock.xml");
        fs::write(
            desktop_dir.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nHidden=true\nIcon=hidden-ico\n",
        )
        .expect("write hidden.desktop");
        fs::write(
            desktop_dir.join("link.desktop"),
            "[Desktop Entry]\nType=Link\nIcon=link-ico\n",
        )
        .expect("write link.desktop");
        fs::write(desktop_dir.join("ignored.txt"), "not a desktop entry").expect("write txt");
        fs::write(
            xdg_desktop.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nNoDisplay=true\nX-Flatpak=org.example.Flat\nIcon=flat-nodisplay\n[Desktop Action New]\nIcon=wrong-action-icon\n",
        )
        .expect("write nodisplay desktop");
        fs::write(
            desktop_dir.join("app.desktop"),
            "[Desktop Entry]\nType=Application\nNoDisplay=false\nX-Flatpak=org.example.Flat\nIcon=flat-visible\nExec=\"/usr/bin/flat-cli\" %U\n",
        )
        .expect("write visible desktop");

        let catalog = load_catalog_from_env(Some(mock.as_os_str()), xdg.to_str(), None);
        assert!(catalog.find_for_package("mock-xml").is_some());
        assert_eq!(catalog.find_desktop_icon("hidden"), None);
        assert_eq!(catalog.find_desktop_icon("link"), None);
        assert_eq!(catalog.find_desktop_icon(""), None);
        let vis = catalog
            .find_desktop_icon("org.example.flat")
            .expect("visible desktop overrides nodisplay");
        assert_eq!(vis.icon, "flat-visible");
        assert!(!vis.no_display);
        assert_eq!(
            catalog
                .find_desktop_icon("flat-cli")
                .map(|e| e.icon.as_str()),
            Some("flat-visible")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_appstream_yaml_handles_media_base_url_sections_and_edge_cases() {
        let yaml = r"---
File: DEP-11
Version: '0.12'
MediaBaseUrl: 'https://cdn.example.org/media/'
---
Type: desktop-application
ID: org.example.YamlRich
Packages:
  - yaml-primary
  - yaml-secondary
Name:
  de_DE: 'Deutsch App'
  C: 'Default Fallback Name'
Summary:
  en_US: 'English summary'
  C: 'Base summary'
License: MIT
Categories:
  - Utility
  - Network
Url:
  homepage: 'https://example.org/yaml'
Launchable:
  desktop-id:
    - org.example.YamlRich.desktop
Icon:
  cached:
    - name: small.png
      width: 32
      height: 32
    - name: large.png
      width: 64
      height: 64
      scale: 2
  remote:
    - url: 'http://insecure.example.org/bad.png'
      width: 128
      height: 128
    - url: 'icons/64x64/rich.png'
      width: 64
      height: 64
  stock: yaml-stock
malformed-no-colon
---
File: DEP-11
MediaBaseUrl: 'http://insecure-base.example.org'
---
Type: desktop-application
ID: org.example.YamlInline
Packages: [inline-pkg]
Name: Plain Scalar Name
Summary: Plain Scalar Summary
Icon:
  remote:
    - url: 'relative/without-base.png'
      width: 64
      height: 64
";
        let comps = parse_appstream_yaml(yaml);
        assert_eq!(comps.len(), 2);
        let rich = &comps[0];
        assert_eq!(rich.pkgname.as_deref(), Some("yaml-primary"));
        assert_eq!(rich.name, "Default Fallback Name");
        assert_eq!(rich.summary.as_deref(), Some("Base summary"));
        assert_eq!(rich.homepage.as_deref(), Some("https://example.org/yaml"));
        assert_eq!(rich.license.as_deref(), Some("MIT"));
        assert_eq!(rich.cached_icon.as_deref(), Some("large.png"));
        assert_eq!(
            rich.remote_icon.as_deref(),
            Some("https://cdn.example.org/media/icons/64x64/rich.png")
        );
        assert_eq!(rich.stock_icon.as_deref(), Some("yaml-stock"));
        assert_eq!(
            rich.launchables,
            vec!["org.example.YamlRich.desktop".to_owned()]
        );

        let no_base = parse_appstream_yaml(
            "---\nFile: DEP-11\nMediaBaseUrl: 'http://insecure-base.example.org'\n---\nType: desktop-application\nID: org.example.YamlInline\nPackages: [inline-pkg]\nName: Plain Scalar Name\nSummary: Plain Scalar Summary\nIcon:\n  remote:\n    - url: 'relative/without-base.png'\n      width: 64\n      height: 64\n",
        );
        assert_eq!(no_base.len(), 1);
        assert_eq!(no_base[0].pkgname.as_deref(), Some("inline-pkg"));
        assert_eq!(no_base[0].name, "Plain Scalar Name");
        assert_eq!(no_base[0].summary.as_deref(), Some("Plain Scalar Summary"));
        assert_eq!(no_base[0].remote_icon, None);
    }

    fn write_gzip_file(path: &Path, content: &[u8]) {
        use std::io::Write;
        let mut child = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn gzip");
        child
            .stdin
            .take()
            .expect("gzip stdin")
            .write_all(content)
            .expect("write gzip stdin");
        let output = child.wait_with_output().expect("wait gzip");
        assert!(output.status.success());
        fs::write(path, output.stdout).expect("write gz file");
    }

    #[test]
    fn index_single_component_and_desktop_entry_edge_cases() {
        let mut cat = AppStreamCatalog::default();
        cat.insert_components(vec![
            AppStreamComponent {
                id: ".desktop".to_owned(),
                name: "DotDesktop".to_owned(),
                launchables: vec![".desktop".to_owned(), "FooLaunch.desktop".to_owned()],
                ..AppStreamComponent::default()
            },
            AppStreamComponent {
                id: "org.example.StemApp.desktop".to_owned(),
                name: "StemApp".to_owned(),
                ..AppStreamComponent::default()
            },
        ]);
        assert!(cat.by_launchable.contains_key("foolaunch"));
        assert!(!cat.by_launchable.contains_key(""));
        assert!(cat.by_stem.contains_key("org.example.stemapp"));
        assert!(!cat.by_stem.contains_key(""));

        let (no_display_entry, _, _) = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nNoDisplay=true\nIcon=no-display-icon\n",
        )
        .expect("no_display entry");
        assert!(no_display_entry.no_display);

        assert!(parse_desktop_entry("[Desktop Entry]\nType=Application\nIcon=\n").is_none());
        let (kept_icon, kept_fp, kept_exec) = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nName=App [Beta]\nComment=[unclosed\nIcon=keep-ico\nIcon=   \nX-Flatpak=org.example.KeepFp\nX-Flatpak=\nExec=/usr/bin/keep-bin %u\nExec=  \n",
        )
        .expect("non-empty fields kept");
        assert_eq!(kept_icon.icon, "keep-ico");
        assert_eq!(kept_fp.as_deref(), Some("org.example.KeepFp"));
        assert_eq!(kept_exec.as_deref(), Some("keep-bin"));

        let (_, empty_fp, empty_exec) = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nIcon=only-ico\nX-Flatpak=\nExec=\n",
        )
        .expect("empty optional fields remain None");
        assert_eq!(empty_fp, None);
        assert_eq!(empty_exec, None);
    }

    #[test]
    fn catalog_and_desktop_dir_recursion_gzip_and_size_guards() {
        let dir = catalog_test_dir("dir-rec");
        let cat_root = dir.join("cat");
        let d4 = cat_root.join("d1/d2/d3/d4");
        let d5 = d4.join("d5");
        fs::create_dir_all(&d5).expect("mkdir d5");
        fs::write(
            d4.join("depth4.xml"),
            "<components><component><id>org.example.D4</id><pkgname>depth4-ok</pkgname></component></components>",
        )
        .expect("write d4");
        fs::write(
            d5.join("depth5.xml"),
            "<components><component><id>org.example.D5</id><pkgname>depth5-skip</pkgname></component></components>",
        )
        .expect("write d5");
        write_gzip_file(
            &cat_root.join("only.yml.gz"),
            b"---\nType: desktop-application\nID: org.example.GzYml\nPackage: gz-yml-pkg\n",
        );
        write_gzip_file(
            &cat_root.join("only.yaml.gz"),
            b"---\nType: desktop-application\nID: org.example.GzYaml\nPackage: gz-yaml-pkg\n",
        );
        fs::write(
            cat_root.join("dup.yaml"),
            "---\nID: org.example.DupPlain\nPackage: dup-plain\n",
        )
        .expect("write dup.yaml");
        write_gzip_file(
            &cat_root.join("dup.yaml.gz"),
            b"---\nID: org.example.DupGz\nPackage: dup-gz\n",
        );
        write_gzip_file(
            &cat_root.join("notes.txt.gz"),
            b"---\nType: desktop-application\nID: org.example.BogusTxtGz\nPackage: bogus-txt-gz\n",
        );

        let desk_root = dir.join("apps");
        let sub2 = desk_root.join("sub1/sub2");
        let sub3 = sub2.join("sub3");
        fs::create_dir_all(&sub3).expect("mkdir sub3");
        fs::write(
            sub2.join("depth2-ok.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=d2-ico\n",
        )
        .expect("write d2 desktop");
        fs::write(
            sub3.join("depth3-skip.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=d3-ico\n",
        )
        .expect("write d3 desktop");
        fs::write(
            desk_root.join("not-a-desktop.txt"),
            "[Desktop Entry]\nType=Application\nIcon=txt-ico\n",
        )
        .expect("write txt");
        let mut padded = String::from("[Desktop Entry]\nType=Application\nIcon=big-ico\n");
        padded.push_str(&"# padded desktop comment line\n".repeat(120));
        assert!(padded.len() > 2048);
        fs::write(desk_root.join("big-desktop.desktop"), padded).expect("write big desktop");

        let mut catalog = load_catalog_from_dirs(std::slice::from_ref(&cat_root));
        catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&desk_root));

        assert!(catalog.find_for_package("depth4-ok").is_some());
        assert!(catalog.find_for_package("depth5-skip").is_none());
        assert!(catalog.find_for_package("gz-yml-pkg").is_some());
        assert!(catalog.find_for_package("gz-yaml-pkg").is_some());
        assert!(catalog.find_for_package("dup-plain").is_some());
        assert!(catalog.find_for_package("dup-gz").is_none());
        assert!(catalog.find_for_package("bogus-txt-gz").is_none());
        assert!(catalog.find_desktop_icon("depth2-ok").is_some());
        assert!(catalog.find_desktop_icon("depth3-skip").is_none());
        assert!(catalog.find_desktop_icon("not-a-desktop.txt").is_none());
        assert!(catalog.desktop_icons.contains_key("big-desktop"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "child helper for load_default_catalog_reads_mock_backend_env"]
    fn load_default_catalog_child_helper() {
        if env::var_os("RPMX_CAT_DEFAULT_CHILD").is_none() {
            return;
        }
        let cat = load_default_catalog();
        assert!(cat.find_for_package("rpmx-default-cat-pkg").is_some());
        assert!(cat.find_desktop_icon("rpmx-default-cat").is_some());
    }

    #[test]
    fn load_catalog_from_env_filters_and_load_default_catalog_child() {
        let dir = catalog_test_dir("env-filters");
        let mock = dir.join("mock");
        let xdg = dir.join("xdg");
        fs::create_dir_all(mock.join("appstream")).expect("mkdir mock app");
        fs::create_dir_all(mock.join("applications")).expect("mkdir mock desk");
        fs::create_dir_all(xdg.join("flatpak/appstream")).expect("mkdir xdg app");
        fs::create_dir_all(xdg.join("applications")).expect("mkdir xdg desk");

        fs::write(
            mock.join("appstream/def.xml"),
            "<components><component><id>org.example.DefCat</id><pkgname>rpmx-default-cat-pkg</pkgname></component></components>",
        )
        .expect("write mock def");
        fs::write(
            mock.join("applications/rpmx-default-cat.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=def-ico\n",
        )
        .expect("write mock desktop");
        fs::write(
            xdg.join("flatpak/appstream/xdg.xml"),
            "<components><component><id>org.example.XdgOnly</id><pkgname>xdg-unique-pkg-91</pkgname></component></components>",
        )
        .expect("write xdg xml");
        fs::write(
            xdg.join("applications/xdg-unique-91.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=xdg-ico\n",
        )
        .expect("write xdg desktop");

        let with_xdg = load_catalog_from_env(Some(mock.as_os_str()), xdg.to_str(), None);
        assert!(with_xdg.find_for_package("xdg-unique-pkg-91").is_some());
        assert!(with_xdg.find_desktop_icon("xdg-unique-91").is_some());

        let (mock_only_dirs, mock_only_desk) =
            resolve_catalog_search_dirs(Some(mock.as_os_str()), Some("   "), Some("/home/ignored"));
        assert_eq!(mock_only_dirs, vec![mock.join("appstream")]);
        assert_eq!(mock_only_desk, vec![mock.join("applications")]);

        let (home_dirs, home_desk) =
            resolve_catalog_search_dirs(None, Some("   "), Some(" /home/tester "));
        assert!(home_dirs.contains(&PathBuf::from(
            "/home/tester/.local/share/flatpak/appstream"
        )));
        assert!(home_desk.contains(&PathBuf::from("/home/tester/.local/share/applications")));
        assert!(home_desk.contains(&PathBuf::from(
            "/home/tester/.local/share/flatpak/exports/share/applications"
        )));

        let (empty_dirs, empty_desk) =
            resolve_catalog_search_dirs(Some(OsStr::new("")), Some("   "), Some("   "));
        assert_eq!(empty_dirs.len(), 9);
        assert_eq!(empty_desk.len(), 3);
        assert!(!empty_dirs.contains(&PathBuf::from("/appstream")));

        let (xdg_sys_dirs, xdg_sys_desk) =
            resolve_catalog_search_dirs(None, Some(" /xdg-base "), Some("/home/ignored"));
        assert!(xdg_sys_dirs.contains(&PathBuf::from("/xdg-base/flatpak/appstream")));
        assert!(xdg_sys_desk.contains(&PathBuf::from("/xdg-base/applications")));
        assert!(!xdg_sys_dirs.contains(&PathBuf::from(
            "/home/ignored/.local/share/flatpak/appstream"
        )));

        let exe = env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .args([
                "--exact",
                "catalog::tests::load_default_catalog_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("RPMX_CAT_DEFAULT_CHILD", "1")
            .env("MOCK_BACKEND", &mock)
            .env_remove("XDG_DATA_HOME")
            .env_remove("HOME")
            .output()
            .expect("spawn default catalog child");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn yaml_parser_tiebreaks_empty_guards_local_icons_and_separators() {
        assert_eq!(
            split_yaml_docs("ID: a\n...\nID: b\n--- # tagged\nID: c\n").len(),
            3
        );

        let yaml = r"---
ID: org.example.YamlEdge
ID:
Package: keep-pkg
Package:
ProjectLicense: Apache-2.0
License:
Name:
  # comment: BogusName
  en_US: First English
  en_GB: Second English
Summary:
  de_DE: Erste Deutsch
  fr_FR: Deuxieme Francais
Categories: []
  - BogusAfterEmptyList
Icon:
  cached:
    - name: cached-first.png
      width: 64
      height: 64
    - name: cached-second.png
      width: 64
      height: 64
  local:
    - name: /usr/share/icons/local-override.png
      width: 128
      height: 128
  remote:
    - url: http://insecure.example.org/only-insecure.png
      width: 128
      height: 128
...
ID: org.example.YamlCatsAndTie
Categories:
  - ''
  - Network
  - Network
Name:
  # comment-only: BadCommentName
Icon:
  remote:
    - url: https://cdn.example.org/first-64.png
      width: 64
      height: 64
    - url: https://cdn.example.org/second-64.png
      width: 64
      height: 64
--- # tag-after-sep
ID: org.example.AfterTaggedSep
Categories: [Audio, Video]
";
        let comps = parse_appstream_yaml(yaml);
        assert_eq!(comps.len(), 3);

        assert_eq!(comps[0].id, "org.example.YamlEdge");
        assert_eq!(comps[0].pkgname.as_deref(), Some("keep-pkg"));
        assert_eq!(comps[0].license.as_deref(), Some("Apache-2.0"));
        assert_eq!(comps[0].name, "First English");
        assert_eq!(comps[0].summary.as_deref(), Some("Erste Deutsch"));
        assert_eq!(comps[0].categories, Vec::<String>::new());
        assert_eq!(comps[0].cached_icon.as_deref(), Some("cached-first.png"));
        assert_eq!(comps[0].remote_icon, None);

        assert_eq!(comps[1].categories, vec!["Network".to_owned()]);
        assert_eq!(comps[1].name, "org.example.YamlCatsAndTie");
        assert_eq!(
            comps[1].remote_icon.as_deref(),
            Some("https://cdn.example.org/first-64.png")
        );

        assert_eq!(comps[2].id, "org.example.AfterTaggedSep");
        assert_eq!(
            comps[2].categories,
            vec!["Audio".to_owned(), "Video".to_owned()]
        );
    }

    #[test]
    fn security_and_format_guards_cover_url_magic_svg_and_flatpak_id() {
        const JXL_BOX: [u8; 12] = [
            0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
        ];

        assert!(is_valid_flatpak_app_id("org.example.App_1"));
        assert!(is_valid_flatpak_app_id("  org.example.App-2  "));
        for bad in [
            "",
            "   ",
            "-bad.app",
            ".bad.app",
            "bad.app.",
            "bad..app",
            "nodot",
            "bad/app.id",
            "bad app.id",
        ] {
            assert!(!is_valid_flatpak_app_id(bad), "expected invalid id: {bad}");
        }

        assert!(has_binary_image_magic(&JXL_BOX));
        assert!(!has_binary_image_magic(&JXL_BOX[..11]));
        assert!(has_binary_image_magic(b"RIFF\x00\x00\x00\x00WEBP"));
        assert!(!has_binary_image_magic(b"RIFF\x00\x00\x00\x00WEB"));
        assert!(has_binary_image_magic(b"\x89PNG\r\n\x1a\n"));
        assert!(has_binary_image_magic(&[0xFF, 0xD8, 0xFF]));
        assert!(has_binary_image_magic(&[0xFF, 0x0A]));

        assert!(looks_like_svg_header(
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"
        ));
        assert!(looks_like_svg_header(
            b"\xef\xbb\xbf <?xml version='1.0'?><svg/>"
        ));
        assert!(looks_like_svg_header(b"<!-- comment --><svg/>"));
        assert!(looks_like_svg_header(b"<!DOCTYPE svg PUBLIC '' ''><svg/>"));
        assert!(!looks_like_svg_header(
            b"<?xml version='1.0'?><not-an-svg/>"
        ));
        assert!(!looks_like_svg_header(b"<!-- comment --><div/>"));
        assert!(!looks_like_svg_header(b"<html><svg/></html>"));

        assert!(is_safe_https_url("https://flathub.org/api/v2/appstream"));
        for bad in [
            "",
            "http://flathub.org/icon.png",
            "-https://flathub.org/icon.png",
            "https://flathub.org/icon\n.png",
            "https://flathub.org/icon\0.png",
        ] {
            assert!(!is_safe_https_url(bad), "expected unsafe url: {bad}");
        }
    }

    #[test]
    fn icon_resolution_covers_cached_desktop_and_theme_probe_guards() {
        let dir = catalog_test_dir("resolve-desk");
        let sub_dir = dir.join("sub");
        fs::create_dir_all(&sub_dir).expect("mkdir sub");
        fs::write(sub_dir.join("slash.png"), b"\x89PNG\r\n\x1a\n").expect("write slash");
        fs::write(dir.join("..dots.png"), b"\x89PNG\r\n\x1a\n").expect("write dots");

        let slash_comp = AppStreamComponent {
            id: "org.example.Slash".to_owned(),
            cached_icon: Some("sub/slash.png".to_owned()),
            ..AppStreamComponent::default()
        };
        let dots_comp = AppStreamComponent {
            id: "org.example.Dots".to_owned(),
            cached_icon: Some("..dots.png".to_owned()),
            ..AppStreamComponent::default()
        };
        assert_eq!(
            resolve_appstream_cached_icon(
                Some(&slash_comp),
                std::slice::from_ref(&dir),
                &mut |_| true
            ),
            None
        );
        assert_eq!(
            resolve_appstream_cached_icon(
                Some(&dots_comp),
                std::slice::from_ref(&dir),
                &mut |_| true
            ),
            None
        );

        let apps_dir = dir.join("apps");
        fs::create_dir_all(&apps_dir).expect("mkdir apps");
        let real_path_icon = dir.join("real-desk.png");
        fs::write(&real_path_icon, b"PNG").expect("write desk png");
        fs::write(
            apps_dir.join("missing-path.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=/nonexistent/rpmx-missing-icon-999.png\n",
        )
        .expect("write missing path desktop");
        fs::write(
            apps_dir.join("corrupt-path.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nIcon={}\n",
                real_path_icon.display()
            ),
        )
        .expect("write corrupt path desktop");
        fs::write(
            apps_dir.join("pixmap-miss.desktop"),
            "[Desktop Entry]\nType=Application\nIcon=rpmx-no-such-pixmap-999\n",
        )
        .expect("write pixmap miss desktop");

        let mut catalog = AppStreamCatalog::default();
        catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&apps_dir));
        assert_eq!(
            resolve_desktop_entry_icon(&catalog, "missing-path", None, &mut |_| true, &mut |_| {
                None
            }),
            None
        );
        assert_eq!(
            resolve_desktop_entry_icon(&catalog, "corrupt-path", None, &mut |_| false, &mut |_| {
                None
            }),
            None
        );
        assert_eq!(
            resolve_desktop_entry_icon(&catalog, "pixmap-miss", None, &mut |_| true, &mut |_| {
                None
            }),
            None
        );

        let probe_comp = AppStreamComponent {
            id: "org.example.ThemeProbe.desktop".to_owned(),
            launchables: vec!["LaunchProbe.desktop".to_owned()],
            ..AppStreamComponent::default()
        };
        assert_eq!(
            resolve_theme_probe_icon("ProbePkg.desktop", Some(&probe_comp), &mut |n| {
                (n == "launchprobe").then(|| n.to_owned())
            }),
            Some(IconResolution::ThemeIcon("launchprobe".to_owned()))
        );
        let probe_res = resolve_package_icon_with(
            IconResolveQuery {
                catalog: &AppStreamCatalog::default(),
                pkg_name: "ProbePkg.desktop",
                icon_dirs: &[],
                config: &RpmxConfig::default(),
                force_offline: true,
            },
            |_| false,
            |n| (n == "probepkg").then(|| n.to_owned()),
        );
        assert_eq!(probe_res, IconResolution::ThemeIcon("probepkg".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn icon_resolution_covers_remote_and_flathub_cache_guards() {
        let dir = catalog_test_dir("resolve-remote-fh");
        let catalog = AppStreamCatalog::default();
        let remote_url = "https://example.invalid/missing-remote-999.png";
        let remote_comp = AppStreamComponent {
            id: "org.example.RemoteGuard".to_owned(),
            remote_icon: Some(remote_url.to_owned()),
            ..AppStreamComponent::default()
        };
        let offline_query = IconResolveQuery {
            catalog: &catalog,
            pkg_name: "remote-guard",
            icon_dirs: &[],
            config: &RpmxConfig::default(),
            force_offline: true,
        };
        assert_eq!(
            resolve_remote_cached_or_download(
                Some(&remote_comp),
                &dir,
                &[],
                &offline_query,
                &mut |_| true,
            ),
            None
        );
        let cached_remote_path = dir.join(cached_icon_filename(remote_url));
        fs::write(&cached_remote_path, b"BAD").expect("write corrupt remote cache");
        let online_cfg = RpmxConfig {
            offline: false,
            downloads: DownloadsConfig {
                icons: true,
                ..DownloadsConfig::default()
            },
            ..RpmxConfig::default()
        };
        let online_query = IconResolveQuery {
            config: &online_cfg,
            force_offline: false,
            ..offline_query
        };
        assert_eq!(
            resolve_remote_cached_or_download(
                Some(&remote_comp),
                &dir,
                &[],
                &online_query,
                &mut |_| false,
            ),
            Some(IconResolution::RemoteDownload(remote_url.to_owned()))
        );

        assert_eq!(collect_flathub_app_ids("no_dot", None), Vec::<&str>::new());
        let fh_comp = AppStreamComponent {
            id: "org.example.FromComp.desktop".to_owned(),
            ..AppStreamComponent::default()
        };
        assert_eq!(
            collect_flathub_app_ids("org.example.FromPkg", Some(&fh_comp)),
            vec!["org.example.FromPkg", "org.example.FromComp"]
        );

        assert_eq!(
            resolve_cached_flathub_icon("org.example.AbsentFlathub", None, &dir, &[], &mut |_| {
                true
            }),
            None
        );
        let corrupt_fh = dir.join("flathub-org.example.corruptflathub.png");
        fs::write(&corrupt_fh, b"CORRUPT").expect("write corrupt flathub");
        assert_eq!(
            resolve_cached_flathub_icon("org.example.CorruptFlathub", None, &dir, &[], &mut |_| {
                false
            }),
            None
        );
        assert_eq!(
            resolve_cached_flathub_icon("org.example.CorruptFlathub", None, &dir, &[], &mut |_| {
                true
            }),
            Some(corrupt_fh)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_jobs_batch_download_and_flathub_curl_status_checks() {
        let dir = catalog_test_dir("fetch-jobs");
        let cache = dir.join("cache");
        fs::create_dir_all(&cache).expect("mkdir cache");
        let valid_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let url1 = "https://example.invalid/job-1.png";
        let url2 = "https://example.invalid/job-2.png";
        fs::write(cache.join(cached_icon_filename(url1)), valid_png).expect("write job-1");
        fs::write(cache.join(cached_icon_filename(url2)), valid_png).expect("write job-2");
        fs::write(cache.join("flathub-org.example.cachedjob.png"), valid_png)
            .expect("write cached flathub");

        assert!(run_fetch_job(&FetchJob::Url(url1.to_owned()), &cache));
        assert!(!run_fetch_job(
            &FetchJob::Url("http://insecure.invalid/job.png".to_owned()),
            &cache
        ));
        assert!(run_fetch_job(
            &FetchJob::Flathub("org.example.CachedJob".to_owned()),
            &cache
        ));
        assert!(!run_fetch_job(
            &FetchJob::Flathub("invalid_id".to_owned()),
            &cache
        ));

        let (tx, rx) = std::sync::mpsc::channel();
        spawn_remote_and_flathub_icon_downloads(
            vec![
                url1.to_owned(),
                url2.to_owned(),
                "http://insecure.invalid/skip.png".to_owned(),
            ],
            vec!["org.example.CachedJob".to_owned()],
            cache.clone(),
            2,
            move |count| {
                let _ = tx.send(count);
            },
        );
        let downloaded = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("batch worker finished");
        assert_eq!(downloaded, 3);

        let fail_json_curl = dir.join("fail-json-curl.sh");
        let script = [
            "#!/bin/sh",
            "out=\"\"",
            "while [ \"$#\" -gt 0 ]; do",
            "  if [ \"$1\" = \"--output\" ]; then shift; out=\"$1\"; fi",
            "  shift",
            "done",
            "if [ -n \"$out\" ]; then",
            "  printf '%s' '<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>' > \"$out\"",
            "  exit 0",
            "fi",
            "printf '%s' '{\"icon\":\"https://dl.flathub.org/media/fail-status.svg\"}'",
            "exit 22",
        ];
        fs::write(&fail_json_curl, format!("{}\n", script.join("\n")))
            .expect("write fail-json curl");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fail_json_curl, fs::Permissions::from_mode(0o755))
                .expect("chmod fail-json curl");
        }
        assert_eq!(
            fetch_flathub_appstream_icon_with_program(
                fail_json_curl.to_str().expect("utf8 path"),
                "https://flathub.org/api/v2/appstream",
                "org.example.FailStatus",
                &cache,
            ),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
