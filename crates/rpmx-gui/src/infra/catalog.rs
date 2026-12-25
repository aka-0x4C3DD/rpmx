//! Offline-first `AppStream` metadata parser and icon resolution policy.

use std::collections::{HashMap, HashSet};
use std::env;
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
    if let Some(mock_dir) = env::var_os("MOCK_BACKEND").filter(|v| !v.is_empty()) {
        let mock_path = PathBuf::from(mock_dir);
        let mut mock_dirs = vec![mock_path.join("appstream")];
        let mut desktop_dirs = vec![mock_path.join("applications")];
        if let Ok(xdg_data) = env::var("XDG_DATA_HOME")
            && !xdg_data.trim().is_empty()
        {
            let xdg = PathBuf::from(xdg_data);
            mock_dirs.push(xdg.join("flatpak/appstream"));
            desktop_dirs.push(xdg.join("applications"));
        }
        let mut catalog = load_catalog_from_dirs(&mock_dirs);
        catalog.load_desktop_icons_from_dirs(&desktop_dirs);
        return catalog;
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
    if let Ok(xdg_data) = env::var("XDG_DATA_HOME")
        && !xdg_data.trim().is_empty()
    {
        let xdg = PathBuf::from(xdg_data);
        dirs.push(xdg.join("flatpak/appstream"));
        desktop_dirs.push(xdg.join("applications"));
        desktop_dirs.push(xdg.join("flatpak/exports/share/applications"));
    } else if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        let local_share = PathBuf::from(home).join(".local/share");
        dirs.push(local_share.join("flatpak/appstream"));
        desktop_dirs.push(local_share.join("applications"));
        desktop_dirs.push(local_share.join("flatpak/exports/share/applications"));
    }
    let mut catalog = load_catalog_from_dirs(&dirs);
    catalog.load_desktop_icons_from_dirs(&desktop_dirs);
    catalog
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
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    let mut uncompressed_names = HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            let is_plain = Path::new(&lower)
                .extension()
                .is_some_and(|e| matches!(e.to_str(), Some("xml" | "yml" | "yaml")));
            if is_plain {
                uncompressed_names.insert(lower.clone());
            }
            files.push((path, lower));
        }
    }
    for (path, lower) in files {
        if !path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES) {
            continue;
        }
        let ext = Path::new(&lower).extension().and_then(|e| e.to_str());
        if ext == Some("xml") {
            if let Ok(content) = fs::read_to_string(&path) {
                catalog.insert_components(parse_appstream_xml(&content));
            }
        } else if lower.ends_with(".xml.gz") {
            let sibling = lower.strip_suffix(".gz").unwrap_or("");
            if !uncompressed_names.contains(sibling)
                && let Some(content) = read_gzip_bounded(&path)
            {
                catalog.insert_components(parse_appstream_xml(&content));
            }
        } else if matches!(ext, Some("yml" | "yaml")) {
            if let Ok(content) = fs::read_to_string(&path) {
                catalog.insert_components(parse_appstream_yaml(&content));
            }
        } else if (lower.ends_with(".yml.gz") || lower.ends_with(".yaml.gz"))
            && !uncompressed_names.contains(lower.strip_suffix(".gz").unwrap_or(""))
            && let Some(content) = read_gzip_bounded(&path)
        {
            catalog.insert_components(parse_appstream_yaml(&content));
        }
    }
    for sub in subdirs {
        collect_catalog_in_dir(&sub, depth + 1, visited_dirs, catalog);
    }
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
            continue;
        }
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
            || !path.metadata().is_ok_and(|m| m.len() <= 1024 * 1024)
        {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Some((desktop_entry, x_flatpak, exec_bin)) = parse_desktop_entry(&content) else {
            continue;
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

fn parse_desktop_entry(
    content: &str,
) -> Option<(DesktopIconEntry, Option<String>, Option<String>)> {
    let mut in_entry = false;
    let mut entry_type: Option<String> = None;
    let mut hidden = false;
    let mut no_display = false;
    let mut icon: Option<String> = None;
    let mut x_flatpak: Option<String> = None;
    let mut exec_raw: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                in_entry = true;
                continue;
            }
            if in_entry {
                break;
            }
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "Type" => entry_type = Some(val.to_owned()),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Icon" if !val.is_empty() => icon = Some(val.to_owned()),
            "X-Flatpak" if !val.is_empty() => x_flatpak = Some(val.to_owned()),
            "Exec" if !val.is_empty() => exec_raw = Some(val.to_owned()),
            _ => {}
        }
    }

    if hidden {
        return None;
    }
    if let Some(ref ty) = entry_type
        && !ty.eq_ignore_ascii_case("Application")
    {
        return None;
    }
    let icon = icon?;
    let is_path = icon.starts_with('/') || icon.contains('/');
    let exec_bin = exec_raw.and_then(|e| safe_exec_basename(&e));
    Some((
        DesktopIconEntry {
            icon,
            is_path,
            no_display,
        },
        x_flatpak,
        exec_bin,
    ))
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
    let mut docs: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed.starts_with("--- ") {
            if !current.is_empty() {
                docs.push(std::mem::take(&mut current));
            }
            continue;
        }
        if trimmed == "..." {
            if !current.is_empty() {
                docs.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(line);
    }
    if !current.is_empty() {
        docs.push(current);
    }

    let mut media_base_url: Option<String> = None;
    let mut components = Vec::new();
    for doc_lines in docs {
        let mut doc_has_id = false;
        for line in &doc_lines {
            let t = line.trim();
            if line.starts_with("ID:") {
                doc_has_id = true;
            } else if !doc_has_id && let Some(raw) = t.strip_prefix("MediaBaseUrl:") {
                let candidate = unquote_yaml(raw.trim());
                if candidate.starts_with("https://") {
                    media_base_url = Some(candidate.trim_end_matches('/').to_owned());
                }
            }
        }
        if let Some(comp) = parse_yaml_component(&doc_lines, media_base_url.as_deref()) {
            components.push(comp);
        }
    }
    components
}

#[derive(Default)]
struct YamlIconItem {
    is_remote: bool,
    value: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    scale: Option<u32>,
}

fn flush_yaml_icon_item(
    pending: &mut Option<YamlIconItem>,
    media_base_url: Option<&str>,
    cached: &mut Option<String>,
    cached_score: &mut u32,
    remote: &mut Option<String>,
    remote_score: &mut u32,
) {
    let Some(item) = pending.take() else {
        return;
    };
    let Some(val) = item.value.filter(|v| !v.is_empty()) else {
        return;
    };
    let score = icon_size_score(item.width, item.height, item.scale);
    if item.is_remote {
        let full_url = if val.starts_with("https://") || val.starts_with("http://") {
            val
        } else if let Some(base) = media_base_url {
            format!("{base}/{}", val.trim_start_matches('/'))
        } else {
            return;
        };
        if full_url.starts_with("https://") && score > *remote_score {
            *remote_score = score;
            *remote = Some(full_url);
        }
    } else if score > *cached_score {
        *cached_score = score;
        *cached = Some(val);
    }
}

#[allow(clippy::too_many_lines)]
fn parse_yaml_component(
    lines: &[&str],
    media_base_url: Option<&str>,
) -> Option<AppStreamComponent> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TopSection {
        None,
        Packages,
        Name,
        Summary,
        Categories,
        Url,
        Launchable,
        Icon,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum IconSub {
        None,
        Cached,
        Remote,
    }

    let mut id: Option<String> = None;
    let mut pkgname: Option<String> = None;
    let mut name: Option<String> = None;
    let mut name_rank = 0_u8;
    let mut summary: Option<String> = None;
    let mut summary_rank = 0_u8;
    let mut stock_icon: Option<String> = None;
    let mut cached_icon: Option<String> = None;
    let mut cached_score = 0_u32;
    let mut remote_icon: Option<String> = None;
    let mut remote_score = 0_u32;
    let mut categories = Vec::new();
    let mut homepage: Option<String> = None;
    let mut license: Option<String> = None;
    let mut launchables = Vec::new();

    let mut top = TopSection::None;
    let mut icon_sub = IconSub::None;
    let mut launchable_desktop = false;
    let mut pending_icon: Option<YamlIconItem> = None;

    for raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len().saturating_sub(raw_line.trim_start().len());
        if indent == 0 {
            flush_yaml_icon_item(
                &mut pending_icon,
                media_base_url,
                &mut cached_icon,
                &mut cached_score,
                &mut remote_icon,
                &mut remote_score,
            );
            icon_sub = IconSub::None;
            launchable_desktop = false;
            let Some((key, raw_val)) = trimmed.split_once(':') else {
                top = TopSection::None;
                continue;
            };
            let key = key.trim();
            let val = raw_val.trim();
            top = TopSection::None;
            match key {
                "ID" if !val.is_empty() => id = Some(unquote_yaml(val)),
                "Package" if !val.is_empty() => pkgname = Some(unquote_yaml(val)),
                "Packages" => {
                    if let Some(first) = parse_inline_yaml_list(val).into_iter().next() {
                        pkgname = Some(first);
                    } else {
                        top = TopSection::Packages;
                    }
                }
                "Name" => {
                    if val.is_empty() {
                        top = TopSection::Name;
                    } else {
                        name = Some(unquote_yaml(val));
                        name_rank = 3;
                    }
                }
                "Summary" => {
                    if val.is_empty() {
                        top = TopSection::Summary;
                    } else {
                        summary = Some(unquote_yaml(val));
                        summary_rank = 3;
                    }
                }
                "ProjectLicense" | "License" if !val.is_empty() => {
                    license = Some(unquote_yaml(val));
                }
                "Categories" => {
                    let inline = parse_inline_yaml_list(val);
                    if inline.is_empty() && val.is_empty() {
                        top = TopSection::Categories;
                    } else {
                        for cat in inline {
                            if !cat.is_empty() && !categories.contains(&cat) {
                                categories.push(cat);
                            }
                        }
                    }
                }
                "Url" => top = TopSection::Url,
                "Launchable" => top = TopSection::Launchable,
                "Icon" => top = TopSection::Icon,
                _ => {}
            }
            continue;
        }

        match top {
            TopSection::Packages => {
                if let Some(item) = trimmed.strip_prefix("- ")
                    && pkgname.is_none()
                {
                    let p = unquote_yaml(item.trim());
                    if !p.is_empty() {
                        pkgname = Some(p);
                    }
                }
            }
            TopSection::Name => {
                if let Some((lang, raw_val)) = trimmed.split_once(':') {
                    let rank = yaml_locale_rank(lang.trim());
                    let v = unquote_yaml(raw_val.trim());
                    if !v.is_empty() && rank > name_rank {
                        name = Some(v);
                        name_rank = rank;
                    }
                }
            }
            TopSection::Summary => {
                if let Some((lang, raw_val)) = trimmed.split_once(':') {
                    let rank = yaml_locale_rank(lang.trim());
                    let v = unquote_yaml(raw_val.trim());
                    if !v.is_empty() && rank > summary_rank {
                        summary = Some(v);
                        summary_rank = rank;
                    }
                }
            }
            TopSection::Categories => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let cat = unquote_yaml(item.trim());
                    if !cat.is_empty() && !categories.contains(&cat) {
                        categories.push(cat);
                    }
                }
            }
            TopSection::Url => {
                if let Some((k, raw_val)) = trimmed.split_once(':')
                    && k.trim() == "homepage"
                {
                    let u = unquote_yaml(raw_val.trim());
                    if u.starts_with("https://") || u.starts_with("http://") {
                        homepage = Some(u);
                    }
                }
            }
            TopSection::Launchable => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    if launchable_desktop {
                        let l = unquote_yaml(item.trim());
                        if !l.is_empty() && !launchables.contains(&l) {
                            launchables.push(l);
                        }
                    }
                } else if let Some((k, raw_val)) = trimmed.split_once(':') {
                    if k.trim() == "desktop-id" {
                        launchable_desktop = true;
                        for l in parse_inline_yaml_list(raw_val.trim()) {
                            if !l.is_empty() && !launchables.contains(&l) {
                                launchables.push(l);
                            }
                        }
                    } else {
                        launchable_desktop = false;
                    }
                }
            }
            TopSection::Icon => {
                if let Some(item_rest) = trimmed.strip_prefix("- ") {
                    flush_yaml_icon_item(
                        &mut pending_icon,
                        media_base_url,
                        &mut cached_icon,
                        &mut cached_score,
                        &mut remote_icon,
                        &mut remote_score,
                    );
                    if icon_sub != IconSub::None {
                        let mut item = YamlIconItem {
                            is_remote: icon_sub == IconSub::Remote,
                            ..YamlIconItem::default()
                        };
                        apply_yaml_icon_kv(&mut item, item_rest.trim());
                        pending_icon = Some(item);
                    }
                } else if let Some((k, raw_val)) = trimmed.split_once(':') {
                    let k = k.trim();
                    let val = raw_val.trim();
                    match k {
                        "stock" if val.is_empty() => {
                            flush_yaml_icon_item(
                                &mut pending_icon,
                                media_base_url,
                                &mut cached_icon,
                                &mut cached_score,
                                &mut remote_icon,
                                &mut remote_score,
                            );
                            icon_sub = IconSub::None;
                        }
                        "stock" => {
                            flush_yaml_icon_item(
                                &mut pending_icon,
                                media_base_url,
                                &mut cached_icon,
                                &mut cached_score,
                                &mut remote_icon,
                                &mut remote_score,
                            );
                            icon_sub = IconSub::None;
                            let s = unquote_yaml(val);
                            if !s.is_empty() {
                                stock_icon = Some(s);
                            }
                        }
                        "cached" => {
                            flush_yaml_icon_item(
                                &mut pending_icon,
                                media_base_url,
                                &mut cached_icon,
                                &mut cached_score,
                                &mut remote_icon,
                                &mut remote_score,
                            );
                            icon_sub = IconSub::Cached;
                        }
                        "remote" => {
                            flush_yaml_icon_item(
                                &mut pending_icon,
                                media_base_url,
                                &mut cached_icon,
                                &mut cached_score,
                                &mut remote_icon,
                                &mut remote_score,
                            );
                            icon_sub = IconSub::Remote;
                        }
                        "local" => {
                            flush_yaml_icon_item(
                                &mut pending_icon,
                                media_base_url,
                                &mut cached_icon,
                                &mut cached_score,
                                &mut remote_icon,
                                &mut remote_score,
                            );
                            icon_sub = IconSub::None;
                        }
                        _ => {
                            if let Some(ref mut item) = pending_icon {
                                apply_yaml_icon_kv(item, trimmed);
                            }
                        }
                    }
                }
            }
            TopSection::None => {}
        }
    }
    flush_yaml_icon_item(
        &mut pending_icon,
        media_base_url,
        &mut cached_icon,
        &mut cached_score,
        &mut remote_icon,
        &mut remote_score,
    );

    let id = id.filter(|s| !s.is_empty())?;
    let name = name.unwrap_or_else(|| id.clone());
    Some(AppStreamComponent {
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
    })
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

fn dir_resolution_rank(path: &Path) -> u8 {
    for comp in path.components().rev() {
        let s = comp.as_os_str().to_string_lossy();
        match s.as_ref() {
            "scalable" => return 1,
            "128x128" => return 2,
            "128x128@2" => return 3,
            "96x96" => return 4,
            "64x64" => return 5,
            "64x64@2" => return 6,
            "48x48" => return 7,
            "32x32" => return 8,
            _ => {}
        }
    }
    9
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

/// Maps an HTTPS icon URL to a safe single-segment cache filename (`icon-<hash>.<ext>`).
#[must_use]
pub fn cached_icon_filename(url: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let path_part = url.split('?').next().unwrap_or(url);
    let ext = Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| matches!(e.as_str(), "png" | "svg" | "jpg" | "jpeg" | "webp" | "jxl"))
        .unwrap_or_else(|| "png".to_owned());
    format!("icon-{hash:016x}.{ext}")
}

/// Validates a reverse-DNS Flatpak application identifier before constructing API/cache paths.
#[must_use]
pub fn is_valid_flatpak_app_id(app_id: &str) -> bool {
    let s = app_id.trim();
    !s.is_empty()
        && !s.starts_with('-')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
        && s.contains('.')
        && s.split('.').all(|seg| !seg.is_empty())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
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

/// Full-color package icon resolver honoring `AppStream` caches, Flathub cache, `.desktop` `Icon=`,
/// non-symbolic `IconTheme` probes, and bounded remote fetching.
#[allow(clippy::too_many_arguments)]
pub fn resolve_package_icon_with<F, G>(
    catalog: &AppStreamCatalog,
    pkg_name: &str,
    _pkg_source: &str,
    icon_dirs: &[PathBuf],
    config: &RpmxConfig,
    force_offline: bool,
    mut can_load_file: F,
    mut resolve_theme_icon: G,
) -> IconResolution
where
    F: FnMut(&Path) -> bool,
    G: FnMut(&str) -> Option<String>,
{
    let comp = catalog.find_for_package(pkg_name);

    let mut ordered_dirs: Vec<PathBuf> = icon_dirs.to_vec();
    ordered_dirs.sort_by_key(|p| dir_resolution_rank(p));
    let user_dir = user_icon_cache_dir();

    // 1. Cached AppStream icon (preferring highest resolution readable files).
    if let Some(c) = comp
        && let Some(ref cached_name) = c.cached_icon
        && !cached_name.contains("..")
        && !cached_name.contains('/')
    {
        for dir in &ordered_dirs {
            let candidate = dir.join(cached_name);
            if candidate.is_file() && can_load_file(&candidate) {
                return IconResolution::CachedFile(candidate);
            }
        }
    }

    // 2. Pre-cached Flathub API v2 icon files.
    if let Some(cached) =
        resolve_cached_flathub_icon(pkg_name, comp, &user_dir, icon_dirs, &mut can_load_file)
    {
        return IconResolution::CachedFile(cached);
    }

    // 3. Installed XDG `.desktop` Icon= entry.
    let desktop_entry = catalog.find_desktop_icon(pkg_name).or_else(|| {
        comp.and_then(|c| {
            catalog.find_desktop_icon(&c.id).or_else(|| {
                c.launchables
                    .iter()
                    .find_map(|l| catalog.find_desktop_icon(l))
            })
        })
    });
    if let Some(entry) = desktop_entry {
        if entry.is_path {
            let path = PathBuf::from(&entry.icon);
            if path.is_file() && can_load_file(&path) {
                return IconResolution::CachedFile(path);
            }
        } else {
            if let Some(resolved) = resolve_theme_icon(&entry.icon) {
                return IconResolution::ThemeIcon(resolved);
            }
            for pixmap in pixmap_candidates(&entry.icon) {
                if pixmap.is_file() && can_load_file(&pixmap) {
                    return IconResolution::CachedFile(pixmap);
                }
            }
        }
    }

    // 4. AppStream stock icon (validated non-symbolic in IconTheme).
    if let Some(c) = comp
        && let Some(ref stock) = c.stock_icon
        && let Some(resolved) = resolve_theme_icon(stock)
    {
        return IconResolution::ThemeIcon(resolved);
    }

    // 5. Direct IconTheme probe by package name, component ID, and launchables.
    let mut probe_names: Vec<String> = Vec::new();
    push_probe_variants(&mut probe_names, pkg_name);
    if let Some(c) = comp {
        push_probe_variants(&mut probe_names, &c.id);
        for launchable in &c.launchables {
            push_probe_variants(&mut probe_names, launchable);
        }
    }
    for name in probe_names {
        if let Some(resolved) = resolve_theme_icon(&name) {
            return IconResolution::ThemeIcon(resolved);
        }
    }

    // 6. Cached or downloadable remote HTTPS icon when online and enabled.
    if let Some(c) = comp
        && let Some(ref remote) = c.remote_icon
        && remote.starts_with("https://")
    {
        let file_name = cached_icon_filename(remote);
        for dir in std::iter::once(&user_dir).chain(ordered_dirs.iter()) {
            let local = dir.join(&file_name);
            if local.is_file() && can_load_file(&local) {
                return IconResolution::CachedFile(local);
            }
        }
        if !force_offline && !config.offline && config.downloads.icons {
            return IconResolution::RemoteDownload(remote.clone());
        }
    }

    IconResolution::FallbackIcon("package-x-generic".to_owned())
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
    let mut flathub_ids: Vec<&str> = Vec::new();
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
    if flathub_ids.is_empty() {
        return None;
    }
    let mut flathub_dirs: Vec<&Path> = vec![user_dir];
    for dir in icon_dirs {
        if !is_appstream_size_subdir(dir) && !flathub_dirs.contains(&dir.as_path()) {
            flathub_dirs.push(dir.as_path());
        }
    }
    for app_id in flathub_ids {
        for dir in &flathub_dirs {
            for candidate in cached_flathub_icon_candidates(dir, app_id) {
                if candidate.is_file() && can_load_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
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
        enum FetchJob {
            Url(String),
            Flathub(String),
        }

        let mut jobs: Vec<FetchJob> = urls.into_iter().map(FetchJob::Url).collect();
        jobs.extend(flathub_app_ids.into_iter().map(FetchJob::Flathub));

        let mut downloaded = 0_usize;
        for chunk in jobs.chunks(workers) {
            thread::scope(|scope| {
                let mut handles = Vec::with_capacity(chunk.len());
                for job in chunk {
                    let dir = cache_dir.clone();
                    handles.push(scope.spawn(move || match job {
                        FetchJob::Url(url) => fetch_https_icon(url, &dir).is_some(),
                        FetchJob::Flathub(app_id) => {
                            fetch_flathub_appstream_icon(app_id, &dir).is_some()
                        }
                    }));
                }
                for h in handles {
                    if h.join().unwrap_or(false) {
                        downloaded += 1;
                    }
                }
            });
        }
        on_complete(downloaded);
    });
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
    if head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(&[0xFF, 0xD8, 0xFF])
        || (head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP")
        || head.starts_with(&[0xFF, 0x0A])
        || (head.len() >= 12
            && head.starts_with(&[
                0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
            ]))
    {
        return true;
    }
    let text = String::from_utf8_lossy(head);
    let lower = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    !lower.contains("<html")
        && (lower.starts_with("<svg")
            || ((lower.starts_with("<?xml")
                || lower.starts_with("<!--")
                || lower.starts_with("<!doctype svg"))
                && lower.contains("<svg")))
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

/// Fetches a Flatpak app icon from `api_base/<app_id>` using `curl_program` into `cache_dir`.
#[must_use]
pub fn fetch_flathub_appstream_icon_with_program(
    curl_program: &str,
    api_base: &str,
    app_id: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    if !is_valid_flatpak_app_id(app_id)
        || !is_valid_curl_program(curl_program)
        || !api_base.starts_with("https://")
        || api_base.starts_with('-')
        || api_base.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    for existing in cached_flathub_icon_candidates(cache_dir, app_id) {
        if looks_like_valid_cached_image(&existing) {
            return Some(existing);
        }
    }
    let api_url = format!("{}/{}", api_base.trim_end_matches('/'), app_id.trim());
    let mut attempts = 0_u8;
    let output = loop {
        // nosemgrep: AIK_Rust-command-injection
        match Command::new(curl_program)
            .args([
                "-fsSL",
                "--connect-timeout",
                "4",
                "--max-time",
                "6",
                "--max-filesize",
                MAX_FLATHUB_JSON_BYTES,
                "--proto",
                "=https",
            ])
            .arg(&api_url)
            .output()
        {
            Ok(out) => break out,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 3 => {
                attempts += 1;
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    };
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let icon_url = parsed.get("icon").and_then(serde_json::Value::as_str)?;
    if !icon_url.starts_with("https://")
        || icon_url.starts_with('-')
        || icon_url.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let path_part = icon_url.split('?').next().unwrap_or(icon_url);
    let ext = Path::new(path_part)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| matches!(e.as_str(), "png" | "svg" | "jpg" | "jpeg" | "webp" | "jxl"))
        .unwrap_or_else(|| "png".to_owned());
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
    if !url.starts_with("https://")
        || url.starts_with('-')
        || url.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    fs::create_dir_all(cache_dir).ok()?;
    let dest = cache_dir.join(cached_icon_filename(url));
    if looks_like_valid_cached_image(&dest) {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{}", cached_icon_filename(url)));
    fetch_https_to_atomic_path(curl_program, url, &tmp, &dest)
}

fn fetch_https_to_atomic_path(
    curl_program: &str,
    url: &str,
    tmp: &Path,
    dest: &Path,
) -> Option<PathBuf> {
    // shortcut: uses curl rather than adding a pure-Rust HTTP/TLS crate tree; replace if offline sandboxing ever strips curl.
    if !is_valid_curl_program(curl_program) {
        return None;
    }
    let mut attempts = 0_u8;
    let output = loop {
        // nosemgrep: AIK_Rust-command-injection
        match Command::new(curl_program)
            .args([
                "-fsSL",
                "--max-time",
                "8",
                "--max-filesize",
                MAX_ICON_BYTES,
                "--proto",
                "=https",
                "--output",
            ])
            .arg(tmp)
            .arg(url)
            .output()
        {
            Ok(out) => break out,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 3 => {
                attempts += 1;
                thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    };
    if !output.status.success() || !tmp.is_file() {
        let _ = fs::remove_file(tmp);
        return None;
    }
    if let Ok(meta) = fs::metadata(tmp)
        && meta.len() == 0
    {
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
}
