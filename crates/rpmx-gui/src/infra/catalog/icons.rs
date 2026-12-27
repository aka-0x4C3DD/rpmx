//! Offline-first icon policy, directory ordering, flatpak ID validation, and cache lookup.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use rpmx_core::config::RpmxConfig;

use super::fetch::cached_icon_filename;
use super::{AppStreamCatalog, AppStreamComponent, IconResolution, enter_dir_once};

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

/// Input query parameters for [`resolve_package_icon_with`].
#[derive(Clone, Copy)]
pub struct IconResolveQuery<'a> {
    /// Loaded offline `AppStream` and `.desktop` icon catalog.
    pub catalog: &'a AppStreamCatalog,
    /// Package name, Flatpak app ID, or `.desktop` ID to resolve.
    pub pkg_name: &'a str,
    /// Pre-scanned offline icon cache directories.
    pub icon_dirs: &'a [PathBuf],
    /// Active user configuration governing download policy.
    pub config: &'a RpmxConfig,
    /// Session-scoped offline flag (`--offline`).
    pub force_offline: bool,
}

/// Resolves the best icon source offline-first, gating remote HTTP(S) downloads on config policy.
#[must_use]
pub fn resolve_icon_policy(
    comp: &AppStreamComponent,
    cached_dirs: &[PathBuf],
    config: &RpmxConfig,
) -> IconResolution {
    if let Some(candidate) = find_safe_cached_file(comp.cached_icon.as_deref(), cached_dirs) {
        return IconResolution::CachedFile(candidate);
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

fn find_safe_cached_file(cached_icon: Option<&str>, cached_dirs: &[PathBuf]) -> Option<PathBuf> {
    let cached_name = cached_icon?;
    if cached_name.contains("..") || cached_name.contains('/') {
        return None;
    }
    cached_dirs
        .iter()
        .map(|dir| dir.join(cached_name))
        .find(|cand| cand.is_file())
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
    if let Some(fp_dir) = user_flatpak_appstream_dir() {
        roots.push(fp_dir);
    }
    collect_icon_cache_dirs_with_user(&roots, &user_cache)
}

pub(super) fn user_flatpak_appstream_dir_from(
    xdg_data: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(d) = xdg_data.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(d).join("flatpak/appstream"));
    }
    home.map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/flatpak/appstream"))
}

fn user_flatpak_appstream_dir() -> Option<PathBuf> {
    user_flatpak_appstream_dir_from(
        env::var("XDG_DATA_HOME").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
    )
}

/// Collects and sorts `AppStream` and local icon cache directories from `roots` up to depth 6.
#[must_use]
pub fn collect_icon_cache_dirs_from_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    collect_icon_cache_dirs_with_user(roots, &user_icon_cache_dir())
}

pub(super) fn collect_icon_cache_dirs_with_user(
    roots: &[PathBuf],
    user_cache: &Path,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut visited = HashSet::new();
    for root in roots {
        collect_subdirs(root, 0, &mut visited, &mut dirs);
    }
    dirs.sort_by_key(|p| (u8::from(!p.starts_with(user_cache)), dir_resolution_rank(p)));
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

pub(super) fn collect_subdirs(
    dir: &Path,
    depth: u8,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if !enter_dir_once(dir, depth, 6, visited) {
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
    crate::model::local_cache_root().join("icons")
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
    !s.starts_with('-') && has_valid_app_id_chars(s)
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

    resolve_local_icon_sources(&query, comp, &user_dir, &ordered_dirs, &mut can_load_file)
        .or_else(|| {
            resolve_desktop_and_theme(&query, comp, &mut can_load_file, &mut resolve_theme_icon)
        })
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

fn resolve_local_icon_sources<F>(
    query: &IconResolveQuery<'_>,
    comp: Option<&AppStreamComponent>,
    user_dir: &Path,
    ordered_dirs: &[PathBuf],
    can_load_file: &mut F,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
{
    resolve_appstream_cached_icon(comp, ordered_dirs, can_load_file).or_else(|| {
        resolve_cached_flathub_icon(
            query.pkg_name,
            comp,
            user_dir,
            query.icon_dirs,
            can_load_file,
        )
        .map(IconResolution::CachedFile)
    })
}

fn resolve_desktop_and_theme<F, G>(
    query: &IconResolveQuery<'_>,
    comp: Option<&AppStreamComponent>,
    can_load_file: &mut F,
    resolve_theme_icon: &mut G,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
    G: FnMut(&str) -> Option<String>,
{
    resolve_desktop_entry_icon(
        query.catalog,
        query.pkg_name,
        comp,
        can_load_file,
        resolve_theme_icon,
    )
    .or_else(|| {
        comp.and_then(|c| c.stock_icon.as_deref())
            .and_then(&mut *resolve_theme_icon)
            .map(IconResolution::ThemeIcon)
    })
    .or_else(|| resolve_theme_probe_icon(query.pkg_name, comp, resolve_theme_icon))
}

pub(super) fn resolve_appstream_cached_icon<F>(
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

pub(super) fn resolve_remote_cached_or_download<F>(
    comp: Option<&AppStreamComponent>,
    user_dir: &Path,
    ordered_dirs: &[PathBuf],
    query: &IconResolveQuery<'_>,
    can_load_file: &mut F,
) -> Option<IconResolution>
where
    F: FnMut(&Path) -> bool,
{
    let remote = comp?
        .remote_icon
        .as_deref()
        .filter(|u| u.starts_with("https://"))?;
    let file_name = cached_icon_filename(remote);
    if let Some(local) = std::iter::once(user_dir)
        .chain(ordered_dirs.iter().map(PathBuf::as_path))
        .map(|dir| dir.join(&file_name))
        .find(|cand| cand.is_file() && can_load_file(cand))
    {
        return Some(IconResolution::CachedFile(local));
    }
    remote_downloads_enabled(query).then(|| IconResolution::RemoteDownload(remote.to_owned()))
}

fn remote_downloads_enabled(query: &IconResolveQuery<'_>) -> bool {
    !query.force_offline && !query.config.offline && query.config.downloads.icons
}

pub(super) fn collect_flathub_app_ids<'a>(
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

pub(super) fn resolve_cached_flathub_icon<F>(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_icon_cache_dir_delegates_to_local_cache_root() {
        let dir = user_icon_cache_dir();
        assert_eq!(dir, crate::model::local_cache_root().join("icons"));
        assert!(dir.ends_with(Path::new("rpmx").join("icons")));
    }

    #[test]
    fn icon_predicates_candidates_and_probe_variants_cover_guards() {
        assert!(!is_appstream_size_subdir(Path::new("/")));
        assert!(!is_appstream_size_subdir(Path::new("/tmp/hicolor")));
        for bad in ["x128", "128x", "ax128", "128xa"] {
            assert!(!is_appstream_size_subdir(Path::new(bad)), "{bad}");
        }
        for bad_id in ["", "nodot", "-org.a", ".org.a", "org.a.", "org..a"] {
            assert!(!is_valid_flatpak_app_id(bad_id), "{bad_id}");
        }
        assert!(!has_valid_app_id_chars(".a") && !has_valid_app_id_chars("org.bad/id"));
        assert_eq!(pixmap_candidates("demo").len(), 4);
        assert_eq!(
            pixmap_candidates("demo.png"),
            [PathBuf::from("/usr/share/pixmaps/demo.png")]
        );
        let mut probes = Vec::new();
        push_probe_variants(&mut probes, "Demo");
        push_probe_variants(&mut probes, "demo");
        assert_eq!(probes, ["Demo", "demo"]);
    }
}
