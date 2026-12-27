//! Unit tests for offline `AppStream` and `.desktop` catalog loading.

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

    let (h_dirs, h_desk) = resolve_catalog_search_dirs(None, Some("   "), Some(" /home/tester "));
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
