use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rpmx_core::adapter::{BackendError, CommandOutput, CommandRequest, CommandRunner};
use rpmx_core::state::{
    InstalledFileEntry, InstalledTarball, StateScope, StateStore, resolve_state_paths_with,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn to_hex(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        let _ = write!(out, "{b:02X}");
    }
    out
}

#[derive(Default)]
struct RecordingRunner {
    calls: RefCell<Vec<CommandRequest>>,
}

impl CommandRunner for RecordingRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.calls.borrow_mut().push(req.clone());
        Ok(CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

#[derive(Default)]
struct MockSqliteDb {
    packages: Vec<InstalledTarball>,
    files: Vec<(StateScope, String, InstalledFileEntry)>,
    history: Vec<(u64, u64, StateScope, String, String, Option<String>)>,
}

#[derive(Default)]
struct MockSqliteRunner {
    dbs: RefCell<HashMap<PathBuf, MockSqliteDb>>,
    calls: RefCell<Vec<CommandRequest>>,
}

impl MockSqliteRunner {
    fn parse_quoted(token: &str) -> String {
        let t = token.trim();
        t.strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map_or_else(|| t.to_owned(), |inner| inner.replace("''", "'"))
    }

    fn split_sql_args(args_str: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_str = false;
        let mut chars = args_str.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                cur.push(c);
                if in_str && chars.peek() == Some(&'\'') {
                    cur.push(chars.next().expect("peeked quote"));
                } else {
                    in_str = !in_str;
                }
            } else if c == ',' && !in_str {
                out.push(cur.trim().to_owned());
                cur.clear();
            } else {
                cur.push(c);
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur.trim().to_owned());
        }
        out
    }

    fn handle_write(&self, db_path: &PathBuf, sql: &str) {
        fs::write(db_path, b"mock-sqlite").expect("touch mock db");
        let mut guard = self.dbs.borrow_mut();
        let db = guard.entry(db_path.clone()).or_default();

        for stmt in sql.split(';') {
            let s = stmt.trim();
            if let Some(rest) = s.strip_prefix("INSERT OR REPLACE INTO packages ") {
                if let Some((_, vals_raw)) = rest.split_once("VALUES (") {
                    let vals = Self::split_sql_args(vals_raw.trim_end_matches(')'));
                    let scope = if Self::parse_quoted(&vals[0]) == "system" {
                        StateScope::System
                    } else {
                        StateScope::User
                    };
                    let pkg = InstalledTarball {
                        scope,
                        source: Self::parse_quoted(&vals[1]),
                        name: Self::parse_quoted(&vals[2]),
                        version: Self::parse_quoted(&vals[3]),
                        prefix: Self::parse_quoted(&vals[4]),
                        sha256: (vals[5].trim() != "NULL").then(|| Self::parse_quoted(&vals[5])),
                        uri: (vals[6].trim() != "NULL").then(|| Self::parse_quoted(&vals[6])),
                        installed_at: vals[7].trim().parse().unwrap_or(0),
                    };
                    db.packages
                        .retain(|p| !(p.scope == pkg.scope && p.name == pkg.name));
                    db.packages.push(pkg);
                }
            } else if let Some(rest) = s.strip_prefix("INSERT INTO package_files ") {
                if let Some((_, vals_raw)) = rest.split_once("VALUES (") {
                    let vals = Self::split_sql_args(vals_raw.trim_end_matches(')'));
                    let scope = if Self::parse_quoted(&vals[0]) == "system" {
                        StateScope::System
                    } else {
                        StateScope::User
                    };
                    db.files.push((
                        scope,
                        Self::parse_quoted(&vals[2]),
                        InstalledFileEntry {
                            path: Self::parse_quoted(&vals[3]),
                            sha256: Self::parse_quoted(&vals[4]),
                        },
                    ));
                }
            } else if let Some(rest) = s.strip_prefix("INSERT INTO history ") {
                if let Some((_, vals_raw)) = rest.split_once("VALUES (") {
                    let vals = Self::split_sql_args(vals_raw.trim_end_matches(')'));
                    let scope = if Self::parse_quoted(&vals[0]) == "system" {
                        StateScope::System
                    } else {
                        StateScope::User
                    };
                    let id = (db.history.len() + 1) as u64;
                    let ts = vals[2].trim().parse().unwrap_or(0);
                    db.history.push((
                        id,
                        ts,
                        scope,
                        Self::parse_quoted(&vals[1]),
                        Self::parse_quoted(&vals[3]),
                        (vals[4].trim() != "NULL").then(|| Self::parse_quoted(&vals[4])),
                    ));
                }
            } else if s.starts_with("DELETE FROM package_files ") {
                db.files.clear();
            } else if s.starts_with("DELETE FROM packages ") {
                db.packages.clear();
            }
        }
    }

    fn handle_read(&self, db_path: &PathBuf, sql: &str) -> String {
        let guard = self.dbs.borrow();
        let Some(db) = guard.get(db_path) else {
            return String::new();
        };
        let mut out = String::new();
        if sql.contains("FROM packages ") {
            for p in &db.packages {
                let sha = p.sha256.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                let uri = p.uri.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                let _ = writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{sha}\t{uri}\t{}",
                    to_hex(&p.source),
                    to_hex(&p.name),
                    to_hex(&p.version),
                    to_hex(&p.prefix),
                    p.installed_at
                );
            }
        } else if sql.contains("FROM package_files ") {
            for (_, _, f) in &db.files {
                let _ = writeln!(out, "{}\t{}", to_hex(&f.path), to_hex(&f.sha256));
            }
        } else if sql.contains("FROM history ") {
            for (id, ts, _, src, cmd, sum) in &db.history {
                let sum_hex = sum.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                let _ = writeln!(
                    out,
                    "{id}\t{ts}\t{}\t{}\t{sum_hex}",
                    to_hex(src),
                    to_hex(cmd)
                );
            }
        }
        out
    }
}

impl CommandRunner for MockSqliteRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        assert_eq!(req.program, "sqlite3");
        assert!(!req.elevate);
        self.calls.borrow_mut().push(req.clone());
        let is_ro = req.args.iter().any(|a| a == "-readonly");
        let sql = req.args.last().expect("sql arg");
        let db_path = PathBuf::from(&req.args[req.args.len() - 2]);
        let stdout = if is_ro {
            self.handle_read(&db_path, sql)
        } else {
            self.handle_write(&db_path, sql);
            String::new()
        };
        Ok(CommandOutput {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        })
    }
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
fn read_only_queries_do_not_create_missing_dbs_or_invoke_sqlite() {
    let base = temp_dir("rpmx-state-missing");
    let user_db = base.join("nested-user/state.db");
    let sys_db = base.join("nested-sys/state.db");

    let runner = RecordingRunner::default();
    let store = StateStore::with_paths(user_db.clone(), sys_db.clone(), &runner);

    let history = store.read_merged_history().expect("empty history");
    let tarballs = store
        .list_tarballs(None)
        .expect("empty tarball list across missing DBs");

    assert!(history.is_empty());
    assert!(tarballs.is_empty());
    assert!(runner.calls.borrow().is_empty());
    assert!(!user_db.exists());
    assert!(!sys_db.exists());
    assert!(!base.join("nested-user").exists());
    assert!(!base.join("nested-sys").exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sqlite3_contract_persists_manifests_and_merges_split_history_readonly() {
    let base = temp_dir("rpmx-state-sqlite");
    let user_db = base.join("user/state.db");
    let sys_db = base.join("system/state.db");

    let runner = MockSqliteRunner::default();
    let store = StateStore::with_paths(user_db.clone(), sys_db.clone(), &runner);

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
            path: "/home/alice/.local/share/doc/it's readme.txt".to_owned(),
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
        .find_tarball(StateScope::User, "ripgrep")
        .expect("find ripgrep")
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

    store
        .remove_tarball(StateScope::User, "ripgrep")
        .expect("remove ripgrep manifest");
    assert!(
        store
            .find_tarball(StateScope::User, "ripgrep")
            .expect("query after remove")
            .is_none()
    );

    let bad = InstalledTarball {
        name: "bad\0pkg".to_owned(),
        ..user_pkg
    };
    assert!(store.record_tarball(&bad, &[]).is_err());

    let _ = fs::remove_dir_all(&base);
}
