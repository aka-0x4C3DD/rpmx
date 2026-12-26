//! Offline-first `AppStream` metadata parser and icon resolution policy.

mod fetch;
mod icons;
mod loader;
mod xml;
mod yaml;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub use self::fetch::{
    cached_icon_filename, fetch_flathub_appstream_icon, fetch_flathub_appstream_icon_with_program,
    fetch_https_icon, fetch_https_icon_with_program, looks_like_valid_cached_image,
    spawn_remote_and_flathub_icon_downloads, spawn_remote_icon_downloads,
};
pub use self::icons::{
    IconResolveQuery, cached_flathub_icon_candidates, collect_icon_cache_dirs_from_roots,
    default_icon_cache_dirs, is_valid_flatpak_app_id, resolve_cached_or_effective,
    resolve_cached_or_policy, resolve_icon_policy, resolve_package_icon_with, user_icon_cache_dir,
};
pub use self::loader::{load_catalog_from_dirs, load_catalog_from_env, load_default_catalog};
pub use self::xml::parse_appstream_xml;
pub use self::yaml::parse_appstream_yaml;

/// Parsed `AppStream` component metadata used to enrich package cards with icons and summaries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AppStreamComponent {
    /// Component identifier (e.g. `org.mozilla.firefox` or `firefox.desktop`).
    pub id: String,
    /// Native distribution package name when declared.
    pub pkgname: Option<String>,
    /// Human-readable application display name.
    pub name: String,
    /// Optional short summary line.
    pub summary: Option<String>,
    /// Optional themed stock icon name.
    pub stock_icon: Option<String>,
    /// Optional cached icon filename.
    pub cached_icon: Option<String>,
    /// Optional HTTPS remote icon URL.
    pub remote_icon: Option<String>,
    /// Declared `AppStream` category labels.
    pub categories: Vec<String>,
    /// Optional upstream homepage URL.
    pub homepage: Option<String>,
    /// Optional SPDX project license expression.
    pub license: Option<String>,
    /// Desktop launchable identifiers associated with this component.
    pub launchables: Vec<String>,
}

/// Parsed XDG `.desktop` `[Desktop Entry]` icon metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopIconEntry {
    /// Icon name or absolute file path from the `.desktop` entry.
    pub icon: String,
    /// `true` when [`DesktopIconEntry::icon`] is a filesystem path rather than a theme name.
    pub is_path: bool,
    /// `true` when `NoDisplay=true` is set in `[Desktop Entry]`.
    pub no_display: bool,
}

/// Resolution result indicating where to load a package icon from under current policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconResolution {
    /// Validated local cached icon file path.
    CachedFile(PathBuf),
    /// Named icon resolved through the active GTK `IconTheme`.
    ThemeIcon(String),
    /// Remote HTTPS icon URL queued for background download.
    RemoteDownload(String),
    /// Generic fallback icon name used when no richer icon is available.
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
        if let Some(pkg_key) = item
            .pkgname
            .as_deref()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
        {
            self.by_pkgname
                .entry(pkg_key)
                .or_insert_with(|| item.clone());
        }
        for launchable in &item.launchables {
            self.index_launchable(launchable, &item);
        }
        let id_lower = item.id.trim().to_ascii_lowercase();
        if !id_lower.is_empty() {
            Self::insert_desktop_stem(&mut self.by_stem, &id_lower, &item);
            self.by_id.entry(id_lower).or_insert(item);
        }
    }

    fn index_launchable(&mut self, launchable: &str, item: &AppStreamComponent) {
        let l_lower = launchable.trim().to_ascii_lowercase();
        if l_lower.is_empty() {
            return;
        }
        self.by_launchable
            .entry(l_lower.clone())
            .or_insert_with(|| item.clone());
        Self::insert_desktop_stem(&mut self.by_launchable, &l_lower, item);
    }

    fn insert_desktop_stem(
        target: &mut HashMap<String, AppStreamComponent>,
        lower: &str,
        item: &AppStreamComponent,
    ) {
        if let Some(stem) = lower.strip_suffix(".desktop")
            && !stem.is_empty()
        {
            target
                .entry(stem.to_owned())
                .or_insert_with(|| item.clone());
        }
    }

    /// Scans XDG `.desktop` directories and indexes `[Desktop Entry]` `Icon=` metadata.
    pub fn load_desktop_icons_from_dirs(&mut self, dirs: &[PathBuf]) {
        let mut visited_dirs = HashSet::new();
        for dir in dirs {
            loader::collect_desktop_in_dir(dir, 0, &mut visited_dirs, self);
        }
    }

    pub(super) fn insert_desktop_icon(&mut self, key: &str, entry: DesktopIconEntry) {
        loader::insert_desktop_icon_entry(&mut self.desktop_icons, key, entry);
    }

    pub(super) fn insert_desktop_exec_icon(&mut self, key: &str, entry: DesktopIconEntry) {
        loader::insert_desktop_icon_entry(&mut self.desktop_exec_icons, key, entry);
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

pub(super) fn icon_size_score(width: Option<u32>, height: Option<u32>, scale: Option<u32>) -> u32 {
    const SCORE_TABLE: &[(u32, u32, u32)] = &[
        (128, 1000, 850),
        (64, 900, 800),
        (96, 750, 700),
        (48, 400, 350),
    ];
    let dim = width.unwrap_or(0).max(height.unwrap_or(0));
    let is_1x = usize::from(scale.unwrap_or(1) == 1);
    if let Some(&(_, s1, sn)) = SCORE_TABLE.iter().find(|&&(d, _, _)| d == dim) {
        return [sn, s1][is_1x];
    }
    if dim >= 64 {
        return [500 + dim.min(200), 600 + dim.min(300)][is_1x];
    }
    if dim > 0 { 100 + dim.min(200) } else { 1 }
}

pub(super) fn enter_dir_once(
    dir: &Path,
    depth: u8,
    max_depth: u8,
    visited: &mut HashSet<PathBuf>,
) -> bool {
    if depth > max_depth || !dir.is_dir() {
        return false;
    }
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    visited.insert(canonical)
}

#[cfg(test)]
pub(super) fn scratch_test_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rpmx-test-tmp")
        .join(format!("rpmx-cat-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create catalog test dir");
    dir
}

#[cfg(test)]
mod tests {
    use super::icons::{
        collect_flathub_app_ids, collect_icon_cache_dirs_with_user, collect_subdirs,
        resolve_appstream_cached_icon, resolve_cached_flathub_icon,
        resolve_remote_cached_or_download, user_flatpak_appstream_dir_from,
    };
    use super::*;
    use rpmx_core::config::RpmxConfig;

    #[test]
    fn index_single_component_skips_empty_dot_desktop_stems() {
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
    }

    #[test]
    fn icon_size_score_covers_exact_scaled_and_fallback_tiers() {
        let cases = [
            (Some(128), Some(1), 1000),
            (Some(128), Some(2), 850),
            (Some(64), Some(2), 800),
            (Some(96), Some(1), 750),
            (Some(96), Some(2), 700),
            (Some(72), Some(1), 672),
            (Some(72), Some(2), 572),
            (Some(48), Some(2), 350),
            (Some(32), None, 132),
            (None, None, 1),
        ];
        for (dim, scale, expected) in cases {
            assert_eq!(icon_size_score(dim, dim, scale), expected);
        }
    }

    #[test]
    fn collect_subdirs_discovers_depth_5_and_6_flatpak_dirs() {
        let root = scratch_test_dir("flatpak-depth");
        let d5 = root.join("flathub/x86_64/abc123/icons/128x128");
        let d6 = root.join("flathub/x86_64/abc123/icons/flatpak/128x128");
        let d7 = d6.join("too-deep");
        fs::create_dir_all(&d5).expect("mkdir d5");
        fs::create_dir_all(&d7).expect("mkdir d7");

        let mut visited = HashSet::new();
        let mut out = Vec::new();
        collect_subdirs(&root, 0, &mut visited, &mut out);
        assert!(out.contains(&d5) && out.contains(&d6) && !out.contains(&d7));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_appstream_and_flathub_private_helpers_guard_paths() {
        let dir = scratch_test_dir("priv-icons");
        fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
        fs::write(dir.join("sub/slash.png"), b"\x89PNG\r\n\x1a\n").expect("write");
        for bad in ["sub/slash.png", "..dots.png"] {
            let comp = AppStreamComponent {
                cached_icon: Some(bad.to_owned()),
                ..AppStreamComponent::default()
            };
            assert_eq!(
                resolve_appstream_cached_icon(Some(&comp), std::slice::from_ref(&dir), &mut |_| {
                    true
                },),
                None
            );
        }
        assert_eq!(collect_flathub_app_ids("no_dot", None), Vec::<&str>::new());
        let fh = AppStreamComponent {
            id: "org.example.FromComp.desktop".to_owned(),
            ..AppStreamComponent::default()
        };
        assert_eq!(
            collect_flathub_app_ids("org.example.FromPkg", Some(&fh)),
            vec!["org.example.FromPkg", "org.example.FromComp"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_remote_and_desktop_private_guards_reject_corrupt_or_offline() {
        let dir = scratch_test_dir("priv-remote");
        let comp = AppStreamComponent {
            id: "org.example.R".to_owned(),
            remote_icon: Some("https://example.invalid/missing-remote-999.png".to_owned()),
            ..AppStreamComponent::default()
        };
        let cat = AppStreamCatalog::default();
        let off_q = IconResolveQuery {
            catalog: &cat,
            pkg_name: "r",
            icon_dirs: &[],
            config: &RpmxConfig::default(),
            force_offline: true,
        };
        assert_eq!(
            resolve_remote_cached_or_download(Some(&comp), &dir, &[], &off_q, &mut |_| true),
            None
        );
        let corrupt = dir.join("flathub-org.example.bad.png");
        fs::write(&corrupt, b"BAD").expect("write");
        assert_eq!(
            resolve_cached_flathub_icon("org.example.Bad", None, &dir, &[], &mut |_| false),
            None
        );
        assert_eq!(
            resolve_cached_flathub_icon("org.example.Bad", None, &dir, &[], &mut |_| true),
            Some(corrupt)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_is_empty_and_category_chips_count_components() {
        let mut cat = AppStreamCatalog::default();
        assert!(cat.is_empty());
        cat.insert_components(vec![AppStreamComponent {
            id: "only.id".to_owned(),
            categories: vec!["Utility".to_owned(), "Audio".to_owned()],
            ..AppStreamComponent::default()
        }]);
        assert!(!cat.is_empty());
        cat.insert_components(vec![AppStreamComponent {
            id: "second.id".to_owned(),
            pkgname: Some("second".to_owned()),
            categories: vec!["Utility".to_owned()],
            ..AppStreamComponent::default()
        }]);
        assert_eq!(
            cat.category_chips(),
            vec![("Utility".to_owned(), 2), ("Audio".to_owned(), 1)]
        );
        let mut pkg_only = AppStreamCatalog::default();
        pkg_only.insert_components(vec![AppStreamComponent {
            pkgname: Some("only-pkg".to_owned()),
            ..AppStreamComponent::default()
        }]);
        assert!(!pkg_only.is_empty());
    }

    #[test]
    fn find_desktop_icon_and_package_fall_back_to_dot_desktop_suffix() {
        let mut cat = AppStreamCatalog::default();
        cat.by_id.insert(
            "raw-only.desktop".to_owned(),
            AppStreamComponent {
                id: "raw-only.desktop".to_owned(),
                ..AppStreamComponent::default()
            },
        );
        cat.desktop_icons.insert(
            "raw-icon.desktop".to_owned(),
            DesktopIconEntry {
                icon: "raw".to_owned(),
                is_path: false,
                no_display: false,
            },
        );
        assert!(cat.find_for_package("raw-only").is_some());
        assert_eq!(
            cat.find_desktop_icon("raw-icon").map(|e| e.icon.as_str()),
            Some("raw")
        );
    }

    #[test]
    fn icon_cache_policy_guards_and_user_precedence_work() {
        let dir = scratch_test_dir("icon-policy-guards");
        let sys_128 = dir.join("sys/128x128");
        let user_48 = dir.join("user/48x48");
        fs::create_dir_all(&sys_128).expect("mkdir sys");
        fs::create_dir_all(&user_48).expect("mkdir user");
        fs::write(user_48.join("foo..bar.png"), b"\x89PNG").expect("write dots");
        let ordered = collect_icon_cache_dirs_with_user(
            &[dir.join("sys"), dir.join("user")],
            &dir.join("user"),
        );
        assert!(ordered[0].starts_with(dir.join("user")));

        let comp = AppStreamComponent {
            id: "org.example.Dots".to_owned(),
            cached_icon: Some("foo..bar.png".to_owned()),
            ..AppStreamComponent::default()
        };
        assert_eq!(
            resolve_icon_policy(&comp, &ordered, &RpmxConfig::default()),
            IconResolution::FallbackIcon("package-x-generic".to_owned())
        );
        assert_eq!(
            user_flatpak_appstream_dir_from(Some("  "), Some("/tmp/h")),
            Some(PathBuf::from("/tmp/h/.local/share/flatpak/appstream"))
        );
        assert_eq!(user_flatpak_appstream_dir_from(None, Some("  ")), None);

        let mut cat = AppStreamCatalog::default();
        loader::index_desktop_file_name(
            &mut cat,
            Path::new("/tmp/.desktop"),
            &DesktopIconEntry {
                icon: "x".to_owned(),
                is_path: false,
                no_display: false,
            },
        );
        assert!(!cat.desktop_icons.contains_key(""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flathub_app_id_dedup_and_cached_dir_lookup_cover_non_user_dirs() {
        let comp = AppStreamComponent {
            id: "org.a.One.desktop".to_owned(),
            ..AppStreamComponent::default()
        };
        assert_eq!(
            icons::collect_flathub_app_ids("org.a.One", Some(&comp)),
            ["org.a.One"]
        );
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-cat-fh-{}", std::process::id()));
        let (user_dir, extra_dir) = (root.join("user"), root.join("extra"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&user_dir).expect("mkdir user");
        fs::create_dir_all(&extra_dir).expect("mkdir extra");
        let expected = extra_dir.join("flathub-org.a.one.png");
        fs::write(&expected, b"png").expect("write png");
        let hit = icons::resolve_cached_flathub_icon(
            "org.a.One",
            Some(&comp),
            &user_dir,
            &[extra_dir],
            &mut |_| true,
        );
        assert_eq!(hit.as_deref(), Some(expected.as_path()));
        let _ = fs::remove_dir_all(&root);
    }
}
