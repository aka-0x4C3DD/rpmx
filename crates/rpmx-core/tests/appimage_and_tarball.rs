#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::cell::RefCell;
#[cfg(feature = "provider-tarball")]
use std::collections::HashMap;
#[cfg(feature = "provider-appimage")]
use std::collections::VecDeque;
#[cfg(feature = "provider-tarball")]
use std::fmt::Write as _;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::fs;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::path::{Path, PathBuf};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::process::Command;
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, ListFilter, MutatingOp,
    SystemRunner,
};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::source::SourceProvider;
#[cfg(feature = "provider-appimage")]
use rpmx_core::source::{AppImagePaths, AppImageProvider};
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::{TarballPaths, TarballProvider};
#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use rpmx_core::state::{StatePaths, StateScope};

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
fn temp_dir(prefix: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[cfg(feature = "provider-appimage")]
struct StubRunner {
    responses: RefCell<VecDeque<CommandOutput>>,
    calls: RefCell<Vec<CommandRequest>>,
}

#[cfg(feature = "provider-appimage")]
impl StubRunner {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            responses: RefCell::new(VecDeque::from(responses)),
            calls: RefCell::new(Vec::new()),
        }
    }
}

#[cfg(feature = "provider-appimage")]
impl CommandRunner for StubRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.calls.borrow_mut().push(req.clone());
        Ok(self
            .responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_installs_lists_generates_desktop_updates_and_removes() {
    let base = temp_dir("rpmx-appimage-test");
    let src_file = base.join("MyTool-1.0.AppImage");
    fs::write(&src_file, "#!/bin/sh\necho mytool-ok\n").expect("write mock appimage");

    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user-state.db"),
            system_db: base.join("sys-state.db"),
        },
    };

    let runner = StubRunner::new(vec![CommandOutput {
        exit_code: 0,
        stdout: "Updated".to_owned(),
        stderr: String::new(),
    }]);

    let no_updater = AppImageProvider::with_paths(paths.clone(), false, &runner);
    assert_eq!(no_updater.id(), "appimage");
    assert!(!no_updater.requires_elevation_for(&MutatingOp::Install {
        target: src_file.to_string_lossy().into_owned(),
    }));

    assert!(
        no_updater
            .plan(&MutatingOp::Install {
                target: base.join("Missing.AppImage").to_string_lossy().into_owned(),
            })
            .is_err()
    );

    let install_op = MutatingOp::Install {
        target: src_file.to_string_lossy().into_owned(),
    };
    let plan = no_updater.plan(&install_op).expect("plan appimage");
    assert!(!plan.staged);
    let _ = no_updater
        .apply(&install_op)
        .expect("apply appimage install");

    let installed_bin = paths.appimages_dir.join("MyTool-1.0.AppImage");
    let desktop_file = paths
        .applications_dir
        .join("rpmx-appimage-MyTool-1.0.desktop");
    assert!(installed_bin.is_file());
    assert!(desktop_file.is_file());
    #[cfg(unix)]
    {
        let mode = fs::metadata(&installed_bin)
            .expect("meta")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "installed AppImage should be executable");
    }
    let desktop_body = fs::read_to_string(&desktop_file).expect("read desktop");
    assert!(desktop_body.contains("Exec="));
    assert!(desktop_body.contains("X-Rpmx-Source=appimage"));

    let listed = no_updater
        .list(ListFilter::Installed)
        .expect("list appimages");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "MyTool-1.0");
    assert_eq!(listed[0].source, "appimage");

    assert_eq!(no_updater.search("mytool").expect("search").len(), 1);
    let details = no_updater.info("MyTool-1.0").expect("info");
    assert!(details.installed);

    assert!(
        no_updater
            .plan(&MutatingOp::Update {
                pkg: Some("MyTool-1.0".to_owned()),
            })
            .is_err()
    );

    let with_updater = AppImageProvider::with_paths(paths.clone(), true, &runner);
    let _ = with_updater
        .apply(&MutatingOp::Update {
            pkg: Some("MyTool-1.0".to_owned()),
        })
        .expect("update via AppImageUpdate");
    assert!(
        runner
            .calls
            .borrow()
            .iter()
            .any(|c| c.program == "AppImageUpdate")
    );

    let _ = no_updater
        .apply(&MutatingOp::Remove {
            pkg: "MyTool-1.0".to_owned(),
        })
        .expect("remove appimage");
    assert!(!installed_bin.exists());
    assert!(!desktop_file.exists());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
fn build_tar_gz(src_dir: &Path, archive_path: &Path) -> String {
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(archive_path)
        .args(["-C"])
        .arg(src_dir)
        .arg(".")
        .status()
        .expect("run tar");
    assert!(status.success());

    let out = Command::new("sha256sum")
        .arg(archive_path)
        .output()
        .expect("run sha256sum");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("sha256")
        .to_owned()
}

#[cfg(feature = "provider-tarball")]
fn to_hex(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.as_bytes() {
        let _ = write!(out, "{b:02X}");
    }
    out
}

#[cfg(feature = "provider-tarball")]
#[derive(Default)]
struct MockTarDb {
    pkg: Option<(InstalledTarball, Vec<InstalledFileEntry>)>,
    history: Vec<(u64, u64, String, String, Option<String>)>,
}

#[cfg(feature = "provider-tarball")]
#[derive(Default)]
struct HybridTarSqliteRunner {
    system: SystemRunner,
    dbs: RefCell<HashMap<PathBuf, MockTarDb>>,
}

#[cfg(feature = "provider-tarball")]
impl HybridTarSqliteRunner {
    fn unquote(raw: &str) -> String {
        raw.trim()
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map_or_else(|| raw.trim().to_owned(), |s| s.replace("''", "'"))
    }

    fn split_args(raw: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_str = false;
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                cur.push(c);
                if in_str && chars.peek() == Some(&'\'') {
                    cur.push(chars.next().expect("quote"));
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

    fn exec_sqlite(&self, req: &CommandRequest) -> CommandOutput {
        let is_ro = req.args.iter().any(|a| a == "-readonly");
        let sql = req.args.last().expect("sql");
        let db_path = PathBuf::from(&req.args[req.args.len() - 2]);
        let mut stdout = String::new();
        if is_ro {
            let guard = self.dbs.borrow();
            if let Some(db) = guard.get(&db_path) {
                if sql.contains("FROM packages ") {
                    if let Some((p, _)) = &db.pkg {
                        let sha = p.sha256.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                        let uri = p.uri.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                        let _ = writeln!(
                            stdout,
                            "{}\t{}\t{}\t{}\t{sha}\t{uri}\t{}",
                            to_hex(&p.source),
                            to_hex(&p.name),
                            to_hex(&p.version),
                            to_hex(&p.prefix),
                            p.installed_at
                        );
                    }
                } else if sql.contains("FROM package_files ") {
                    if let Some((_, files)) = &db.pkg {
                        for f in files {
                            let _ = writeln!(stdout, "{}\t{}", to_hex(&f.path), to_hex(&f.sha256));
                        }
                    }
                } else if sql.contains("FROM history ") {
                    for (id, ts, src, cmd, sum) in &db.history {
                        let sum_h = sum.as_deref().map_or_else(|| "-".to_owned(), to_hex);
                        let _ = writeln!(
                            stdout,
                            "{id}\t{ts}\t{}\t{}\t{sum_h}",
                            to_hex(src),
                            to_hex(cmd)
                        );
                    }
                }
            }
        } else {
            fs::write(&db_path, b"mock").expect("touch db");
            let mut guard = self.dbs.borrow_mut();
            let db = guard.entry(db_path).or_default();
            for stmt in sql.split(';') {
                let s = stmt.trim();
                if let Some(rest) = s.strip_prefix("INSERT OR REPLACE INTO packages ") {
                    if let Some((_, vr)) = rest.split_once("VALUES (") {
                        let v = Self::split_args(vr.trim_end_matches(')'));
                        let scope = if Self::unquote(&v[0]) == "system" {
                            StateScope::System
                        } else {
                            StateScope::User
                        };
                        let pkg = InstalledTarball {
                            scope,
                            source: Self::unquote(&v[1]),
                            name: Self::unquote(&v[2]),
                            version: Self::unquote(&v[3]),
                            prefix: Self::unquote(&v[4]),
                            sha256: (v[5] != "NULL").then(|| Self::unquote(&v[5])),
                            uri: (v[6] != "NULL").then(|| Self::unquote(&v[6])),
                            installed_at: v[7].parse().unwrap_or(0),
                        };
                        db.pkg = Some((pkg, Vec::new()));
                    }
                } else if let Some(rest) = s.strip_prefix("INSERT INTO package_files ") {
                    if let Some((_, vr)) = rest.split_once("VALUES (") {
                        let v = Self::split_args(vr.trim_end_matches(')'));
                        if let Some((_, ref mut files)) = db.pkg {
                            files.push(InstalledFileEntry {
                                path: Self::unquote(&v[3]),
                                sha256: Self::unquote(&v[4]),
                            });
                        }
                    }
                } else if let Some(rest) = s.strip_prefix("INSERT INTO history ") {
                    if let Some((_, vr)) = rest.split_once("VALUES (") {
                        let v = Self::split_args(vr.trim_end_matches(')'));
                        let id = (db.history.len() + 1) as u64;
                        db.history.push((
                            id,
                            v[2].parse().unwrap_or(0),
                            Self::unquote(&v[1]),
                            Self::unquote(&v[3]),
                            (v[4] != "NULL").then(|| Self::unquote(&v[4])),
                        ));
                    }
                } else if s.starts_with("DELETE FROM packages ") {
                    db.pkg = None;
                }
            }
        }
        CommandOutput {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        }
    }
}

#[cfg(feature = "provider-tarball")]
impl CommandRunner for HybridTarSqliteRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        if req.program == "sqlite3" {
            return Ok(self.exec_sqlite(req));
        }
        self.system.run(req)
    }
}

#[cfg(feature = "provider-tarball")]
use rpmx_core::state::{InstalledFileEntry, InstalledTarball};

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_verifies_sha256_installs_fhs_records_sqlite_and_cleans_on_remove() {
    let base = temp_dir("rpmx-tar-fhs");
    let src_root = base.join("stage/mycli-2.0");
    fs::create_dir_all(src_root.join("bin")).expect("mkdir bin");
    fs::create_dir_all(src_root.join("share/man/man1")).expect("mkdir man1");

    let bin_src = src_root.join("bin/mycli");
    fs::write(&bin_src, "#!/bin/sh\necho mycli-2.0\n").expect("write bin");
    #[cfg(unix)]
    fs::set_permissions(&bin_src, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    fs::write(src_root.join("share/man/man1/mycli.1"), "manual\n").expect("write man");

    let archive = base.join("mycli-2.0.tar.gz");
    let real_sha = build_tar_gz(&base.join("stage"), &archive);

    let prefix = base.join("prefix");
    fs::create_dir_all(prefix.join("bin")).expect("create prefix bin");
    fs::write(prefix.join("bin/keep-me"), "untouched\n").expect("write keep-me");

    let paths = TarballPaths {
        prefix: prefix.clone(),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = HybridTarSqliteRunner::default();

    let bad_provider = TarballProvider::with_paths(
        StateScope::User,
        paths.clone(),
        Some("0".repeat(64)),
        &runner,
    );
    assert!(
        bad_provider
            .plan(&MutatingOp::Install {
                target: archive.to_string_lossy().into_owned(),
            })
            .is_err(),
        "wrong checksum must reject tarball before install"
    );

    let provider =
        TarballProvider::with_paths(StateScope::User, paths, Some(real_sha.clone()), &runner);
    let op = MutatingOp::Install {
        target: archive.to_string_lossy().into_owned(),
    };
    let plan = provider.plan(&op).expect("plan valid tarball");
    assert!(!plan.staged);
    let _ = provider.apply(&op).expect("apply valid tarball");

    let installed_bin = prefix.join("bin/mycli");
    let installed_man = prefix.join("share/man/man1/mycli.1");
    assert!(installed_bin.is_file());
    assert!(installed_man.is_file());

    let listed = provider.list(ListFilter::Installed).expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "mycli-2.0");
    assert_eq!(listed[0].source, "tarball");

    let info = provider.info("mycli-2.0").expect("info");
    assert!(info.installed);
    assert!(info.description.unwrap_or_default().contains("2 file(s)"));

    let hist = provider.history().expect("history");
    assert!(!hist.is_empty());

    let _ = provider
        .apply(&MutatingOp::Remove {
            pkg: "mycli-2.0".to_owned(),
        })
        .expect("remove tarball");

    assert!(!installed_bin.exists());
    assert!(!installed_man.exists());
    assert!(!prefix.join("share/man/man1").exists());
    assert!(prefix.join("bin/keep-me").is_file());
    assert!(
        provider
            .list(ListFilter::Installed)
            .expect("empty")
            .is_empty()
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
struct EvilTarRunner;

#[cfg(feature = "provider-tarball")]
impl CommandRunner for EvilTarRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        assert_eq!(req.program, "tar");
        assert!(req.args.iter().any(|a| a == "-tf"));
        Ok(CommandOutput {
            exit_code: 0,
            stdout: "pkg/../../etc/cron.d/pwn\n".to_owned(),
            stderr: String::new(),
        })
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_installs_single_binary_and_rejects_source_and_traversal() {
    let base = temp_dir("rpmx-tar-rules");
    let runner = HybridTarSqliteRunner::default();
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);

    // 1. Single executable archive + docs -> installs into <prefix>/bin/solo
    let single_stage = base.join("single/solo-0.9");
    fs::create_dir_all(&single_stage).expect("mkdir single");
    let solo_bin = single_stage.join("solo");
    fs::write(&solo_bin, "#!/bin/sh\necho solo\n").expect("write solo");
    #[cfg(unix)]
    fs::set_permissions(&solo_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(single_stage.join("LICENSE"), "MIT").expect("write license");
    let single_tar = base.join("solo-0.9.tar.gz");
    let _ = build_tar_gz(&base.join("single"), &single_tar);

    let _ = provider
        .apply(&MutatingOp::Install {
            target: single_tar.to_string_lossy().into_owned(),
        })
        .expect("install single executable tarball");
    assert!(paths.prefix.join("bin/solo").is_file());
    let _ = provider
        .apply(&MutatingOp::Remove {
            pkg: "solo-0.9".to_owned(),
        })
        .expect("remove solo");
    assert!(!paths.prefix.join("bin/solo").exists());

    // 2. Source compilation archive (Makefile / Cargo.toml) -> rejected cleanly
    let src_stage = base.join("srcpkg/app-src");
    fs::create_dir_all(src_stage.join("src")).expect("mkdir src");
    fs::write(src_stage.join("Makefile"), "all:\n\techo build\n").expect("makefile");
    fs::write(src_stage.join("src/main.c"), "int main(void){return 0;}\n").expect("main.c");
    let src_tar = base.join("app-src.tar.gz");
    let _ = build_tar_gz(&base.join("srcpkg"), &src_tar);

    assert!(
        provider
            .plan(&MutatingOp::Install {
                target: src_tar.to_string_lossy().into_owned(),
            })
            .is_err(),
        "source compilation tarballs must be rejected"
    );

    // 3. Traversal listing rejected without unpacking
    let evil_tar = base.join("evil.tar.gz");
    fs::write(&evil_tar, b"dummy").expect("write dummy");
    let evil_runner = EvilTarRunner;
    let evil_provider = TarballProvider::with_paths(StateScope::User, paths, None, &evil_runner);
    assert!(
        evil_provider
            .plan(&MutatingOp::Install {
                target: evil_tar.to_string_lossy().into_owned(),
            })
            .is_err(),
        "traversal entries in archive must be rejected"
    );

    let _ = fs::remove_dir_all(&base);
}
