//! Runtime staging for the bundled YAPA desktop entry and `hicolor` application icon.

use std::path::{Path, PathBuf};
use std::{env, fs};

use relm4::gtk;
use relm4::gtk::gdk;
use rpmx_core::APP_ID;

use crate::model::local_cache_root;

const BUNDLED_APP_ICON_SVG: &str = include_str!("../../../../assets/icon.svg");
const BUNDLED_DESKTOP_ENTRY: &str =
    include_str!("../../../../dist/applications/io.github.aka_0x4C3DD.rpmx.desktop");

/// Stages `assets/icon.svg` under `cache_root/icons/hicolor/scalable/apps/{APP_ID}.svg`.
fn stage_bundled_app_icon_at(cache_root: &Path) -> std::io::Result<PathBuf> {
    let icons_root = cache_root.join("icons");
    let svg_dir = icons_root.join("hicolor/scalable/apps");
    let svg_path = svg_dir.join(format!("{APP_ID}.svg"));
    if !svg_path.is_file() {
        fs::create_dir_all(&svg_dir)?;
        fs::write(&svg_path, BUNDLED_APP_ICON_SVG)?;
    }
    Ok(icons_root)
}

/// Ensures `APP_ID` is resolvable in `theme` by staging `assets/icon.svg` under `cache_root` when missing.
pub(crate) fn ensure_bundled_app_icon_at(theme: &gtk::IconTheme, cache_root: &Path) {
    let icons_root = cache_root.join("icons");
    let already_registered = theme.search_path().iter().any(|p| p == &icons_root);
    if theme.has_icon(APP_ID) && !already_registered {
        return;
    }
    if stage_bundled_app_icon_at(cache_root).is_err() {
        return;
    }
    if !already_registered {
        theme.add_search_path(&icons_root);
    } else if !theme.has_icon(APP_ID) {
        let paths = theme.search_path();
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        theme.set_search_path(&refs);
    }
}

/// Registers the bundled YAPA icon with the active display's default `gtk::IconTheme`.
pub(crate) fn ensure_bundled_app_icon(display: &gdk::Display) {
    let theme = gtk::IconTheme::for_display(display);
    ensure_bundled_app_icon_at(&theme, &local_cache_root());
}

/// Installs a user-local `.desktop` entry and `hicolor` icon under `data_home` when absent system-wide.
pub(crate) fn stage_user_desktop_icon_fallback_at(
    data_home: &Path,
    system_desktop_roots: &[&Path],
) -> std::io::Result<bool> {
    let desktop_name = format!("{APP_ID}.desktop");
    if system_desktop_roots
        .iter()
        .any(|dir| dir.join(&desktop_name).is_file())
    {
        return Ok(false);
    }
    let svg_dir = data_home.join("icons/hicolor/scalable/apps");
    let svg_path = svg_dir.join(format!("{APP_ID}.svg"));
    if !svg_path.is_file() {
        fs::create_dir_all(&svg_dir)?;
        fs::write(&svg_path, BUNDLED_APP_ICON_SVG)?;
    }
    let apps_dir = data_home.join("applications");
    let desktop_path = apps_dir.join(&desktop_name);
    if !desktop_path.is_file() {
        fs::create_dir_all(&apps_dir)?;
        fs::write(&desktop_path, BUNDLED_DESKTOP_ENTRY)?;
    }
    Ok(true)
}

/// Resolves `XDG_DATA_HOME` (or `$HOME/.local/share`) and installs desktop/icon fallback when unpackaged.
pub(crate) fn ensure_runtime_desktop_icon_fallback() {
    let is_mock = env::var_os("RPMX_MOCK_APPSTREAM_DIR").is_some_and(|v| !v.is_empty())
        || env::var_os("MOCK_BACKEND").is_some_and(|v| !v.is_empty());
    if Path::new("/.flatpak-info").exists() || is_mock {
        return;
    }
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        });
    let Some(data_home) = data_home else {
        return;
    };
    let _ = stage_user_desktop_icon_fallback_at(
        &data_home,
        &[
            Path::new("/usr/share/applications"),
            Path::new("/usr/local/share/applications"),
            Path::new("/app/share/applications"),
        ],
    );
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use rpmx_core::APP_ID;

    use crate::model::clear_local_caches_at;

    use super::{
        BUNDLED_APP_ICON_SVG, BUNDLED_DESKTOP_ENTRY, stage_bundled_app_icon_at,
        stage_user_desktop_icon_fallback_at,
    };

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn stage_bundled_app_icon_writes_and_restages_real_yapa_svg() {
        let dir = scratch_dir("about-icon");
        let icons_root = stage_bundled_app_icon_at(&dir).expect("stage bundled icon");
        let svg_path = icons_root.join(format!("hicolor/scalable/apps/{APP_ID}.svg"));
        let contents = fs::read_to_string(&svg_path).expect("read staged svg");
        assert_eq!(contents, BUNDLED_APP_ICON_SVG);
        assert!(contents.contains("<svg"));

        // Clearing local caches removes staged icons, and staging again restores it cleanly.
        clear_local_caches_at(&dir).expect("clear local caches");
        assert!(!svg_path.exists());
        stage_bundled_app_icon_at(&dir).expect("restage bundled icon");
        assert!(svg_path.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_desktop_icon_fallback_stages_when_system_entry_absent_only() {
        let base = scratch_dir("desktop-fallback");
        let sys_apps = base.join("usr-share-applications");
        let empty_sys = base.join("empty-usr-share-applications");
        let data_home = base.join("xdg-data-home");
        fs::create_dir_all(&sys_apps).expect("create sys apps dir");
        fs::create_dir_all(&empty_sys).expect("create empty sys dir");
        let desktop_file = format!("{APP_ID}.desktop");
        fs::write(sys_apps.join(&desktop_file), BUNDLED_DESKTOP_ENTRY).expect("write sys desktop");

        // When system-wide desktop entry exists, user-local fallback must no-op.
        assert!(!stage_user_desktop_icon_fallback_at(&data_home, &[&sys_apps]).unwrap());
        assert!(!data_home.exists());

        // When absent system-wide, icon SVG and .desktop entry are staged idempotently.
        assert!(stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys]).unwrap());
        let staged_svg = data_home.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg"));
        let staged_desktop = data_home.join(format!("applications/{desktop_file}"));
        assert_eq!(
            fs::read_to_string(&staged_svg).unwrap(),
            BUNDLED_APP_ICON_SVG
        );
        assert_eq!(
            fs::read_to_string(&staged_desktop).unwrap(),
            BUNDLED_DESKTOP_ENTRY
        );
        assert!(stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys]).unwrap());

        let _ = fs::remove_dir_all(&base);
    }
}
