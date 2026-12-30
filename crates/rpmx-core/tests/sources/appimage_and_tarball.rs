#[cfg(feature = "provider-appimage")]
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
#[cfg(feature = "provider-tarball")]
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
        if req.program == "sha256sum" {
            return SystemRunner::default().run(req);
        }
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
            delete_data: false,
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
            delete_data: false,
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
#[test]
fn tarball_removal_preserves_replacements_and_tolerates_missing_files() {
    let base = temp_dir("rpmx-tar-replaced");
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let stage = base.join("stage");
    fs::create_dir_all(stage.join("bin")).expect("bin");
    fs::create_dir_all(stage.join("share/doc/demo")).expect("doc");
    fs::write(stage.join("bin/demo"), "#!/bin/sh\necho demo\n").expect("bin");
    #[cfg(unix)]
    fs::set_permissions(stage.join("bin/demo"), fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(stage.join("share/doc/demo/README"), "original").expect("doc");
    let archive = base.join("demo.tar.gz");
    let _ = build_tar_gz(&stage, &archive);
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);
    provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("install demo");
    let remove = MutatingOp::Remove {
        pkg: "demo".to_owned(),
        delete_data: false,
    };
    provider.plan(&remove).expect("plan unchanged demo");
    let bin = paths.prefix.join("bin/demo");
    let doc = paths.prefix.join("share/doc/demo/README");
    fs::write(&bin, "replacement").expect("replace after plan");
    let result = provider.apply(&remove);
    assert_eq!(fs::read_to_string(&bin).expect("bin"), "replacement");
    assert_eq!(fs::read_to_string(&doc).expect("doc"), "original");
    assert!(matches!(result, Err(BackendError::UnsupportedOp(_))));
    assert!(matches!(
        provider.plan(&remove),
        Err(BackendError::UnsupportedOp(_))
    ));
    let no_backups = TarballProvider::with_paths(StateScope::User, paths, None, &runner)
        .with_backup_policy(false, 0);
    assert!(matches!(
        no_backups.apply(&remove),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(provider.info("demo").expect("manifest").installed);
    assert!(!base.join("backups").exists());

    fs::rename(&bin, base.join("replacement")).expect("move replacement out of the way");
    provider.plan(&remove).expect("plan with missing binary");
    provider.apply(&remove).expect("remove remaining files");
    assert!(!doc.exists());
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("restore remaining files");
    assert_eq!(fs::read_to_string(&doc).expect("doc"), "original");
    assert!(!bin.exists());
    fs::remove_file(&doc).unwrap();
    provider.apply(&remove).expect("forget the empty manifest");
    assert_eq!(provider.list(ListFilter::Installed).unwrap(), []);
    assert!(
        provider
            .plan(&MutatingOp::Rollback { tx_id: None })
            .is_err(),
        "removing an empty manifest must not create an empty rollback"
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
            delete_data: false,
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

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_listing_enforces_entry_and_size_limits() {
    use std::fmt::Write as _;

    let mut too_many = String::with_capacity(25_001 * 48);
    for i in 0..25_001 {
        let _ = writeln!(too_many, "-rw-r--r-- root/root 1 2026-01-01 00:00 bin/f{i}");
    }
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(&too_many),
        Err(BackendError::UnsupportedOp(_))
    ));

    let single_too_large = format!(
        "-rw-r--r-- root/root {} 2026-01-01 00:00 bin/huge\n",
        512 * 1024 * 1024_u64 + 1
    );
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(&single_too_large),
        Err(BackendError::UnsupportedOp(_))
    ));

    let mut too_large_total = String::new();
    for i in 0..5 {
        let _ = writeln!(
            too_large_total,
            "-rw-r--r-- root/root {} 2026-01-01 00:00 lib/part{i}.bin",
            500 * 1024 * 1024_u64
        );
    }
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(&too_large_total),
        Err(BackendError::UnsupportedOp(_))
    ));

    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x root/root nope 2026-01-01 00:00 bin/app\n"
        ),
        Err(BackendError::UnsupportedOp(_))
    ));

    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x  1 root root bogus Jan  1 00:00 bin/app\n"
        ),
        Err(BackendError::UnsupportedOp(_))
    ));

    let bsd_too_large = format!(
        "-rwxr-xr-x  1 root root {} Jan  1 00:00 bin/huge\n",
        512 * 1024 * 1024_u64 + 1
    );
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(&bsd_too_large),
        Err(BackendError::UnsupportedOp(_))
    ));

    let mut five_thousand = String::with_capacity(5_000 * 48);
    for i in 0..5_000 {
        let _ = writeln!(
            five_thousand,
            "-rw-r--r-- root/root 128 2026-01-01 00:00 bin/f{i}"
        );
    }
    assert!(rpmx_core::source::validate_tar_listing_text(&five_thousand).is_ok());

    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x  1 root root 4096 Jan  1 00:00 bin/app\n"
        )
        .is_ok()
    );
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_listing_handles_owner_spaces_filename_dates_and_header_spoofs() {
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rw-r--r-- root/domain users 4096 2026-01-01 00:00 bin/app\n"
        )
        .is_ok()
    );
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x 1 root domain users 4096 Jan 1 00:00 bin/app\n"
        )
        .is_ok()
    );
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rw-r--r-- 0/0 4096 2026-01-01 00:00 share/doc/part 1 2026-12-22 14:30 summary.txt\n"
        )
        .is_ok()
    );
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rw-r--r-- root/root 4096 2026-01-01 00:00 share/doc/Report Jan 15 2026 final.pdf\n"
        )
        .is_ok()
    );
    assert!(
        rpmx_core::source::validate_tar_listing_text(
            "-rw-r--r-- 0/0 4096 2026-01-01 00:00 share/doc/Notes 2026-12-22 14:30 summary.txt\n"
        )
        .is_ok()
    );

    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x root/root 1 537919488 2026-01-01 00:00 bin/bomb\n"
        ),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text(
            "-rwxr-xr-x root/root 1 2026-01-01 00:00 bin/ok 537919488 2026-01-01 00:00 /etc/cron.d/pwn\n"
        ),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text("-rwxr-xr-x garbage here\n"),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        rpmx_core::source::validate_tar_listing_text("drwxr-xr-x garbage here\n"),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_rejects_sparse_decompression_bomb_before_extracting() {
    let base = temp_dir("rpmx-tar-bomb");
    let stage_bin = base.join("stage/bomb-1.0/bin");
    fs::create_dir_all(&stage_bin).expect("mkdir bomb bin");
    let bomb_file = stage_bin.join("bomb");
    let file = fs::File::create(&bomb_file).expect("create sparse bomb");
    file.set_len(513 * 1024 * 1024).expect("set sparse len");
    drop(file);
    #[cfg(unix)]
    fs::set_permissions(&bomb_file, fs::Permissions::from_mode(0o755)).expect("chmod bomb");

    let archive = base.join("bomb-1.0.tar.gz");
    let sha = build_tar_gz(&base.join("stage"), &archive);
    assert!(
        fs::metadata(&archive).expect("archive meta").len() < 2 * 1024 * 1024,
        "sparse bomb archive should compress well below its 513 MiB payload"
    );

    let prefix = base.join("prefix");
    fs::create_dir_all(&prefix).expect("mkdir prefix");
    let paths = TarballPaths {
        prefix: prefix.clone(),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths, Some(sha), &runner);
    let op = MutatingOp::Install {
        target: archive.to_string_lossy().into_owned(),
    };
    assert!(matches!(
        provider.plan(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        provider.apply(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(!prefix.join("bin/bomb").exists());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_download_credentials_stay_out_of_launcher_and_history() {
    struct DownloadRunner;
    impl CommandRunner for DownloadRunner {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            if req.program != "curl" {
                return SystemRunner::default().run(req);
            }
            let output = req
                .args
                .iter()
                .position(|arg| arg == "-o")
                .expect("curl output");
            assert!(req.args.last().expect("download").contains("token=secret"));
            let dir = Path::new(&req.args[output + 1]).parent().unwrap();
            assert_ne!(dir, std::env::temp_dir());
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            fs::write(&req.args[output + 1], b"\x7fELF-demo").expect("download fixture");
            Ok(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }
    let base = temp_dir("rpmx-ai-download");
    let paths = appimage_backup_fixture(&base);
    let provider = AppImageProvider::with_paths(paths.clone(), false, &DownloadRunner);
    let op = MutatingOp::Install {
        target: "https://user:secret@example.test/tool.AppImage?token=secret#fragment".to_owned(),
    };
    let installed = provider.apply(&op).expect("install");
    let launcher = paths.applications_dir.join("rpmx-appimage-tool.desktop");
    let contents = fs::read_to_string(&launcher).expect("launcher");
    assert!(contents.contains("X-Rpmx-Origin=https://example.test/tool.AppImage\n"));
    assert_eq!(installed.changes[0].name, "tool");
    // Earlier launchers can contain the original download URL. Keep the app discoverable.
    fs::write(
        &launcher,
        "X-Rpmx-Origin=https://user:secret@example.test/tool.AppImage#secret\n",
    )
    .expect("legacy launcher");
    let info = provider.info("tool").expect("info");
    assert_eq!(
        info.summary.as_deref(),
        Some("https://example.test/tool.AppImage")
    );
    assert!(
        provider
            .list(ListFilter::Installed)
            .expect("installed")
            .iter()
            .any(|app| app.name == "tool" && app.summary == info.summary)
    );
    provider
        .apply(&MutatingOp::Remove {
            pkg: "tool".to_owned(),
            delete_data: false,
        })
        .expect("remove");
    let rollback = provider
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback");
    assert_eq!(
        rollback.changes[0].version.as_deref(),
        Some("https://example.test/tool.AppImage")
    );
    for entry in provider.history().expect("history") {
        assert!(!entry.summary.unwrap_or_default().contains("secret"));
    }
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
fn appimage_backup_fixture(base: &Path) -> AppImagePaths {
    let paths = AppImagePaths {
        appimages_dir: base.join("apps"),
        applications_dir: base.join("desktop"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    fs::create_dir_all(&paths.appimages_dir).expect("app directory");
    fs::create_dir_all(&paths.applications_dir).expect("launcher directory");
    fs::write(paths.appimages_dir.join("Demo.AppImage"), b"\x7fELF-demo").expect("binary");
    fs::write(
        paths.applications_dir.join("rpmx-appimage-Demo.desktop"),
        "Exec=Demo",
    )
    .expect("launcher");
    paths
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_refuses_ambiguous_removal_and_unreadable_ownership() {
    let base = temp_dir("rpmx-ai-ownership");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider =
        AppImageProvider::with_paths(paths.clone(), false, &runner).with_backup_policy(false, 0);
    let first = paths.appimages_dir.join("Demo.AppImage");
    let second = paths.appimages_dir.join("demo.AppImage");
    fs::write(&second, b"\x7fELF-second").unwrap();
    let remove = |name: &str| MutatingOp::Remove {
        pkg: name.to_owned(),
        delete_data: false,
    };
    assert!(provider.plan(&remove("DEMO")).is_err());
    assert!(provider.apply(&remove("DEMO")).is_err());
    assert!(first.exists() && second.exists());
    provider.apply(&remove("demo")).expect("exact ID");
    assert!(first.exists() && !second.exists());
    fs::remove_file(&paths.state.user_db).unwrap();
    fs::create_dir(&paths.state.user_db).unwrap();
    assert!(provider.plan(&remove("Demo")).is_err());
    fs::remove_dir(&paths.state.user_db).unwrap();
    fs::write(&paths.state.user_db, b"unreadable state").unwrap();
    assert!(provider.plan(&remove("Demo")).is_err());
    assert!(provider.apply(&remove("Demo")).is_err());
    assert!(first.exists());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_rejects_invalid_payloads_before_replacement() {
    let base = temp_dir("rpmx-ai-payload");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    let src = base.join("Demo.AppImage");
    fs::write(&src, b"upstream temporarily unavailable").unwrap();
    let install = MutatingOp::Install {
        target: src.to_string_lossy().into_owned(),
    };
    assert!(provider.plan(&install).is_err());
    assert!(provider.apply(&install).is_err());
    assert_eq!(
        fs::read(paths.appimages_dir.join("Demo.AppImage")).unwrap(),
        b"\x7fELF-demo"
    );
    fs::remove_dir_all(base).unwrap();
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_reinstalling_a_managed_file_preserves_its_bytes() {
    let base = temp_dir("rpmx-ai-self-copy");
    let paths = appimage_backup_fixture(&base);
    let bin = paths.appimages_dir.join("Demo.AppImage");
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner);
    provider
        .apply(&MutatingOp::Install {
            target: bin.to_string_lossy().into_owned(),
        })
        .unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"\x7fELF-demo");
    fs::remove_dir_all(base).unwrap();
}

#[cfg(all(feature = "provider-appimage", unix))]
#[test]
fn appimage_replacement_preserves_other_hardlinks() {
    let base = temp_dir("rpmx-ai-linked-dest");
    let paths = appimage_backup_fixture(&base);
    let bin = paths.appimages_dir.join("Demo.AppImage");
    let original = base.join("original");
    fs::hard_link(&bin, &original).unwrap();
    let src = base.join("Demo.AppImage");
    fs::write(&src, b"\x7fELF-new").unwrap();
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner).with_backup_policy(false, 0);
    assert!(
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned()
            })
            .is_err()
    );
    assert_eq!(fs::read(original).unwrap(), b"\x7fELF-demo");
    fs::remove_dir_all(base).unwrap();
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_unicode_lookup_without_extension_is_safe() {
    let base = temp_dir("rpmx-ai-unicode");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner);
    assert!(matches!(
        provider.info("é12345678"),
        Err(BackendError::NotFound(_))
    ));
    fs::remove_dir_all(base).unwrap();
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_removal_validates_launchers_even_when_backups_are_disabled() {
    let base = temp_dir("rpmx-ai-launcher-check");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider =
        AppImageProvider::with_paths(paths.clone(), false, &runner).with_backup_policy(false, 0);
    let remove = MutatingOp::Remove {
        pkg: "Demo".to_owned(),
        delete_data: false,
    };
    provider.plan(&remove).unwrap();
    let desktop = paths.applications_dir.join("rpmx-appimage-Demo.desktop");
    fs::remove_file(&desktop).unwrap();
    fs::create_dir(&desktop).unwrap();
    assert!(provider.apply(&remove).is_err());
    assert!(provider.plan(&remove).is_err());
    assert!(paths.appimages_dir.join("Demo.AppImage").is_file());
    assert!(desktop.is_dir());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_removal_keeps_originals_when_backup_verification_fails() {
    struct CorruptLauncher;
    impl CommandRunner for CorruptLauncher {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            if let Some(blob) = req.args.iter().find(|arg| arg.ends_with("/app.desktop")) {
                fs::write(blob, "damaged").expect("corrupt launcher copy before hashing");
            }
            SystemRunner::default().run(req)
        }
    }
    let base = temp_dir("rpmx-ai-backup-mismatch");
    let paths = appimage_backup_fixture(&base);
    let provider = AppImageProvider::with_paths(paths.clone(), false, &CorruptLauncher);
    let result = provider.apply(&MutatingOp::Remove {
        pkg: "Demo".to_owned(),
        delete_data: false,
    });
    assert!(matches!(result, Err(BackendError::Io(msg)) if msg.contains("SHA256")));
    assert_eq!(
        fs::read(paths.appimages_dir.join("Demo.AppImage")).expect("binary"),
        b"\x7fELF-demo"
    );
    assert_eq!(
        fs::read(paths.applications_dir.join("rpmx-appimage-Demo.desktop")).expect("launcher"),
        b"Exec=Demo"
    );
    assert!(matches!(
        provider.plan(&MutatingOp::Rollback { tx_id: None }),
        Err(BackendError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_removal_refuses_to_reuse_an_existing_backup_directory() {
    let base = temp_dir("rpmx-ai-backup-collision");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    let dir = base.join("backups/user/appimage/1");
    fs::create_dir_all(&dir).expect("existing backup");
    fs::write(dir.join("app.AppImage"), "previous").expect("old backup");
    assert!(
        provider
            .apply(&MutatingOp::Remove {
                pkg: "Demo".to_owned(),
                delete_data: false,
            })
            .is_err()
    );
    assert!(paths.appimages_dir.join("Demo.AppImage").exists());
    assert_eq!(
        fs::read(dir.join("app.AppImage")).expect("old backup"),
        b"previous"
    );
    assert!(matches!(
        provider.plan(&MutatingOp::Rollback { tx_id: None }),
        Err(BackendError::NotFound(_))
    ));
    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(feature = "provider-appimage", unix))]
#[test]
fn appimage_removal_refuses_symlinked_backup_parents() {
    let base = temp_dir("rpmx-ai-backup-parent");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    let other = base.join("other");
    fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&other, base.join("backups")).unwrap();
    assert!(
        provider
            .apply(&MutatingOp::Remove {
                pkg: "Demo".to_owned(),
                delete_data: false,
            })
            .is_err()
    );
    assert!(paths.appimages_dir.join("Demo.AppImage").exists());
    assert!(!other.join("user").exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_rollback_verifies_every_blob_before_writing() {
    let base = temp_dir("rpmx-ai-rollback-corruption");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Demo".to_owned(),
            delete_data: false,
        })
        .expect("remove");
    let rollback = MutatingOp::Rollback { tx_id: None };
    let bin = paths.appimages_dir.join("Demo.AppImage");
    let desktop = paths.applications_dir.join("rpmx-appimage-Demo.desktop");
    let dir = base.join("backups/user/appimage/1");
    for name in ["app.desktop", "app.AppImage"] {
        provider.plan(&rollback).expect("valid backup");
        let blob = dir.join(name);
        let original = fs::read(&blob).expect("backup");
        fs::write(&blob, "damaged").expect("corrupt after planning");
        assert!(
            matches!(provider.apply(&rollback), Err(BackendError::Io(msg)) if msg.contains("SHA256"))
        );
        assert!(!bin.exists() && !desktop.exists(), "no partial rollback");
        assert!(provider.plan(&rollback).is_err());
        fs::write(&blob, original).expect("repair backup");
    }
    #[cfg(unix)]
    {
        let blob = dir.join("app.desktop");
        let real = base.join("real.desktop");
        fs::rename(&blob, &real).expect("move launcher");
        std::os::unix::fs::symlink(&real, &blob).expect("symlink with correct bytes");
        assert!(matches!(
            provider.apply(&rollback),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(!bin.exists() && !desktop.exists());
        fs::rename(real, blob).expect("restore regular file");
    }
    provider.apply(&rollback).expect("retry intact backup");
    assert_eq!(fs::read(&bin).expect("binary"), b"\x7fELF-demo");
    assert_eq!(fs::read(&desktop).expect("launcher"), b"Exec=Demo");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_legacy_backup_is_preserved_but_cannot_be_verified() {
    let base = temp_dir("rpmx-ai-legacy");
    let paths = appimage_backup_fixture(&base);
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Demo".to_owned(),
            delete_data: false,
        })
        .expect("remove");
    let store =
        rpmx_core::state::StateStore::with_paths(paths.state.user_db, paths.state.system_db);
    let dir = store.backup_dir_for(StateScope::User, "appimage", 1);
    let legacy =
        r#"{"id":"Demo","mode":493,"bin_blob":"app.AppImage","desktop_blob":"app.desktop"}"#;
    store
        .update_journal_backup(
            StateScope::User,
            1,
            Some(&dir.to_string_lossy()),
            Some(legacy),
        )
        .expect("legacy journal");
    let rollback = MutatingOp::Rollback { tx_id: None };
    assert!(
        matches!(provider.apply(&rollback), Err(BackendError::UnsupportedOp(msg)) if msg.contains("reinstall"))
    );
    assert!(provider.plan(&rollback).is_err());
    assert!(!paths.appimages_dir.join("Demo.AppImage").exists());
    assert!(dir.join("app.AppImage").is_file() && dir.join("app.desktop").is_file());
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
            delete_data: false,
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
    assert!(
        !paths.prefix.join("share/doc/demo/v1.txt").exists(),
        "stale v1-only file must be removed after v2 upgrade"
    );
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
            delete_data: false,
        })
        .expect("remove demo");
    assert!(!paths.prefix.join("bin/demo").exists());
    provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback remove");
    assert!(paths.prefix.join("bin/demo").is_file());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_is_opt_in_scoped_and_protects_xdg_and_symlinks() {
    let base = temp_dir("rpmx-ai-xdg-clean");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));
    assert!(provider.supports_delete_data());

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");

    let install_one = |name: &str| {
        let src = stage.join(format!("{name}.AppImage"));
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned(),
            })
            .expect("install appimage");
    };

    // Protected XDG directories & unrelated app dirs
    fs::create_dir_all(data_home.join("rpmx/backups")).expect("rpmx");
    fs::create_dir_all(data_home.join("applications")).expect("applications");
    fs::create_dir_all(data_home.join("icons")).expect("icons");
    fs::create_dir_all(data_home.join("OtherApp")).expect("other data");
    fs::write(data_home.join("OtherApp/keep.txt"), "keep").expect("keep");
    fs::create_dir_all(cache_home.join("OtherApp")).expect("other cache");

    // 1. Default delete_data: false preserves app XDG data/cache
    install_one("KeepApp-1.0");
    fs::create_dir_all(data_home.join("KeepApp")).expect("keepapp data");
    fs::create_dir_all(cache_home.join("KeepApp")).expect("keepapp cache");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "KeepApp-1.0".to_owned(),
            delete_data: false,
        })
        .expect("default remove");
    assert!(data_home.join("KeepApp").is_dir());
    assert!(cache_home.join("KeepApp").is_dir());

    // 2. Opt-in delete_data: true removes multi-word stripped dir (MyNotes-1.0 -> MyNotes, NOT My)
    install_one("My-Notes-1.0");
    fs::create_dir_all(data_home.join("My-Notes")).expect("mynotes data");
    fs::create_dir_all(cache_home.join("My-Notes")).expect("mynotes cache");
    fs::create_dir_all(data_home.join("My")).expect("unrelated My prefix dir");
    let plan_keep = provider
        .plan(&MutatingOp::Remove {
            pkg: "My-Notes-1.0".to_owned(),
            delete_data: false,
        })
        .expect("plan false");
    let plan_del = provider
        .plan(&MutatingOp::Remove {
            pkg: "My-Notes-1.0".to_owned(),
            delete_data: true,
        })
        .expect("plan true");
    assert_eq!(plan_keep.changes, plan_del.changes);
    assert_ne!(plan_keep.summary, plan_del.summary);

    provider
        .apply(&MutatingOp::Remove {
            pkg: "My-Notes-1.0".to_owned(),
            delete_data: true,
        })
        .expect("delete_data remove");
    assert!(!data_home.join("My-Notes").exists());
    assert!(!cache_home.join("My-Notes").exists());
    assert!(
        data_home.join("My").is_dir(),
        "must never split('-').next()"
    );
    assert!(data_home.join("OtherApp/keep.txt").is_file());
    assert!(data_home.join("rpmx/backups").is_dir());
    assert!(data_home.join("applications").is_dir());
    assert!(data_home.join("icons").is_dir());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_protects_generic_and_reserved_xdg_names() {
    let base = temp_dir("rpmx-ai-xdg-prot");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home));

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    fs::create_dir_all(data_home.join("icons")).expect("icons");
    fs::create_dir_all(data_home.join("app")).expect("generic app dir");
    for name in ["icons", "app"] {
        let src = stage.join(format!("{name}.AppImage"));
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned(),
            })
            .expect("install appimage");
        provider
            .apply(&MutatingOp::Remove {
                pkg: name.to_owned(),
                delete_data: true,
            })
            .expect("remove appimage");
    }
    assert!(
        data_home.join("icons").is_dir(),
        "icons XDG dir must stay intact"
    );
    assert!(
        data_home.join("app").is_dir(),
        "generic app dir must stay intact"
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_rejects_symlinks_and_avoids_tmp_fallback() {
    let base = temp_dir("rpmx-ai-xdg-sym");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home));

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    fs::create_dir_all(&data_home).expect("data_home");
    let install_one = |name: &str| {
        let src = stage.join(format!("{name}.AppImage"));
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned(),
            })
            .expect("install appimage");
    };

    #[cfg(unix)]
    {
        let outside = base.join("outside-secret");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("secret.txt"), "do-not-delete").expect("secret");
        install_one("TrapApp");
        std::os::unix::fs::symlink(&outside, data_home.join("TrapApp")).expect("symlink trap");

        let trap_op = MutatingOp::Remove {
            pkg: "TrapApp".to_owned(),
            delete_data: true,
        };
        assert!(matches!(
            provider.plan(&trap_op),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            provider.apply(&trap_op),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(outside.join("secret.txt").is_file());
        assert!(paths.appimages_dir.join("TrapApp.AppImage").is_file());
    }

    // No /tmp fallback when xdg_dirs are None
    let no_xdg_provider = AppImageProvider::with_paths(paths, false, &runner);
    install_one("NoFallbackApp");
    no_xdg_provider
        .apply(&MutatingOp::Remove {
            pkg: "NoFallbackApp".to_owned(),
            delete_data: true,
        })
        .expect("remove with None xdg_dirs succeeds cleanly");

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_delete_data_user_only_scoped_and_symlink_safe() {
    let base = temp_dir("rpmx-tar-xdg-clean");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();

    let sys_provider =
        TarballProvider::with_paths(StateScope::System, paths.clone(), None, &runner);
    assert!(!sys_provider.supports_delete_data());
    assert!(matches!(
        sys_provider.plan(&MutatingOp::Remove {
            pkg: "anything".to_owned(),
            delete_data: true,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        sys_provider.apply(&MutatingOp::Remove {
            pkg: "anything".to_owned(),
            delete_data: true,
        }),
        Err(BackendError::UnsupportedOp(_))
    ));

    let user_provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));
    assert!(user_provider.supports_delete_data());

    let src_root = base.join("stage/my-cli-2.0/bin");
    fs::create_dir_all(&src_root).expect("mkdir bin");
    let bin_src = src_root.join("my-cli");
    fs::write(&bin_src, "#!/bin/sh\necho ok\n").expect("write bin");
    #[cfg(unix)]
    fs::set_permissions(&bin_src, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let archive = base.join("my-cli-2.0.tar.gz");
    let _ = build_tar_gz(&base.join("stage"), &archive);

    // Install and test delete_data: false preserves XDG dirs
    user_provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("install");
    fs::create_dir_all(data_home.join("my-cli")).expect("data");
    fs::create_dir_all(cache_home.join("my-cli")).expect("cache");
    fs::create_dir_all(data_home.join("unrelated")).expect("unrelated");
    user_provider
        .apply(&MutatingOp::Remove {
            pkg: "my-cli-2.0".to_owned(),
            delete_data: false,
        })
        .expect("default remove");
    assert!(data_home.join("my-cli").is_dir());
    assert!(cache_home.join("my-cli").is_dir());

    // Re-install and test symlink trap aborts before deleting managed binary
    user_provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("reinstall");
    #[cfg(unix)]
    {
        let outside = base.join("outside-tar");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("keep.txt"), "keep").expect("keep");
        let _ = fs::remove_dir_all(cache_home.join("my-cli"));
        std::os::unix::fs::symlink(&outside, cache_home.join("my-cli")).expect("symlink trap");
        assert!(matches!(
            user_provider.apply(&MutatingOp::Remove {
                pkg: "my-cli-2.0".to_owned(),
                delete_data: true,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(paths.prefix.join("bin/my-cli").is_file());
        assert!(outside.join("keep.txt").is_file());
        let _ = fs::remove_file(cache_home.join("my-cli"));
        fs::create_dir_all(cache_home.join("my-cli")).expect("real cache dir");
    }

    // Opt-in delete_data: true cleans XDG data & cache for my-cli while preserving unrelated
    user_provider
        .apply(&MutatingOp::Remove {
            pkg: "my-cli-2.0".to_owned(),
            delete_data: true,
        })
        .expect("delete_data remove");
    assert!(!paths.prefix.join("bin/my-cli").exists());
    assert!(!data_home.join("my-cli").exists());
    assert!(!cache_home.join("my-cli").exists());
    assert!(data_home.join("unrelated").is_dir());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs() {
    let base = temp_dir("rpmx-ai-nonxdg-pres");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let config_home = base.join("xdg-config");
    let state_home = base.join("xdg-state");
    let fake_home = base.join("home");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    let src = stage.join("DemoApp.AppImage");
    fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
    provider
        .apply(&MutatingOp::Install {
            target: src.to_string_lossy().into_owned(),
        })
        .expect("install DemoApp");

    fs::create_dir_all(data_home.join("DemoApp")).expect("xdg data");
    fs::create_dir_all(cache_home.join("DemoApp")).expect("xdg cache");
    fs::create_dir_all(config_home.join("DemoApp")).expect("xdg config");
    fs::create_dir_all(state_home.join("DemoApp")).expect("xdg state");
    fs::create_dir_all(fake_home.join(".DemoApp")).expect("non-xdg dotfolder");
    fs::create_dir_all(fake_home.join(".ssh")).expect("ssh dotfolder");
    fs::write(config_home.join("DemoApp/prefs.ini"), "keep=1\n").expect("cfg file");
    fs::write(state_home.join("DemoApp/history.log"), "keep\n").expect("state file");
    fs::write(fake_home.join(".DemoApp/vault.db"), "keep").expect("dotfile");
    fs::write(fake_home.join(".ssh/id_ed25519"), "key").expect("ssh key");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "DemoApp".to_owned(),
            delete_data: true,
        })
        .expect("remove DemoApp --delete-data");

    assert!(!data_home.join("DemoApp").exists());
    assert!(!cache_home.join("DemoApp").exists());
    assert!(config_home.join("DemoApp/prefs.ini").is_file());
    assert!(state_home.join("DemoApp/history.log").is_file());
    assert!(fake_home.join(".DemoApp/vault.db").is_file());
    assert!(fake_home.join(".ssh/id_ed25519").is_file());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_delete_data_preserves_non_xdg_dotfolders_and_config_state_dirs() {
    let base = temp_dir("rpmx-tar-nonxdg-pres");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let config_home = base.join("xdg-config");
    let state_home = base.join("xdg-state");
    let fake_home = base.join("home");
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(StateScope::User, paths, None, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));

    let src_root = base.join("stage/my-cli-2.0/bin");
    fs::create_dir_all(&src_root).expect("mkdir bin");
    let bin_src = src_root.join("my-cli");
    fs::write(&bin_src, "#!/bin/sh\necho ok\n").expect("write bin");
    #[cfg(unix)]
    fs::set_permissions(&bin_src, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let archive = base.join("my-cli-2.0.tar.gz");
    let _ = build_tar_gz(&base.join("stage"), &archive);

    provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("install tarball");

    fs::create_dir_all(data_home.join("my-cli")).expect("xdg data");
    fs::create_dir_all(cache_home.join("my-cli")).expect("xdg cache");
    fs::create_dir_all(config_home.join("my-cli")).expect("xdg config");
    fs::create_dir_all(state_home.join("my-cli")).expect("xdg state");
    fs::create_dir_all(fake_home.join(".my-cli")).expect("non-xdg dotfolder");
    fs::create_dir_all(fake_home.join(".ssh")).expect("ssh dotfolder");
    fs::write(config_home.join("my-cli/config.toml"), "keep = true\n").expect("cfg file");
    fs::write(state_home.join("my-cli/state.log"), "keep\n").expect("state file");
    fs::write(fake_home.join(".my-cli/rc"), "keep").expect("dotfile");
    fs::write(fake_home.join(".ssh/id_ed25519"), "key").expect("ssh key");

    provider
        .apply(&MutatingOp::Remove {
            pkg: "my-cli-2.0".to_owned(),
            delete_data: true,
        })
        .expect("remove tarball --delete-data");

    assert!(!data_home.join("my-cli").exists());
    assert!(!cache_home.join("my-cli").exists());
    assert!(config_home.join("my-cli/config.toml").is_file());
    assert!(state_home.join("my-cli/state.log").is_file());
    assert!(fake_home.join(".my-cli/rc").is_file());
    assert!(fake_home.join(".ssh/id_ed25519").is_file());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(unix, feature = "provider-appimage"))]
#[test]
fn appimage_install_refuses_symlinked_desktop_entry() {
    let base = temp_dir("rpmx-ai-sym-desktop");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner);
    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    fs::create_dir_all(&paths.applications_dir).expect("applications dir");
    let outside_file = base.join("outside-desktop.txt");
    fs::write(&outside_file, "untouched").expect("write outside");
    let sym_desktop = paths.applications_dir.join("rpmx-appimage-DemoApp.desktop");
    std::os::unix::fs::symlink(&outside_file, &sym_desktop).expect("symlink desktop");
    let src = stage.join("DemoApp.AppImage");
    fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
    assert!(matches!(
        provider.apply(&MutatingOp::Install {
            target: src.to_string_lossy().into_owned(),
        }),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert_eq!(
        fs::read_to_string(&outside_file).expect("read outside"),
        "untouched"
    );
    assert!(!paths.appimages_dir.join("DemoApp.AppImage").exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_cleans_portable_sidecars_preserves_dotfolders_and_shared_stems() {
    let base = temp_dir("rpmx-ai-sidecar-dot");
    let fake_home = base.join("home");
    let data_home = fake_home.join(".local/share");
    let cache_home = fake_home.join(".cache");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: data_home.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths.clone(), false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home.clone()));

    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    let install_one = |name: &str| {
        let src = stage.join(format!("{name}.AppImage"));
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned(),
            })
            .expect("install appimage");
    };

    // Custom non-XDG ~/.<dotfolder> & critical dotfiles must never be touched
    for dot in [
        ".demoapp",
        ".DemoApp",
        ".ssh",
        ".gnupg",
        ".cargo",
        ".git",
        ".config/DemoApp",
    ] {
        let p = fake_home.join(dot);
        fs::create_dir_all(&p).expect("create dotfolder");
        fs::write(p.join("keep"), "precious").expect("write keep");
    }

    // 1. Default remove preserves .AppImage.home and .AppImage.config sidecars
    install_one("DemoApp");
    let side_home = paths.appimages_dir.join("DemoApp.AppImage.home");
    let side_cfg = paths.appimages_dir.join("DemoApp.AppImage.config");
    fs::create_dir_all(&side_home).expect("sidecar home");
    fs::create_dir_all(&side_cfg).expect("sidecar config");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "DemoApp".to_owned(),
            delete_data: false,
        })
        .expect("default remove");
    assert!(side_home.is_dir() && side_cfg.is_dir());

    // 2. Symlinked portable sidecar aborts before removing binary
    install_one("DemoApp");
    #[cfg(unix)]
    {
        let outside = base.join("outside-sidecar");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("secret"), "safe").expect("secret");
        let _ = fs::remove_dir_all(&side_home);
        std::os::unix::fs::symlink(&outside, &side_home).expect("symlink sidecar");
        assert!(matches!(
            provider.apply(&MutatingOp::Remove {
                pkg: "DemoApp".to_owned(),
                delete_data: true,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(paths.appimages_dir.join("DemoApp.AppImage").is_file());
        assert!(outside.join("secret").is_file());
        let _ = fs::remove_file(&side_home);
        fs::create_dir_all(&side_home).expect("real sidecar home");
    }

    // 3. Opt-in delete_data removes XDG + portable sidecars while preserving ~/.<dotfolder>
    fs::create_dir_all(data_home.join("DemoApp")).expect("xdg data");
    fs::create_dir_all(cache_home.join("DemoApp")).expect("xdg cache");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "DemoApp".to_owned(),
            delete_data: true,
        })
        .expect("delete_data remove");
    assert!(!side_home.exists() && !side_cfg.exists());
    assert!(!data_home.join("DemoApp").exists() && !cache_home.join("DemoApp").exists());
    for dot in [
        ".demoapp/keep",
        ".DemoApp/keep",
        ".ssh/keep",
        ".gnupg/keep",
        ".cargo/keep",
        ".git/keep",
        ".config/DemoApp/keep",
    ] {
        assert!(
            fake_home.join(dot).is_file(),
            "non-XDG dotfolder {dot} must remain untouched"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn appimage_delete_data_preserves_shared_multi_version_xdg_stem() {
    let base = temp_dir("rpmx-ai-shared-stem");
    let data_home = base.join("xdg-data");
    let cache_home = base.join("xdg-cache");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let provider = AppImageProvider::with_paths(paths, false, &runner)
        .with_xdg_dirs(Some(data_home.clone()), Some(cache_home));
    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    for name in ["Blender", "Blender-4.1", "Blender-4.2"] {
        let src = stage.join(format!("{name}.AppImage"));
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        provider
            .apply(&MutatingOp::Install {
                target: src.to_string_lossy().into_owned(),
            })
            .expect("install appimage");
    }
    fs::create_dir_all(data_home.join("Blender")).expect("shared stem data");
    fs::create_dir_all(data_home.join("Blender-4.1")).expect("4.1 data");
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Blender".to_owned(),
            delete_data: true,
        })
        .expect("remove unversioned Blender");
    assert!(
        data_home.join("Blender").is_dir(),
        "an exact name can also be the shared stem of installed versions"
    );
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Blender-4.1".to_owned(),
            delete_data: true,
        })
        .expect("remove 4.1");
    assert!(!data_home.join("Blender-4.1").exists());
    assert!(
        data_home.join("Blender").is_dir(),
        "shared XDG stem must stay while Blender-4.2 is still installed"
    );
    provider
        .apply(&MutatingOp::Remove {
            pkg: "Blender-4.2".to_owned(),
            delete_data: true,
        })
        .expect("remove 4.2");
    assert!(!data_home.join("Blender").exists());

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-appimage")]
#[test]
fn delete_data_rejects_unsafe_xdg_base_roots_and_dot_prefixed_names() {
    let base = temp_dir("rpmx-xdg-root-guard");
    let paths = AppImagePaths {
        appimages_dir: base.join("appimages"),
        applications_dir: base.join("applications"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let runner = SystemRunner::default();
    let stage = base.join("stage");
    fs::create_dir_all(&stage).expect("stage");
    let src = stage.join("Notes.AppImage");
    fs::write(&src, b"\x7fELF-appimage").expect("write appimage");

    let mut bad_bases = vec![
        PathBuf::from("/"),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/home"),
        PathBuf::from("/var/usrlocal"),
        base.join("nested/.."),
    ];
    fs::create_dir_all(base.join("nested")).expect("nested");
    if let Some(real_home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
    {
        bad_bases.push(real_home);
    }

    for bad_base in bad_bases {
        let p = AppImageProvider::with_paths(paths.clone(), false, &runner)
            .with_xdg_dirs(Some(bad_base.clone()), None);
        p.apply(&MutatingOp::Install {
            target: src.to_string_lossy().into_owned(),
        })
        .expect("install");
        let res = p.apply(&MutatingOp::Remove {
            pkg: "Notes".to_owned(),
            delete_data: true,
        });
        assert!(
            matches!(res, Err(BackendError::UnsupportedOp(_))),
            "unsafe XDG base `{}` must be rejected: {res:?}",
            bad_base.display()
        );
    }

    // Dot-prefixed & protected names (`git`, `Documents`) must never be deleted inside valid XDG base
    let valid_data = base.join("xdg-data");
    fs::create_dir_all(valid_data.join("git")).expect("git xdg");
    fs::create_dir_all(valid_data.join("Documents")).expect("docs xdg");
    fs::create_dir_all(valid_data.join(".ssh")).expect(".ssh in xdg");
    let safe_p = AppImageProvider::with_paths(paths, false, &runner)
        .with_xdg_dirs(Some(valid_data.clone()), None);
    for reserved in ["git", "Documents", ".ssh"] {
        let rsrc = stage.join(format!("{reserved}.AppImage"));
        fs::write(&rsrc, b"\x7fELF-appimage").expect("write");
        safe_p
            .apply(&MutatingOp::Install {
                target: rsrc.to_string_lossy().into_owned(),
            })
            .expect("install reserved");
        safe_p
            .apply(&MutatingOp::Remove {
                pkg: reserved.to_owned(),
                delete_data: true,
            })
            .expect("remove reserved");
        assert!(
            valid_data.join(reserved).is_dir(),
            "protected/dot-prefixed dir `{reserved}` must never be deleted"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(any(feature = "provider-appimage", feature = "provider-tarball"))]
#[test]
fn appimage_and_tarball_search_always_mark_verified_false() {
    let base = temp_dir("rpmx-local-verified");
    let runner = SystemRunner::default();

    #[cfg(feature = "provider-appimage")]
    {
        let paths = AppImagePaths {
            appimages_dir: base.join("appimages"),
            applications_dir: base.join("applications"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        };
        let stage = base.join("stage");
        fs::create_dir_all(&stage).expect("stage");
        let src = stage.join("LocalNotes.AppImage");
        fs::write(&src, b"\x7fELF-appimage").expect("write appimage");
        let p = AppImageProvider::with_paths(paths, false, &runner);
        p.apply(&MutatingOp::Install {
            target: src.to_string_lossy().into_owned(),
        })
        .expect("install appimage");
        let hits = p.search("LocalNotes").expect("search appimage");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verified, Some(false));
    }

    #[cfg(feature = "provider-tarball")]
    {
        let paths = TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("tb-user.db"),
                system_db: base.join("tb-sys.db"),
            },
        };
        let stage = base.join("tb-stage");
        fs::create_dir_all(stage.join("bin")).expect("mkdir bin");
        fs::write(stage.join("bin/localtar"), "#!/bin/sh\necho ok\n").expect("write bin");
        let archive = base.join("localtar-1.0.0.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .args(["-C"])
            .arg(&stage)
            .arg(".")
            .status()
            .expect("tar");
        assert!(status.success());
        let p = TarballProvider::with_paths(StateScope::User, paths, None, &runner);
        p.apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("install tarball");
        let hits = p.search("localtar").expect("search tarball");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].verified, Some(false));
    }

    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(unix, feature = "provider-tarball"))]
fn build_ostree_test_tarballs(base: &Path) -> (PathBuf, String, PathBuf) {
    let stage_v1 = base.join("stage-v1/ostreetool-1.0");
    fs::create_dir_all(stage_v1.join("bin")).expect("mkdir v1 bin");
    fs::create_dir_all(stage_v1.join("share/man/man1")).expect("mkdir v1 man");
    let v1_bin = stage_v1.join("bin/ostreetool");
    fs::write(&v1_bin, "#!/bin/sh\necho v1\n").expect("write v1 bin");
    fs::set_permissions(&v1_bin, fs::Permissions::from_mode(0o755)).expect("chmod v1");
    fs::write(stage_v1.join("share/man/man1/ostreetool.1"), "man-v1\n").expect("write v1 man");
    let tar_v1 = base.join("ostreetool-1.0.tar.gz");
    let sha_v1 = build_tar_gz(&base.join("stage-v1"), &tar_v1);

    let stage_v2 = base.join("stage-v2/ostreetool-1.0");
    fs::create_dir_all(stage_v2.join("bin")).expect("mkdir v2 bin");
    let v2_bin = stage_v2.join("bin/ostreetool");
    fs::write(&v2_bin, "#!/bin/sh\necho v2\n").expect("write v2 bin");
    fs::set_permissions(&v2_bin, fs::Permissions::from_mode(0o755)).expect("chmod v2");
    let tar_v2 = base.join("ostreetool-1.0-v2.tar.gz");
    let _ = build_tar_gz(&base.join("stage-v2"), &tar_v2);
    (tar_v1, sha_v1, tar_v2)
}

#[cfg(all(unix, feature = "provider-tarball"))]
fn assert_ostree_abs_symlink_and_inner_escape_guard(
    base: &Path,
    usr_local: &Path,
    var_usrlocal: &Path,
    tar_v2: &Path,
    provider: &TarballProvider<'_>,
) {
    fs::remove_file(usr_local).expect("remove relative symlink");
    std::os::unix::fs::symlink(var_usrlocal, usr_local).expect("create absolute symlink");
    provider
        .apply(&MutatingOp::Install {
            target: tar_v2.to_string_lossy().into_owned(),
        })
        .expect("install through absolute /usr/local -> /var/usrlocal symlink");
    assert!(var_usrlocal.join("bin/ostreetool").is_file());
    provider
        .apply(&MutatingOp::Remove {
            pkg: "ostreetool-1.0-v2".to_owned(),
            delete_data: false,
        })
        .expect("remove after abs symlink install");

    let outside = base.join("outside-etc");
    fs::create_dir_all(&outside).expect("mkdir outside");
    let _ = fs::remove_dir_all(var_usrlocal.join("bin"));
    std::os::unix::fs::symlink(&outside, var_usrlocal.join("bin"))
        .expect("plant malicious inner /usr/local/bin -> outside symlink");
    let op = MutatingOp::Install {
        target: tar_v2.to_string_lossy().into_owned(),
    };
    assert!(matches!(
        provider.plan(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        provider.apply(&op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(!outside.join("ostreetool").exists());
}

#[cfg(all(unix, feature = "provider-tarball"))]
#[test]
fn tarball_system_prefix_works_through_ostree_usr_local_symlink_and_blocks_inner_symlinks() {
    let base = temp_dir("rpmx-tar-ostree-usrlocal");
    let runner = SystemRunner::default();
    let usr_dir = base.join("usr");
    let var_dir = base.join("var");
    fs::create_dir_all(&usr_dir).expect("mkdir usr");
    fs::create_dir_all(&var_dir).expect("mkdir var");
    let usr_local = usr_dir.join("local");
    let var_usrlocal = var_dir.join("usrlocal");
    std::os::unix::fs::symlink("../var/usrlocal", &usr_local).expect("symlink /usr/local");
    assert!(!var_usrlocal.exists());

    let (tar_v1, sha_v1, tar_v2) = build_ostree_test_tarballs(&base);
    let paths = TarballPaths {
        prefix: usr_local.clone(),
        state: StatePaths {
            user_db: base.join("home-user.db"),
            system_db: var_dir.join("lib/rpmx/state.db"),
        },
    };
    let provider =
        TarballProvider::with_paths(StateScope::System, paths.clone(), Some(sha_v1), &runner);

    let install_v1 = MutatingOp::Install {
        target: tar_v1.to_string_lossy().into_owned(),
    };
    provider.plan(&install_v1).expect("plan through symlink");
    provider
        .apply(&install_v1)
        .expect("install through dangling symlink");
    assert!(
        fs::symlink_metadata(&usr_local)
            .expect("meta")
            .file_type()
            .is_symlink()
    );
    assert!(var_usrlocal.join("bin/ostreetool").is_file());
    assert!(var_usrlocal.join("share/man/man1/ostreetool.1").is_file());

    let listed = provider.list(ListFilter::Installed).expect("list");
    assert_eq!(listed.len(), 1);
    let info = provider.info("ostreetool-1.0").expect("info");
    assert_eq!(
        info.repo.as_deref(),
        Some(usr_local.to_string_lossy().as_ref())
    );

    let provider_no_sha = TarballProvider::with_paths(StateScope::System, paths, None, &runner);
    provider_no_sha
        .apply(&MutatingOp::Remove {
            pkg: "ostreetool-1.0".to_owned(),
            delete_data: false,
        })
        .expect("remove");
    assert!(!var_usrlocal.join("bin/ostreetool").exists());

    fs::remove_dir_all(&var_usrlocal).expect("wipe var/usrlocal before rollback");
    let rb_op = MutatingOp::Rollback { tx_id: None };
    provider_no_sha.plan(&rb_op).expect("plan rollback");
    provider_no_sha.apply(&rb_op).expect("apply rollback");
    assert!(var_usrlocal.join("bin/ostreetool").is_file());
    provider_no_sha
        .apply(&MutatingOp::Remove {
            pkg: "ostreetool-1.0".to_owned(),
            delete_data: false,
        })
        .expect("cleanup before abs symlink check");

    assert_ostree_abs_symlink_and_inner_escape_guard(
        &base,
        &usr_local,
        &var_usrlocal,
        &tar_v2,
        &provider_no_sha,
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_mid_flight_crash_recovery_and_missing_backup_error_cleanly() {
    use rpmx_core::state::{NewJournalEntry, StateStore};

    let base = temp_dir("rpmx-tar-crash-recovery");
    let runner = SystemRunner::default();
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    fs::create_dir_all(&paths.prefix).expect("mkdir prefix");
    let store = StateStore::with_paths(paths.state.user_db.clone(), paths.state.system_db.clone());

    // Simulate a backup directory created on disk before crash (metadata missing) and a dangling tx_journal row
    let orphan_backup = base.join("backups/incomplete");
    fs::create_dir_all(&orphan_backup).expect("mkdir orphan backup");
    store
        .record_journal(
            StateScope::User,
            &NewJournalEntry {
                source: "tarball",
                op: "install",
                target: "crashed-pkg-1.0",
                previous_ref: None,
                backup_dir: Some(orphan_backup.to_string_lossy().as_ref()),
                metadata_json: None,
                ts: 1_700_000_123,
            },
        )
        .expect("record incomplete journal entry");

    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);
    assert_eq!(
        provider
            .list(ListFilter::Installed)
            .expect("list after crash must succeed")
            .len(),
        0
    );
    assert!(
        matches!(
            provider.remove_err_probe_or_apply("crashed-pkg-1.0"),
            Err(BackendError::NotFound(_))
        ),
        "removing uncommitted package must return clean NotFound"
    );
    let rb_err = provider
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect_err("rollback against incomplete/missing backup payload must error cleanly");
    assert_ne!(
        rb_err.to_string().trim(),
        "",
        "rollback error message must be non-empty"
    );

    // Verify SQLite state remains healthy and accepts subsequent transactions cleanly
    let stage = base.join("stage/healthy-1.0");
    fs::create_dir_all(stage.join("bin")).expect("mkdir bin");
    let bin = stage.join("bin/healthy");
    fs::write(&bin, "#!/bin/sh\necho ok\n").expect("write healthy");
    #[cfg(unix)]
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod healthy");
    let tar_path = base.join("healthy-1.0.tar.gz");
    let _ = build_tar_gz(stage.parent().expect("parent"), &tar_path);

    provider
        .apply(&MutatingOp::Install {
            target: tar_path.to_string_lossy().into_owned(),
        })
        .expect("healthy install must succeed after incomplete crash state");
    assert_eq!(
        provider
            .list(ListFilter::Installed)
            .expect("list healthy")
            .len(),
        1
    );

    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
trait RemoveHelper {
    fn remove_err_probe_or_apply(
        &self,
        pkg: &str,
    ) -> Result<rpmx_core::adapter::ActionOutcome, BackendError>;
}

#[cfg(feature = "provider-tarball")]
impl RemoveHelper for TarballProvider<'_> {
    fn remove_err_probe_or_apply(
        &self,
        pkg: &str,
    ) -> Result<rpmx_core::adapter::ActionOutcome, BackendError> {
        self.apply(&MutatingOp::Remove {
            pkg: pkg.to_owned(),
            delete_data: false,
        })
    }
}

#[cfg(all(unix, feature = "provider-tarball"))]
#[test]
fn tarball_unwritable_prefix_refuses_atomically_preserving_existing_binary() {
    use rpmx_core::adapter::is_effective_root;

    struct PermsRestore(PathBuf);
    impl Drop for PermsRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    if is_effective_root() {
        return;
    }

    let base = temp_dir("rpmx-tar-0555");
    let runner = SystemRunner::default();
    let paths = TarballPaths {
        prefix: base.join("prefix"),
        state: StatePaths {
            user_db: base.join("user.db"),
            system_db: base.join("sys.db"),
        },
    };
    let provider = TarballProvider::with_paths(StateScope::User, paths.clone(), None, &runner);

    let stage1 = base.join("stage1/permtool-1.0");
    fs::create_dir_all(stage1.join("bin")).expect("mkdir s1 bin");
    let bin1 = stage1.join("bin/permtool");
    fs::write(&bin1, b"#!/bin/sh\necho v1-intact\n").expect("write v1");
    fs::set_permissions(&bin1, fs::Permissions::from_mode(0o755)).expect("chmod v1");
    let tar1 = base.join("permtool-1.0.tar.gz");
    let _ = build_tar_gz(stage1.parent().expect("p1"), &tar1);

    provider
        .apply(&MutatingOp::Install {
            target: tar1.to_string_lossy().into_owned(),
        })
        .expect("v1 install");

    let stage2 = base.join("stage2/permtool-2.0");
    fs::create_dir_all(stage2.join("bin")).expect("mkdir s2 bin");
    let bin2 = stage2.join("bin/permtool");
    fs::write(&bin2, b"#!/bin/sh\necho v2-should-not-write\n").expect("write v2");
    fs::set_permissions(&bin2, fs::Permissions::from_mode(0o755)).expect("chmod v2");
    let tar2 = base.join("permtool-2.0.tar.gz");
    let _ = build_tar_gz(stage2.parent().expect("p2"), &tar2);

    let bin_dir = paths.prefix.join("bin");
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0o555 bin");
    let restore = PermsRestore(bin_dir.clone());

    let err = provider
        .apply(&MutatingOp::Install {
            target: tar2.to_string_lossy().into_owned(),
        })
        .expect_err("unwritable 0o555 bin dir must refuse write");
    assert_ne!(
        err.to_string().trim(),
        "",
        "unwritable prefix error must be non-empty"
    );

    let installed_bytes = fs::read(bin_dir.join("permtool")).expect("existing v1 binary intact");
    assert_eq!(installed_bytes, b"#!/bin/sh\necho v1-intact\n");
    let list = provider
        .list(ListFilter::Installed)
        .expect("list after fail");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "permtool-1.0");

    drop(restore);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(unix, feature = "provider-appimage", feature = "provider-tarball"))]
#[test]
fn hostile_filenames_and_leading_dash_rejection() {
    let base = temp_dir("rpmx-hostile-names");
    let runner = SystemRunner::default();
    let pwned_marker = PathBuf::from("shell-expanded-marker");
    let _ = fs::remove_file(&pwned_marker);
    let hostile_stem = "My Tool 's' \"d\" e\u{0301} $(id)-1.0";

    // 1. Hostile local tarball filename + leading '-' rejection
    let tb_paths = TarballPaths {
        prefix: base.join("tb-prefix"),
        state: StatePaths {
            user_db: base.join("tb-user.db"),
            system_db: base.join("tb-sys.db"),
        },
    };
    let tb_provider =
        TarballProvider::with_paths(StateScope::User, tb_paths.clone(), None, &runner);

    let dash_tar = base.join("-evil-1.0.tar.gz");
    fs::write(&dash_tar, b"dummy").expect("write dash tar");
    assert!(
        matches!(
            tb_provider.plan(&MutatingOp::Install {
                target: "-evil-1.0.tar.gz".to_owned(),
            }),
            Err(BackendError::UnsupportedOp(_))
        ),
        "leading dash target must be rejected"
    );
    assert!(
        matches!(
            tb_provider.apply(&MutatingOp::Install {
                target: dash_tar.to_string_lossy().into_owned(),
            }),
            Err(BackendError::UnsupportedOp(_))
        ),
        "leading dash filename stem must be rejected"
    );

    let tb_stage = base.join("tb-stage/safecmd");
    fs::create_dir_all(tb_stage.join("bin")).expect("mkdir tb bin");
    let tb_bin = tb_stage.join("bin/safecmd");
    fs::write(&tb_bin, "#!/bin/sh\necho safe\n").expect("write safecmd");
    fs::set_permissions(&tb_bin, fs::Permissions::from_mode(0o755)).expect("chmod safecmd");
    let hostile_tar = base.join(format!("{hostile_stem}.tar.gz"));
    let _ = build_tar_gz(tb_stage.parent().expect("tb parent"), &hostile_tar);

    let tar_op = MutatingOp::Install {
        target: hostile_tar.to_string_lossy().into_owned(),
    };
    let plan = tb_provider
        .plan(&tar_op)
        .expect("plan hostile tar filename");
    tb_provider
        .apply(&tar_op)
        .expect("apply hostile tar filename");
    assert!(tb_paths.prefix.join("bin/safecmd").is_file());
    assert!(
        !pwned_marker.exists(),
        "filename triggered shell expansion!"
    );
    let installed_name = plan.changes[0].name.clone();
    tb_provider
        .apply(&MutatingOp::Remove {
            pkg: installed_name,
            delete_data: false,
        })
        .expect("remove installed hostile tar");

    verify_hostile_appimage_filenames(&base, &pwned_marker, hostile_stem);

    let _ = fs::remove_dir_all(&base);
}

#[cfg(all(unix, feature = "provider-appimage"))]
fn verify_hostile_appimage_filenames(base: &Path, pwned_marker: &Path, hostile_stem: &str) {
    let ai_paths = AppImagePaths {
        appimages_dir: base.join("ai-dir"),
        applications_dir: base.join("ai-apps"),
        state: StatePaths {
            user_db: base.join("ai-user.db"),
            system_db: base.join("ai-sys.db"),
        },
    };
    let ai_runner = StubRunner::new(vec![]);
    let ai_provider = AppImageProvider::with_paths(ai_paths, false, &ai_runner);

    let dash_ai = base.join("-evil.AppImage");
    fs::write(&dash_ai, b"#!/bin/sh\n").expect("write dash AppImage");
    assert!(
        matches!(
            ai_provider.plan(&MutatingOp::Install {
                target: "-evil.AppImage".to_owned(),
            }),
            Err(BackendError::UnsupportedOp(_))
        ),
        "leading dash AppImage target must be rejected"
    );
    assert!(
        matches!(
            ai_provider.apply(&MutatingOp::Install {
                target: dash_ai.to_string_lossy().into_owned(),
            }),
            Err(BackendError::UnsupportedOp(_))
        ),
        "leading dash AppImage basename must be rejected"
    );

    let hostile_ai = base.join(format!("{hostile_stem}.AppImage"));
    fs::write(&hostile_ai, b"#!/bin/sh\necho ai-ok\n").expect("write hostile AppImage");
    let ai_op = MutatingOp::Install {
        target: hostile_ai.to_string_lossy().into_owned(),
    };
    let ai_plan = ai_provider.plan(&ai_op).expect("plan hostile AppImage");
    ai_provider.apply(&ai_op).expect("apply hostile AppImage");
    assert!(
        !pwned_marker.exists(),
        "AppImage filename triggered shell expansion!"
    );
    let listed = ai_provider.list(ListFilter::Installed).expect("list ai");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, ai_plan.changes[0].name);
    ai_provider
        .apply(&MutatingOp::Remove {
            pkg: listed[0].name.clone(),
            delete_data: false,
        })
        .expect("remove hostile AppImage");
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_rejects_remote_http_without_sha256() {
    let base = temp_dir("rpmx-tar-http");
    let state = StatePaths {
        user_db: base.join("user.db"),
        system_db: base.join("sys.db"),
    };
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(
        StateScope::User,
        TarballPaths {
            prefix: base.join("prefix"),
            state,
        },
        None,
        &runner,
    );
    let http_err = provider
        .plan(&MutatingOp::Install {
            target: "http://example.invalid/demo-1.0.tar.gz".to_owned(),
        })
        .expect_err("non-loopback http:// tarball without --sha256 must be rejected");
    assert!(
        matches!(http_err, BackendError::UnsupportedOp(_)),
        "{http_err:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
fn seed_tarball_manifest(
    store: &rpmx_core::state::StateStore,
    dir: &Path,
    name: &str,
    version: &str,
    rel_file: &str,
) -> PathBuf {
    let file_path = dir.join(rel_file);
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent).expect("mkdir seeded prefix");
    }
    fs::write(&file_path, "keep").expect("write seeded file");
    let row = rpmx_core::state::InstalledTarball {
        scope: StateScope::User,
        source: "tarball".to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        prefix: dir.to_string_lossy().into_owned(),
        sha256: None,
        uri: None,
        installed_at: 1,
    };
    let entry = rpmx_core::state::InstalledFileEntry {
        path: file_path.to_string_lossy().into_owned(),
        sha256: "0".repeat(64),
    };
    store
        .record_tarball(&row, &[entry])
        .expect("seed manifest row");
    file_path
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_rejects_tampered_prefix_on_remove() {
    let base = temp_dir("rpmx-tar-tampered");
    let state = StatePaths {
        user_db: base.join("user.db"),
        system_db: base.join("sys.db"),
    };
    let store =
        rpmx_core::state::StateStore::with_paths(state.user_db.clone(), state.system_db.clone());
    let decoy_file = seed_tarball_manifest(
        &store,
        &base.join("decoy-prefix"),
        "tampered",
        "1.0",
        "bin/keep",
    );
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(
        StateScope::User,
        TarballPaths {
            prefix: base.join("prefix"),
            state,
        },
        None,
        &runner,
    );
    let rm_err = provider
        .plan(&MutatingOp::Remove {
            pkg: "tampered".to_owned(),
            delete_data: false,
        })
        .expect_err("tampered prefix outside configured prefix must be rejected");
    assert!(
        matches!(rm_err, BackendError::UnsupportedOp(_)),
        "{rm_err:?}"
    );
    assert!(decoy_file.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_reinstall_without_backups_rejects_mismatched_previous_prefix_before_commit() {
    let base = temp_dir("rpmx-tar-prev-prefix");
    let prefix = base.join("prefix");
    let old_prefix = base.join("old-prefix");
    let state = StatePaths {
        user_db: base.join("user.db"),
        system_db: base.join("sys.db"),
    };
    let store =
        rpmx_core::state::StateStore::with_paths(state.user_db.clone(), state.system_db.clone());
    let old_bin = seed_tarball_manifest(&store, &old_prefix, "demo-1.0", "0.9", "bin/demo");

    let src_dir = base.join("src");
    fs::create_dir_all(src_dir.join("bin")).expect("mkdir src bin");
    let new_src_bin = src_dir.join("bin/demo");
    fs::write(&new_src_bin, "#!/bin/sh\necho new\n").expect("write new bin");
    #[cfg(unix)]
    fs::set_permissions(&new_src_bin, fs::Permissions::from_mode(0o755)).expect("chmod new bin");
    let archive = base.join("demo-1.0.tar.gz");
    let sha = build_tar_gz(&src_dir, &archive);

    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(
        StateScope::User,
        TarballPaths {
            prefix: prefix.clone(),
            state,
        },
        Some(sha),
        &runner,
    )
    .with_backup_policy(false, 0);

    let err = provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect_err("mismatched previous prefix must fail before committing");
    assert!(matches!(err, BackendError::UnsupportedOp(_)), "{err:?}");
    assert!(!prefix.join("bin/demo").exists());
    let (after_row, _) = store
        .find_manifest_for_source(StateScope::User, "tarball", "demo-1.0")
        .expect("read manifest")
        .expect("manifest must still exist");
    assert_eq!(after_row.version, "0.9");
    assert_eq!(after_row.prefix, old_prefix.to_string_lossy());
    assert!(old_bin.exists());
    let _ = fs::remove_dir_all(&base);
}

#[cfg(feature = "provider-tarball")]
#[test]
fn tarball_listing_validator_and_public_plan_cover_bsd_dates_and_remote_urls() {
    use rpmx_core::source::validate_tar_listing_text;

    assert!(
        validate_tar_listing_text("-rwxr-xr-x 0 user group 1024 Jan 5 2025 bin/tool\n").is_ok()
    );
    assert!(
        validate_tar_listing_text("-rwxr-xr-x 0/0 1024 2025-01-05 12:00:05 bin/tool2\n").is_ok()
    );
    assert!(validate_tar_listing_text("-rwxr-xr-x 0/0 1024 bad-date 12:00 bin/bad\n").is_err());
    assert!(validate_tar_listing_text("-rwxr-xr-x 0/0 1024 2025-01-05 12:00 ../bad\n").is_err());

    let base = temp_dir("rpmx-tar-pub-plan");
    let runner = SystemRunner::default();
    let provider = TarballProvider::with_paths(
        StateScope::User,
        TarballPaths {
            prefix: base.join("prefix"),
            state: StatePaths {
                user_db: base.join("user.db"),
                system_db: base.join("sys.db"),
            },
        },
        None,
        &runner,
    );
    assert!(matches!(
        provider.plan(&MutatingOp::Upgrade),
        Err(BackendError::UnsupportedOp(_))
    ));
    let plan = provider
        .plan(&MutatingOp::Install {
            target: "https://example.org/demo-1.0.tar.gz".to_owned(),
        })
        .expect("remote plan");
    assert!(plan.summary.contains("demo"));
    let _ = fs::remove_dir_all(&base);
}

mod xdg_trash_and_external;
