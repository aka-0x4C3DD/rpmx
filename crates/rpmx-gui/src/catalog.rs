//! Offline-first `AppStream` metadata parser and icon resolution policy.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use rpmx_core::config::RpmxConfig;

const MAX_XML_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ICON_BYTES: &str = "2097152";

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

/// Scans standard offline native `AppStream` & Flatpak `AppStream` cache directories.
#[must_use]
pub fn load_default_catalog() -> AppStreamCatalog {
    if let Some(mock_dir) = env::var_os("MOCK_BACKEND").filter(|v| !v.is_empty()) {
        let mut mock_dirs = vec![PathBuf::from(mock_dir).join("appstream")];
        if let Ok(xdg_data) = env::var("XDG_DATA_HOME")
            && !xdg_data.trim().is_empty()
        {
            mock_dirs.push(PathBuf::from(xdg_data).join("flatpak/appstream"));
        }
        return load_catalog_from_dirs(&mock_dirs);
    }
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
            continue;
        }
        let lower_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase);
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
            && path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES)
            && let Ok(content) = fs::read_to_string(&path)
        {
            catalog.insert_components(parse_appstream_xml(&content));
        } else if lower_name.is_some_and(|n| n.ends_with(".xml.gz"))
            && path.metadata().is_ok_and(|m| m.len() <= MAX_XML_BYTES)
            && let Some(content) = read_gzip_xml_bounded(&path)
        {
            catalog.insert_components(parse_appstream_xml(&content));
        }
    }
}

fn read_gzip_xml_bounded(path: &Path) -> Option<String> {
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

/// Returns standard offline `AppStream` and local `rpmx` icon cache leaf directories.
#[must_use]
pub fn default_icon_cache_dirs() -> Vec<PathBuf> {
    let mut roots = vec![
        user_icon_cache_dir(),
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

    let mut dirs = Vec::new();
    for root in roots {
        collect_subdirs(&root, 0, &mut dirs);
    }
    dirs
}

fn collect_subdirs(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    if depth > 4 || !dir.is_dir() {
        return;
    }
    out.push(dir.to_path_buf());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_subdirs(&p, depth + 1, out);
        }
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
        .filter(|e| matches!(e.as_str(), "png" | "svg" | "jpg" | "jpeg" | "webp"))
        .unwrap_or_else(|| "png".to_owned());
    format!("icon-{hash:016x}.{ext}")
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

/// Downloads up to `max_concurrent` remote HTTPS icons into `cache_dir` atomically using `curl`.
pub fn spawn_remote_icon_downloads<F>(
    urls: Vec<String>,
    cache_dir: PathBuf,
    max_concurrent: usize,
    on_complete: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    let workers = max_concurrent.clamp(1, 4);
    thread::spawn(move || {
        let mut downloaded = 0_usize;
        for chunk in urls.chunks(workers) {
            thread::scope(|scope| {
                let mut handles = Vec::with_capacity(chunk.len());
                for url in chunk {
                    let dir = cache_dir.clone();
                    handles.push(scope.spawn(move || fetch_https_icon(url, &dir).is_some()));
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
    if dest.is_file() {
        return Some(dest);
    }
    let tmp = cache_dir.join(format!(".tmp-{}", cached_icon_filename(url)));
    // shortcut: uses curl rather than adding a pure-Rust HTTP/TLS crate tree; replace if offline sandboxing ever strips curl.
    let mut attempts = 0_u8;
    let output = loop {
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
            .arg(&tmp)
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
        let _ = fs::remove_file(&tmp);
        return None;
    }
    if let Ok(meta) = fs::metadata(&tmp)
        && meta.len() == 0
    {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    fs::rename(&tmp, &dest).ok()?;
    Some(dest)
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
}
