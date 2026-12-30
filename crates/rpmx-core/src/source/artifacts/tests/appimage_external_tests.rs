use super::*;
use std::ffi::OsString;
use std::sync::atomic::{AtomicU64, Ordering};

static EXT_UNIT_SEQ: AtomicU64 = AtomicU64::new(1);

#[test]
fn external_appimage_dir_env_parser_and_root_helpers_enforce_guards() {
    assert_eq!(parse_external_appimage_dirs_raw(&OsString::from("")), None);
    let bad = std::env::join_paths(["/", "rel/path", "/opt/../bad"]).expect("join bad");
    assert_eq!(parse_external_appimage_dirs_raw(&bad), None);
    let mixed = std::env::join_paths(["/", "/opt/ext1", "rel", "/opt/ext2"]).expect("join");
    assert_eq!(
        parse_external_appimage_dirs_raw(&mixed),
        Some(vec![PathBuf::from("/opt/ext1"), PathBuf::from("/opt/ext2")])
    );

    let seq = EXT_UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rpmx-test-tmp")
        .join(format!("ext-unit-{}-{seq}", std::process::id()));
    let managed = dir.join("managed");
    fs::create_dir_all(&managed).expect("mkdir managed");
    let mut roots = Vec::new();
    push_non_symlink_root(&mut roots, &managed);
    push_non_symlink_root(&mut roots, &managed);
    assert_eq!(roots.len(), 1);
    assert!(is_inside_managed_dir(
        &managed.join("Foo.AppImage"),
        &managed,
        None
    ));
    assert!(!is_inside_managed_dir(
        &dir.join("other/Foo.AppImage"),
        &managed,
        fs::canonicalize(&managed).ok().as_deref()
    ));
    let entries = [InstalledFileEntry {
        path: "/tmp/Foo.AppImage".to_owned(),
        sha256: "a".to_owned(),
    }];
    assert!(format_adopt_summary("Foo", &entries, true).starts_with("Adopt external"));
    assert!(format_adopt_summary("Foo", &entries, false).starts_with("Adopted external"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_external_appimage_dirs_with_reads_provider_closure() {
    assert_eq!(
        parse_external_appimage_dirs_with(|k| {
            (k == "RPMX_EXTERNAL_APPIMAGE_DIRS").then(|| OsString::from("/opt/ext-a:/opt/ext-b"))
        }),
        Some(vec![
            PathBuf::from("/opt/ext-a"),
            PathBuf::from("/opt/ext-b")
        ])
    );
    assert_eq!(parse_external_appimage_dirs_with(|_| None), None);
}

#[test]
fn exclusion_and_scan_dir_guards_cover_all_branches() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rpmx-test-tmp")
        .join(format!("ext-excl-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let root_dir = dir.join("root");
    let managed = root_dir.join("managed");
    let outer = dir.join("outer");
    for d in [&managed, &outer] {
        fs::create_dir_all(d).expect("mkdir");
    }
    fs::write(managed.join("InManaged.AppImage"), b"\x7fELF").expect("write");
    fs::write(outer.join("Out.AppImage"), b"\x7fELF").expect("write");
    let mut excl = ExternalExclusions {
        managed_dir: managed.clone(),
        canon_managed_dir: fs::canonicalize(&managed).ok(),
        owned_paths: HashSet::from([PathBuf::from("/raw/Only.AppImage")]),
    };
    assert!(is_excluded_path(
        Path::new("/raw/Only.AppImage"),
        Path::new("/c/Other.AppImage"),
        &excl
    ));
    excl.owned_paths = HashSet::from([PathBuf::from("/canon/Only.AppImage")]);
    assert!(is_excluded_path(
        Path::new("/raw/Other.AppImage"),
        Path::new("/canon/Only.AppImage"),
        &excl
    ));
    excl.owned_paths.clear();
    assert!(is_excluded_path(
        Path::new("/raw/Other.AppImage"),
        &managed.join("X.AppImage"),
        &excl
    ));
    assert!(!is_excluded_path(
        Path::new("/raw/Other.AppImage"),
        &outer.join("X.AppImage"),
        &excl
    ));
    let mut roots = Vec::new();
    push_non_symlink_root(&mut roots, &root_dir);
    let mut by_canon = BTreeMap::new();
    scan_external_dir(&managed, &roots, &excl, &mut by_canon);
    scan_external_dir(&outer, &roots, &excl, &mut by_canon);
    assert!(by_canon.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_external_appimage_dirs_env_reads_process_env() {
    if env::var_os("RPMX_EXT_DIRS_CHILD").is_some() {
        let got = parse_external_appimage_dirs_env().expect("env var set");
        assert_eq!(
            got,
            vec![PathBuf::from("/tmp/ext-a"), PathBuf::from("/tmp/ext-b")]
        );
        return;
    }
    let exe = env::current_exe().expect("current exe");
    let out = std::process::Command::new(exe)
        .arg("--exact")
        .arg("source::appimage_external::tests::parse_external_appimage_dirs_env_reads_process_env")
        .env("RPMX_EXT_DIRS_CHILD", "1")
        .env("RPMX_EXTERNAL_APPIMAGE_DIRS", "/tmp/ext-a:/tmp/ext-b")
        .output()
        .expect("spawn child test");
    assert!(out.status.success(), "{out:?}");
}
