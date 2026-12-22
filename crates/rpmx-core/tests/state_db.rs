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
    assert_eq!(
        store.read_merged_history().expect("empty history"),
        Vec::new()
    );
    assert_eq!(
        store.list_tarballs(None).expect("empty tarballs"),
        Vec::new()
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
    assert_eq!(
        store.read_merged_history().expect("empty file reads empty"),
        Vec::new()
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

#[test]
fn split_state_db_records_queries_and_marks_transaction_journal_entries() {
    use rpmx_core::adapter::HistoryRecord;
    use rpmx_core::state::{JournalEntry, NewJournalEntry};

    let base = temp_dir("rpmx-state-journal");
    let store = StateStore::with_paths(base.join("user.db"), base.join("system.db"));

    // Read-only queries on empty split DB must return empty without creating files.
    assert_eq!(
        store.list_journal(None, None).expect("empty journal"),
        Vec::new()
    );
    assert!(!base.join("user.db").exists());
    assert!(!base.join("system.db").exists());

    let user_id_1 = store
        .record_journal(
            StateScope::User,
            &NewJournalEntry {
                source: "flatpak",
                op: "update",
                target: "org.example.App",
                previous_ref: Some("abc123"),
                backup_dir: None,
                metadata_json: Some("{\"branch\":\"stable\"}"),
                ts: 100,
            },
        )
        .expect("record user journal 1");
    let sys_id_1 = store
        .record_journal(
            StateScope::System,
            &NewJournalEntry {
                source: "tarball",
                op: "install",
                target: "demo-cli",
                previous_ref: Some("1.0"),
                backup_dir: Some(
                    store
                        .backup_dir_for(StateScope::System, "tarball", 1)
                        .to_string_lossy()
                        .as_ref(),
                ),
                metadata_json: Some("{\"files\":[\"/opt/rpmx/bin/demo\"]}"),
                ts: 200,
            },
        )
        .expect("record system journal 1");

    // Scope isolation: User query must not return System row.
    let user_rows: Vec<JournalEntry> = store
        .list_journal(Some(StateScope::User), None)
        .expect("user journal rows");
    assert_eq!(user_rows.len(), 1);
    assert_eq!(user_rows[0].id, user_id_1);
    assert_eq!(user_rows[0].previous_ref.as_deref(), Some("abc123"));
    assert!(!user_rows[0].rolled_back);

    let sys_latest = store
        .find_journal(StateScope::System, "tarball", None)
        .expect("find latest sys")
        .expect("sys row exists");
    assert_eq!(sys_latest.id, sys_id_1);

    // HistoryRecord carries additive source + rollback_id metadata cleanly.
    let hist: Vec<HistoryRecord> = store
        .history_from_journal(Some(StateScope::User), Some("flatpak"))
        .expect("journal history");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].source.as_deref(), Some("flatpak"));
    assert_eq!(hist[0].rollback_id.as_deref(), Some("1"));

    // Mark rolled back -> find_journal excludes rolled-back rows.
    store
        .mark_journal_rolled_back(StateScope::User, user_id_1)
        .expect("mark rolled back");
    assert!(
        store
            .find_journal(StateScope::User, "flatpak", None)
            .expect("find after rollback")
            .is_none()
    );
    let after_hist = store
        .history_from_journal(Some(StateScope::User), Some("flatpak"))
        .expect("history after rollback");
    assert_eq!(after_hist[0].rollback_id, None);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn pruning_cannot_delete_a_different_transactions_backup() {
    use rpmx_core::state::NewJournalEntry;

    let base = temp_dir("rpmx-state-backup-ownership");
    let store = StateStore::with_paths(base.join("user.db"), base.join("system.db"));
    let scope = StateScope::User;
    let other = store.backup_dir_for(scope, "tarball", 2);
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("keep"), b"retained").unwrap();
    let entry = NewJournalEntry {
        source: "tarball",
        op: "remove",
        target: "demo",
        previous_ref: None,
        backup_dir: other.to_str(),
        metadata_json: None,
        ts: 1,
    };
    assert_eq!(store.record_journal(scope, &entry).unwrap(), 1);
    assert_eq!(store.record_journal(scope, &entry).unwrap(), 2);
    assert!(store.prune_backup_dirs(scope, "tarball", 1).is_err());
    assert_eq!(fs::read(other.join("keep")).unwrap(), b"retained");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn split_state_db_prunes_old_backup_dirs_within_scope() {
    use rpmx_core::state::NewJournalEntry;

    let base = temp_dir("rpmx-state-backup-prune");
    let store = StateStore::with_paths(base.join("user.db"), base.join("system.db"));
    let b1 = store.backup_dir_for(StateScope::System, "tarball", 1);
    let b2 = store.backup_dir_for(StateScope::System, "tarball", 2);
    fs::create_dir_all(&b1).expect("b1");
    fs::create_dir_all(&b2).expect("b2");
    fs::write(b1.join("a"), b"1").expect("write b1");
    fs::write(b2.join("b"), b"2").expect("write b2");
    let _id2 = store
        .record_journal(
            StateScope::System,
            &NewJournalEntry {
                source: "tarball",
                op: "install",
                target: "demo-cli-2",
                previous_ref: None,
                backup_dir: Some(&b1.to_string_lossy()),
                metadata_json: None,
                ts: 210,
            },
        )
        .expect("j2");
    let _id3 = store
        .record_journal(
            StateScope::System,
            &NewJournalEntry {
                source: "tarball",
                op: "install",
                target: "demo-cli-3",
                previous_ref: None,
                backup_dir: Some(&b2.to_string_lossy()),
                metadata_json: None,
                ts: 220,
            },
        )
        .expect("j3");
    let pruned = store
        .prune_backup_dirs(StateScope::System, "tarball", 1)
        .expect("prune backups");
    assert!(pruned >= 1);
    assert!(!b1.exists());
    assert!(b2.exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn schema_user_version_gates_ddl_and_equivalent_paths_share_write_lock() {
    let base = temp_dir("rpmx-state-user-version");

    // 1. Fresh DB sets PRAGMA user_version = 1 on first write.
    let fresh_db = base.join("fresh/state.db");
    let fresh_sys = base.join("fresh/sys.db");
    StateStore::with_paths(fresh_db.clone(), fresh_sys)
        .record_history(StateScope::User, "tarball", 1, "init", None)
        .expect("init fresh db");
    let fresh_conn = rusqlite::Connection::open(&fresh_db).expect("open fresh db");
    let fresh_ver: i64 = fresh_conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    assert_eq!(fresh_ver, 1);
    drop(fresh_conn);

    // 2. Legacy DB (user_version = 0) with existing history row upgrades cleanly and preserves rows.
    let legacy_dir = base.join("legacy");
    fs::create_dir_all(&legacy_dir).expect("create legacy dir");
    let legacy_db = legacy_dir.join("state.db");
    let legacy_sys = legacy_dir.join("sys.db");
    {
        let conn = rusqlite::Connection::open(&legacy_db).expect("create legacy db");
        conn.execute_batch(
            "CREATE TABLE history (\
               id INTEGER PRIMARY KEY AUTOINCREMENT,\
               scope TEXT NOT NULL,\
               source TEXT NOT NULL,\
               ts INTEGER NOT NULL,\
               command TEXT NOT NULL,\
               summary TEXT\
             );\
             INSERT INTO history (scope, source, ts, command, summary) \
             VALUES ('user', 'tarball', 100, 'legacy-install', 'kept');\
             PRAGMA user_version = 0;",
        )
        .expect("seed legacy schema");
    }
    let legacy_store = StateStore::with_paths(legacy_db.clone(), legacy_sys);
    legacy_store
        .record_history(StateScope::User, "tarball", 200, "new-install", None)
        .expect("upgrade legacy db on write");
    let legacy_conn = rusqlite::Connection::open(&legacy_db).expect("reopen legacy db");
    let legacy_ver: i64 = legacy_conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read upgraded user_version");
    assert_eq!(legacy_ver, 1);
    drop(legacy_conn);
    let legacy_rows = legacy_store
        .read_merged_history()
        .expect("read legacy rows");
    assert_eq!(legacy_rows.len(), 2);
    assert!(legacy_rows.iter().any(|r| r.command == "legacy-install"));
    assert!(legacy_rows.iter().any(|r| r.command == "new-install"));

    // 3. Equivalent paths (canonical vs ./nested/..) share one in-process writer lock.
    let shared_dir = base.join("shared");
    fs::create_dir_all(shared_dir.join("nested")).expect("create shared/nested");
    let direct_db = shared_dir.join("state.db");
    let alias_db = shared_dir
        .join(".")
        .join("nested")
        .join("..")
        .join("state.db");
    let sys_db = shared_dir.join("sys.db");

    let mut handles = Vec::new();
    for worker in 0..8_u64 {
        let udb = if worker % 2 == 0 {
            direct_db.clone()
        } else {
            alias_db.clone()
        };
        let sdb = sys_db.clone();
        handles.push(thread::spawn(move || {
            let store = StateStore::with_paths(udb, sdb);
            for step in 0..10_u64 {
                let pkg = format!("pkg-{worker}-{step}");
                let manifest = InstalledTarball {
                    scope: StateScope::User,
                    source: "tarball".to_owned(),
                    name: pkg.clone(),
                    version: "1.0".to_owned(),
                    prefix: "/tmp".to_owned(),
                    sha256: None,
                    uri: None,
                    installed_at: 1_700_000_000 + worker * 100 + step,
                };
                let files = [InstalledFileEntry {
                    path: format!("/tmp/x/{pkg}"),
                    sha256: "deadbeef".to_owned(),
                }];
                store
                    .record_tarball(&manifest, &files)
                    .expect("equivalent-path concurrent write should succeed");
                let _ = store.list_tarballs(Some(StateScope::User)).expect("read");
            }
        }));
    }
    for h in handles {
        h.join().expect("worker joined");
    }
    let persisted = StateStore::with_paths(direct_db, sys_db)
        .list_tarballs(Some(StateScope::User))
        .expect("list persisted");
    assert_eq!(persisted.len(), 80);

    let _ = fs::remove_dir_all(&base);
}
