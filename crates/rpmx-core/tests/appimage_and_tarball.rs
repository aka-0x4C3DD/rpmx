#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
use std::cell::RefCell;
#[cfg(feature = "provider-appimage")]
use std::collections::VecDeque;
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
    let runner = SystemRunner::default();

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
    assert_ne!(hist, Vec::new());

    let _ = provider
        .apply(&MutatingOp::Remove {
            pkg: "mycli-2.0".to_owned(),
        })
        .expect("remove tarball");

    assert!(!installed_bin.exists());
    assert!(!installed_man.exists());
    assert!(!prefix.join("share/man/man1").exists());
    assert!(prefix.join("bin/keep-me").is_file());
    assert_eq!(
        provider.list(ListFilter::Installed).expect("empty"),
        Vec::new()
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
struct EvilTarRunner;

#[cfg(feature = "provider-tarball")]
impl CommandRunner for EvilTarRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        assert_eq!(req.program, "tar");
        assert!(req.args.iter().any(|a| a == "-tvf"));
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
    let runner = SystemRunner::default();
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

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_rejects_hardlinks_special_files_and_symlink_parent_escapes() {
    let base = temp_dir("rpmx-tar-sec");
    let runner = SystemRunner::default();

    // Verbose listing hardlinks and special device nodes must be rejected
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "hrwxr-xr-x root/root 0 2026-01-01 00:00 bin/evil link to ../../etc/passwd\n"
        )
        .is_err()
    );
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "crw-rw-rw- root/root 1,3 2026-01-01 00:00 dev/null\n"
        )
        .is_err()
    );

    // Pre-existing destination symlink parent outside prefix must be rejected
    #[cfg(unix)]
    {
        let outside = base.join("outside-target");
        fs::create_dir_all(&outside).expect("mkdir outside");
        let escape_prefix = base.join("escape-prefix");
        fs::create_dir_all(&escape_prefix).expect("mkdir escape prefix");
        std::os::unix::fs::symlink(&outside, escape_prefix.join("bin")).expect("symlink bin");

        let escape_stage = base.join("escape-stage/esc-1.0/bin");
        fs::create_dir_all(&escape_stage).expect("mkdir esc");
        let esc_bin = escape_stage.join("esc");
        fs::write(&esc_bin, "#!/bin/sh\necho esc\n").expect("write esc");
        fs::set_permissions(&esc_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
        let esc_tar = base.join("esc-1.0.tar.gz");
        let _ = build_tar_gz(&base.join("escape-stage"), &esc_tar);

        let escape_paths = TarballPaths {
            prefix: escape_prefix,
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        };
        let esc_provider =
            TarballProvider::with_paths(StateScope::User, escape_paths, None, &runner);
        assert!(
            esc_provider
                .apply(&MutatingOp::Install {
                    target: esc_tar.to_string_lossy().into_owned(),
                })
                .is_err(),
            "destination symlink parent escaping prefix must be rejected"
        );
        assert!(!outside.join("esc").exists());
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_backups_only_on_overwrite_or_remove_and_restores_on_rollback() {
    let base = temp_dir("rpmx-ai-backup");
    let app_dir = base.join("apps");
    let apps_desktop = base.join("desktop");
    let paths = AppImagePaths {
        appimages_dir: app_dir.clone(),
        applications_dir: apps_desktop.clone(),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    let app_file = stage.join("ToolX.AppImage");
    fs::write(&app_file, b"\x7fELF-appimage-v1").expect("write v1");

    // Fresh install -> zero backups created
    provider
        .apply(&MutatingOp::Install {
            target: app_file.to_string_lossy().into_owned(),
        })
        .expect("fresh install");
    assert!(
        !base.join("backups").exists(),
        "fresh install must not create backups"
    );

    // Overwrite -> captures backup, restores exact v1 bytes on Rollback
    fs::write(&app_file, b"\x7fELF-appimage-v2").expect("write v2");
    provider
        .apply(&MutatingOp::Install {
            target: app_file.to_string_lossy().into_owned(),
        })
        .expect("overwrite install");
    assert!(
        base.join("backups/user/appimage").exists(),
        "overwrite must save backup"
    );
    assert_eq!(
        fs::read(app_dir.join("ToolX.AppImage")).expect("read v2"),
        b"\x7fELF-appimage-v2"
    );

    let plan = provider
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback plan");
    assert_eq!(plan.changes[0].name, "ToolX");

    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback overwrite");
    assert_eq!(
        fs::read(app_dir.join("ToolX.AppImage")).expect("restored v1"),
        b"\x7fELF-appimage-v1"
    );

    // Disable backup_on_overwrite -> overwrite creates no backup
    let no_backup =
        AppImageProvider::with_paths(paths, false, &runner).with_backup_policy(false, 5);
    fs::write(&app_file, b"\x7fELF-appimage-v3").expect("write v3");
    no_backup
        .apply(&MutatingOp::Install {
            target: app_file.to_string_lossy().into_owned(),
        })
        .expect("no-backup overwrite");
    assert!(matches!(
        no_backup.plan(&MutatingOp::Rollback { tx_id: None }),
        Err(BackendError::NotFound(_))
    ));

    // Remove with backup enabled -> saves backup and Rollback restores removed AppImage
    provider
        .apply(&MutatingOp::Remove {
            pkg: "ToolX".to_owned(),
        })
        .expect("remove appimage");
    assert!(!app_dir.join("ToolX.AppImage").exists());
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback removal");
    assert_eq!(
        fs::read(app_dir.join("ToolX.AppImage")).expect("restored after remove"),
        b"\x7fELF-appimage-v3"
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_backups_only_on_overwrite_or_remove_and_restores_manifest() {
    let base = temp_dir("rpmx-tar-backup");
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);

    let tar_dir_1 = base.join("dl-v1");
    let tar_dir_2 = base.join("dl-v2");
    fs::create_dir_all(&tar_dir_1).expect("dl1");
    fs::create_dir_all(&tar_dir_2).expect("dl2");
    let st1 = base.join("st1/demo-1.0");
    fs::create_dir_all(st1.join("bin")).expect("bin1");
    fs::create_dir_all(st1.join("share/doc/demo")).expect("doc1");
    fs::write(st1.join("bin/demo"), "#!/bin/sh\necho v1\n").expect("b1");
    #[cfg(unix)]
    fs::set_permissions(st1.join("bin/demo"), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(st1.join("share/doc/demo/v1.txt"), "one").expect("doc1");
    let tar1 = tar_dir_1.join("demo.tar.gz");
    let _ = build_tar_gz(&base.join("st1"), &tar1);

    let st2 = base.join("st2/demo-2.0");
    fs::create_dir_all(st2.join("bin")).expect("bin2");
    fs::create_dir_all(st2.join("share/doc/demo")).expect("doc2");
    fs::write(st2.join("bin/demo"), "#!/bin/sh\necho v2\n").expect("b2");
    #[cfg(unix)]
    fs::set_permissions(st2.join("bin/demo"), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(st2.join("share/doc/demo/v2.txt"), "two").expect("doc2");
    let tar2 = tar_dir_2.join("demo.tar.gz");
    let _ = build_tar_gz(&base.join("st2"), &tar2);

    // Fresh install -> zero backups
    provider
        .apply(&MutatingOp::Install {
            target: tar1.to_string_lossy().into_owned(),
        })
        .expect("install v1");
    assert!(
        !base.join("backups").exists(),
        "fresh tarball install creates zero backups"
    );

    // Overwrite install -> creates backup and Rollback restores v1 files & SQLite manifest
    provider
        .apply(&MutatingOp::Install {
            target: tar2.to_string_lossy().into_owned(),
        })
        .expect("overwrite v2");
    assert!(base.join("backups/user/tarball").exists());
    assert!(paths.prefix.join("share/doc/demo/v2.txt").is_file());

    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback v2 -> v1");
    assert!(
        !paths.prefix.join("share/doc/demo/v2.txt").exists(),
        "v2-only file must be removed"
    );
    assert_eq!(
        fs::read_to_string(paths.prefix.join("bin/demo")).expect("restored bin"),
        "#!/bin/sh\necho v1\n"
    );
    assert_eq!(
        fs::read_to_string(paths.prefix.join("share/doc/demo/v1.txt")).expect("restored v1.txt"),
        "one"
    );

    // Remove -> creates backup and Rollback restores removed tarball cleanly
    provider
        .apply(&MutatingOp::Remove {
            pkg: "demo".to_owned(),
        })
        .expect("remove demo");
    assert!(!paths.prefix.join("bin/demo").exists());
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback remove");
    assert!(paths.prefix.join("bin/demo").is_file());

    let _ = fs::remove_dir_all(&base);
}
