use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
#[cfg(feature = "provider-tarball")]
use std::process::Command;
use std::sync::Arc;
use std::thread;

use proptest::prelude::*;
#[cfg(feature = "provider-tarball")]
use rpmx_core::adapter::MutatingOp;
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter, DnfAdapter,
    ListFilter, RpmOstreeAdapter, ZypperAdapter,
};
use rpmx_core::config::{DownloadAccelerator, RpmxConfig, ScopeSetting};
use rpmx_core::diagnostics::{DiagnosticLogger, RedactionContext, redact_text};
use rpmx_core::distro::{SystemProbe, UpgradeMode, detect_from_probe};
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::{SourceProvider, TarballPaths, TarballProvider, validate_tar_listing_text};
#[cfg(feature = "provider-tarball")]
use rpmx_core::state::StatePaths;
use rpmx_core::state::{InstalledFileEntry, InstalledTarball, StateScope, StateStore};

struct SequenceRunner {
    outputs: RefCell<VecDeque<CommandOutput>>,
}

impl SequenceRunner {
    fn single(stdout: String) -> Self {
        Self {
            outputs: RefCell::new(VecDeque::from([CommandOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            }])),
        }
    }
}

impl CommandRunner for SequenceRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        Ok(self
            .outputs
            .borrow_mut()
            .pop_front()
            .unwrap_or(CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn fuzz_os_release_probe_never_panics(raw in "\\PC{0,512}") {
        let _ = detect_from_probe(&SystemProbe {
            os_release_content: raw,
            ostree_booted: false,
            has_dnf5: true,
            has_transactional_update: false,
            root_read_only: false,
        });
    }

    #[test]
    fn fuzz_config_toml_parser_never_panics(raw in "\\PC{0,512}") {
        let _ = RpmxConfig::parse(&raw);
    }

    #[test]
    fn prop_config_round_trip_preserves_valid_values(
        parallel in 1u8..=20u8,
        ttl in 0u32..=1440u32,
        retention in 0u32..=20u32,
        max_backups in 0u32..=50u32,
        check_interval in 0u32..=168u32,
        scope_idx in 0usize..3usize,
        accel_idx in 0usize..3usize,
        notifications in any::<bool>(),
        ask_for_reboot in any::<bool>(),
        offline in any::<bool>(),
        require_sha256 in any::<bool>(),
        verbose in any::<bool>(),
    ) {
        let scopes = [ScopeSetting::User, ScopeSetting::System, ScopeSetting::Ask];
        let accels = [
            DownloadAccelerator::Auto,
            DownloadAccelerator::Curl,
            DownloadAccelerator::Aria2c,
        ];
        let mut cfg = RpmxConfig::default();
        cfg.downloads.parallel = parallel;
        cfg.downloads.accelerator = accels[accel_idx];
        cfg.cache_ttl_minutes = ttl;
        cfg.logs.retention = retention;
        cfg.logs.verbose = verbose;
        cfg.rollback.max_backups = max_backups;
        cfg.updates.check_interval = check_interval;
        cfg.updates.notifications = notifications;
        cfg.updates.ask_for_reboot = ask_for_reboot;
        cfg.offline = offline;
        cfg.security.require_sha256 = require_sha256;
        cfg.tarball_scope_setting = scopes[scope_idx];
        cfg.flatpak_scope_setting = scopes[scope_idx];
        cfg.flatpak_scope = scopes[scope_idx].flatpak_default();

        let toml = cfg.to_toml();
        let reparsed = RpmxConfig::parse(&toml).expect("serialized config must always parse");
        prop_assert_eq!(reparsed, cfg);
    }

    #[test]
    fn fuzz_zypper_xml_and_snapper_csv_never_panic(raw in "\\PC{0,512}") {
        let xml_runner = SequenceRunner::single(raw.clone());
        let zypper = ZypperAdapter::new(UpgradeMode::Dup, &xml_runner);
        let _ = zypper.search("test");
        let _ = zypper.search_provides("test");
        let _ = zypper.sources_list();

        let hist_runner = SequenceRunner::single(raw);
        let zypper_hist = ZypperAdapter::new(UpgradeMode::Up, &hist_runner);
        let _ = zypper_hist.history();
    }

    #[test]
    fn fuzz_dnf_parsers_never_panic(raw in "\\PC{0,512}") {
        for use_dnf5 in [true, false] {
            let runner_search = SequenceRunner::single(raw.clone());
            let _ = DnfAdapter::new(use_dnf5, &runner_search).search("test");

            let runner_provides = SequenceRunner::single(raw.clone());
            let _ = DnfAdapter::new(use_dnf5, &runner_provides).search_provides("/usr/bin/test");

            let runner_info = SequenceRunner::single(raw.clone());
            let _ = DnfAdapter::new(use_dnf5, &runner_info).info("test");

            let runner_list = SequenceRunner::single(raw.clone());
            let _ = DnfAdapter::new(use_dnf5, &runner_list).list(ListFilter::Installed);

            let runner_hist = SequenceRunner::single(raw.clone());
            let _ = DnfAdapter::new(use_dnf5, &runner_hist).history();
        }
    }

    #[test]
    fn fuzz_rpm_ostree_json_never_panics(raw in "\\PC{0,512}") {
        let r1 = SequenceRunner::single(raw.clone());
        let _ = RpmOstreeAdapter::new(&r1).history();
        let r2 = SequenceRunner::single(raw);
        let _ = RpmOstreeAdapter::new(&r2).list(ListFilter::Installed);
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn fuzz_tar_listing_validator_never_panics_and_rejects_unsafe_types(
        raw in "\\PC{0,384}",
        bad_kind in prop_oneof![
            Just('h'),
            Just('b'),
            Just('c'),
            Just('p'),
            Just('s'),
            Just('D'),
            Just('S'),
        ],
    ) {
        let _ = validate_tar_listing_text(&raw);
        let hostile = format!("{bad_kind}rwxr-xr-x root/root 0 2026-01-01 00:00 bin/evil\n");
        prop_assert!(validate_tar_listing_text(&hostile).is_err());
    }

    #[test]
    fn prop_redactor_scrubs_injected_secrets_across_arbitrary_unicode(
        noise_before in "\\PC{0,64}",
        noise_after in "\\PC{0,64}",
        secret in "[a-zA-Z0-9]{10,20}",
    ) {
        let ctx = RedactionContext {
            username: Some("testuser99".to_owned()),
            home_dir: Some("/home/testuser99".to_owned()),
        };
        let payload = format!(
            "{noise_before} https://testuser99:{secret}@example.invalid/repo \
             /home/testuser99/.config ghp_{secret} token={secret} {noise_after}"
        );
        let redacted = redact_text(&payload, &ctx);
        prop_assert!(!redacted.contains(&secret));
        prop_assert!(!redacted.contains("/home/testuser99"));
        prop_assert!(!redacted.contains("ghp_"));
    }

    #[test]
    fn fuzz_v1_event_envelope_and_history_never_panic(
        raw in "\\PC{0,512}",
        id in "[a-zA-Z0-9._:-]{1,24}",
        source in prop::option::of("[a-z0-9-]{1,16}"),
        rollback_id in prop::option::of("[0-9.]{1,16}"),
    ) {
        use rpmx_core::adapter::HistoryRecord;
        use rpmx_core::events::{Event, EventEnvelope};

        if let Ok(env) = serde_json::from_str::<EventEnvelope>(&raw) {
            let encoded = serde_json::to_string(&env).expect("re-serialize v1 envelope");
            prop_assert!(encoded.contains("\"event\""));
        }
        if let Ok(rec) = serde_json::from_str::<HistoryRecord>(&raw) {
            let _ = serde_json::to_string(&rec);
        }

        let record = HistoryRecord {
            id,
            timestamp: Some("2026-12-03T00:00:00Z".to_owned()),
            command: raw.clone(),
            summary: Some(raw),
            source,
            rollback_id,
        };
        let wrapped = EventEnvelope::now(Event::Item {
            kind: "history-entry".to_owned(),
            data: serde_json::to_value(&record).expect("history json"),
        });
        let wire = serde_json::to_string(&wrapped).expect("wire json");
        let parsed: EventEnvelope = serde_json::from_str(&wire).expect("parse wire json");
        prop_assert_eq!(parsed.event, "v1");
    }
}

struct StressTemp {
    dir: PathBuf,
}

impl StressTemp {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rpmx-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create stress dir");
        Self { dir }
    }
}

impl Drop for StressTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(feature = "provider-tarball")]
struct NoopRunner;

#[cfg(feature = "provider-tarball")]
impl CommandRunner for NoopRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        let out = Command::new(&req.program)
            .args(&req.args)
            .output()
            .map_err(|e| BackendError::Io(e.to_string()))?;
        Ok(CommandOutput {
            exit_code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

#[cfg(feature = "provider-tarball")]
#[test]
fn stress_5000_file_tarbomb_validates_installs_and_removes_cleanly() {
    let tmp = StressTemp::new("5k-tarball");
    let src_root = tmp.dir.join("payload");
    let bin_dir = src_root.join("bin");
    let share_dir = src_root.join("share/tool-5k");
    fs::create_dir_all(&bin_dir).expect("create bin");
    fs::create_dir_all(&share_dir).expect("create share");
    let exe = bin_dir.join("tool-5k");
    fs::write(&exe, b"#!/bin/sh\necho ok\n").expect("write exe");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }

    for i in 0..4999 {
        let p = share_dir.join(format!("f-{i:04}.txt"));
        fs::write(&p, b"ok\n").expect("write payload file");
    }

    let archive = tmp.dir.join("tool-5k-1.0.tar.gz");
    let tar_status = Command::new("tar")
        .args(["-czf", &archive.to_string_lossy(), "-C"])
        .arg(&src_root)
        .args(["bin", "share"])
        .status()
        .expect("build 5k archive");
    assert!(tar_status.success());

    let prefix = tmp.dir.join("user-prefix");
    let paths = TarballPaths {
        prefix: prefix.clone(),
        state: StatePaths {
            user_db: tmp.dir.join("user-state.db"),
            system_db: tmp.dir.join("sys-state.db"),
        },
    };
    let runner = NoopRunner;
    let provider = TarballProvider::with_paths(StateScope::User, paths, None, &runner);

    let installed = provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect("install 5k-file tarball");
    assert!(installed.summary.contains("5000"), "{}", installed.summary);
    assert!(prefix.join("bin/tool-5k").is_file());
    assert!(prefix.join("share/tool-5k/f-4998.txt").is_file());

    let removed = provider
        .apply(&MutatingOp::Remove {
            pkg: "tool-5k-1.0".to_owned(),
            delete_data: false,
        })
        .expect("remove 5k-file tarball");
    assert!(removed.summary.contains("5000"), "{}", removed.summary);
    assert!(!prefix.join("bin/tool-5k").exists());
    assert!(!prefix.join("share/tool-5k/f-4998.txt").exists());
    assert!(!prefix.join("share/tool-5k").exists());
}

#[cfg(feature = "provider-tarball")]
#[test]
fn fault_partial_tarball_install_cleans_up_copied_files_on_failure() {
    let tmp = StressTemp::new("partial-tar");
    let src_root = tmp.dir.join("src");
    let bin_dir = src_root.join("bin");
    let share_dir = src_root.join("share/partial-app");
    fs::create_dir_all(&bin_dir).expect("create bin");
    fs::create_dir_all(&share_dir).expect("create share");
    let exe = bin_dir.join("partial-app");
    fs::write(&exe, b"#!/bin/sh\nexit 0\n").expect("write exe");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }
    fs::write(share_dir.join("data.txt"), b"data").expect("write data");

    let archive = tmp.dir.join("partial-app-1.0.tar.gz");
    let tar_status = Command::new("tar")
        .args(["-czf", &archive.to_string_lossy(), "-C"])
        .arg(&src_root)
        .args(["bin", "share"])
        .status()
        .expect("pack tarball");
    assert!(tar_status.success());

    let prefix = tmp.dir.join("prefix");
    fs::create_dir_all(prefix.join("share/partial-app/data.txt")).expect("create collision dir");

    let paths = TarballPaths {
        prefix: prefix.clone(),
        state: StatePaths {
            user_db: tmp.dir.join("user-state.db"),
            system_db: tmp.dir.join("sys-state.db"),
        },
    };
    let runner = NoopRunner;
    let provider = TarballProvider::with_paths(StateScope::User, paths, None, &runner);

    let err = provider
        .apply(&MutatingOp::Install {
            target: archive.to_string_lossy().into_owned(),
        })
        .expect_err("mid-copy collision must fail");
    assert!(matches!(err, BackendError::Io(_)), "got {err:?}");
    assert!(!prefix.join("bin/partial-app").exists());
    assert!(!prefix.join("bin").exists());
}

#[test]
fn stress_concurrent_sqlite_and_rotated_logs_do_not_deadlock_or_corrupt() {
    let tmp = StressTemp::new("concurrent-db-log");
    let user_db = tmp.dir.join("user.db");
    let sys_db = tmp.dir.join("sys.db");
    let logger = Arc::new(DiagnosticLogger::new(
        tmp.dir.join("logs"),
        4,
        180,
        RedactionContext {
            username: Some("stressuser".to_owned()),
            home_dir: Some("/home/stressuser".to_owned()),
        },
    ));

    let mut handles = Vec::new();
    for worker in 0..8 {
        let udb = user_db.clone();
        let sdb = sys_db.clone();
        let l = Arc::clone(&logger);
        handles.push(thread::spawn(move || {
            let store = StateStore::with_paths(udb, sdb);
            for step in 0..10 {
                let pkg = format!("pkg-{worker}-{step}");
                let manifest = InstalledTarball {
                    scope: StateScope::User,
                    source: "tarball".to_owned(),
                    name: pkg.clone(),
                    version: "1.0".to_owned(),
                    prefix: "/tmp".to_owned(),
                    sha256: None,
                    uri: None,
                    installed_at: 1_700_000_000,
                };
                let files = [InstalledFileEntry {
                    path: format!("/tmp/x/{pkg}"),
                    sha256: "deadbeef".to_owned(),
                }];
                store
                    .record_tarball(&manifest, &files)
                    .expect("concurrent sqlite write should succeed");
                let _ = store.list_tarballs(Some(StateScope::User)).expect("read");
                l.append(
                    "INFO",
                    &format!(
                        "worker={worker} step={step} /home/stressuser token=tok_{worker}_{step}"
                    ),
                )
                .expect("concurrent log append should succeed");
            }
        }));
    }
    for h in handles {
        h.join().expect("worker joined");
    }

    let store = StateStore::with_paths(user_db, sys_db);
    let pkgs = store
        .list_tarballs(Some(StateScope::User))
        .expect("list persisted");
    assert_eq!(pkgs.len(), 80);

    let log_files = logger.list_log_files();
    assert_ne!(log_files, Vec::<std::path::PathBuf>::new());
    assert!(log_files.len() <= 4);
    for line in logger.read_recent_lines(200) {
        assert!(!line.contains("stressuser"));
        assert!(!line.contains("tok_"));
    }
}

#[test]
fn soak_25000_package_parsers_events_and_sqlite_journal_throughput() {
    use std::fmt::Write as _;
    use std::time::{Duration, Instant};

    use rpmx_core::events::{Event, EventEnvelope, PlannedChange};
    use rpmx_core::state::NewJournalEntry;

    let mut dnf_buf = String::with_capacity(25_000 * 32);
    let mut zyp_buf = String::with_capacity(25_000 * 64);
    zyp_buf.push_str("<stream><search-result><solvable-list>");
    for i in 0..25_000 {
        let _ = writeln!(dnf_buf, "pkg-{i:05}.x86_64 : Soak test tool {i}");
        let _ = write!(
            zyp_buf,
            "<solvable status=\"available\" name=\"zpkg-{i:05}\" edition=\"1.0-{i}\" summary=\"Soak {i}\"/>"
        );
    }
    zyp_buf.push_str("</solvable-list></search-result></stream>");

    let t0 = Instant::now();
    let dnf_hits = DnfAdapter::new(false, &SequenceRunner::single(dnf_buf))
        .search("pkg")
        .expect("25k dnf parse");
    assert_eq!(dnf_hits.len(), 25_000);

    let zyp_hits = ZypperAdapter::new(UpgradeMode::Dup, &SequenceRunner::single(zyp_buf))
        .search("zpkg")
        .expect("25k zypper xml parse");
    assert_eq!(zyp_hits.len(), 25_000);

    for i in 0..25_000_u32 {
        let env = EventEnvelope::now(Event::Item {
            kind: "package".to_owned(),
            data: serde_json::to_value(PlannedChange {
                action: "list".to_owned(),
                name: format!("pkg-{i:05}"),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
            })
            .expect("json"),
        });
        let raw = serde_json::to_string(&env).expect("ser");
        let parsed: EventEnvelope = serde_json::from_str(&raw).expect("de");
        assert_eq!(parsed.event, "v1");
    }

    let tmp = StressTemp::new("25k-journal");
    let store = StateStore::with_paths(tmp.dir.join("u.db"), tmp.dir.join("s.db"));
    for i in 0..250 {
        let _ = store
            .record_journal(
                StateScope::User,
                &NewJournalEntry {
                    source: "flatpak",
                    op: "update",
                    target: &format!("org.example.App{i}"),
                    previous_ref: Some("deadbeef1234"),
                    backup_dir: None,
                    metadata_json: None,
                    ts: 1_700_000_000 + i,
                },
            )
            .expect("journal insert");
    }
    assert_eq!(
        store
            .list_journal(Some(StateScope::User), Some("flatpak"))
            .expect("list journal")
            .len(),
        250
    );

    let elapsed = t0.elapsed();
    eprintln!("soak_25000 elapsed: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(20),
        "25k parser/event soak exceeded budget: {elapsed:?}"
    );
}
