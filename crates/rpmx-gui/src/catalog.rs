//! Offline-first `AppStream` metadata parser and icon resolution policy.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use rpmx_core::config::RpmxConfig;

const MAX_XML_BYTES: u64 = 16 * 1024 * 1024;

/// Parsed `AppStream` component metadata used to enrich package cards with icons and summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStreamComponent {
    pub id: String,
    pub pkgname: Option<String>,
    pub name: String,
    pub summary: Option<String>,
    pub stock_icon: Option<String>,
    pub cached_icon: Option<String>,
    pub remote_icon: Option<String>,
}

/// Resolution result indicating where to load a package icon from under current policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconResolution {
    CachedFile(PathBuf),
    ThemeIcon(String),
    RemoteDownload(String),
    FallbackIcon(String),
}

/// In-memory index of locally discovered `AppStream` components keyed by package name and ID.
#[derive(Debug, Default, Clone)]
pub struct AppStreamCatalog {
    by_pkgname: HashMap<String, AppStreamComponent>,
    by_id: HashMap<String, AppStreamComponent>,
}

impl AppStreamCatalog {
    /// Inserts parsed components into both package-name and component-ID indices.
    pub fn insert_components(&mut self, items: Vec<AppStreamComponent>) {
        for item in items {
            if let Some(ref pkg) = item.pkgname {
                self.by_pkgname
                    .entry(pkg.to_ascii_lowercase())
                    .or_insert_with(|| item.clone());
            }
            if !item.id.is_empty() {
                self.by_id
                    .entry(item.id.to_ascii_lowercase())
                    .or_insert(item);
            }
        }
    }

    /// Looks up component metadata by package identifier (`rpm` name or Flatpak app ID).
    #[must_use]
    pub fn find_for_package(&self, name_or_id: &str) -> Option<&AppStreamComponent> {
        let key = name_or_id.trim().to_ascii_lowercase();
        self.by_pkgname.get(&key).or_else(|| self.by_id.get(&key))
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
}

/// Scans standard offline native `AppStream` & Flatpak `AppStream` cache directories.
#[must_use]
pub fn load_default_catalog() -> AppStreamCatalog {
    let mut dirs = vec![
        PathBuf::from("/usr/share/swcatalog/xml"),
        PathBuf::from("/usr/share/app-info/xmls"),
        PathBuf::from("/var/lib/flatpak/appstream"),
    ];
    if let Ok(xdg_data) = env::var("XDG_DATA_HOME")
        && !xdg_data.trim().is_empty()
    {
        dirs.push(PathBuf::from(xdg_data).join("flatpak/appstream"));
    } else if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        dirs.push(PathBuf::from(home).join(".local/share/flatpak/appstream"));
    }
    load_catalog_from_dirs(&dirs)
}

/// Loads uncompressed `.xml` `AppStream` files from `dirs`, skipping unreadable paths safely.
#[must_use]
pub fn load_catalog_from_dirs(dirs: &[PathBuf]) -> AppStreamCatalog {
    let mut catalog = AppStreamCatalog::default();
    for dir in dirs {
        collect_xml_in_dir(dir, 0, &mut catalog);
    }
    catalog
}

fn collect_xml_in_dir(dir: &Path, depth: u8, catalog: &mut AppStreamCatalog) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_xml_in_dir(&path, depth + 1, catalog);
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
            && path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES)
            && let Ok(content) = fs::read_to_string(&path)
        {
            catalog.insert_components(parse_appstream_xml(&content));
        }
    }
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

        components.push(AppStreamComponent {
            id,
            pkgname,
            name,
            summary,
            stock_icon,
            cached_icon,
            remote_icon,
        });
    }
    components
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
    let mut remote = None;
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
        if attrs.contains("type=\"stock\"") || attrs.contains("type='stock'") {
            if stock.is_none() {
                stock = Some(val);
            }
        } else if attrs.contains("type=\"cached\"") || attrs.contains("type='cached'") {
            if cached.is_none() {
                cached = Some(val);
            }
        } else if (attrs.contains("type=\"remote\"") || attrs.contains("type='remote'"))
            && remote.is_none()
        {
            remote = Some(val);
        }
    }
    (stock, cached, remote)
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
