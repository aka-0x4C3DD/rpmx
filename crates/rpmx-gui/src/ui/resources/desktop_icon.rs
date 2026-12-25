//! Runtime staging for the bundled YAPA desktop entry and `hicolor` application icon.

use std::path::{Path, PathBuf};
use std::{env, fs};

use relm4::gtk;
use relm4::gtk::gdk;
use rpmx_core::APP_ID;

use crate::model::local_cache_root;

const BUNDLED_APP_ICON_SVG: &str = include_str!("../../../../../assets/app/icon.svg");
const BUNDLED_DESKTOP_ENTRY: &str =
    include_str!("../../../../../packaging/desktop/io.github.aka_0x4C3DD.rpmx.desktop");
const RUNTIME_DESKTOP_MARKER: &str = "# Managed-By: rpmx-gui-runtime-fallback\n";

/// Stages `assets/app/icon.svg` under `cache_root/icons/hicolor/scalable/apps/{APP_ID}.svg`.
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

/// Ensures `APP_ID` is resolvable in `theme` by staging `assets/app/icon.svg` under `cache_root` when missing.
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
    let svg_dir = data_home.join("icons/hicolor/scalable/apps");
    let svg_path = svg_dir.join(format!("{APP_ID}.svg"));
    if !svg_path.is_file() {
        fs::create_dir_all(&svg_dir)?;
        fs::write(&svg_path, BUNDLED_APP_ICON_SVG)?;
    }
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
        BUNDLED_APP_ICON_SVG, BUNDLED_DESKTOP_ENTRY, RUNTIME_DESKTOP_MARKER,
        format_desktop_exec_command, stage_bundled_app_icon_at,
        stage_user_desktop_icon_fallback_at,
    };

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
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
}
