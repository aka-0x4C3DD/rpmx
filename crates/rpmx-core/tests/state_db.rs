use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rpmx_core::state::{
    InstalledFileEntry, InstalledTarball, StateScope, StateStore, lookup_passwd_home,
    resolve_state_paths_with,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn split_scope_paths_respect_overrides_xdg_and_defaults() {
    let custom = resolve_state_paths_with(
        Some("/tmp/custom-user.db"),
        Some("/tmp/custom-sys.db"),
        Some("/xdg"),
        Some("/home/alice"),
    );
    assert_eq!(custom.user_db, PathBuf::from("/tmp/custom-user.db"));
    assert_eq!(custom.system_db, PathBuf::from("/tmp/custom-sys.db"));

    let xdg = resolve_state_paths_with(None, None, Some("/xdg/data"), Some("/home/alice"));
    assert_eq!(xdg.user_db, PathBuf::from("/xdg/data/rpmx/state.db"));
    assert_eq!(xdg.system_db, PathBuf::from("/var/lib/rpmx/state.db"));

    let home = resolve_state_paths_with(None, Some(""), Some(""), Some("/home/alice"));
    assert_eq!(
        home.user_db,
        PathBuf::from("/home/alice/.local/share/rpmx/state.db")
    );
    assert_eq!(home.system_db, PathBuf::from("/var/lib/rpmx/state.db"));
}

#[test]
fn read_only_queries_do_not_create_missing_dbs_and_work_on_readonly_dir() {
    let base = temp_dir("rpmx-state-missing");
    let user_db = base.join("nested-user/state.db");
    let sys_db = base.join("nested-sys/state.db");

    let store = StateStore::with_paths(user_db.clone(), sys_db.clone());
    assert!(
        store
            .read_merged_history()
            .expect("empty history")
            .is_empty()
    );
    assert!(
        store
            .list_tarballs(None)
            .expect("empty tarballs")
            .is_empty()
    );
    assert!(!user_db.exists());
    assert!(!sys_db.exists());
    assert!(!base.join("nested-user").exists());
    assert!(!base.join("nested-sys").exists());

    store
        .record_history(
            StateScope::System,
            "tarball",
            1_700_000_010,
            "install sys-tool",
            Some("System read-only check"),
        )
        .expect("seed system db");

    #[cfg(unix)]
    {
        let sys_dir = sys_db.parent().expect("sys parent");
        fs::set_permissions(sys_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
        let merged = store
            .read_merged_history()
            .expect("read-only open succeeds without directory write perms");
        fs::set_permissions(sys_dir, fs::Permissions::from_mode(0o755)).expect("restore 0755");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].command, "install sys-tool");
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rusqlite_persists_manifests_and_merges_split_history_readonly() {
    let base = temp_dir("rpmx-state-sqlite");
    let user_db = base.join("user/state.db");
    let sys_db = base.join("system/state.db");
    let store = StateStore::with_paths(user_db, sys_db);

    let user_pkg = InstalledTarball {
        scope: StateScope::User,
        source: "tarball".to_owned(),
        name: "ripgrep".to_owned(),
        version: "14.1.1".to_owned(),
        prefix: "/home/alice/.local".to_owned(),
        sha256: Some("a".repeat(64)),
        uri: Some("https://example.org/rg's-bin.tar.gz".to_owned()),
        installed_at: 1_700_000_001,
    };
    let user_files = vec![
        InstalledFileEntry {
            path: "/home/alice/.local/bin/rg".to_owned(),
            sha256: "b".repeat(64),
        },
        InstalledFileEntry {
            path: "/home/alice/.local/share/doc/it's\nreadme.txt".to_owned(),
            sha256: "c".repeat(64),
        },
    ];
    store
        .record_tarball(&user_pkg, &user_files)
        .expect("record user tarball");
    store
        .record_history(
            StateScope::User,
            "tarball",
            1_700_000_002,
            "install ripgrep",
            Some("User tarball 'ripgrep'\tinstalled"),
        )
        .expect("record user history");

    let sys_pkg = InstalledTarball {
        scope: StateScope::System,
        source: "tarball".to_owned(),
        name: "fd".to_owned(),
        version: "10.0.0".to_owned(),
        prefix: "/usr/local".to_owned(),
        sha256: None,
        uri: None,
        installed_at: 1_700_000_003,
    };
    let sys_files = vec![InstalledFileEntry {
        path: "/usr/local/bin/fd".to_owned(),
        sha256: "d".repeat(64),
    }];
    store
        .record_tarball(&sys_pkg, &sys_files)
        .expect("record system tarball");
    store
        .record_history(
            StateScope::System,
            "tarball",
            1_700_000_004,
            "install fd",
            Some("System tarball fd"),
        )
        .expect("record system history");

    let listed_all = store.list_tarballs(None).expect("list all");
    assert_eq!(listed_all.len(), 2);

    let (found, found_files) = store
        .find_tarball(StateScope::User, "RIPGREP")
        .expect("find ripgrep case-insensitively")
        .expect("ripgrep present");
    assert_eq!(found, user_pkg);
    assert_eq!(found_files, user_files);

    let merged = store.read_merged_history().expect("merged history");
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].command, "install fd");
    assert_eq!(merged[0].summary.as_deref(), Some("System tarball fd"));
    assert_eq!(merged[1].command, "install ripgrep");
    assert_eq!(
        merged[1].summary.as_deref(),
        Some("User tarball 'ripgrep'\tinstalled")
    );
    assert_eq!(
        store
            .read_source_history("TARBALL")
            .expect("source history")
            .len(),
        2
    );

    store
        .remove_tarball(StateScope::User, "ripgrep")
        .expect("remove ripgrep manifest");
    assert!(
        store
            .find_tarball(StateScope::User, "ripgrep")
            .expect("query after remove")
            .is_none()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rejects_nul_bytes_and_preserves_quotes_and_unicode() {
    let base = temp_dir("rpmx-state-encoding");
    let store = StateStore::with_paths(base.join("u.db"), base.join("s.db"));
    let pkg = InstalledTarball {
        scope: StateScope::User,
        source: "tarball".to_owned(),
        name: "ripgrep".to_owned(),
        version: "14.1.1".to_owned(),
        prefix: "/home/alice/.local".to_owned(),
        sha256: Some("a".repeat(64)),
        uri: Some("https://example.org/rg's-pkg-🚀.tar.gz".to_owned()),
        installed_at: 1_700_000_005,
    };
    let files = vec![InstalledFileEntry {
        path: "/home/alice/.local/share/it's\tline\nbreak.txt".to_owned(),
        sha256: "b".repeat(64),
    }];
    store.record_tarball(&pkg, &files).expect("record utf8");
    let (found, found_files) = store
        .find_tarball(StateScope::User, "ripgrep")
        .expect("query")
        .expect("present");
    assert_eq!(found, pkg);
    assert_eq!(found_files, files);

    let bad = InstalledTarball {
        name: "bad\0pkg".to_owned(),
        ..pkg
    };
    assert!(store.record_tarball(&bad, &[]).is_err());
    assert!(
        store
            .record_history(StateScope::User, "tarball", 1, "bad\0cmd", None)
            .is_err()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn corrupt_or_empty_state_db_returns_clear_error_without_panic() {
    let base = temp_dir("rpmx-state-corrupt");
    let user_db = base.join("user.db");
    let sys_db = base.join("sys.db");
    let store = StateStore::with_paths(user_db.clone(), sys_db);

    fs::write(&user_db, b"").expect("write zero-byte db");
    assert!(
        store
            .read_merged_history()
            .expect("empty file reads empty")
            .is_empty()
    );

    fs::write(&user_db, b"NOT A SQLITE FILE AT ALL").expect("write garbage bytes");
    let read_err = store
        .read_merged_history()
        .expect_err("corrupt db must fail clearly on read");
    assert!(
        read_err
            .to_string()
            .to_ascii_lowercase()
            .contains("corrupt")
            || read_err
                .to_string()
                .to_ascii_lowercase()
                .contains("database"),
        "unexpected error: {read_err}"
    );
    assert!(
        store
            .record_history(StateScope::User, "tarball", 1, "cmd", None)
            .is_err()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn concurrent_writers_and_readers_respect_busy_timeout() {
    let base = temp_dir("rpmx-state-concurrent");
    let user_db = base.join("shared/state.db");
    let sys_db = base.join("shared/sys.db");

    // Seed schema once so writers contend cleanly on INSERT/SELECT.
    StateStore::with_paths(user_db.clone(), sys_db.clone())
        .record_history(StateScope::User, "tarball", 1, "seed", None)
        .expect("seed db");

    let mut handles = Vec::new();
    for tid in 0..8_u64 {
        let u = user_db.clone();
        let s = sys_db.clone();
        handles.push(thread::spawn(move || {
            let store = StateStore::with_paths(u, s);
            for step in 0..10_u64 {
                let ts = 1_700_000_000 + tid * 100 + step;
                store
                    .record_history(
                        StateScope::User,
                        "tarball",
                        ts,
                        &format!("install pkg-{tid}-{step}"),
                        None,
                    )
                    .expect("concurrent write should succeed via busy_timeout");
                let _ = store
                    .read_merged_history()
                    .expect("concurrent read should succeed via busy_timeout");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread panicked");
    }

    let final_rows = StateStore::with_paths(user_db, sys_db)
        .read_merged_history()
        .expect("final read");
    assert_eq!(final_rows.len(), 81);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn parses_pkexec_uid_home_from_passwd_and_blocks_root_home() {
    let passwd = "\
root:x:0:0:root:/root:/bin/bash\n\
bin:x:1:1:bin:/bin:/sbin/nologin\n\
alice:x:1000:1000:Alice:/home/alice:/bin/zsh\n\
broken:x:1001:1001::relative/home:/bin/sh\n";
    assert_eq!(
        lookup_passwd_home(passwd, 1000),
        Some(PathBuf::from("/home/alice"))
    );
    assert_eq!(lookup_passwd_home(passwd, 0), None);
    assert_eq!(lookup_passwd_home(passwd, 1001), None);
    assert_eq!(lookup_passwd_home(passwd, 9999), None);
}

#[test]
fn refuses_to_open_db_when_unexpected_wal_sibling_or_symlink_exists() {
    let base = temp_dir("rpmx-state-wal-guard");
    let user_db = base.join("state.db");
    let sys_db = base.join("sys.db");
    let store = StateStore::with_paths(user_db.clone(), sys_db.clone());
    store
        .record_history(StateScope::User, "tarball", 1_700_000_000, "seed", None)
        .expect("seed delete-mode db");

    // Poison sibling -wal file (defense-in-depth against untrusted WAL siblings).
    let wal_path = base.join("state.db-wal");
    fs::write(&wal_path, b"crafted-wal-bytes").expect("write poison wal");

    let read_err = store
        .list_tarballs(Some(StateScope::User))
        .expect_err("read must refuse unexpected -wal sibling");
    assert!(matches!(read_err, rpmx_core::adapter::BackendError::Io(_)));

    let write_err = store
        .record_history(StateScope::User, "tarball", 2, "later", None)
        .expect_err("write must refuse unexpected -wal sibling");
    assert!(matches!(write_err, rpmx_core::adapter::BackendError::Io(_)));

    #[cfg(unix)]
    {
        let link_db = base.join("link.db");
        std::os::unix::fs::symlink(&sys_db, &link_db).expect("symlink db");
        let link_store = StateStore::with_paths(link_db, sys_db);
        let sym_err = link_store
            .list_tarballs(Some(StateScope::User))
            .expect_err("symlink sqlite db must be rejected");
        assert!(matches!(sym_err, rpmx_core::adapter::BackendError::Io(_)));
    }

    let _ = fs::remove_dir_all(&base);
}
