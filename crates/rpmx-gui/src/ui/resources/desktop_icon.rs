//! Runtime staging for the bundled YAPA desktop entry and `hicolor` application icon.

use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::{env, fs};

use relm4::gtk;
use relm4::gtk::prelude::*;
use relm4::gtk::{gdk, glib};
use rpmx_core::APP_ID;

use crate::model::local_cache_root;

const BUNDLED_APP_ICON_SVG: &str = include_str!("../../../../../assets/app/icon.svg");
const BUNDLED_DESKTOP_ENTRY: &str =
    include_str!("../../../../../packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop");
const RUNTIME_DESKTOP_MARKER: &str = "# Managed-By: rpmx-gui-runtime-fallback\n";
const HICOLOR_APP_ICON_FILE: &str = "io.github.aka_0x4C3DD.rpmx.svg";
const HICOLOR_APP_ICON_REL: &str = "hicolor/scalable/apps/io.github.aka_0x4C3DD.rpmx.svg";

/// Rejects paths that already exist as symlinks or non-directory entries.
fn reject_symlink_or_non_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked or non-directory icon path",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Returns `true` when `svg_path` is unreadable or differs from `BUNDLED_APP_ICON_SVG`.
fn should_write_hicolor_svg(svg_path: &Path) -> bool {
    let Ok(existing) = fs::read_to_string(svg_path) else {
        return true;
    };
    existing != BUNDLED_APP_ICON_SVG
}

/// Validates that `icons_root` is non-empty and contains no parent-directory traversal.
fn validate_icons_root(icons_root: &Path) -> io::Result<()> {
    if icons_root.as_os_str().is_empty()
        || icons_root
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid icons root path",
        ));
    }
    Ok(())
}

/// Ensures `icons_root/hicolor/scalable/apps` exists without symlinks and stays inside `icons_root`.
fn ensure_canonical_svg_dir(icons_root: &Path) -> io::Result<PathBuf> {
    let hicolor_dir = icons_root.join("hicolor");
    let scalable_dir = hicolor_dir.join("scalable");
    let svg_dir = scalable_dir.join("apps");
    for dir in [icons_root, &hicolor_dir, &scalable_dir, &svg_dir] {
        reject_symlink_or_non_dir(dir)?;
    }
    fs::create_dir_all(&svg_dir)?;
    let canon_root = fs::canonicalize(icons_root)?;
    let canon_svg_dir = fs::canonicalize(&svg_dir)?;
    if !canon_svg_dir.starts_with(&canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "icon directory escapes icons root",
        ));
    }
    Ok(canon_svg_dir)
}

fn refresh_existing_svg(canon_svg_dir: &Path, safe_svg_path: &Path) -> io::Result<bool> {
    let canon_svg = fs::canonicalize(safe_svg_path)?;
    if !canon_svg.starts_with(canon_svg_dir) || canon_svg.parent() != Some(canon_svg_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "icon path escapes target directory",
        ));
    }
    if !should_write_hicolor_svg(&canon_svg) {
        return Ok(false);
    }
    fs::write(&canon_svg, BUNDLED_APP_ICON_SVG)?;
    Ok(true)
}

fn create_new_svg(safe_svg_path: &Path) -> io::Result<bool> {
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(safe_svg_path)?;
    out.write_all(BUNDLED_APP_ICON_SVG.as_bytes())?;
    Ok(true)
}

fn write_canonical_svg_file(canon_svg_dir: &Path, safe_svg_path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(safe_svg_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlinked or non-regular icon file",
        )),
        Ok(_) => refresh_existing_svg(canon_svg_dir, safe_svg_path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_new_svg(safe_svg_path),
        Err(err) => Err(err),
    }
}

/// Writes `BUNDLED_APP_ICON_SVG` under `icons_root/hicolor/scalable/apps/{APP_ID}.svg` when missing or stale.
fn write_hicolor_app_svg_if_stale(icons_root: &Path) -> io::Result<bool> {
    validate_icons_root(icons_root)?;
    let canon_svg_dir = ensure_canonical_svg_dir(icons_root)?;
    let safe_svg_path = canon_svg_dir.join(HICOLOR_APP_ICON_FILE);
    if safe_svg_path.parent() != Some(canon_svg_dir.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid icon target parent",
        ));
    }
    write_canonical_svg_file(&canon_svg_dir, &safe_svg_path)
}

/// Stages or refreshes `assets/app/icon.svg` under `cache_root/icons/hicolor/scalable/apps/{APP_ID}.svg`.
fn stage_bundled_app_icon_status_at(cache_root: &Path) -> io::Result<(PathBuf, bool)> {
    let icons_root = cache_root.join("icons");
    let updated = write_hicolor_app_svg_if_stale(&icons_root)?;
    Ok((icons_root, updated))
}

/// Stages `assets/app/icon.svg` under `cache_root/icons/hicolor/scalable/apps/{APP_ID}.svg`.
#[cfg_attr(not(test), allow(dead_code))]
fn stage_bundled_app_icon_at(cache_root: &Path) -> std::io::Result<PathBuf> {
    stage_bundled_app_icon_status_at(cache_root).map(|(icons_root, _)| icons_root)
}

/// Decodes the bundled `YAPA` application `SVG` into a `gdk::Texture`.
#[must_use]
pub(crate) fn decode_bundled_app_icon_texture() -> Option<gdk::Texture> {
    let bytes = BUNDLED_APP_ICON_SVG.as_bytes();
    if let Ok(tex) = gdk::Texture::from_bytes(&glib::Bytes::from_static(bytes)) {
        return Some(tex);
    }
    let loader = gtk::gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(128, 128);
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(gdk::Texture::for_pixbuf(&pixbuf))
}

/// Builds a decorative `YAPA` brand `gtk::Image` decoding the bundled application icon.
#[must_use]
pub(crate) fn bundled_app_icon_image(pixel_size: i32) -> gtk::Image {
    let img = decode_bundled_app_icon_texture().map_or_else(
        || gtk::Image::from_icon_name(APP_ID),
        |tex| gtk::Image::from_paintable(Some(&tex)),
    );
    img.set_pixel_size(pixel_size);
    img.set_valign(gtk::Align::Center);
    img.set_accessible_role(gtk::AccessibleRole::Presentation);
    img
}

fn has_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

fn sync_theme_search_path(
    theme: &gtk::IconTheme,
    icons_root: &Path,
    already_registered: bool,
    updated: bool,
) {
    if !already_registered {
        theme.add_search_path(icons_root);
    } else if updated || !theme.has_icon(APP_ID) {
        let paths = theme.search_path();
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        theme.set_search_path(&refs);
    }
}

/// Ensures `APP_ID` is resolvable in `theme` by staging or refreshing `assets/app/icon.svg` under `cache_root`.
pub(crate) fn ensure_bundled_app_icon_at(theme: &gtk::IconTheme, cache_root: &Path) {
    let icons_root = cache_root.join("icons");
    let cached_svg = icons_root.join(HICOLOR_APP_ICON_REL);
    let already_registered = theme.search_path().iter().any(|p| p == &icons_root);
    if theme.has_icon(APP_ID) && !already_registered && !has_non_symlink_file(&cached_svg) {
        return;
    }
    let Ok((_, updated)) = stage_bundled_app_icon_status_at(cache_root) else {
        return;
    };
    sync_theme_search_path(theme, &icons_root, already_registered, updated);
}

/// Registers the bundled YAPA icon with the active display's default `gtk::IconTheme`.
pub(crate) fn ensure_bundled_app_icon(display: &gdk::Display) {
    let theme = gtk::IconTheme::for_display(display);
    ensure_bundled_app_icon_at(&theme, &local_cache_root());
}

fn escape_desktop_exec_char(escaped: &mut String, character: char) {
    match character {
        '\\' => escaped.push_str("\\\\\\\\"),
        '"' | '`' | '$' => {
            escaped.push_str("\\\\");
            escaped.push(character);
        }
        '%' => escaped.push_str("%%"),
        _ => escaped.push(character),
    }
}

fn format_desktop_exec_command(executable_path: &Path) -> Option<String> {
    if !executable_path.is_absolute() {
        return None;
    }
    let raw_path = executable_path.to_str()?;
    if raw_path.is_empty() || raw_path.chars().any(char::is_control) {
        return None;
    }
    let mut escaped = String::with_capacity(raw_path.len() + 8);
    for character in raw_path.chars() {
        escape_desktop_exec_char(&mut escaped, character);
    }
    Some(format!("\"{escaped}\" %U"))
}

fn render_runtime_desktop_entry(executable_path: Option<&Path>) -> String {
    let Some(exec_command) = executable_path.and_then(format_desktop_exec_command) else {
        return BUNDLED_DESKTOP_ENTRY.to_owned();
    };
    let rendered = BUNDLED_DESKTOP_ENTRY.replacen(
        "\nExec=rpmx-gui %U\n",
        &format!("\nExec={exec_command}\n"),
        1,
    );
    format!("{RUNTIME_DESKTOP_MARKER}{rendered}")
}

fn should_write_user_desktop_entry(desktop_path: &Path, desired_entry: &str) -> bool {
    let Ok(existing_entry) = fs::read_to_string(desktop_path) else {
        return !desktop_path.exists();
    };
    if existing_entry == desired_entry {
        return false;
    }
    if existing_entry.starts_with(RUNTIME_DESKTOP_MARKER)
        && !desired_entry.starts_with(RUNTIME_DESKTOP_MARKER)
    {
        return false;
    }
    existing_entry == BUNDLED_DESKTOP_ENTRY || existing_entry.starts_with(RUNTIME_DESKTOP_MARKER)
}

/// Installs a user-local `.desktop` entry and `hicolor` icon under `data_home` when absent system-wide.
pub(crate) fn stage_user_desktop_icon_fallback_at(
    data_home: &Path,
    system_desktop_roots: &[&Path],
    executable_path: Option<&Path>,
) -> std::io::Result<bool> {
    let desktop_name = format!("{APP_ID}.desktop");
    if system_desktop_roots
        .iter()
        .any(|root_dir| root_dir.join(&desktop_name).is_file())
    {
        return Ok(false);
    }
    let icons_root = data_home.join("icons");
    write_hicolor_app_svg_if_stale(&icons_root)?;
    let apps_dir = data_home.join("applications");
    let desktop_path = apps_dir.join(&desktop_name);
    let desired_entry = render_runtime_desktop_entry(executable_path);
    if should_write_user_desktop_entry(&desktop_path, &desired_entry) {
        fs::create_dir_all(&apps_dir)?;
        fs::write(&desktop_path, desired_entry)?;
    }
    Ok(true)
}

fn is_mock_desktop_env() -> bool {
    env::var_os("RPMX_MOCK_APPSTREAM_DIR").is_some_and(|env_val| !env_val.is_empty())
        || env::var_os("MOCK_BACKEND").is_some_and(|env_val| !env_val.is_empty())
}

/// Resolves `XDG_DATA_HOME` (or `$HOME/.local/share`) and installs desktop/icon fallback when unpackaged.
pub(crate) fn ensure_runtime_desktop_icon_fallback() {
    if Path::new("/.flatpak-info").exists() || is_mock_desktop_env() {
        return;
    }
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|env_val| !env_val.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|env_val| !env_val.is_empty())
                .map(|home_dir| PathBuf::from(home_dir).join(".local/share"))
        });
    let Some(data_home) = data_home else {
        return;
    };
    let executable_path = fs::read_link("/proc/self/exe")
        .ok()
        .filter(|candidate_path| candidate_path.is_file());
    let _ = stage_user_desktop_icon_fallback_at(
        &data_home,
        &[
            Path::new("/usr/share/applications"),
            Path::new("/usr/local/share/applications"),
            Path::new("/app/share/applications"),
        ],
        executable_path.as_deref(),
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
        BUNDLED_APP_ICON_SVG, BUNDLED_DESKTOP_ENTRY, HICOLOR_APP_ICON_FILE, HICOLOR_APP_ICON_REL,
        RUNTIME_DESKTOP_MARKER, format_desktop_exec_command, stage_bundled_app_icon_at,
        stage_bundled_app_icon_status_at, stage_user_desktop_icon_fallback_at,
        write_hicolor_app_svg_if_stale,
    };

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .join("target/rpmx-test-tmp")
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

        clear_local_caches_at(&dir).expect("clear local caches");
        assert!(!svg_path.exists());
        stage_bundled_app_icon_at(&dir).expect("restage bundled icon");
        assert!(svg_path.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_desktop_icon_fallback_stages_resolved_exec_and_refreshes_stale_entry() {
        let base = scratch_dir("desktop-fallback");
        let sys_apps = base.join("usr-share-applications");
        let empty_sys = base.join("empty-usr-share-applications");
        let data_home = base.join("xdg-data-home");
        fs::create_dir_all(&sys_apps).expect("create sys apps dir");
        fs::create_dir_all(&empty_sys).expect("create empty sys dir");
        let desktop_file = format!("{APP_ID}.desktop");
        fs::write(sys_apps.join(&desktop_file), BUNDLED_DESKTOP_ENTRY).expect("write sys desktop");

        assert!(!stage_user_desktop_icon_fallback_at(&data_home, &[&sys_apps], None).unwrap());
        assert!(!data_home.exists());

        let exe_a = base.join("portable v1/rpmx-gui");
        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], Some(&exe_a)).unwrap()
        );
        let staged_desktop = data_home.join(format!("applications/{desktop_file}"));
        let staged_text = fs::read_to_string(&staged_desktop).unwrap();
        assert!(staged_text.starts_with(RUNTIME_DESKTOP_MARKER));
        assert!(staged_text.contains(&format!("\nExec=\"{}\" %U\n", exe_a.display())));
        assert!(!staged_text.contains("Exec=rpmx-gui %U"));

        fs::write(&staged_desktop, BUNDLED_DESKTOP_ENTRY).unwrap();
        let exe_b = base.join("portable v2/rpmx-gui");
        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], Some(&exe_b)).unwrap()
        );
        assert!(
            fs::read_to_string(&staged_desktop)
                .unwrap()
                .contains(&format!("\nExec=\"{}\" %U\n", exe_b.display()))
        );
        assert!(stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], None).unwrap());
        assert!(
            fs::read_to_string(&staged_desktop)
                .unwrap()
                .contains(&format!("\nExec=\"{}\" %U\n", exe_b.display()))
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn desktop_exec_fallback_preserves_custom_entry_escapes_and_validates() {
        let base = scratch_dir("desktop-escape");
        let empty_sys = base.join("empty-sys");
        let data_home = base.join("xdg-data-home");
        fs::create_dir_all(&empty_sys).expect("create empty sys");

        assert_eq!(format_desktop_exec_command(Path::new("rpmx-gui")), None);
        assert_eq!(
            format_desktop_exec_command(Path::new("/tmp/bad\npath/rpmx-gui")),
            None
        );
        assert_eq!(
            format_desktop_exec_command(Path::new("/opt/100% $app/quote\"`\\bin/rpmx-gui"))
                .as_deref(),
            Some("\"/opt/100%% \\\\$app/quote\\\\\"\\\\`\\\\\\\\bin/rpmx-gui\" %U")
        );

        let exe = base.join("portable (dev)/rpmx-gui");
        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], Some(&exe)).unwrap()
        );
        let desktop_path = data_home.join(format!("applications/{APP_ID}.desktop"));
        if Path::new("/usr/bin/desktop-file-validate").is_file() {
            let status = std::process::Command::new("/usr/bin/desktop-file-validate")
                .arg(&desktop_path)
                .status()
                .expect("run desktop-file-validate");
            assert!(status.success());
        }

        let custom = "[Desktop Entry]\nType=Application\nName=Custom\nExec=/custom/bin\n";
        fs::write(&desktop_path, custom).unwrap();
        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], Some(&exe)).unwrap()
        );
        assert_eq!(fs::read_to_string(&desktop_path).unwrap(), custom);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn stage_bundled_app_icon_refreshes_stale_svg_and_is_idempotent() {
        let dir = scratch_dir("stale-icon");
        let svg_path = dir.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg"));
        fs::create_dir_all(svg_path.parent().expect("parent")).expect("create icon dir");
        fs::write(
            &svg_path,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"/>",
        )
        .expect("write stale svg");

        let (icons_root, updated) =
            stage_bundled_app_icon_status_at(&dir).expect("refresh stale bundled icon");
        assert!(updated);
        assert_eq!(icons_root, dir.join("icons"));
        assert_eq!(fs::read_to_string(&svg_path).unwrap(), BUNDLED_APP_ICON_SVG);

        let (_, second_updated) =
            stage_bundled_app_icon_status_at(&dir).expect("idempotent restage");
        assert!(!second_updated);
        assert_eq!(fs::read_to_string(&svg_path).unwrap(), BUNDLED_APP_ICON_SVG);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_desktop_icon_fallback_refreshes_stale_svg_and_preserves_matching() {
        let base = scratch_dir("stale-fallback-svg");
        let empty_sys = base.join("empty-sys");
        let data_home = base.join("xdg-data-home");
        fs::create_dir_all(&empty_sys).expect("create empty sys");

        let svg_path = data_home.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg"));
        fs::create_dir_all(svg_path.parent().expect("parent")).expect("create fallback svg dir");
        fs::write(&svg_path, "<svg>stale</svg>").expect("write stale fallback svg");

        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], None)
                .expect("refresh fallback svg")
        );
        assert_eq!(fs::read_to_string(&svg_path).unwrap(), BUNDLED_APP_ICON_SVG);

        assert!(
            stage_user_desktop_icon_fallback_at(&data_home, &[&empty_sys], None)
                .expect("idempotent fallback svg")
        );
        assert_eq!(fs::read_to_string(&svg_path).unwrap(), BUNDLED_APP_ICON_SVG);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bundled_app_icon_svg_is_clean_static_minimalist_vector() {
        let lower = BUNDLED_APP_ICON_SVG.to_ascii_lowercase();
        assert!(BUNDLED_APP_ICON_SVG.contains("viewBox=\"0 0 128 128\""));
        for forbidden in [
            "<style",
            "@keyframes",
            "<animate",
            "<filter",
            "<lineargradient",
            "<radialgradient",
        ] {
            assert!(
                !lower.contains(forbidden),
                "bundled icon.svg must omit {forbidden}"
            );
        }
    }

    #[test]
    fn write_hicolor_app_svg_rejects_parent_dir_and_symlinks() {
        assert_eq!(HICOLOR_APP_ICON_FILE, format!("{APP_ID}.svg"));
        assert_eq!(
            HICOLOR_APP_ICON_REL,
            format!("hicolor/scalable/apps/{APP_ID}.svg")
        );
        assert!(write_hicolor_app_svg_if_stale(Path::new("")).is_err());
        assert!(write_hicolor_app_svg_if_stale(Path::new("../escape/icons")).is_err());

        #[cfg(unix)]
        {
            let base = scratch_dir("symlink-guard");
            let icons_root = base.join("icons");
            let apps_dir = icons_root.join("hicolor/scalable/apps");
            fs::create_dir_all(&apps_dir).expect("create apps dir");

            let outside = base.join("outside.svg");
            fs::write(&outside, "sentinel").expect("write outside sentinel");
            let link_svg = apps_dir.join(format!("{APP_ID}.svg"));
            std::os::unix::fs::symlink(&outside, &link_svg).expect("create symlink svg");

            assert!(write_hicolor_app_svg_if_stale(&icons_root).is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "sentinel");

            let dir_link_base = base.join("dir-link");
            let dir_icons = dir_link_base.join("icons");
            fs::create_dir_all(&dir_icons).expect("create dir_icons");
            let real_dir = base.join("real-hicolor");
            fs::create_dir_all(&real_dir).expect("create real_dir");
            std::os::unix::fs::symlink(&real_dir, dir_icons.join("hicolor"))
                .expect("create dir symlink");
            assert!(write_hicolor_app_svg_if_stale(&dir_icons).is_err());

            let _ = fs::remove_dir_all(&base);
        }
    }
}
