use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::common::{MockResponse, StubRunner, ok};
use rpmx_core::adapter::dnf_solver::{
    DnfRemovePlan, format_dnf_remove_summary, parse_dnf_freed_space_line, parse_dnf_remove_output,
    parse_dnf_userinstalled,
};
use rpmx_core::adapter::ostree_overrides::{OstreeOverrideOp, build_ostree_overrides_summary};
use rpmx_core::adapter::protection::{
    ensure_cascade_unprotected, ensure_not_protected_package, is_protected_system_package,
    normalize_rpm_package_name,
};
use rpmx_core::adapter::zypper_solver::{
    format_bytes_iec, format_zypper_remove_summary, parse_zypper_remove_xml,
    parse_zypper_unneeded_xml, parse_zypper_user_installed,
};
use rpmx_core::adapter::{
    ActionOutcome, BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter,
    DnfAdapter, HistoryRecord, ListFilter, MutatingOp, PackageDetails, PackageSummary, RepoSource,
    RpmOstreeAdapter, TransactionalUpdateAdapter, ZypperAdapter, has_pending_unbooted_snapshot,
};
use rpmx_core::distro::{PackageManager, UpgradeMode};
use rpmx_core::events::PlannedChange;

fn test_tmp_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/rpmx-test-tmp")
        .join(format!("part1a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test tmp dir");
    fs::canonicalize(&dir).unwrap_or(dir)
}

const PROTECTED_TARGETS: &[&str] = &[
    "rpmx",
    "rpmx-gui",
    "yapa",
    "systemd",
    "systemd-libs",
    "systemd-udev",
    "glibc",
    "kernel",
    "kernel-core",
    "kernel-modules",
    "kernel-default",
    "grub2-common",
    "grub2-efi-x64",
    "shim-x64",
    "dbus-broker",
    "dbus-daemon",
    "rpm",
    "dnf",
    "dnf5",
    "zypper",
    "rpm-ostree",
    "transactional-update",
    "polkit",
    "sudo",
    "bash",
    "coreutils",
    "gnome-shell",
    "mutter",
    "plasmashell",
    "kwin-wayland",
    "systemd-256.8-1.fc41.x86_64",
    "BASH.x86_64",
];

#[test]
fn protection_blocks_all_critical_packages_across_all_native_adapters() {
    let runner = StubRunner::new(vec![]);
    let dnf4 = DnfAdapter::new(false, &runner);
    let dnf5 = DnfAdapter::new(true, &runner);
    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    let ostree = RpmOstreeAdapter::new(&runner);

    let adapters: [&dyn DistroAdapter; 5] = [&dnf4, &dnf5, &zyp, &tu, &ostree];
    for adapter in adapters {
        for &target in PROTECTED_TARGETS {
            let op = MutatingOp::Remove {
                pkg: target.to_owned(),
                delete_data: false,
            };
            assert!(matches!(
                adapter.plan(&op),
                Err(BackendError::UnsupportedOp(_))
            ));
            assert!(matches!(
                adapter.apply(&op),
                Err(BackendError::UnsupportedOp(_))
            ));
            let batch = vec!["ripgrep".to_owned(), target.to_owned()];
            assert!(matches!(
                adapter.plan_remove_many(&batch),
                Err(BackendError::UnsupportedOp(_))
            ));
            assert!(matches!(
                adapter.apply_remove_many(&batch),
                Err(BackendError::UnsupportedOp(_))
            ));
        }
    }
    assert_eq!(runner.calls(), Vec::new());
    assert_eq!(
        normalize_rpm_package_name("0:glibc-2.40-1.fc41.x86_64"),
        "glibc"
    );
    assert!(!is_protected_system_package("rpmfusion-free-release"));
    assert!(ensure_not_protected_package("rpmfusion-free-release").is_ok());
    assert!(ensure_cascade_unprotected(&["ok".into()], &[]).is_ok());
}

#[test]
fn dnf_solver_preview_enriches_plan_and_blocks_protected_cascades() {
    let cascade_safe = "\
================================================================================
 Package                 Arch      Version           Repository        Size
================================================================================
Removing:
 ripgrep                 x86_64    14.1.1-1.fc40     @updates          4.5 M
Removing dependent packages:
 ripgrep-zsh             noarch    14.1.1-1.fc40     @updates          20 k
Removing unused dependencies:
 oniguruma               x86_64    6.9.9-2.fc40      @fedora           600 k

Transaction Summary
================================================================================
Remove  3 Packages

Freed space: 5.1 M
Operation aborted.
";
    let cascade_protected = "\
Removing:
 network-applet          x86_64    1.0-1.fc41        updates           1.0 MiB
Removing dependent packages:
 gnome-shell             x86_64    47.0-1.fc41       updates          12.0 MiB
Removing:
 2 packages
After this operation, 13 MiB of disk space will be freed.
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf",
            expect_args_contain: &["remove", "--assumeno", "ripgrep"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: cascade_safe.to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf",
            expect_args_contain: &["remove", "--assumeno", "network-applet"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: cascade_protected.to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf",
            expect_args_contain: &["remove", "--assumeno", "network-applet"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: cascade_protected.to_owned(),
                stderr: String::new(),
            },
        },
    ]);

    let dnf4 = DnfAdapter::new(false, &runner);
    let plan = dnf4
        .plan(&MutatingOp::Remove {
            pkg: "ripgrep".to_owned(),
            delete_data: false,
        })
        .expect("dnf4 remove plan");
    assert_eq!(plan.changes.len(), 3);
    assert!(plan.summary.contains("1 dependent"));
    assert!(plan.summary.contains("1 unused"));
    assert!(plan.summary.contains("5.1 M"));

    let bad_op = MutatingOp::Remove {
        pkg: "network-applet".to_owned(),
        delete_data: false,
    };
    assert!(matches!(
        dnf4.plan(&bad_op),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        dnf4.apply(&bad_op),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn dnf_batch_remove_falls_back_on_minimal_mock_and_rejects_empty() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "--assumeno", "fd", "bat"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: "Operation aborted.\n".to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "--assumeno", "fd", "bat"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: "Operation aborted.\n".to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "-y", "fd", "bat"],
            expect_elevate: Some(true),
            output: ok("Complete!\n"),
        },
    ]);
    let dnf5 = DnfAdapter::new(true, &runner);
    let batch_plan = dnf5
        .plan_remove_many(&["fd".to_owned(), "bat".to_owned()])
        .expect("minimal mock batch fallback");
    assert_eq!(batch_plan.changes.len(), 2);
    assert_eq!(batch_plan.changes[0].name, "fd");
    assert_eq!(batch_plan.changes[1].name, "bat");

    let batch_apply = dnf5
        .apply_remove_many(&["fd".to_owned(), "bat".to_owned()])
        .expect("batch apply");
    assert_eq!(batch_apply.changes.len(), 2);
    assert!(matches!(
        dnf5.plan_remove_many(&[]),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn dnf_user_installed_and_autoremove_cover_orphans_empty_and_protected_guard() {
    let orphan_table = "\
Removing unused dependencies:
 libunused1 x86_64 1.0-1.fc41 updates 500 KiB
 libunused2 noarch 2.0-1.fc41 fedora 100 KiB
Transaction Summary:
 Removing: 2 packages
After this operation, 600 KiB will be freed.
";
    let protected_orphan = "\
Removing unused dependencies:
 kernel-core x86_64 6.12.1-1.fc41 updates 80 MiB
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "repoquery", "--userinstalled", "--qf"],
            expect_elevate: Some(false),
            output: ok("ripgrep\nbat.x86_64\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "repoquery", "--userinstalled", "--qf"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "cache miss".to_owned(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "--assumeno"],
            expect_elevate: Some(false),
            output: ok("Nothing to do.\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "--assumeno"],
            expect_elevate: Some(false),
            output: ok("Nothing to do.\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "--assumeno"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: orphan_table.to_owned(),
                stderr: "Last metadata check\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "--assumeno"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: orphan_table.to_owned(),
                stderr: "Last metadata check\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "-y"],
            expect_elevate: Some(true),
            output: ok("Complete!\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["autoremove", "--assumeno"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: protected_orphan.to_owned(),
                stderr: String::new(),
            },
        },
    ]);

    let dnf5 = DnfAdapter::new(true, &runner).with_offline(true);
    assert_eq!(
        dnf5.user_installed_packages(),
        Some(HashSet::from(["ripgrep".to_owned(), "bat".to_owned()]))
    );
    assert_eq!(dnf5.user_installed_packages(), None);

    let empty_plan = dnf5.plan_autoremove().expect("empty autoremove plan");
    assert_eq!(empty_plan.changes, Vec::<PlannedChange>::new());
    let empty_apply = dnf5.apply_autoremove().expect("empty autoremove apply");
    assert_eq!(empty_apply.changes, Vec::<PlannedChange>::new());

    let orphan_plan = dnf5.plan_autoremove().expect("orphan plan");
    assert_eq!(orphan_plan.changes.len(), 2);
    assert!(orphan_plan.summary.contains("600 KiB"));
    assert_eq!(
        dnf5.apply_autoremove().expect("orphan apply").changes.len(),
        2
    );
    assert!(matches!(
        dnf5.plan_autoremove(),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn zypper_solver_preview_and_exit5_rpm_fallback_enforce_protection() {
    let xml_ok = r#"<?xml version='1.0'?>
<stream><install-summary space-usage-diff="-3145728"><to-remove>
<solvable type="package" name="ripgrep" edition="14.1.1-1.1"/>
<solvable type="package" name="ripgrep-doc" edition="14.1.1-1.1"/>
</to-remove></install-summary></stream>"#;
    let xml_protected = r#"<stream><to-remove><solvable name="foo"/><solvable name="polkit"/></to-remove></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "ripgrep",
            ],
            expect_elevate: Some(false),
            output: ok(xml_ok),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "rm", "--dry-run", "foo"],
            expect_elevate: Some(false),
            output: ok(xml_protected),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "rm", "--dry-run", "foo"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 5,
                stdout: String::new(),
                stderr: "Root privileges are required to run this command.\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--qf", "--", "foo"],
            expect_elevate: Some(false),
            output: ok("foo\t1.0-1\t1024\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--qf", "--", "foo"],
            expect_elevate: Some(false),
            output: ok("systemd\t256-1\t4096\n"),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "rm", "--dry-run", "foo"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 5,
                stdout: String::new(),
                stderr: "Root privileges are required.\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--qf", "--", "foo"],
            expect_elevate: Some(false),
            output: ok("foo\t1.0-1\t1024\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--qf", "--", "foo"],
            expect_elevate: Some(false),
            output: ok("foo-plugin\t1.0-1\t2048\n"),
        },
    ]);

    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let plan = zyp
        .plan(&MutatingOp::Remove {
            pkg: "ripgrep".to_owned(),
            delete_data: false,
        })
        .expect("zypper xml remove plan");
    assert_eq!(plan.changes.len(), 2);
    assert!(plan.summary.contains("3.0 MiB"));

    let foo_rm = MutatingOp::Remove {
        pkg: "foo".to_owned(),
        delete_data: false,
    };
    assert!(matches!(
        zyp.apply(&foo_rm),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        zyp.plan(&foo_rm),
        Err(BackendError::UnsupportedOp(_))
    ));

    let fb_plan = zyp.plan(&foo_rm).expect("safe exit 5 rpm fallback");
    assert_eq!(fb_plan.changes.len(), 2);
    assert!(fb_plan.summary.contains("3.0 KiB"));
}

#[test]
fn zypper_user_installed_and_unneeded_autoremove_work_cleanly() {
    let user_table = "\
S  | Repository              | Name    | Version    | Arch
---+-------------------------+---------+------------+-------
i+ | openSUSE-Tumbleweed-Oss | bat     | 0.24.0-1.1 | x86_64
i  | openSUSE-Tumbleweed-Oss | libgit2 | 1.8.0-1.1  | x86_64
";
    let unneeded_xml = "\
<?xml version='1.0'?>
<stream>
<message type=\"info\">Loading repository data...</message>
<message type=\"info\">Reading installed packages...</message>
S  | Repository              | Name      | Version   | Arch
---+-------------------------+-----------+-----------+-------
i  | openSUSE-Tumbleweed-Oss | liborphan | 1.0-1.1   | x86_64
</stream>
";
    let orphan_rm_xml = r#"<stream><to-remove><solvable name="liborphan" edition="1.0-1.1" size="1024"/></to-remove></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--no-refresh",
                "packages",
                "--installed-only",
            ],
            expect_elevate: Some(false),
            output: ok(user_table),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "packages", "--unneeded"],
            expect_elevate: Some(false),
            output: ok(unneeded_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "liborphan",
            ],
            expect_elevate: Some(false),
            output: ok(orphan_rm_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "packages", "--unneeded"],
            expect_elevate: Some(false),
            output: ok(unneeded_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "liborphan",
            ],
            expect_elevate: Some(false),
            output: ok(orphan_rm_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "rm", "-y", "liborphan"],
            expect_elevate: Some(true),
            output: ok(""),
        },
    ]);

    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    assert_eq!(
        zyp.user_installed_packages(),
        Some(HashSet::from(["bat".to_owned()]))
    );
    let auto_plan = zyp.plan_autoremove().expect("autoremove plan");
    assert_eq!(auto_plan.changes.len(), 1);
    assert_eq!(auto_plan.changes[0].name, "liborphan");
    assert_eq!(
        zyp.apply_autoremove()
            .expect("autoremove apply")
            .changes
            .len(),
        1
    );
}

#[test]
fn zypper_autoremove_enforces_cascade_protection_on_live_table_output() {
    let live_unneeded = "\
<?xml version='1.0'?>
<stream>
<message type=\"info\">Loading repository data...</message>
<message type=\"info\">Reading installed packages...</message>
S  | Repository              | Name   | Version   | Arch
---+-------------------------+--------+-----------+-------
i  | openSUSE-Tumbleweed-Oss | libjq1 | 1.8.2-3.2 | x86_64
</stream>
";
    let libjq_rm_xml = r#"<stream><to-remove><solvable name="libjq1" edition="1.8.2-3.2" size="1024"/></to-remove></stream>"#;
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "packages", "--unneeded"],
            expect_elevate: Some(false),
            output: ok(live_unneeded),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "rm", "--dry-run", "libjq1"],
            expect_elevate: Some(false),
            output: ok(libjq_rm_xml),
        },
    ]);
    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let plan = zyp.plan_autoremove().expect("live libjq1 autoremove");
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.changes[0].name, "libjq1");
    assert_eq!(plan.changes[0].version.as_deref(), Some("1.8.2-3.2"));
}

#[test]
fn transactional_update_continue_flag_honors_pending_snapshot_and_omits_on_rollback() {
    let pending_csv = "number,default,active\n0,no,no\n11,no,yes\n12,yes,no\n";
    let positional_pending = "11,yes,no\n12,no,yes\n";

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok(pending_csv),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &[
                "--non-interactive",
                "--continue",
                "pkg",
                "install",
                "-y",
                "ripgrep",
            ],
            expect_elevate: Some(true),
            output: ok("Reboot required\n"),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok(positional_pending),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "--continue", "dup"],
            expect_elevate: Some(true),
            output: ok("Reboot required\n"),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "rollback", "11"],
            expect_elevate: Some(true),
            output: ok("Reboot required\n"),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok(pending_csv),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "bat",
                "fd",
            ],
            expect_elevate: Some(false),
            output: ok(""),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &[
                "--non-interactive",
                "--continue",
                "pkg",
                "remove",
                "-y",
                "bat",
                "fd",
            ],
            expect_elevate: Some(true),
            output: ok("Reboot required\n"),
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    assert!(
        tu.apply(&MutatingOp::Install {
            target: "ripgrep".to_owned(),
        })
        .expect("pending install")
        .staged
    );
    assert!(
        tu.apply(&MutatingOp::Upgrade)
            .expect("pending upgrade")
            .staged
    );
    let rb = tu
        .apply(&MutatingOp::Rollback {
            tx_id: Some("11".to_owned()),
        })
        .expect("rollback");
    assert!(rb.staged && rb.reboot_required);
    let calls = runner.calls();
    assert!(!calls[4].args.iter().any(|a| a == "--continue"));

    let rm_many = tu
        .apply_remove_many(&["bat".to_owned(), "fd".to_owned()])
        .expect("apply remove many");
    assert!(rm_many.staged && rm_many.reboot_required);
    assert_eq!(rm_many.changes.len(), 2);
}

#[test]
fn pending_unbooted_snapshot_probe_handles_synced_missing_cols_and_errors() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok("number,active,default\n0,no,no\n12,yes,yes\n"),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok("config,subvolume,#,type,pre-#,date\nroot,/,12,single,,2026\n"),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "AccessDenied".to_owned(),
            },
        },
    ]);
    assert!(!has_pending_unbooted_snapshot(&runner));
    assert!(!has_pending_unbooted_snapshot(&runner));
    assert!(!has_pending_unbooted_snapshot(&runner));
}

const OSTREE_OVERRIDES_STATUS_JSON: &str = r#"{
  "deployments": [
    {
      "id": "dep-staged",
      "version": "41.2",
      "booted": false,
      "staged": true,
      "requested-packages": ["htop"]
    },
    {
      "id": "dep-booted",
      "version": "41.1",
      "booted": true,
      "requested-packages": ["htop"],
      "base-removals": ["firefox"],
      "base-local-replacements": ["mesa-24.2-1.fc41.x86_64"],
      "base-remote-replacements": [{"nevra": "nano-8.0-1.fc41.x86_64"}]
    },
    {
      "id": "dep-prev",
      "version": "41.0",
      "booted": false
    }
  ]
}"#;

#[test]
fn rpm_ostree_overrides_summary_parses_booted_and_staged_state() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "rpm-ostree",
        expect_args_contain: &["status", "--json"],
        expect_elevate: Some(false),
        output: ok(OSTREE_OVERRIDES_STATUS_JSON),
    }]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);
    let summary = (&adapter as &dyn DistroAdapter)
        .ostree_overrides_summary()
        .expect("overrides summary");
    assert_eq!(summary.layered_packages, vec!["htop"]);
    assert_eq!(summary.base_removals, vec!["firefox"]);
    assert_eq!(
        summary.base_local_replacements,
        vec!["mesa-24.2-1.fc41.x86_64"]
    );
    assert_eq!(
        summary.base_remote_replacements,
        vec!["nano-8.0-1.fc41.x86_64"]
    );
    assert!(summary.staged_pending && summary.rollback_available);
    let empty_sum = build_ostree_overrides_summary(&serde_json::json!({"deployments": []}));
    assert!(!empty_sum.staged_pending && !empty_sum.rollback_available);
}

#[test]
fn rpm_ostree_override_remove_enforces_base_check_and_dependents() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--", "firefox"],
            expect_elevate: Some(false),
            output: ok("firefox-132.0-1.fc41.x86_64\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--qf", "--", "firefox"],
            expect_elevate: Some(false),
            output: ok("firefox-langpacks\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--", "libfoo"],
            expect_elevate: Some(false),
            output: ok("libfoo-1.0-1.fc41.x86_64\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--qf", "--", "libfoo"],
            expect_elevate: Some(false),
            output: ok("mutter\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--", "not-in-base"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "package not-in-base is not installed".to_owned(),
            },
        },
    ]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);
    let ov_rm_plan = adapter
        .plan_ostree_override(&OstreeOverrideOp::Remove(vec!["firefox".to_owned()]))
        .expect("override remove plan");
    assert!(ov_rm_plan.staged && ov_rm_plan.reboot_required);
    assert!(ov_rm_plan.summary.contains("firefox-langpacks"));

    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Remove(vec!["libfoo".to_owned()])),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Remove(vec!["not-in-base".to_owned()])),
        Err(BackendError::NotFound(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Remove(vec!["bash".to_owned()])),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn rpm_ostree_override_replace_validates_paths_and_headers() {
    let tmp = test_tmp_dir("ostree-replace");
    let custom_rpm = tmp.join("custom-mesa-24.2-1.fc41.x86_64.rpm");
    let protected_rpm = tmp.join("systemd-256.8-1.fc41.x86_64.rpm");
    let renamed_rpm = tmp.join("innocent-looking.rpm");
    for p in [&custom_rpm, &protected_rpm, &renamed_rpm] {
        fs::write(p, b"rpm-stub").expect("write stub rpm");
    }
    let custom_s = custom_rpm.to_string_lossy().into_owned();
    let protected_s = protected_rpm.to_string_lossy().into_owned();
    let renamed_s = renamed_rpm.to_string_lossy().into_owned();

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-qp", "--qf", "--"],
            expect_elevate: Some(false),
            output: ok("custom-mesa\n"),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["override", "replace"],
            expect_elevate: Some(true),
            output: ok("Staging deployment... done\n"),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-qp", "--qf", "--"],
            expect_elevate: Some(false),
            output: ok("bash\n"),
        },
    ]);

    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(protected_s)),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace("/no/such/pkg.rpm".to_owned())),
        Err(BackendError::NotFound(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace("/no/such/pkg.txt".to_owned())),
        Err(BackendError::UnsupportedOp(_))
    ));

    let rep_apply = adapter
        .apply_ostree_override(&OstreeOverrideOp::Replace(custom_s.clone()))
        .expect("override replace apply");
    assert!(rep_apply.staged && rep_apply.reboot_required);
    let calls = runner.calls();
    assert!(calls[1].args.contains(&custom_s));
    assert!(!calls[1].args.iter().any(|a| a == "-C" || a == "-y"));

    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(renamed_s)),
        Err(BackendError::UnsupportedOp(_))
    ));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn rpm_ostree_override_reset_and_batch_remove_work_cleanly() {
    let status_json = r#"{
      "deployments": [{
        "id": "dep-booted",
        "version": "41.1",
        "booted": true,
        "requested-packages": ["htop", "ripgrep"],
        "base-local-replacements": ["mesa-24.2-1.fc41.x86_64"]
      }]
    }"#;
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["override", "reset", "mesa"],
            expect_elevate: Some(true),
            output: ok("Staging deployment... done\n"),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--"],
            expect_elevate: Some(false),
            output: ok("mutter\n"),
        },
    ]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);
    assert!(
        adapter
            .apply_ostree_override(&OstreeOverrideOp::Reset(vec!["mesa".to_owned()]))
            .expect("override reset apply")
            .staged
    );
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Reset(vec!["not-overridden".to_owned()])),
        Err(BackendError::NotFound(_))
    ));
    assert!(matches!(
        adapter.apply_remove_many(&["htop".to_owned(), "ripgrep".to_owned()]),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn transactional_update_delegates_user_installed_autoremove_and_missing_zypper_fallback() {
    let tu_missing_zyp = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &DummyMissingRunner);
    assert_eq!(tu_missing_zyp.user_installed_packages(), None);
    assert!(!has_pending_unbooted_snapshot(&DummyMissingRunner));

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "packages", "--unneeded"],
            expect_elevate: Some(false),
            output: ok(
                r#"<stream><package-list><package name="liborphan"/></package-list></stream>"#,
            ),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "liborphan",
            ],
            expect_elevate: Some(false),
            output: ok(""),
        },
    ]);
    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    let auto_plan = tu.plan_autoremove().expect("tu autoremove plan");
    assert!(auto_plan.staged && auto_plan.reboot_required);
    assert_eq!(auto_plan.changes.len(), 1);
}

struct MinimalAdapterStub;

impl DistroAdapter for MinimalAdapterStub {
    fn backend(&self) -> PackageManager {
        PackageManager::Dnf
    }
    fn is_immutable(&self) -> bool {
        false
    }
    fn search(&self, _q: &str) -> Result<Vec<PackageSummary>, BackendError> {
        Ok(Vec::new())
    }
    fn info(&self, _p: &str) -> Result<PackageDetails, BackendError> {
        Err(BackendError::NotFound("m".into()))
    }
    fn list(&self, _f: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        Ok(Vec::new())
    }
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        Ok(Vec::new())
    }
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        Ok(Vec::new())
    }
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("plan {op:?}"),
            changes: Vec::new(),
        })
    }
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        Ok(ActionOutcome {
            staged: false,
            reboot_required: false,
            summary: format!("apply {op:?}"),
            changes: Vec::new(),
        })
    }
}

struct DummyMissingRunner;

impl CommandRunner for DummyMissingRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        Err(BackendError::NotFound("no binary".into()))
    }
}

#[test]
fn distro_adapter_default_methods_cover_all_new_capabilities() {
    let stub = MinimalAdapterStub;
    assert_eq!(stub.user_installed_packages(), None);
    assert_eq!(stub.ostree_overrides_summary(), None);
    assert!(stub.plan_remove_many(&["one".into()]).is_ok());
    assert!(stub.apply_remove_many(&["one".into()]).is_ok());
    assert!(matches!(
        stub.plan_remove_many(&["a".into(), "b".into()]),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        stub.apply_remove_many(&["a".into(), "b".into()]),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        stub.plan_autoremove(),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        stub.apply_autoremove(),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        stub.plan_ostree_override(&OstreeOverrideOp::Remove(vec!["a".into()])),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        stub.apply_ostree_override(&OstreeOverrideOp::Remove(vec!["a".into()])),
        Err(BackendError::UnsupportedOp(_))
    ));
}

#[test]
fn solver_formatters_and_empty_parser_paths_work_cleanly() {
    assert_eq!(format_bytes_iec(512), "512 B");
    assert_eq!(format_bytes_iec(2048), "2.0 KiB");
    assert_eq!(format_bytes_iec(2 * 1024 * 1024), "2.0 MiB");
    assert_eq!(format_bytes_iec(2 * 1024 * 1024 * 1024), "2.0 GiB");
    assert_eq!(parse_dnf_freed_space_line("unrelated"), None);
    assert_eq!(
        format_dnf_remove_summary(&["a".into(), "b".into()], &DnfRemovePlan::default()),
        "Remove 2 packages (a, b)"
    );
    assert_eq!(
        format_zypper_remove_summary(
            &["a".into(), "b".into()],
            &parse_zypper_remove_xml("<stream><to-remove/></stream>")
        ),
        "Remove 2 packages (a, b)"
    );
    assert_eq!(
        parse_dnf_remove_output("Nothing to do.\n").changes,
        Vec::<PlannedChange>::new()
    );
    assert_eq!(parse_dnf_userinstalled(""), None);
    assert_eq!(parse_zypper_user_installed("i | dep | package\n"), None);
    assert_eq!(
        parse_zypper_unneeded_xml("<stream/>"),
        Vec::<PlannedChange>::new()
    );
    assert_eq!(
        parse_zypper_remove_xml(
            "<stream><to-remove-extra><solvable name=\"bash\"/></to-remove-extra></stream>"
        )
        .changes,
        Vec::<PlannedChange>::new()
    );
}

#[cfg(unix)]
#[test]
fn rpm_ostree_override_replace_rejects_symlink_traversal_and_failed_rpm_qp() {
    use std::os::unix::fs::symlink;

    let tmp = test_tmp_dir("ostree-replace-hardened");
    let prot_target = tmp.join("systemd-256.rpm");
    let custom_rpm = tmp.join("mesa-override.rpm");
    let link_rpm = tmp.join("innocent-link.rpm");
    fs::write(&prot_target, b"rpm").unwrap();
    fs::write(&custom_rpm, b"rpm").unwrap();
    let _ = fs::remove_file(&link_rpm);
    symlink(&prot_target, &link_rpm).unwrap();

    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "rpm",
        expect_args_contain: &["-qp", "--qf", "--"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "error: invalid rpm".to_owned(),
        },
    }]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);

    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(
            link_rpm.to_string_lossy().into_owned()
        )),
        Err(BackendError::UnsupportedOp(_))
    ));
    let trav = format!(
        "{}/../ostree-replace-hardened/mesa-override.rpm",
        tmp.display()
    );
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(trav)),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(
            custom_rpm.to_string_lossy().into_owned()
        )),
        Err(BackendError::UnsupportedOp(_))
    ));
    let _ = fs::remove_dir_all(&tmp);
}

struct ExactArgsRunner {
    calls: std::sync::Mutex<Vec<Vec<String>>>,
    outputs: std::sync::Mutex<std::collections::VecDeque<Result<CommandOutput, BackendError>>>,
}

impl ExactArgsRunner {
    fn new(outputs: Vec<Result<CommandOutput, BackendError>>) -> Self {
        Self {
            calls: std::sync::Mutex::new(Vec::new()),
            outputs: std::sync::Mutex::new(outputs.into()),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().expect("lock calls").clone()
    }
}

impl CommandRunner for ExactArgsRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.calls
            .lock()
            .expect("lock calls")
            .push(req.args.clone());
        self.outputs
            .lock()
            .expect("lock outputs")
            .pop_front()
            .expect("queued mock output")
    }
}

#[test]
fn dnf_parallel_zero_and_stderr_preview_fallbacks_work() {
    let runner = ExactArgsRunner::new(vec![
        Ok(ok("Nothing to do.\n")),
        Ok(CommandOutput {
            exit_code: 1,
            stdout: "Operation aborted.\nFreed space: 5 MiB\n".to_owned(),
            stderr: "   \n".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Removing:\n foo x86_64 1.0 updates 1 M\nOperation aborted.\n".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Removing unused dependencies:\n orphan x86_64 1.0 updates 1 M\nOperation aborted.\n".to_owned(),
        }),
        Ok(ok("")),
    ]);
    let dnf = DnfAdapter::new(true, &runner).with_parallel_downloads(0);
    dnf.plan(&MutatingOp::Install {
        target: "fd".to_owned(),
    })
    .expect("parallel 0 plan");
    assert!(
        runner.calls()[0]
            .iter()
            .any(|a| a == "--setopt=max_parallel_downloads=1")
    );
    let kept = dnf
        .plan(&MutatingOp::Remove {
            pkg: "foo".to_owned(),
            delete_data: false,
        })
        .expect("keep freed space");
    assert!(kept.summary.contains("5 MiB"));
    let from_err = dnf
        .plan(&MutatingOp::Remove {
            pkg: "foo".to_owned(),
            delete_data: false,
        })
        .expect("stderr table");
    assert_eq!(from_err.changes[0].version.as_deref(), Some("1.0"));
    assert_eq!(dnf.plan_autoremove().expect("auto stderr").changes.len(), 1);
    assert_eq!(dnf.plan_autoremove().expect("auto empty").changes, []);
}

#[test]
fn zypper_solver_covers_fractions_self_closing_and_rpm_empty_sizes() {
    assert_eq!(format_bytes_iec(1536), "1.5 KiB");
    assert_eq!(format_bytes_iec(1084), "1.1 KiB");
    let xml = r#"<stream><install-summary space-usage-diff="0"/><to-remove/><to-remove><solvable type="package" name="ok" edition="" size="2048"/><solvable name="-bad"/></to-remove></stream>"#;
    let plan = parse_zypper_remove_xml(xml);
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.changes[0].version, None);
    assert_eq!(plan.freed_space.as_deref(), Some("2.0 KiB"));
    assert_eq!(
        parse_zypper_remove_xml(r#"<stream><install-summary space-usage-diff="0"/></stream>"#)
            .freed_space,
        None
    );

    let table = "\nno pipe\ni+\ni+ |\ni+ | @System | Name | 1.0 | x86_64\ni+ | @System | bad name | 1.0 | x86_64\ni+ | @System | -flag | 1.0 | x86_64\ni+ | @System | good.x86_64 | 1.0 | x86_64\ni+ | four | cols | only\n";
    assert_eq!(
        parse_zypper_user_installed(table),
        Some(HashSet::from(["good".to_owned()]))
    );
    let unneeded = parse_zypper_unneeded_xml(
        r#"<stream><solvable name="-bad"/><solvable name="ok" edition=""/></stream>"#,
    );
    assert_eq!(unneeded.len(), 1);
    assert_eq!(unneeded[0].version, None);

    let runner = ExactArgsRunner::new(vec![
        Ok(CommandOutput {
            exit_code: 5,
            stdout: String::new(),
            stderr: "Root privileges are required to run this command.\n".to_owned(),
        }),
        Ok(ok("foo\t\t0\n")),
        Ok(ok("")),
    ]);
    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let fb = zyp
        .plan(&MutatingOp::Remove {
            pkg: "foo".to_owned(),
            delete_data: false,
        })
        .expect("empty version fallback");
    assert_eq!(fb.changes[0].version, None);
    assert!(!fb.summary.contains("frees"));
}

#[test]
fn transactional_update_covers_pending_notfound_missing_bin_and_nothing_to_do() {
    let pending = ok("number,default,active\n1,no,yes\n2,yes,no\n");
    let runner = ExactArgsRunner::new(vec![
        Ok(ok(
            "i+ | openSUSE-Tumbleweed-Oss | bat | 0.24.0-1.1 | x86_64\n",
        )),
        Ok(pending.clone()),
        Ok(CommandOutput {
            exit_code: 104,
            stdout: String::new(),
            stderr: "package bat not found".to_owned(),
        }),
        Ok(ok("Please reboot.\n")),
        Ok(ok("number,default,active\n1,yes,yes\n")),
        Ok(CommandOutput {
            exit_code: 104,
            stdout: String::new(),
            stderr: "not found".to_owned(),
        }),
        Ok(ok("number,default,active\n1,yes,yes\n")),
        Err(BackendError::NotFound(
            "mock backend binary not found".to_owned(),
        )),
        Ok(ok("Nothing to do.\n")),
        Ok(ok("number,default,active\n1,yes,yes\n")),
        Err(BackendError::NotFound("executable not found".to_owned())),
        Ok(ok("Nothing to do. Please reboot.\n")),
    ]);
    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    assert_eq!(
        tu.user_installed_packages(),
        Some(HashSet::from(["bat".into()]))
    );
    let ok_single = tu
        .apply_remove_many(&["bat".into()])
        .expect("pending ignores zypper 104");
    assert_eq!(ok_single.summary, "Remove bat (staged; reboot required)");
    for _ in 0..2 {
        assert!(matches!(
            tu.apply_remove_many(&["bat".into()]),
            Err(BackendError::NotFound(_))
        ));
    }
    let ok_many = tu
        .apply_remove_many(&["bat".into(), "fd".into()])
        .expect("nothing to do with reboot notice");
    assert!(ok_many.summary.contains("Remove 2 packages (bat, fd)"));
}

#[test]
fn ostree_adapter_covers_exit77_inactive_overrides_and_rpm_edges() {
    let no_rollback = serde_json::json!({
        "deployments": [
            { "id": "d1", "version": "41.5", "booted": false, "staged": true, "requested-packages": ["htop"] },
            { "id": "d0", "version": "41.4", "booted": true, "staged": false, "requested-packages": ["htop"] }
        ]
    });
    let no_staged = serde_json::json!({
        "deployments": [{ "id": "d0", "version": "41.4", "booted": true, "staged": false }]
    });
    let unbooted = serde_json::json!({
        "deployments": [{ "id": "d0", "version": "41.5", "booted": false, "staged": false, "requested-packages": ["htop"] }]
    });
    let staged_status = serde_json::json!({
        "deployments": [
            {"id": "d1", "version": "41.9", "booted": false, "staged": true, "requested-packages": ["ripgrep"]},
            {"id": "d0", "version": "41.8", "booted": false, "staged": false, "base-removals": ["inactive-rm"]}
        ]
    });
    let sum_nr = build_ostree_overrides_summary(&no_rollback);
    assert!(sum_nr.staged_pending && !sum_nr.rollback_available);
    assert!(!build_ostree_overrides_summary(&no_staged).staged_pending);
    let s_only = build_ostree_overrides_summary(&staged_status);
    assert!(s_only.staged_pending && s_only.rollback_available);
    assert_eq!(s_only.base_removals, vec!["inactive-rm"]);

    let runner = ExactArgsRunner::new(vec![
        Ok(CommandOutput {
            exit_code: 77,
            stdout: "Version: 41.2\n".to_owned(),
            stderr: String::new(),
        }),
        Ok(ok("Version: 41.2\n")),
        Ok(ok(
            r#"{"deployments":[{"booted":true,"requested-packages":["htop"]}]}"#,
        )),
        Ok(ok("basepkg\t\tBase summary\n")),
        Ok(ok(
            r#"{"deployments":[{"booted":true,"requested-packages":["htop"]}]}"#,
        )),
        Ok(CommandOutput {
            exit_code: 1,
            stdout: "error text\n".to_owned(),
            stderr: String::new(),
        }),
        Ok(ok(&unbooted.to_string())),
        Ok(ok("no package requires htop\n-bad\n")),
        Ok(ok("firefox-1.0\n")),
        Ok(ok("no package requires firefox\n-bad\n")),
        Ok(ok("dupdep-1.0\n")),
        Ok(ok("dep-a\ndep-a\n")),
        Ok(ok(&staged_status.to_string())),
    ]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);
    assert_eq!(adapter.list(ListFilter::Updates).expect("exit 77"), []);
    assert_eq!(
        adapter.list(ListFilter::Updates).expect("has update").len(),
        1
    );
    let listed = adapter.list(ListFilter::Installed).expect("base list");
    assert_eq!(
        (
            listed[1].scope.as_deref(),
            listed[1].version.as_ref(),
            listed[1].summary.as_deref()
        ),
        (Some("base"), None, Some("Base summary"))
    );
    assert_eq!(
        adapter
            .list(ListFilter::Installed)
            .expect("bad rpm -qa")
            .len(),
        1
    );
    let batch = adapter
        .plan_remove_many(&["htop".into()])
        .expect("fallback deployment chain");
    assert!(
        batch
            .summary
            .contains("Remove htop (staged; reboot required)")
    );
    let ov_rm = adapter
        .plan_ostree_override(&OstreeOverrideOp::Remove(vec!["firefox".into()]))
        .expect("ov rm");
    assert_eq!(ov_rm.changes[0].action, "override-remove");
    assert_eq!(
        ov_rm.summary,
        "Override remove base package(s) firefox (staged; reboot required)"
    );
    let ov_dup = adapter
        .plan_ostree_override(&OstreeOverrideOp::Remove(vec!["dupdep".into()]))
        .expect("ov dup");
    assert!(ov_dup.summary.contains("dep-a") && !ov_dup.summary.contains("dep-a, dep-a"));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Reset(vec!["inactive-rm".into()])),
        Err(BackendError::NotFound(_))
    ));
}

#[test]
fn ostree_override_replace_rejects_dir_and_empty_rpm_qp() {
    let tmp = test_tmp_dir("ostree-empty-qp");
    let dir_rpm = tmp.join("folder.rpm");
    let custom_rpm = tmp.join("mesa.rpm");
    fs::create_dir_all(&dir_rpm).expect("mkdir .rpm");
    fs::write(&custom_rpm, b"stub").expect("write rpm");
    let runner = ExactArgsRunner::new(vec![Ok(ok(""))]);
    let adapter = RpmOstreeAdapter::new(&runner);
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(
            dir_rpm.to_string_lossy().into_owned()
        )),
        Err(BackendError::UnsupportedOp(_))
    ));
    assert!(matches!(
        adapter.plan_ostree_override(&OstreeOverrideOp::Replace(
            custom_rpm.to_string_lossy().into_owned()
        )),
        Err(BackendError::UnsupportedOp(_))
    ));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn zypper_unpriv_exit5_rpm_fallback_enforces_cascade_protection() {
    let runner = ExactArgsRunner::new(vec![
        Err(BackendError::CommandFailed {
            program: "zypper".to_owned(),
            exit_code: 5,
            stderr: "Root privileges are required for this operation.".to_owned(),
        }),
        Ok(ok("demo-lib\t1.0-1.1\t4096\n")),
        Ok(ok("bash\t5.2-1.1\t1048576\n")),
    ]);
    let adapter = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let err = adapter
        .plan_remove_many(&["demo-lib".to_owned()])
        .expect_err("protected reverse dependent in rpm fallback must fail closed");
    assert!(
        matches!(&err, BackendError::UnsupportedOp(msg) if msg.contains("protected")),
        "unexpected error: {err:?}"
    );
}

#[test]
fn ostree_override_reset_allows_inactive_requested_overrides_and_rejects_unknown() {
    let status = serde_json::json!({
        "deployments": [{
            "booted": true,
            "staged": false,
            "base-removals": [],
            "base-local-replacements": [],
            "base-remote-replacements": [],
            "requested-base-local-replacements": ["foo-1.2-1.fc41.x86_64"],
            "requested-base-remote-replacements": ["bar"],
            "requested-base-removals": ["baz"]
        }]
    });
    let status_s = status.to_string();
    let runner = ExactArgsRunner::new(vec![
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
    ]);
    let adapter = RpmOstreeAdapter::new(&runner);
    for pkg in ["foo", "bar", "baz"] {
        let out = adapter
            .plan_ostree_override(&OstreeOverrideOp::Reset(vec![pkg.into()]))
            .expect("inactive requested override should be resettable");
        assert_eq!(out.changes[0].action, "override-reset");
        assert_eq!(out.changes[0].name, pkg);
    }
    let err = adapter
        .plan_ostree_override(&OstreeOverrideOp::Reset(vec!["missing-pkg".into()]))
        .expect_err("unknown package must still fail");
    assert!(matches!(err, BackendError::NotFound(_)));
}

#[test]
fn ostree_overrides_decode_real_gvariant_av_avv_and_asv_shapes() {
    let status = serde_json::json!({
        "deployments": [{
            "booted": true,
            "staged": false,
            "version": "43.20261229.0",
            "requested-packages": ["htop"],
            "base-removals": [
                ["firefox-133.0-1.fc43.x86_64", "firefox", "133.0-1.fc43", "x86_64"],
                {"name": "toolbox"}
            ],
            "base-local-replacements": [
                [
                    ["mesa-libGL-compat-24.3-1.fc43.x86_64", "mesa-libGL-compat", "24.3-1.fc43", "x86_64"],
                    ["mesa-libGL-24.2-1.fc43.x86_64", "mesa-libGL", "24.2-1.fc43", "x86_64"]
                ],
                ["twofield-1.0-1.fc43.x86_64", "spurious-second-field"],
                [{"nevra": "objstr-1.0-1.fc43.x86_64"}, "spurious-after-obj"],
                ["strobj-1.0-1.fc43.x86_64", {"nevra": "spurious-after-str"}]
            ],
            "base-remote-replacements": {
                "updates-testing": [
                    [
                        {"nevra": "nano-8.2-1.fc43.x86_64"},
                        {"nevra": "nano-8.1-1.fc43.x86_64"}
                    ]
                ],
                "fedora": [
                    "vim-minimal-9.1-1.fc43.x86_64"
                ]
            }
        }]
    });

    let summary = build_ostree_overrides_summary(&status);
    assert_eq!(
        summary.base_removals,
        vec!["firefox-133.0-1.fc43.x86_64", "toolbox"]
    );
    assert_eq!(
        summary.base_local_replacements,
        vec![
            "mesa-libGL-compat-24.3-1.fc43.x86_64",
            "twofield-1.0-1.fc43.x86_64",
            "objstr-1.0-1.fc43.x86_64",
            "strobj-1.0-1.fc43.x86_64"
        ]
    );
    assert_eq!(
        summary.base_remote_replacements,
        vec!["vim-minimal-9.1-1.fc43.x86_64", "nano-8.2-1.fc43.x86_64"]
    );

    let status_s = status.to_string();
    let runner = ExactArgsRunner::new(vec![
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
        Ok(ok(&status_s)),
    ]);
    let adapter = RpmOstreeAdapter::new(&runner);
    for pkg in ["firefox", "toolbox", "mesa-libGL", "nano", "vim-minimal"] {
        let out = adapter
            .plan_ostree_override(&OstreeOverrideOp::Reset(vec![pkg.into()]))
            .expect("real GVariant override entry should match reset");
        assert_eq!(out.changes[0].action, "override-reset");
        assert_eq!(out.changes[0].name, pkg);
    }
    for spurious in [
        "spurious-second-field",
        "spurious-after-obj",
        "spurious-after-str",
    ] {
        let err = adapter
            .plan_ostree_override(&OstreeOverrideOp::Reset(vec![spurious.into()]))
            .expect_err("2-element metadata tuple must not match spurious second element");
        assert!(matches!(err, BackendError::NotFound(_)));
    }
}
