#[path = "../common/mod.rs"]
mod common;
mod lifecycle_protection_and_solvers;

use common::{MockResponse, StubRunner, ok};
use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter, DnfAdapter,
    ListFilter, MutatingOp, RpmOstreeAdapter, ZypperAdapter, adapter_for,
};
use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

fn distro(pm: PackageManager, upgrade_mode: UpgradeMode, is_immutable: bool) -> DistroInfo {
    DistroInfo {
        id: "test".to_owned(),
        family: match pm {
            PackageManager::Dnf | PackageManager::Dnf5 | PackageManager::RpmOstree => {
                DistroFamily::Fedora
            }
            PackageManager::Zypper | PackageManager::TransactionalUpdate => DistroFamily::OpenSuse,
        },
        variant: None,
        version_id: None,
        pretty_name: "Test Distro".to_owned(),
        logo: None,
        is_immutable,
        package_manager: pm,
        upgrade_mode,
        supports_rollback: true,
    }
}

#[test]
fn dnf5_parses_search_info_list_updates_and_two_phase_install() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["search", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("Matched fields: name\nripgrep.x86_64\tLine oriented search tool\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["repoquery", "-q", "--qf", "--", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("ripgrep\tfedora\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["info", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("Name            : ripgrep\nVersion         : 14.1.1\nArchitecture    : x86_64\nRepository      : fedora\nLicense         : MIT\nSummary         : Line oriented search tool\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["check-update"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 100,
                stdout: "ripgrep.x86_64 14.1.2-1.fc41 updates\n".to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["install", "--assumeno", "ripgrep"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: "Installing:\n ripgrep x86_64 14.1.1-1.fc41 fedora 1.5 MiB\nOperation aborted.\n"
                    .to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["install", "-y", "ripgrep"],
            expect_elevate: Some(true),
            output: ok("Complete!\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );

    let hits = adapter.search("ripgrep").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "ripgrep");
    assert_eq!(
        hits[0].summary.as_deref(),
        Some("Line oriented search tool")
    );

    let details = adapter.info("ripgrep").expect("info");
    assert_eq!(details.version, "14.1.1");
    assert_eq!(details.license.as_deref(), Some("MIT"));

    let updates = adapter.list(ListFilter::Updates).expect("updates");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].name, "ripgrep");
    assert_eq!(updates[0].version.as_deref(), Some("14.1.2-1.fc41"));

    let plan = adapter
        .plan(&MutatingOp::Install {
            target: "ripgrep".to_owned(),
        })
        .expect("plan");
    assert!(!plan.reboot_required);
    assert_eq!(plan.changes[0].name, "ripgrep");

    let applied = adapter
        .apply(&MutatingOp::Install {
            target: "ripgrep".to_owned(),
        })
        .expect("apply");
    assert!(!applied.staged);
    assert!(!applied.reboot_required);
    assert_eq!(runner.calls().len(), 6);
}

#[test]
fn dnf4_uses_dnf_binary_and_maps_missing_package_to_not_found() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf",
        expect_args_contain: &["info", "nonexistent-pkg"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Error: No matching Packages to list".to_owned(),
        },
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf, UpgradeMode::Upgrade, false),
        &runner,
    );
    let err = adapter.info("nonexistent-pkg").expect_err("should fail");
    assert!(matches!(err, BackendError::NotFound(_)));
}

#[test]
fn dnf5_info_silent_exit_1_with_quiet_flag_maps_to_not_found() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["info", "-q", "SmokeTool"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
        },
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let err = adapter
        .info("SmokeTool")
        .expect_err("should map to NotFound");
    assert!(
        matches!(err, BackendError::NotFound(_)),
        "expected NotFound for silent dnf5 info -q exit 1, got {err:?}"
    );
}

#[test]
fn zypper_uses_dup_on_tumbleweed_up_on_leap_and_parses_xmlout() {
    let xml_search = r#"<?xml version='1.0'?>
<stream>
<search-result version="0.0">
<solvable-list>
<solvable status="not-installed" name="ripgrep" kind="package" edition="14.1.1-1.1" summary="Fast search tool"/>
<solvable status="installed" name="fd" kind="package" edition="10.2.0-1.1" summary="Find replacement"/>
</solvable-list>
</search-result>
</stream>"#;

    let runner_tw = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "ripgrep"],
            expect_elevate: Some(false),
            output: ok(xml_search),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "dup", "-y"],
            expect_elevate: Some(true),
            output: ok("Nothing to do.\n"),
        },
    ]);

    let tw = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner_tw,
    );
    let hits = tw.search("ripgrep").expect("xml search");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].name, "ripgrep");
    assert!(!hits[0].installed);
    assert_eq!(hits[1].name, "fd");
    assert!(hits[1].installed);

    let res = tw.apply(&MutatingOp::Upgrade).expect("dup");
    assert!(!res.reboot_required);

    let runner_leap = StubRunner::new(vec![MockResponse {
        expect_program: "zypper",
        expect_args_contain: &["--non-interactive", "up", "-y"],
        expect_elevate: Some(true),
        output: ok("Nothing to do.\n"),
    }]);
    let leap = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Up, false),
        &runner_leap,
    );
    leap.apply(&MutatingOp::Upgrade).expect("up");
}

#[test]
fn rpm_ostree_models_staged_reboot_required_and_parses_status_json() {
    let status_json = r#"{
      "deployments": [
        {
          "id": "fedora-41-abc",
          "version": "41.20241101.0",
          "timestamp": 1730419200,
          "booted": true,
          "requested-packages": ["htop", "ripgrep"]
        },
        {
          "id": "fedora-41-prev",
          "version": "41.20241030.0",
          "timestamp": 1730246400,
          "booted": false,
          "requested-packages": ["htop"]
        }
      ]
    }"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-qa", "--qf"],
            expect_elevate: Some(false),
            output: ok(
                "htop\t3.3.0-1.fc41\tProcess viewer\nbash\t5.2.32-1.fc41\tGNU Bourne Again shell\n",
            ),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["install", "vim"],
            expect_elevate: Some(true),
            output: ok("Staging deployment... done\nRun \"systemctl reboot\" to start a reboot\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    assert!(adapter.is_immutable());

    let installed = adapter.list(ListFilter::Installed).expect("installed");
    assert_eq!(installed.len(), 3);
    assert_eq!(installed[0].name, "htop");
    assert_eq!(installed[0].scope, None);
    assert_eq!(installed[1].name, "ripgrep");
    assert_eq!(installed[1].scope, None);
    assert_eq!(installed[2].name, "bash");
    assert_eq!(installed[2].scope.as_deref(), Some("base"));

    let history = adapter.history().expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].id, "fedora-41-abc");

    let out = adapter
        .apply(&MutatingOp::Install {
            target: "vim".to_owned(),
        })
        .expect("install");
    assert!(out.staged);
    assert!(out.reboot_required);
}

#[test]
fn transactional_update_delegates_queries_to_zypper_and_sets_reboot_required() {
    let xml_repos = r#"<?xml version='1.0'?>
<stream>
<repo-list>
<repo alias="repo-oss" name="Main Repository (OSS)" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>
</repo-list>
</stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(xml_repos),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok("number,active,default\n0,no,no\n1,yes,yes\n"),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "pkg", "install", "-y", "ripgrep"],
            expect_elevate: Some(true),
            output: ok("Please reboot your machine to activate the changes.\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
        &runner,
    );
    assert!(adapter.is_immutable());

    let repos = adapter.sources_list().expect("repos");
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].id, "repo-oss");
    assert!(repos[0].enabled);

    let out = adapter
        .apply(&MutatingOp::Install {
            target: "ripgrep".to_owned(),
        })
        .expect("apply");
    assert!(out.staged);
    assert!(out.reboot_required);
}

#[test]
fn contract_all_adapters_reject_missing_local_rpm_before_running_backend() {
    for (pm, mode, imm) in [
        (PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        (PackageManager::Dnf, UpgradeMode::Upgrade, false),
        (PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        (PackageManager::Zypper, UpgradeMode::Dup, false),
        (PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
    ] {
        let runner = StubRunner::new(vec![]);
        let adapter = adapter_for(&distro(pm, mode, imm), &runner);
        let err = adapter
            .plan(&MutatingOp::Install {
                target: "./definitely-missing-pkg.rpm".to_owned(),
            })
            .expect_err("missing local rpm should error before spawn");
        assert!(matches!(err, BackendError::NotFound(_)));
        assert_eq!(runner.calls(), Vec::new());
    }
}

#[test]
fn dnf5_info_parses_installed_header_release_and_multiline_description() {
    let raw = "\
Installed packages
Name            : bash
Epoch           : 0
Version         : 5.3.15
Release         : 2.fc45
Architecture    : x86_64
From repository : fedora
Summary         : The GNU Bourne Again shell
License         : GPL-3.0-or-later
Description     : The GNU Bourne Again shell (Bash) is a shell
                : interpreter compatible with sh.
Available packages
Name            : bash
Version         : 5.3.16
From repository : updates
";
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["info", "bash"],
        expect_elevate: Some(false),
        output: ok(raw),
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let details = adapter.info("bash").expect("info");
    assert!(details.installed);
    assert_eq!(details.version, "5.3.15-2.fc45");
    assert_eq!(details.repo.as_deref(), Some("fedora"));
    assert_eq!(
        details.description.as_deref(),
        Some("The GNU Bourne Again shell (Bash) is a shell interpreter compatible with sh.")
    );
}

#[test]
fn dnf5_history_parses_space_delimited_timestamp_rows() {
    let raw = "\
ID Command line                            Date and time       Action(s) Altered
 2 dnf5 --config /kiwi_dnf5.config -y --di 2026-11-28 06:47:58 E               1
 1 dnf5 --config /builddir/result/image/bu 2026-11-28 06:47:49 I             149
";
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["history", "list"],
        expect_elevate: Some(false),
        output: ok(raw),
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let records = adapter.history().expect("history");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].id, "2");
    assert_eq!(
        records[0].command,
        "dnf5 --config /kiwi_dnf5.config -y --di"
    );
    assert_eq!(records[0].timestamp.as_deref(), Some("2026-11-28 06:47:58"));
    assert_eq!(records[0].summary.as_deref(), Some("E 1"));
}

#[test]
fn dnf5_search_deduplicates_multiarch_hits() {
    let raw = "\
Matched fields: name
NearTree-devel.i686\tDevelopment tools
NearTree-devel.x86_64\tDevelopment tools
tree.x86_64\tFile system tree viewer
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["search", "tree"],
            expect_elevate: Some(false),
            output: ok(raw),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["repoquery", "-q", "--qf", "--", "NearTree-devel", "tree"],
            expect_elevate: Some(false),
            output: ok("NearTree-devel\tfedora\ntree\tfedora\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let hits = adapter.search("tree").expect("search");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].name, "NearTree-devel");
    assert_eq!(hits[1].name, "tree");
}

#[test]
fn rpm_ostree_upgrade_plan_uses_preview_and_handles_exit_77() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["upgrade", "--preview"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 77,
                stdout: "No updates available.\n".to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["upgrade"],
            expect_elevate: Some(true),
            output: ok("No upgrade available.\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let plan = adapter.plan(&MutatingOp::Upgrade).expect("upgrade preview");
    assert!(plan.staged);
    assert!(plan.reboot_required);
    assert!(!runner.calls()[0].args.iter().any(|a| a == "--dry-run"));

    let applied = adapter.apply(&MutatingOp::Upgrade).expect("upgrade apply");
    assert!(applied.staged);
}

#[test]
fn rpm_ostree_install_remove_rollback_plan_avoids_privileged_update_deployment() {
    let status_json = r#"{
      "deployments": [
        {
          "id": "fedora-41-abc",
          "version": "41.20241101.0",
          "booted": true,
          "requested-packages": ["vim"]
        },
        {
          "id": "fedora-41-prev",
          "version": "41.20241030.0",
          "booted": false,
          "requested-packages": []
        }
      ]
    }"#;
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "vim"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires vim\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
    ]);
    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );

    let missing_rpm = adapter.plan(&MutatingOp::Install {
        target: "/nonexistent/rpmx-missing.rpm".to_owned(),
    });
    assert!(matches!(missing_rpm, Err(BackendError::NotFound(_))));

    let install_plan = adapter
        .plan(&MutatingOp::Install {
            target: "vim".to_owned(),
        })
        .expect("unprivileged install plan");
    assert!(install_plan.staged);
    assert!(install_plan.reboot_required);
    assert!(
        runner.calls().is_empty(),
        "install plan must avoid rpm-ostree calls"
    );

    let remove_plan = adapter
        .plan(&MutatingOp::Remove {
            pkg: "vim".to_owned(),
            delete_data: false,
        })
        .expect("unprivileged remove plan");
    assert!(remove_plan.staged);
    assert!(remove_plan.reboot_required);

    let rollback_plan = adapter
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("unprivileged rollback plan");
    assert!(rollback_plan.staged);
    assert!(rollback_plan.reboot_required);

    let calls = runner.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|c| !c.elevate && !c.args.iter().any(|a| a == "--dry-run"))
    );
}

#[test]
fn rpm_ostree_search_provides_queries_local_rpm_db() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "rpm",
        expect_args_contain: &["-q", "--whatprovides", "/usr/bin/sh"],
        expect_elevate: Some(false),
        output: ok("bash\t5.3.0-1.fc45\tThe GNU Bourne Again shell\n"),
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let hits = adapter
        .search_provides("/usr/bin/sh")
        .expect("rpm-ostree provides queries local rpm db");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "bash");
    assert_eq!(hits[0].version.as_deref(), Some("5.3.0-1.fc45"));
    assert!(hits[0].installed);
}

#[test]
fn rpm_ostree_lists_requested_local_and_fileoverride_packages() {
    let status_json = r#"{
      "deployments": [
        {
          "id": "fedora-coreos-abc.0",
          "version": "45.20261030.3.1",
          "booted": true,
          "requested-packages": [],
          "requested-local-packages": ["rpmx-dummy-1.0-1.noarch"],
          "requested-local-fileoverride-packages": ["override-pkg-2.0-1.x86_64"]
        }
      ]
    }"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-qa", "--qf"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "rpmdb unavailable".to_owned(),
            },
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let installed = adapter
        .list(ListFilter::Installed)
        .expect("installed local rpm-ostree packages");
    assert_eq!(installed.len(), 2);
    assert_eq!(installed[0].name, "rpmx-dummy-1.0-1.noarch");
    assert_eq!(installed[1].name, "override-pkg-2.0-1.x86_64");
}

#[test]
fn zypper_and_transactional_plan_handle_unprivileged_exit_5_dry_run() {
    for (pm, expect_immutable) in [
        (PackageManager::Zypper, false),
        (PackageManager::TransactionalUpdate, true),
    ] {
        let runner = StubRunner::new(vec![
            MockResponse {
                expect_program: "zypper",
                expect_args_contain: &["--non-interactive", "in", "--dry-run", "flatpak"],
                expect_elevate: Some(false),
                output: CommandOutput {
                    exit_code: 5,
                    stdout: String::new(),
                    stderr: "Root privileges are required to run this command.\n".to_owned(),
                },
            },
            MockResponse {
                expect_program: "zypper",
                expect_args_contain: &["--non-interactive", "in", "--dry-run", "flatpak"],
                expect_elevate: Some(false),
                output: CommandOutput {
                    exit_code: 4,
                    stdout: String::new(),
                    stderr: "System management is locked\n".to_owned(),
                },
            },
        ]);

        let adapter = adapter_for(&distro(pm, UpgradeMode::Dup, expect_immutable), &runner);
        let plan = adapter
            .plan(&MutatingOp::Install {
                target: "flatpak".to_owned(),
            })
            .expect("zypper exit 5 privilege error should not block phase-1 plan");
        assert_eq!(plan.staged, expect_immutable);
        assert_eq!(plan.reboot_required, expect_immutable);
        assert!(plan.summary.contains("Install flatpak"));

        let err = adapter
            .plan(&MutatingOp::Install {
                target: "flatpak".to_owned(),
            })
            .expect_err("non-privilege zypper errors must still fail");
        assert!(matches!(
            err,
            BackendError::CommandFailed { exit_code: 4, .. }
        ));
    }
}

#[test]
fn transactional_update_rollback_defaults_to_last_when_no_tx_id_given() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "rollback", "last"],
            expect_elevate: Some(true),
            output: ok("ID: 2\nPlease reboot to finish rollback!\n"),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "rollback", "2"],
            expect_elevate: Some(true),
            output: ok("ID: 2\nPlease reboot to finish rollback!\n"),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
        &runner,
    );

    let default_rb = adapter
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("default rollback passes last");
    assert!(default_rb.staged);
    assert!(default_rb.reboot_required);

    let explicit_rb = adapter
        .apply(&MutatingOp::Rollback {
            tx_id: Some("2".to_owned()),
        })
        .expect("explicit rollback passes id");
    assert!(explicit_rb.staged);
    assert!(explicit_rb.reboot_required);
}

#[test]
fn transactional_update_upgrade_omits_unsupported_y_flag() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok("number,active,default\n0,no,no\n1,yes,yes\n"),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "dup"],
            expect_elevate: Some(true),
            output: ok("Please reboot your machine to activate the changes.\n"),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
            expect_elevate: Some(false),
            output: ok("number,active,default\n0,no,no\n1,yes,yes\n"),
        },
        MockResponse {
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "up"],
            expect_elevate: Some(true),
            output: ok("Please reboot your machine to activate the changes.\n"),
        },
    ]);

    let aeon = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
        &runner,
    );
    let _ = aeon.apply(&MutatingOp::Upgrade).expect("dup");

    let leap_imm = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Up, true),
        &runner,
    );
    let _ = leap_imm.apply(&MutatingOp::Upgrade).expect("up");

    for call in runner.calls() {
        assert!(
            !call.args.iter().any(|a| a == "-y"),
            "unexpected -y in {:?}",
            call.args
        );
    }
}

#[test]
fn contract_all_backends_reject_leading_dash_option_injection_and_control_chars() {
    let runner = StubRunner::new(vec![]);
    let adapters = [
        adapter_for(
            &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
            &runner,
        ),
        adapter_for(
            &distro(PackageManager::Dnf, UpgradeMode::Upgrade, false),
            &runner,
        ),
        adapter_for(
            &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
            &runner,
        ),
        adapter_for(
            &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
            &runner,
        ),
        adapter_for(
            &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
            &runner,
        ),
    ];

    for adapter in &adapters {
        for bad_op in [
            MutatingOp::Install {
                target: "--assumeyes".to_owned(),
            },
            MutatingOp::Remove {
                pkg: "-rf".to_owned(),
                delete_data: false,
            },
            MutatingOp::Update {
                pkg: Some("pkg\n--evil".to_owned()),
            },
        ] {
            assert!(
                adapter.plan(&bad_op).is_err(),
                "plan must reject {bad_op:?}"
            );
            assert!(
                adapter.apply(&bad_op).is_err(),
                "apply must reject {bad_op:?}"
            );
        }
        assert!(adapter.search("--allowerasing").is_err());
        assert!(adapter.info("-evil").is_err());
    }
    assert!(runner.calls().is_empty(), "must fail before spawning");
}

#[test]
fn elevated_binary_resolution_allows_only_fixed_backend_allowlist() {
    let id = std::process::id();
    let dir = std::env::temp_dir().join(format!("rpmx-elev-resolve-{id}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    let evil_bin = dir.join("bash");
    let dnf5_bin = dir.join("dnf5");
    std::fs::write(&evil_bin, "#!/bin/sh\n").expect("write evil");
    std::fs::write(&dnf5_bin, "#!/bin/sh\n").expect("write dnf5");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&evil_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod evil");
        std::fs::set_permissions(&dnf5_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod dnf5");
    }

    let search_dirs = [dir.as_path()];
    assert_eq!(
        rpmx_core::adapter::resolve_elevated_backend_in("dnf5", &search_dirs).expect("dnf5"),
        dnf5_bin
    );
    assert!(
        matches!(
            rpmx_core::adapter::resolve_elevated_backend_in("zypper", &search_dirs),
            Err(BackendError::NotFound(_))
        ),
        "missing backend must map to NotFound (exit 15)"
    );
    assert!(
        rpmx_core::adapter::resolve_elevated_backend_in("bash", &search_dirs).is_err(),
        "arbitrary programs must not be allowlisted for elevation"
    );
    assert!(
        rpmx_core::adapter::resolve_elevated_backend_in("/tmp/evil", &search_dirs).is_err(),
        "arbitrary absolute paths must not be allowlisted for backend elevation"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dnf_passes_max_parallel_downloads_when_configured() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &[
                "--setopt=max_parallel_downloads=10",
                "install",
                "-y",
                "ripgrep",
            ],
            expect_elevate: Some(true),
            output: ok("Complete!\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["--setopt=max_parallel_downloads=10", "upgrade", "-y"],
            expect_elevate: Some(true),
            output: ok("Nothing to do.\n"),
        },
    ]);
    let adapter = DnfAdapter::new(true, &runner).with_parallel_downloads(10);
    let _ = adapter
        .apply(&MutatingOp::Install {
            target: "ripgrep".to_owned(),
        })
        .expect("install with parallel");
    let _ = adapter
        .apply(&MutatingOp::Upgrade)
        .expect("upgrade with parallel");
}

#[test]
fn dnf_search_provides_parses_file_and_capability_hits() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["provides", "-q", "/usr/bin/rg"],
        expect_elevate: Some(false),
        output: ok("ripgrep-14.1.1-1.fc45.x86_64 : Line oriented search tool\n\
             Repo         : fedora\n\
             Matched From :\n\
             Filename     : /usr/bin/rg\n\n\
             ripgrep-14.1.1-1.fc45.aarch64 : Line oriented search tool\n\
             Repo         : fedora\n"),
    }]);

    let adapter = DnfAdapter::new(true, &runner);
    let hits = adapter
        .search_provides("/usr/bin/rg")
        .expect("dnf5 provides");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "ripgrep");
    assert_eq!(hits[0].version.as_deref(), Some("14.1.1-1.fc45"));
    assert_eq!(
        hits[0].summary.as_deref(),
        Some("Line oriented search tool")
    );
}

#[test]
fn zypper_search_provides_uses_match_exact_and_tolerates_exit_106() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "zypper",
        expect_args_contain: &[
            "--non-interactive",
            "--xmlout",
            "se",
            "--provides",
            "--match-exact",
            "/usr/bin/bash",
        ],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 106,
            stdout: "<?xml version='1.0'?><stream><search-result><solvable-list>\
                     <solvable status=\"installed\" name=\"bash\" summary=\"The GNU Bourne-Again Shell\"/>\
                     </solvable-list></search-result></stream>"
                .to_owned(),
            stderr: String::new(),
        },
    }]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter
        .search_provides("/usr/bin/bash")
        .expect("zypper exit 106 with solvable-list succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "bash");
    assert!(hits[0].installed);
}

#[test]
fn parse_progress_percent_extracts_standard_package_manager_markers() {
    assert_eq!(
        rpmx_core::adapter::parse_progress_percent("[ 42%] Downloading ripgrep"),
        Some(42.0)
    );
    assert_eq!(
        rpmx_core::adapter::parse_progress_percent("Installing bash (100%)"),
        Some(100.0)
    );
    assert_eq!(
        rpmx_core::adapter::parse_progress_percent("Retrieving metadata"),
        None
    );
}

#[test]
fn parse_progress_cancellable_flags_critical_commit_phases() {
    assert!(rpmx_core::adapter::parse_progress_cancellable(
        "dnf5",
        "[ 42%] Downloading ripgrep"
    ));
    assert!(rpmx_core::adapter::parse_progress_cancellable(
        "dnf5",
        "[ 75%] Installing ripgrep"
    ));
    assert!(!rpmx_core::adapter::parse_progress_cancellable(
        "dnf5",
        "Running transaction"
    ));
    assert!(!rpmx_core::adapter::parse_progress_cancellable(
        "dnf5",
        "  Installing       : ripgrep-14.1.1-1.x86_64   1/1"
    ));
    assert!(!rpmx_core::adapter::parse_progress_cancellable(
        "zypper",
        "Committing changes..."
    ));
    assert!(!rpmx_core::adapter::parse_progress_cancellable(
        "rpm-ostree",
        "Staging deployment... done"
    ));
    assert!(!rpmx_core::adapter::parse_progress_cancellable(
        "transactional-update",
        "Creating new snapshot from default"
    ));
}

#[test]
fn dnf_search_provides_falls_back_to_cache_and_rpm_db_when_offline() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["provides", "-q", "/usr/bin/bash"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Failed to download metadata (metalink): Could not resolve host: mirrors.fedoraproject.org".to_owned(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "provides", "-q", "/usr/bin/bash"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Cache-only enabled but no cache for repository \"fedora\"".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatprovides", "--", "/usr/bin/bash"],
            expect_elevate: Some(false),
            output: ok("bash\t5.3.15-2.fc45\tThe GNU Bourne Again shell\n"),
        },
    ]);

    let adapter = DnfAdapter::new(true, &runner);
    let hits = adapter
        .search_provides("/usr/bin/bash")
        .expect("offline provides falls back cleanly to local rpm DB");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "bash");
    assert_eq!(hits[0].version.as_deref(), Some("5.3.15-2.fc45"));
    assert!(hits[0].installed);
}

#[test]
fn adapters_propagate_offline_mode_to_dnf_and_zypper_queries() {
    let dnf_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "search", "-q", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("ripgrep.x86_64 : Search tool\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "repoquery", "-q", "--qf", "--", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("ripgrep\tfedora\n"),
        },
    ]);
    let dnf = rpmx_core::adapter::adapter_for_settings(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        Some(5),
        true,
        &dnf_runner,
    );
    assert_eq!(dnf.search("ripgrep").expect("offline dnf search").len(), 1);

    let zyp_runner = StubRunner::new(vec![MockResponse {
        expect_program: "zypper",
        expect_args_contain: &[
            "--non-interactive",
            "--no-refresh",
            "--xmlout",
            "se",
            "-s",
            "ripgrep",
        ],
        expect_elevate: Some(false),
        output: ok(
            "<?xml version='1.0'?><stream><search-result><solvable-list>\
             <solvable status=\"installed\" name=\"ripgrep\" summary=\"Search tool\"/>\
             </solvable-list></search-result></stream>",
        ),
    }]);
    let zypper = rpmx_core::adapter::adapter_for_settings(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        None,
        true,
        &zyp_runner,
    );
    assert_eq!(
        zypper
            .search("ripgrep")
            .expect("offline zypper search")
            .len(),
        1
    );
}

#[test]
fn system_runner_enforces_command_timeout_outside_critical_commit() {
    use rpmx_core::adapter::SystemRunner;
    use std::time::{Duration, Instant};

    let runner = SystemRunner {
        timeout: Some(Duration::from_millis(80)),
        ..SystemRunner::default()
    };
    let start = Instant::now();
    let res = runner.run(&CommandRequest {
        program: "/bin/sleep".to_owned(),
        args: vec!["2".to_owned()],
        elevate: false,
    });
    assert!(
        matches!(res, Err(BackendError::CommandFailed { exit_code: 124, .. })),
        "expected timeout exit 124, got {res:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "timeout took too long: {:?}",
        start.elapsed()
    );
}

#[test]
fn zypper_snapper_rollback_resolves_undochange_range_and_validates_missing_snapshot() {
    use rpmx_core::adapter::{DistroAdapter, ZypperAdapter, resolve_elevated_backend_in};

    let tmp = std::env::temp_dir().join(format!("rpmx-snapper-bin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let snapper_bin = tmp.join("snapper");
    std::fs::write(&snapper_bin, "#!/bin/sh\n").expect("write snapper bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&snapper_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod snapper");
    }
    let resolved = resolve_elevated_backend_in("snapper", &[tmp.as_path()])
        .expect("snapper must be allowlisted in fixed dirs");
    assert_eq!(resolved, snapper_bin);
    let _ = std::fs::remove_dir_all(&tmp);

    let csv = "\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
11,pre,,2026-12-01 10:00:00,root,1.0 MiB,number,zypp(zypper),
12,post,11,2026-12-01 10:01:00,root,2.0 MiB,number,zypp(zypper),
";

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["undochange", "11..12"],
            expect_elevate: Some(true),
            output: ok(""),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
    ]);

    let adapter = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let history = adapter.history().expect("snapper history");
    let post = history
        .iter()
        .find(|h| h.id == "12")
        .expect("post snapshot 12");
    assert_eq!(post.source.as_deref(), Some("zypper"));
    assert_eq!(post.rollback_id.as_deref(), Some("11..12"));
    assert_eq!(
        history
            .iter()
            .find(|h| h.id == "0")
            .and_then(|h| h.rollback_id.as_deref()),
        None
    );

    let plan = adapter
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("unprivileged snapper plan");
    assert!(!plan.reboot_required);
    assert!(plan.summary.contains("11..12"));

    let outcome = adapter
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("snapper undochange apply");
    assert!(!outcome.reboot_required);

    let missing = adapter.apply(&MutatingOp::Rollback {
        tx_id: Some("999".to_owned()),
    });
    assert!(matches!(missing, Err(BackendError::NotFound(_))));
}

#[test]
fn dnf5_remove_exit_zero_with_no_packages_to_remove_maps_to_not_found() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "--assumeno", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 0,
                stdout: "Nothing to do.\n".to_owned(),
                stderr: "No packages to remove for argument: rpmx-nonexistent-pkg\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "--assumeno", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: "Removing:\n rpmx-nonexistent-pkg x86_64 1.0-1 fedora 1 MiB\nOperation aborted.\n"
                    .to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["remove", "-y", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(true),
            output: CommandOutput {
                exit_code: 0,
                stdout: "Nothing to do.\n".to_owned(),
                stderr: "No packages to remove for argument: rpmx-nonexistent-pkg\n".to_owned(),
            },
        },
    ]);

    let adapter = DnfAdapter::new(true, &runner);
    let op = MutatingOp::Remove {
        pkg: "rpmx-nonexistent-pkg".to_owned(),
        delete_data: false,
    };
    assert!(
        matches!(adapter.plan(&op), Err(BackendError::NotFound(_))),
        "dnf5 remove --assumeno on missing pkg must return NotFound"
    );
    assert!(
        matches!(adapter.apply(&op), Err(BackendError::NotFound(_))),
        "dnf5 remove -y on missing pkg must return NotFound"
    );
}

#[test]
fn rpm_ostree_uninstall_unlayered_maps_not_found() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "vim"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires vim\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["uninstall", "-y", "vim"],
            expect_elevate: Some(true),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "error: Package/capability 'vim' is not currently requested\n".to_owned(),
            },
        },
    ]);
    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let err = adapter
        .apply(&MutatingOp::Remove {
            pkg: "vim".to_owned(),
            delete_data: false,
        })
        .expect_err("unlayered uninstall must return NotFound");
    assert!(
        matches!(err, BackendError::NotFound(_)),
        "expected NotFound, got {err:?}"
    );
}

#[test]
fn rpm_ostree_propagates_offline_cache_only_only_where_supported() {
    let status_json = r#"{"deployments":[
        {"id":"fedora-41-booted","version":"41.1","booted":true,"requested-packages":["vim"]},
        {"id":"fedora-41-prev","version":"41.0","booted":false,"requested-packages":[]}
    ]}"#;
    let unchanged = CommandOutput {
        exit_code: 77,
        stdout: String::new(),
        stderr: String::new(),
    };
    let req = |args: &'static [&'static str], elevate: bool, output: CommandOutput| MockResponse {
        expect_program: "rpm-ostree",
        expect_args_contain: args,
        expect_elevate: Some(elevate),
        output,
    };
    let runner = StubRunner::new(vec![
        req(&["upgrade", "-C", "--check"], false, unchanged.clone()),
        req(&["upgrade", "-C", "--preview"], false, unchanged),
        req(
            &["install", "-C", "-y", "vim"],
            true,
            ok("Staging deployment... done\n"),
        ),
        req(&["upgrade", "-C"], true, ok("Staging deployment... done\n")),
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "vim"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires vim\n".to_owned(),
            },
        },
        req(
            &["uninstall", "-y", "vim"],
            true,
            ok("Staging deployment... done\n"),
        ),
        req(&["status", "--json"], false, ok(status_json)),
        req(&["rollback"], true, ok("Staging deployment... done\n")),
    ]);

    let adapter = rpmx_core::adapter::adapter_for_settings(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        None,
        true,
        &runner,
    );
    assert_eq!(adapter.list(ListFilter::Updates).expect("updates").len(), 0);
    adapter.plan(&MutatingOp::Upgrade).expect("upgrade plan");
    adapter
        .apply(&MutatingOp::Install {
            target: "vim".to_owned(),
        })
        .expect("install");
    adapter.apply(&MutatingOp::Upgrade).expect("upgrade");
    adapter
        .apply(&MutatingOp::Remove {
            pkg: "vim".to_owned(),
            delete_data: false,
        })
        .expect("remove");
    adapter
        .apply(&MutatingOp::Rollback { tx_id: None })
        .expect("rollback");

    let calls = runner.calls();
    assert!(
        !calls[5]
            .args
            .iter()
            .any(|a| a == "-C" || a == "--cache-only"),
        "uninstall must not pass -C: {:?}",
        calls[5].args
    );
    assert!(
        !calls[7]
            .args
            .iter()
            .any(|a| a == "-C" || a == "--cache-only"),
        "rollback must not pass -C: {:?}",
        calls[7].args
    );
}

fn rpm_ostree_layered_status_json() -> &'static str {
    r#"{
      "deployments": [
        {
          "id": "fedora-41-staged",
          "version": "41.2",
          "booted": false,
          "staged": true,
          "requested-packages": ["ripgrep"],
          "requested-local-packages": [],
          "requested-local-fileoverride-packages": []
        },
        {
          "id": "fedora-41-booted",
          "version": "41.1",
          "booted": true,
          "requested-packages": ["htop"],
          "requested-local-packages": ["rpmx-dummy-1.0-1.noarch"],
          "requested-local-fileoverride-packages": []
        }
      ]
    }"#
}

#[test]
fn rpm_ostree_plan_remove_checks_status_json_for_layered_and_local_packages() {
    let status_json = rpm_ostree_layered_status_json();
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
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
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "rpmx-dummy"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "ripgrep"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires".to_owned(),
            },
        },
    ]);
    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );

    let protected_err = adapter
        .plan(&MutatingOp::Remove {
            pkg: "bash".to_owned(),
            delete_data: false,
        })
        .expect_err("protected critical pkg must fail plan(Remove) immediately");
    assert!(matches!(protected_err, BackendError::UnsupportedOp(_)));
    assert_eq!(runner.calls(), Vec::new());

    let base_err = adapter
        .plan(&MutatingOp::Remove {
            pkg: "less".to_owned(),
            delete_data: false,
        })
        .expect_err("base/non-layered pkg must fail plan(Remove)");
    assert!(matches!(base_err, BackendError::NotFound(_)));
    for layered in ["htop", "rpmx-dummy", "ripgrep"] {
        assert!(
            adapter
                .plan(&MutatingOp::Remove {
                    pkg: layered.to_owned(),
                    delete_data: false,
                })
                .is_ok()
        );
    }

    let calls_before_install = runner.calls().len();
    assert!(
        adapter
            .plan(&MutatingOp::Install {
                target: "vim".to_owned(),
            })
            .is_ok()
    );
    assert_eq!(runner.calls().len(), calls_before_install);
}

#[test]
fn rpm_ostree_history_marks_staged_and_rollback_ids() {
    let status_json = r#"{
      "deployments": [
        {"id": "fedora-41-staged", "version": "41.3", "timestamp": 1730500000, "booted": false, "staged": true},
        {"id": "fedora-41-booted", "version": "41.2", "timestamp": 1730419200, "booted": true},
        {"id": "fedora-41-prev", "version": "41.1", "timestamp": 1730246400, "booted": false},
        {"id": "fedora-41-pinned", "version": "41.0", "timestamp": 1730000000, "booted": false, "pinned": true}
      ]
    }"#;
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "rpm-ostree",
        expect_args_contain: &["status", "--json"],
        expect_elevate: Some(false),
        output: ok(status_json),
    }]);
    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let history = adapter.history().expect("history");
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].command, "deployment (staged)");
    assert_eq!(history[0].rollback_id, None);
    assert_eq!(history[1].command, "deployment (booted)");
    assert_eq!(history[1].rollback_id, None);
    assert_eq!(history[2].command, "deployment");
    assert_eq!(history[2].rollback_id.as_deref(), Some("fedora-41-prev"));
    assert_eq!(history[3].rollback_id, None);
}

#[test]
fn rpm_ostree_rollback_validates_target_deployments() {
    let status_json = r#"{
      "deployments": [
        {"id": "fedora-41-staged", "version": "41.3", "timestamp": 1730500000, "booted": false, "staged": true},
        {"id": "fedora-41-booted", "version": "41.2", "timestamp": 1730419200, "booted": true},
        {"id": "fedora-41-prev", "version": "41.1", "timestamp": 1730246400, "booted": false},
        {"id": "fedora-41-pinned", "version": "41.0", "timestamp": 1730000000, "booted": false, "pinned": true}
      ]
    }"#;
    let single_json =
        r#"{"deployments":[{"id":"fedora-41-booted","version":"41.2","booted":true}]}"#;
    let status_resp = |json| MockResponse {
        expect_program: "rpm-ostree",
        expect_args_contain: &["status", "--json"],
        expect_elevate: Some(false),
        output: ok(json),
    };
    let runner = StubRunner::new(vec![
        status_resp(status_json),
        status_resp(status_json),
        status_resp(status_json),
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["rollback"],
            expect_elevate: Some(true),
            output: ok("Staging deployment... done\n"),
        },
        status_resp(status_json),
        status_resp(status_json),
        status_resp(status_json),
        status_resp(single_json),
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );
    let default_plan = adapter
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect("default rollback plan");
    assert!(default_plan.staged);

    adapter
        .plan(&MutatingOp::Rollback {
            tx_id: Some("fedora-41-prev".to_owned()),
        })
        .expect("explicit prev rollback plan");
    adapter
        .apply(&MutatingOp::Rollback {
            tx_id: Some("fedora-41-prev".to_owned()),
        })
        .expect("explicit prev rollback apply");

    let pinned_err = adapter
        .plan(&MutatingOp::Rollback {
            tx_id: Some("fedora-41-pinned".to_owned()),
        })
        .expect_err("non-adjacent pinned rollback must reject");
    assert!(matches!(pinned_err, BackendError::UnsupportedOp(_)));

    let booted_err = adapter
        .plan(&MutatingOp::Rollback {
            tx_id: Some("fedora-41-booted".to_owned()),
        })
        .expect_err("booted deployment cannot be rollback target");
    assert!(matches!(booted_err, BackendError::NotFound(_)));

    let missing_err = adapter
        .plan(&MutatingOp::Rollback {
            tx_id: Some("nonexistent".to_owned()),
        })
        .expect_err("unknown deployment must return NotFound");
    assert!(matches!(missing_err, BackendError::NotFound(_)));

    let single_err = adapter
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect_err("single deployment host has no rollback target");
    assert!(matches!(single_err, BackendError::NotFound(_)));
}

#[test]
fn rpm_ostree_info_reports_staged_local_and_base_packages() {
    let status_json = r#"{
      "deployments": [
        {
          "id": "fedora-41-staged",
          "version": "41.2",
          "booted": false,
          "staged": true,
          "requested-packages": ["ripgrep"],
          "requested-local-packages": [],
          "requested-local-fileoverride-packages": []
        },
        {
          "id": "fedora-41-booted",
          "version": "41.1",
          "booted": true,
          "requested-packages": [],
          "requested-local-packages": ["rpmx-dummy-1.0-1.noarch"],
          "requested-local-fileoverride-packages": []
        }
      ]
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
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--", "bash"],
            expect_elevate: Some(false),
            output: ok(
                "bash\t5.3.0-1.fc45\tx86_64\tGPL-3.0-or-later\tThe GNU Bourne Again shell\nGNU Bash description\n",
            ),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["status", "--json"],
            expect_elevate: Some(false),
            output: ok(status_json),
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--", "missing-pkg"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "package missing-pkg is not installed\n".to_owned(),
            },
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::RpmOstree, UpgradeMode::Upgrade, true),
        &runner,
    );

    let staged = adapter.info("ripgrep").expect("staged info");
    assert!(!staged.installed);
    assert_eq!(staged.repo.as_deref(), Some("rpm-ostree (staged)"));

    let local = adapter.info("rpmx-dummy").expect("local info");
    assert!(local.installed);
    assert_eq!(local.version, "1.0-1");
    assert_eq!(local.repo.as_deref(), Some("rpm-ostree"));

    let base = adapter.info("bash").expect("base info");
    assert!(base.installed);
    assert_eq!(base.version, "5.3.0-1.fc45");
    assert_eq!(base.arch.as_deref(), Some("x86_64"));
    assert_eq!(base.license.as_deref(), Some("GPL-3.0-or-later"));
    assert_eq!(base.repo.as_deref(), Some("rpm-ostree (base)"));
    assert_eq!(base.description.as_deref(), Some("GNU Bash description"));

    let missing = adapter
        .info("missing-pkg")
        .expect_err("missing pkg must return NotFound");
    assert!(matches!(missing, BackendError::NotFound(_)));
}

#[test]
fn transactional_update_plan_rejects_repo_ops_with_unsupported_op() {
    let runner = StubRunner::new(vec![]);
    let adapter = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
        &runner,
    );
    for op in [
        MutatingOp::SourceAdd {
            name: "extra".to_owned(),
            uri: Some("https://example.invalid/repo".to_owned()),
        },
        MutatingOp::SourceDisable {
            name: "extra".to_owned(),
        },
        MutatingOp::SourceRemove {
            name: "extra".to_owned(),
        },
    ] {
        let err = adapter
            .plan(&op)
            .expect_err("repo ops must fail plan() with UnsupportedOp");
        assert!(
            matches!(err, BackendError::UnsupportedOp(_)),
            "expected UnsupportedOp for {op:?}, got {err:?}"
        );
    }
    assert!(
        runner.calls().is_empty(),
        "plan() must not invoke zypper lr for unsupported repo ops"
    );
}

#[test]
fn zypper_and_transactional_plan_propagate_offline_no_refresh() {
    for (pm, imm) in [
        (PackageManager::Zypper, false),
        (PackageManager::TransactionalUpdate, true),
    ] {
        let runner = StubRunner::new(vec![MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--no-refresh",
                "in",
                "--dry-run",
                "ripgrep",
            ],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 5,
                stdout: String::new(),
                stderr: "Root privileges are required to run this command.\n".to_owned(),
            },
        }]);
        let adapter = rpmx_core::adapter::adapter_for_settings(
            &distro(pm, UpgradeMode::Dup, imm),
            None,
            true,
            &runner,
        );
        let plan = adapter
            .plan(&MutatingOp::Install {
                target: "ripgrep".to_owned(),
            })
            .expect("offline dry-run plan");
        assert_eq!(plan.staged, imm);
        assert_eq!(plan.reboot_required, imm);
        assert_eq!(runner.calls()[0].args[1], "--no-refresh");
    }
}

#[test]
fn transactional_update_history_emits_single_snapshot_id_and_preserves_zypper_range() {
    use rpmx_core::adapter::{TransactionalUpdateAdapter, ZypperAdapter};

    let csv = "\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
1,single,,,root,,,initial,
11,pre,,2026-12-01 10:00:00,root,1.0 MiB,number,zypp(zypper),
12,post,11,2026-12-01 10:01:00,root,2.0 MiB,number,zypp(zypper),
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    let tu_hist = tu.history().expect("transactional-update history");
    assert!(
        tu_hist
            .iter()
            .all(|h| h.source.as_deref() == Some("transactional-update"))
    );
    assert_eq!(
        tu_hist
            .iter()
            .find(|h| h.id == "0")
            .and_then(|h| h.rollback_id.as_deref()),
        None
    );
    assert_eq!(
        tu_hist
            .iter()
            .find(|h| h.id == "1")
            .and_then(|h| h.rollback_id.as_deref()),
        Some("1")
    );
    assert_eq!(
        tu_hist
            .iter()
            .find(|h| h.id == "12")
            .and_then(|h| h.rollback_id.as_deref()),
        Some("12")
    );

    let zyp = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let zyp_hist = zyp.history().expect("zypper history");
    assert_eq!(
        zyp_hist
            .iter()
            .find(|h| h.id == "12")
            .and_then(|h| h.source.as_deref()),
        Some("zypper")
    );
    assert_eq!(
        zyp_hist
            .iter()
            .find(|h| h.id == "12")
            .and_then(|h| h.rollback_id.as_deref()),
        Some("11..12")
    );
}

#[test]
fn transactional_update_plan_rollback_validates_snapper_ids_and_handles_unprivileged_snapper() {
    use rpmx_core::adapter::TransactionalUpdateAdapter;

    let csv = "\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
1,single,,,root,,,initial,
12,post,11,2026-12-01 10:01:00,root,2.0 MiB,number,zypp(zypper),
";
    let only_zero_csv = "\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Failure (org.freedesktop.DBus.Error.AccessDenied).\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(only_zero_csv),
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);

    assert!(tu.plan(&MutatingOp::Rollback { tx_id: None }).is_ok());
    assert!(
        tu.plan(&MutatingOp::Rollback {
            tx_id: Some("last".to_owned()),
        })
        .is_ok()
    );
    assert!(
        tu.plan(&MutatingOp::Rollback {
            tx_id: Some("12".to_owned()),
        })
        .is_ok()
    );
    assert!(matches!(
        tu.plan(&MutatingOp::Rollback {
            tx_id: Some("999".to_owned()),
        }),
        Err(BackendError::NotFound(_))
    ));

    // Unprivileged snapper permission failure still allows Phase-1 plan to proceed.
    assert!(tu.plan(&MutatingOp::Rollback { tx_id: None }).is_ok());

    // Snapper readable with zero rollback candidates returns NotFound.
    assert!(matches!(
        tu.plan(&MutatingOp::Rollback { tx_id: None }),
        Err(BackendError::NotFound(_))
    ));

    // Invalid syntax is rejected in both plan() and apply() without spawning snapper or transactional-update.
    let calls_before_invalid = runner.calls().len();
    for bad in ["11..12", "0", "bad"] {
        let op = MutatingOp::Rollback {
            tx_id: Some(bad.to_owned()),
        };
        assert!(
            matches!(tu.plan(&op), Err(BackendError::UnsupportedOp(_))),
            "plan must reject `{bad}`"
        );
        assert!(
            matches!(tu.apply(&op), Err(BackendError::UnsupportedOp(_))),
            "apply must reject `{bad}`"
        );
    }
    assert_eq!(runner.calls().len(), calls_before_invalid);
}

#[test]
fn transactional_update_snapper_csv_leading_blank_line_ignores_header_row() {
    use rpmx_core::adapter::TransactionalUpdateAdapter;

    let csv_with_leading_blank = "\n\
number,type,pre-number,date,user,used-space,cleanup,description,userdata
0,single,,,root,,,current,
";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv_with_leading_blank),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(csv_with_leading_blank),
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    let hist = tu.history().expect("history");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].id, "0");
    assert_eq!(hist[0].rollback_id, None);

    let err = tu
        .plan(&MutatingOp::Rollback { tx_id: None })
        .expect_err("only snapshot 0 after leading blank line must return NotFound");
    assert!(matches!(err, BackendError::NotFound(_)));
}

#[test]
fn transactional_update_headerless_snapper_csv_with_number_cleanup_is_not_header() {
    use rpmx_core::adapter::TransactionalUpdateAdapter;

    let headerless_csv = "root,5,pre,0,2026-12-05 10:00:00,number,transactional-update dup\n";
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(headerless_csv),
        },
        MockResponse {
            expect_program: "snapper",
            expect_args_contain: &["--csvout", "list"],
            expect_elevate: Some(false),
            output: ok(headerless_csv),
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner);
    let hist = tu.history().expect("history");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].id, "5");
    assert_eq!(hist[0].rollback_id.as_deref(), Some("5"));

    let plan = tu
        .plan(&MutatingOp::Rollback {
            tx_id: Some("5".to_owned()),
        })
        .expect("plan rollback 5 should succeed on headerless CSV with cleanup=number");
    assert!(plan.staged);
    assert!(plan.reboot_required);
}

#[test]
fn dnf5_and_dnf4_search_classify_official_third_party_and_system_repos() {
    let search_out = "\
Matched fields: name
ripgrep.x86_64 : Line search
htop.x86_64 : Process viewer
openh264.x86_64 : Codec
nodejs.x86_64 : JS runtime
lazygit.x86_64 : Git TUI
chrome.x86_64 : Browser
bash.x86_64 : Shell
unknown-pkg.x86_64 : Unmapped
";
    let repoquery_out = "\
ripgrep\tfedora
htop\tupdates
openh264\tfedora-cisco-openh264
nodejs\tfedora-modular
lazygit\tcopr:copr.fedorainfracloud.org:atim:lazygit
chrome\tgoogle-chrome
bash\t@System
bash\tupdates
";

    for pm in [PackageManager::Dnf5, PackageManager::Dnf] {
        let prog = if pm == PackageManager::Dnf5 {
            "dnf5"
        } else {
            "dnf"
        };
        let runner = StubRunner::new(vec![
            MockResponse {
                expect_program: prog,
                expect_args_contain: &["search", "-q", "tool"],
                expect_elevate: Some(false),
                output: ok(search_out),
            },
            MockResponse {
                expect_program: prog,
                expect_args_contain: &["repoquery", "-q", "--qf", "--"],
                expect_elevate: Some(false),
                output: ok(repoquery_out),
            },
        ]);

        let adapter = adapter_for(&distro(pm, UpgradeMode::Upgrade, false), &runner);
        let hits = adapter.search("tool").expect("search");
        assert_eq!(hits.len(), 8);
        let by_name: std::collections::HashMap<&str, Option<bool>> =
            hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
        assert_eq!(by_name["ripgrep"], Some(true));
        assert_eq!(by_name["htop"], Some(true));
        assert_eq!(by_name["openh264"], Some(true));
        assert_eq!(by_name["nodejs"], Some(true));
        assert_eq!(by_name["lazygit"], Some(false));
        assert_eq!(by_name["chrome"], Some(false));
        assert_eq!(by_name["bash"], Some(true));
        assert_eq!(by_name["unknown-pkg"], None);
    }

    // `@System`-only must remain `None`, never falsely verified.
    let sys_only_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["search", "-q", "bash"],
            expect_elevate: Some(false),
            output: ok("bash.x86_64 : Shell\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["repoquery", "-q", "--qf", "--", "bash"],
            expect_elevate: Some(false),
            output: ok("bash\t@System\n"),
        },
    ]);
    let sys_adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &sys_only_runner,
    );
    let sys_hits = sys_adapter.search("bash").expect("search @System");
    assert_eq!(sys_hits.len(), 1);
    assert_eq!(sys_hits[0].verified, None);
}

#[test]
fn dnf_search_fails_closed_when_official_and_third_party_repos_share_package_name() {
    let search_out = "\
Matched fields: name
dualpkg.x86_64 : Package in both official and COPR repos
bash.x86_64 : Shell
";
    let orders = [
        "\
dualpkg\tfedora
dualpkg\tcopr:copr.fedorainfracloud.org:someone:pkg
bash\t@System
bash\tupdates
",
        "\
dualpkg\tcopr:copr.fedorainfracloud.org:someone:pkg
dualpkg\tfedora
bash\tupdates
bash\t@System
",
    ];
    for pm in [PackageManager::Dnf5, PackageManager::Dnf] {
        let prog = if pm == PackageManager::Dnf5 {
            "dnf5"
        } else {
            "dnf"
        };
        for repoquery_out in orders {
            let runner = StubRunner::new(vec![
                MockResponse {
                    expect_program: prog,
                    expect_args_contain: &["search", "-q", "dualpkg"],
                    expect_elevate: Some(false),
                    output: ok(search_out),
                },
                MockResponse {
                    expect_program: prog,
                    expect_args_contain: &["repoquery", "-q", "--qf", "--"],
                    expect_elevate: Some(false),
                    output: ok(repoquery_out),
                },
            ]);
            let adapter = adapter_for(&distro(pm, UpgradeMode::Upgrade, false), &runner);
            let hits = adapter.search("dualpkg").expect("search");
            assert_eq!(hits.len(), 2);
            let by_name: std::collections::HashMap<&str, Option<bool>> =
                hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
            assert_eq!(by_name["dualpkg"], Some(false));
            assert_eq!(by_name["bash"], Some(true));
        }
    }
}

#[test]
fn dnf_search_degrades_to_verified_none_when_repoquery_fails_or_offline_uncached() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "search", "-q", "ripgrep"],
            expect_elevate: Some(false),
            output: ok("ripgrep.x86_64 : Search tool\n"),
        },
        MockResponse {
            expect_program: "dnf5",
            expect_args_contain: &["-C", "repoquery", "-q", "--qf", "--", "ripgrep"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Cache-only enabled but no cache".to_owned(),
            },
        },
    ]);
    let adapter = rpmx_core::adapter::adapter_for_settings(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        None,
        true,
        &runner,
    );
    let hits = adapter.search("ripgrep").expect("offline search succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].verified, None);
}

#[test]
fn dnf_search_skips_repoquery_when_search_returns_empty() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["search", "-q", "nonexistent"],
        expect_elevate: Some(false),
        output: ok("No matches found.\n"),
    }]);
    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let hits = adapter.search("nonexistent").expect("empty search");
    assert_eq!(hits, Vec::new());
    assert_eq!(runner.calls().len(), 1);
}

#[test]
fn zypper_search_classifies_official_tumbleweed_leap16_cdn_codecs_and_excludes_obs() {
    let se_xml = r#"<?xml version='1.0'?>
<stream><search-result><solvable-list>
<solvable status="not-installed" name="ripgrep" edition="14.1.1-1.1" repository="repo-oss" summary="Official TW"/>
<solvable status="not-installed" name="vim" edition="9.1-1.1" repository="Main Repository (OSS)" summary="Matched by name"/>
<solvable status="not-installed" name="openh264" edition="2.4.0-1.1" repository="repo-openh264" summary="Codecs"/>
<solvable status="not-installed" name="fish" edition="3.7.0-1.1" repository="obs-shells" summary="OBS sharing download.opensuse.org"/>
<solvable status="not-installed" name="ffmpeg" edition="7.0-1.1" repository="packman" summary="Packman"/>
<solvable status="installed" name="systemd" edition="256-1.1" repository="@System" summary="Local"/>
</solvable-list></search-result></stream>"#;
    let lr_xml = r#"<?xml version='1.0'?>
<stream><repo-list>
<repo alias="repo-oss" name="openSUSE:repo-oss" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>
<repo alias="leap16-oss" name="Main Repository (OSS)" enabled="1"><url>https://cdn.opensuse.org/distribution/leap/16.0/repo/oss/?foo=1&amp;bar=2</url></repo>
<repo alias="repo-openh264" name="Open H.264 Codec" enabled="1"><url>https://codecs.opensuse.org/openh264/openSUSE_Tumbleweed/</url></repo>
<repo alias="obs-shells" name="shells:fish" enabled="1"><url>https://download.opensuse.org/repositories/shells:/fish/openSUSE_Tumbleweed/</url></repo>
<repo alias="packman" name="Packman" enabled="1"><url>https://ftp.gwdg.de/pub/linux/misc/packman/suse/openSUSE_Tumbleweed/</url></repo>
</repo-list></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "tool"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter.search("tool").expect("zypper search");
    let by_name: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_name["ripgrep"], Some(true));
    assert_eq!(by_name["vim"], Some(true));
    assert_eq!(by_name["openh264"], Some(true));
    assert_eq!(by_name["fish"], Some(false));
    assert_eq!(by_name["ffmpeg"], Some(false));
    assert_eq!(by_name["systemd"], None);
}

#[test]
fn zypper_and_transactional_update_degrade_to_verified_none_when_lr_fails() {
    use rpmx_core::adapter::TransactionalUpdateAdapter;

    let se_xml = r#"<?xml version='1.0'?>
<stream><search-result><solvable-list>
<solvable status="not-installed" name="ripgrep" edition="14.1.1-1.1" repository="repo-oss" summary="Grep"/>
</solvable-list></search-result></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--no-refresh",
                "--xmlout",
                "se",
                "-s",
                "ripgrep",
            ],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--no-refresh", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "Repository lookup failed".to_owned(),
            },
        },
    ]);

    let tu = TransactionalUpdateAdapter::new(UpgradeMode::Dup, &runner).with_offline(true);
    let hits = tu.search("ripgrep").expect("search succeeds when lr fails");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].verified, None);
}

#[test]
fn zypper_xml_attr_does_not_spoof_repository_from_summary_or_attribute_suffix() {
    let se_xml = r#"<?xml version='1.0'?>
<stream><search-result><solvable-list>
<solvable status="not-installed" summary='repository="repo-oss" hack' name="evil-quoted" edition="1.0" repository="obs-evil" kind="package"/>
<solvable status="not-installed" name="evil-suffix" edition="1.0" orig_repository="repo-oss" repository="obs-evil" summary="Suffix" kind="package"/>
</solvable-list></search-result></stream>"#;
    let lr_xml = r#"<?xml version='1.0'?>
<stream><repo-list>
<repo alias="repo-oss" name="openSUSE-Tumbleweed-Oss" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>
<repo alias="obs-evil" name="obs:evil" enabled="1"><url>https://download.opensuse.org/repositories/home:/evil/openSUSE_Tumbleweed/</url></repo>
</repo-list></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "evil"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter.search("evil").expect("zypper search");
    let by_name: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_name["evil-quoted"], Some(false));
    assert_eq!(by_name["evil-suffix"], Some(false));
}

#[test]
fn zypper_rejects_percent_encoded_and_backslash_repo_url_traversals() {
    let se_xml = r#"<?xml version='1.0'?>
<stream><search-result><solvable-list>
<solvable status="not-installed" name="pkg-pct-lower" edition="1.0" repository="r1" summary="T1"/>
<solvable status="not-installed" name="pkg-pct-upper" edition="1.0" repository="r2" summary="T2"/>
<solvable status="not-installed" name="pkg-pct-slash" edition="1.0" repository="r3" summary="T3"/>
<solvable status="not-installed" name="pkg-backslash" edition="1.0" repository="r4" summary="T4"/>
<solvable status="not-installed" name="pkg-pct-backslash" edition="1.0" repository="r5" summary="T5"/>
<solvable status="not-installed" name="pkg-dot-seg" edition="1.0" repository="r6" summary="T6"/>
<solvable status="not-installed" name="pkg-official-query" edition="1.0" repository="r7" summary="OK"/>
</solvable-list></search-result></stream>"#;
    let lr_xml = r#"<?xml version='1.0'?>
<stream><repo-list>
<repo alias="r1" name="r1" enabled="1"><url>https://download.opensuse.org/tumbleweed/%2e%2e/repositories/home:/evil/openSUSE_Tumbleweed/</url></repo>
<repo alias="r2" name="r2" enabled="1"><url>https://download.opensuse.org/tumbleweed/%2E%2E/repositories/home:/evil/openSUSE_Tumbleweed/</url></repo>
<repo alias="r3" name="r3" enabled="1"><url>https://download.opensuse.org/tumbleweed/foo%2f..%2frepositories/home:/evil/</url></repo>
<repo alias="r4" name="r4" enabled="1"><url>https://download.opensuse.org/tumbleweed/..\repositories\home:/evil/</url></repo>
<repo alias="r5" name="r5" enabled="1"><url>https://download.opensuse.org/tumbleweed/%5c..%5crepositories/home:/evil/</url></repo>
<repo alias="r6" name="r6" enabled="1"><url>https://download.opensuse.org/tumbleweed/./repositories/home:/evil/</url></repo>
<repo alias="r7" name="r7" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/?country=de#frag</url></repo>
</repo-list></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "trav"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter.search("trav").expect("zypper search");
    let by_name: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_name["pkg-pct-lower"], Some(false));
    assert_eq!(by_name["pkg-pct-upper"], Some(false));
    assert_eq!(by_name["pkg-pct-slash"], Some(false));
    assert_eq!(by_name["pkg-backslash"], Some(false));
    assert_eq!(by_name["pkg-pct-backslash"], Some(false));
    assert_eq!(by_name["pkg-dot-seg"], Some(false));
    assert_eq!(by_name["pkg-official-query"], Some(true));
}

#[test]
fn zypper_search_tolerates_self_closing_solvable_list_on_exit_106() {
    use rpmx_core::adapter::ZypperAdapter;

    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "zypper",
        expect_args_contain: &[
            "--non-interactive",
            "--no-refresh",
            "--xmlout",
            "se",
            "-s",
            "empty106",
        ],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 106,
            stdout: "<?xml version='1.0'?><stream><message type='warning'>Repository is out-of-date.</message><search-result version='0.0'><solvable-list/></search-result></stream>".to_owned(),
            stderr: "Repository 'repo-oss' is not cached".to_owned(),
        },
    }]);

    let adapter = ZypperAdapter::new(UpgradeMode::Dup, &runner).with_offline(true);
    let hits = adapter
        .search("empty106")
        .expect("exit 106 with <solvable-list/> must succeed with empty results");
    assert_eq!(hits, Vec::new());
}

#[test]
fn zypper_rejects_userinfo_colon_before_at_percent40_and_invalid_ports() {
    let se_xml = r#"<?xml version='1.0'?>
<stream><search-result><solvable-list>
<solvable status="not-installed" name="pkg-userinfo-colon" edition="1.0" repository="r1" summary="T1"/>
<solvable status="not-installed" name="pkg-cdn-userinfo" edition="1.0" repository="r2" summary="T2"/>
<solvable status="not-installed" name="pkg-user-pass-official" edition="1.0" repository="r3" summary="T3"/>
<solvable status="not-installed" name="pkg-pct40-colon" edition="1.0" repository="r4" summary="T4"/>
<solvable status="not-installed" name="pkg-pct40-user" edition="1.0" repository="r5" summary="T5"/>
<solvable status="not-installed" name="pkg-backslash-auth" edition="1.0" repository="r6" summary="T6"/>
<solvable status="not-installed" name="pkg-bad-port" edition="1.0" repository="r7" summary="T7"/>
<solvable status="not-installed" name="pkg-empty-port" edition="1.0" repository="r8" summary="T8"/>
<solvable status="not-installed" name="pkg-valid-443" edition="1.0" repository="r9" summary="OK"/>
</solvable-list></search-result></stream>"#;
    let lr_xml = r#"<?xml version='1.0'?>
<stream><repo-list>
<repo alias="r1" name="r1" enabled="1"><url>https://download.opensuse.org:pass@evil.example.com/tumbleweed/repo/oss/</url></repo>
<repo alias="r2" name="r2" enabled="1"><url>https://cdn.opensuse.org:x@evil.example.com/distribution/leap/16.0/repo/oss/</url></repo>
<repo alias="r3" name="r3" enabled="1"><url>https://user:pass@download.opensuse.org/tumbleweed/repo/oss/</url></repo>
<repo alias="r4" name="r4" enabled="1"><url>https://download.opensuse.org:pass%40evil.example.com/tumbleweed/repo/oss/</url></repo>
<repo alias="r5" name="r5" enabled="1"><url>https://user%40evil.example.com/tumbleweed/repo/oss/</url></repo>
<repo alias="r6" name="r6" enabled="1"><url>https://download.opensuse.org\tumbleweed/repo/oss/</url></repo>
<repo alias="r7" name="r7" enabled="1"><url>https://download.opensuse.org:abc/tumbleweed/repo/oss/</url></repo>
<repo alias="r8" name="r8" enabled="1"><url>https://download.opensuse.org:/tumbleweed/repo/oss/</url></repo>
<repo alias="r9" name="r9" enabled="1"><url>https://download.opensuse.org:443/tumbleweed/repo/oss/</url></repo>
</repo-list></stream>"#;

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "auth"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter.search("auth").expect("zypper search");
    let by_name: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_name["pkg-userinfo-colon"], Some(false));
    assert_eq!(by_name["pkg-cdn-userinfo"], Some(false));
    assert_eq!(by_name["pkg-user-pass-official"], Some(false));
    assert_eq!(by_name["pkg-pct40-colon"], Some(false));
    assert_eq!(by_name["pkg-pct40-user"], Some(false));
    assert_eq!(by_name["pkg-backslash-auth"], Some(false));
    assert_eq!(by_name["pkg-bad-port"], Some(false));
    assert_eq!(by_name["pkg-empty-port"], Some(false));
    assert_eq!(by_name["pkg-valid-443"], Some(true));
}

#[test]
fn zypper_parses_multiline_and_tab_whitespace_after_xml_tag_names() {
    let se_xml = "<?xml version='1.0'?>\n\
<stream><search-result><solvable-list>\n\
<solvable\n  status=\"not-installed\"\n  name=\"newline-pkg\"\n  edition=\"1.0-1\"\n  repository=\"repo-oss\"\n  summary=\"Newline tag\"/>\n\
<solvable\tstatus=\"not-installed\"\tname=\"tab-pkg\"\tedition=\"2.0-1\"\trepository=\"repo-leap\"\tsummary=\"Tab tag\"/>\n\
</solvable-list></search-result></stream>";
    let lr_xml = "<?xml version='1.0'?>\n\
<stream><repo-list>\n\
<repo\n  alias=\"repo-oss\"\n  name=\"openSUSE-Tumbleweed-Oss\"\n  enabled=\"1\"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo>\n\
<repo\talias=\"repo-leap\"\tname=\"openSUSE-Leap-Oss\"\tenabled=\"1\"><url>https://cdn.opensuse.org/distribution/leap/16.0/repo/oss/</url></repo>\n\
</repo-list></stream>";
    let updates_xml = "<?xml version='1.0'?>\n\
<stream><update-status><update-list>\n\
<update\n  name=\"newline-upd\"\n  edition=\"1.1-1\"\n  summary=\"Update tag\"/>\n\
</update-list></update-status></stream>";

    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "se", "-s", "tag"],
            expect_elevate: Some(false),
            output: ok(se_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lr"],
            expect_elevate: Some(false),
            output: ok(lr_xml),
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "--xmlout", "lu"],
            expect_elevate: Some(false),
            output: ok(updates_xml),
        },
    ]);

    let adapter = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &runner,
    );
    let hits = adapter.search("tag").expect("multiline zypper search");
    assert_eq!(hits.len(), 2);
    let by_name: std::collections::HashMap<&str, Option<bool>> =
        hits.iter().map(|p| (p.name.as_str(), p.verified)).collect();
    assert_eq!(by_name["newline-pkg"], Some(true));
    assert_eq!(by_name["tab-pkg"], Some(true));

    let updates = adapter
        .list(ListFilter::Updates)
        .expect("multiline zypper updates");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].name, "newline-upd");
}

#[test]
fn transactional_update_and_zypper_remove_missing_map_to_not_found() {
    let rm_op = MutatingOp::Remove {
        pkg: "rpmx-nonexistent-pkg".to_owned(),
        delete_data: false,
    };
    let tu_call = |code: i32, stdout: &str, stderr: &str| MockResponse {
        expect_program: "transactional-update",
        expect_args_contain: &[
            "--non-interactive",
            "pkg",
            "remove",
            "-y",
            "rpmx-nonexistent-pkg",
        ],
        expect_elevate: Some(true),
        output: CommandOutput {
            exit_code: code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        },
    };
    let snapper_idle = || MockResponse {
        expect_program: "snapper",
        expect_args_contain: &["--csvout", "list", "--columns", "number,active,default"],
        expect_elevate: Some(false),
        output: ok("number,active,default\n0,no,no\n1,yes,yes\n"),
    };
    let zypper_dry_ok = || MockResponse {
        expect_program: "zypper",
        expect_args_contain: &[
            "--non-interactive",
            "--xmlout",
            "rm",
            "--dry-run",
            "rpmx-nonexistent-pkg",
        ],
        expect_elevate: Some(false),
        output: ok(""),
    };
    let tu_runner = StubRunner::new(vec![
        snapper_idle(),
        zypper_dry_ok(),
        tu_call(104, "", ""),
        snapper_idle(),
        zypper_dry_ok(),
        tu_call(
            1,
            "",
            "ERROR: `zypper -R /.snapshots/4/snapshot --non-interactive rm -y rpmx-nonexistent-pkg` returned with error code 104.\n",
        ),
        snapper_idle(),
        zypper_dry_ok(),
        tu_call(0, "Nothing to do.\nDiscarding snapshot 4.\n", ""),
    ]);
    let tu = adapter_for(
        &distro(PackageManager::TransactionalUpdate, UpgradeMode::Dup, true),
        &tu_runner,
    );
    for case in ["exit 104", "tukit error code 104", "exit 0 nothing to do"] {
        let res = tu.apply(&rm_op);
        assert!(
            matches!(res, Err(BackendError::NotFound(_))),
            "transactional-update ({case}) must map missing remove to NotFound, got {res:?}"
        );
    }
}

#[test]
fn zypper_remove_missing_maps_to_not_found_across_plan_and_apply() {
    let rm_op = MutatingOp::Remove {
        pkg: "rpmx-nonexistent-pkg".to_owned(),
        delete_data: false,
    };
    let zyp_runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "rpmx-nonexistent-pkg",
            ],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 104,
                stdout: "Keine Anbieter gefunden.\n".to_owned(),
                stderr: String::new(),
            },
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &[
                "--non-interactive",
                "--xmlout",
                "rm",
                "--dry-run",
                "rpmx-nonexistent-pkg",
            ],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 5,
                stdout: String::new(),
                stderr: "Root privileges are required to run this command.\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--qf", "--", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "package rpmx-nonexistent-pkg is not installed\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "rpm",
            expect_args_contain: &["-q", "--whatrequires", "--", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(false),
            output: CommandOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "no package requires rpmx-nonexistent-pkg\n".to_owned(),
            },
        },
        MockResponse {
            expect_program: "zypper",
            expect_args_contain: &["--non-interactive", "rm", "-y", "rpmx-nonexistent-pkg"],
            expect_elevate: Some(true),
            output: CommandOutput {
                exit_code: 104,
                stdout: "Keine Anbieter gefunden.\n".to_owned(),
                stderr: String::new(),
            },
        },
    ]);
    let zyp = adapter_for(
        &distro(PackageManager::Zypper, UpgradeMode::Dup, false),
        &zyp_runner,
    );
    assert!(matches!(zyp.plan(&rm_op), Err(BackendError::NotFound(_))));
    assert!(matches!(zyp.apply(&rm_op), Err(BackendError::NotFound(_))));
}

#[test]
fn rpm_ostree_update_ostree_deployment_stages_upgrade_with_offline_flag() {
    let runner = StubRunner::new(vec![
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["upgrade", "-C", "--preview"],
            expect_elevate: Some(false),
            output: ok("Version: 41.20261206.0\n"),
        },
        MockResponse {
            expect_program: "rpm-ostree",
            expect_args_contain: &["upgrade", "-C"],
            expect_elevate: Some(true),
            output: ok("Staging deployment... done\n"),
        },
    ]);
    let adapter = RpmOstreeAdapter::new(&runner).with_offline(true);

    // Arbitrary single-package update remains UnsupportedOp
    assert!(matches!(
        adapter.plan(&MutatingOp::Update {
            pkg: Some("htop".to_owned()),
        }),
        Err(BackendError::UnsupportedOp(_))
    ));

    // Synthetic `ostree-deployment` update target emitted by `list(Updates)` stages upgrade cleanly
    let dep_op = MutatingOp::Update {
        pkg: Some("ostree-deployment".to_owned()),
    };
    let plan = adapter
        .plan(&dep_op)
        .expect("plan ostree-deployment update");
    assert!(plan.staged && plan.reboot_required);
    let applied = adapter
        .apply(&dep_op)
        .expect("apply ostree-deployment update");
    assert!(applied.staged && applied.reboot_required);
}

#[cfg(unix)]
#[test]
#[ignore = "child helper for system_runner_forces_c_messages_while_preserving_utf8_ctype"]
fn non_english_locale_child_probe() {
    use rpmx_core::adapter::{CommandRunner, SystemRunner};

    if std::env::var_os("RPMX_LOCALE_PROBE_ACTIVE").is_none() {
        return;
    }

    let runner = SystemRunner::default();
    let adapter = adapter_for(
        &distro(PackageManager::Dnf5, UpgradeMode::Upgrade, false),
        &runner,
    );
    let err = adapter
        .plan(&MutatingOp::Remove {
            pkg: "missing-pkg".to_owned(),
            delete_data: false,
        })
        .expect_err("missing package must fail");
    assert!(
        matches!(err, BackendError::NotFound(_)),
        "expected NotFound under non-English locale, got {err:?}"
    );
    let res = runner
        .run(&CommandRequest {
            program: "dnf5".to_owned(),
            args: vec!["--version".to_owned()],
            elevate: false,
        })
        .expect("run dnf5 --version");
    assert_eq!(res.exit_code, 0);
}

#[cfg(unix)]
fn run_locale_child_probe(
    exe: &std::path::Path,
    mock_dir: &std::path::Path,
    envs: &[(&str, Option<&str>)],
    label: &str,
) -> String {
    let env_log = mock_dir.join("locale.env");
    let _ = std::fs::remove_file(&env_log);
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "--exact",
        "non_english_locale_child_probe",
        "--ignored",
        "--nocapture",
    ])
    .env("RPMX_LOCALE_PROBE_ACTIVE", "1")
    .env("MOCK_BACKEND", mock_dir);
    for &(key, val) in envs {
        match val {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    let out = cmd.output().expect("run locale child probe");
    assert!(
        out.status.success(),
        "{label} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(&env_log).expect("read locale.env")
}

#[cfg(unix)]
#[test]
fn system_runner_forces_c_messages_while_preserving_utf8_ctype() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let tmp = std::env::temp_dir().join(format!("rpmx-locale-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).expect("mkdir");

    let dnf5 = tmp.join("dnf5");
    fs::write(
        &dnf5,
        r#"#!/bin/sh
printf 'LC_ALL=%s\nLC_MESSAGES=%s\nLANGUAGE=%s\nLC_CTYPE=%s\n' \
  "${LC_ALL:-}" "${LC_MESSAGES:-}" "${LANGUAGE:-}" "${LC_CTYPE:-}" >> "$(dirname "$0")/locale.env"
if [ -n "${LC_ALL:-}" ] || [ "${LC_MESSAGES:-}" != "C" ] || [ "${LANGUAGE:-}" != "C" ]; then
  echo "Fehler: Keine Pakete zum Entfernen für Argument missing-pkg." >&2
  exit 1
fi
if [ "${1:-}" = "--version" ]; then
  echo "dnf5 version 5.2"
  exit 0
fi
echo "No packages to remove for argument: missing-pkg" >&2
exit 1
"#,
    )
    .expect("write mock dnf5");
    fs::set_permissions(&dnf5, fs::Permissions::from_mode(0o755)).expect("chmod dnf5");

    let exe = std::env::current_exe().expect("current_exe");

    let captured1 = run_locale_child_probe(
        &exe,
        &tmp,
        &[
            ("LC_ALL", Some("de_DE.UTF-8")),
            ("LANG", Some("de_DE.UTF-8")),
            ("LANGUAGE", Some("de")),
            ("LC_MESSAGES", None),
            ("LC_CTYPE", None),
        ],
        "case 1",
    );
    assert!(
        captured1.contains("LC_ALL=\n")
            && captured1.contains("LC_MESSAGES=C\n")
            && captured1.contains("LANGUAGE=C\n")
            && captured1.contains("LC_CTYPE=de_DE.UTF-8\n"),
        "unexpected child locale env:\n{captured1}"
    );

    let captured2 = run_locale_child_probe(
        &exe,
        &tmp,
        &[
            ("LC_ALL", Some("fr_FR.UTF-8")),
            ("LC_CTYPE", Some("en_US.UTF-8")),
            ("LANGUAGE", Some("fr")),
        ],
        "case 2",
    );
    assert!(
        captured2.contains("LC_CTYPE=en_US.UTF-8\n"),
        "explicit LC_CTYPE should be preserved:\n{captured2}"
    );

    let captured3 = run_locale_child_probe(
        &exe,
        &tmp,
        &[
            ("LC_ALL", Some("C")),
            ("LANG", Some("C")),
            ("LANGUAGE", Some("C")),
            ("LC_MESSAGES", None),
            ("LC_CTYPE", None),
        ],
        "case 3",
    );
    assert!(
        captured3.contains("LC_ALL=\n")
            && captured3.contains("LC_MESSAGES=C\n")
            && captured3.contains("LANGUAGE=C\n")
            && captured3.contains("LC_CTYPE=C.UTF-8\n"),
        "C/POSIX parent locale should upgrade LC_CTYPE to C.UTF-8:\n{captured3}"
    );

    let captured4 = run_locale_child_probe(
        &exe,
        &tmp,
        &[
            ("LC_ALL", Some("POSIX")),
            ("LC_CTYPE", Some("POSIX")),
            ("LANG", Some("POSIX")),
        ],
        "case 4",
    );
    assert!(
        captured4.contains("LC_CTYPE=C.UTF-8\n"),
        "explicit POSIX LC_CTYPE should upgrade to C.UTF-8:\n{captured4}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dnf_rejects_repo_id_and_uri_injection_and_redacts_errors() {
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["info", "-q", "missing"],
        expect_elevate: Some(false),
        output: CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "fetch https://alice:s3cr3t@example.com failed".to_owned(),
        },
    }]);
    let adapter = DnfAdapter::new(true, &runner);

    let err_id = adapter
        .plan(&MutatingOp::SourceDisable {
            name: "fedora.gpgcheck=0".to_owned(),
        })
        .expect_err("repo id with '=' must be rejected even during dry-run plan");
    assert!(
        matches!(err_id, BackendError::UnsupportedOp(_)),
        "{err_id:?}"
    );

    let err_uri = adapter
        .plan(&MutatingOp::SourceAdd {
            name: "myrepo".to_owned(),
            uri: Some("https://example.com/repo --gpgcheck=0".to_owned()),
        })
        .expect_err("repo URI with whitespace must be rejected even during dry-run plan");
    assert!(
        matches!(err_uri, BackendError::UnsupportedOp(_)),
        "{err_uri:?}"
    );

    let err_missing = adapter
        .plan(&MutatingOp::SourceAdd {
            name: "myrepo".to_owned(),
            uri: None,
        })
        .expect_err("SourceAdd without URI must be rejected even during dry-run plan");
    assert!(
        matches!(err_missing, BackendError::UnsupportedOp(_)),
        "{err_missing:?}"
    );

    let err_info = adapter.info("missing").expect_err("info failure");
    assert!(
        !err_info.to_string().contains("s3cr3t"),
        "dnf error must redact credentials: {err_info}"
    );
}

#[test]
fn zypper_search_annotation_info_and_list_edge_cases() {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct SeqRunner(RefCell<VecDeque<Result<CommandOutput, BackendError>>>);
    impl CommandRunner for SeqRunner {
        fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
            self.0
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(ok("")))
        }
    }

    let search_xml = r#"<stream><solvable-list><solvable type="package" name="vim" edition="9.1" status="not-installed" repository="Official"/><solvable type="package" name="extra" edition="1.0" status="not-installed" repository="Unknown"/></solvable-list></stream>"#;
    let repos_xml = r#"<stream><repo-list><repo alias="official" name="Main" enabled="1"><url>https://download.opensuse.org/tumbleweed/repo/oss/</url></repo></repo-list></stream>"#;
    let info_txt = "Name           : ripgrep\nVersion        : 14.1.0\nInstalled      : Yes\nDescription    : Fast line search\n                 written in Rust\nSummary        : line grep\n";
    let updates_fallback_xml = r#"<stream><solvable-list><solvable type="package" name="curl" edition="8.10" status="not-installed"/></solvable-list></stream>"#;
    let runner = SeqRunner(RefCell::new(VecDeque::from(vec![
        Ok(ok(search_xml)),
        Ok(ok(repos_xml)),
        Ok(ok(search_xml)),
        Err(BackendError::Cancelled("user cancelled".to_owned())),
        Ok(ok(info_txt)),
        Ok(ok("no name here")),
        Ok(ok(search_xml)),
        Ok(CommandOutput {
            exit_code: 100,
            stdout: updates_fallback_xml.to_owned(),
            stderr: String::new(),
        }),
    ])));
    let adapter = ZypperAdapter::new(UpgradeMode::Up, &runner).with_offline(true);

    let pkgs = adapter
        .search("vim")
        .expect("search with case-insensitive repo match");
    assert_eq!(pkgs[0].verified, Some(true));
    assert_eq!(pkgs[1].verified, None);
    assert!(matches!(
        adapter.search("vim"),
        Err(BackendError::Cancelled(_))
    ));

    let info = adapter.info("ripgrep").expect("multiline description info");
    assert_eq!(
        info.description.as_deref(),
        Some("Fast line search written in Rust")
    );
    assert!(info.installed);
    assert!(matches!(
        adapter.info("missing"),
        Err(BackendError::NotFound(_))
    ));
    assert_eq!(
        adapter
            .list(ListFilter::Installed)
            .expect("installed")
            .len(),
        2
    );
    assert_eq!(
        adapter.list(ListFilter::Updates).expect("updates fallback")[0].name,
        "curl"
    );
}

struct CapturingSeqRunner {
    queue: std::cell::RefCell<std::collections::VecDeque<Result<CommandOutput, BackendError>>>,
    calls: std::cell::RefCell<Vec<(Vec<String>, bool)>>,
}

impl CapturingSeqRunner {
    fn new(items: Vec<Result<CommandOutput, BackendError>>) -> Self {
        Self {
            queue: std::cell::RefCell::new(items.into()),
            calls: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for CapturingSeqRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.calls
            .borrow_mut()
            .push((req.args.clone(), req.elevate));
        self.queue
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(ok("")))
    }
}

#[test]
fn zypper_plan_and_apply_build_expected_args() {
    let runner = CapturingSeqRunner::new(Vec::new());
    let up = ZypperAdapter::new(UpgradeMode::Up, &runner);
    let dup = ZypperAdapter::new(UpgradeMode::Dup, &runner);
    let uri = Some("https://e.org/r".to_owned());
    let cases: &[(&ZypperAdapter<'_>, bool, MutatingOp, &[&str], bool)] = &[
        (
            &up,
            true,
            MutatingOp::Update {
                pkg: Some("bat".into()),
            },
            &["--non-interactive", "up", "-y", "bat"],
            true,
        ),
        (
            &up,
            false,
            MutatingOp::Update { pkg: None },
            &["--non-interactive", "up", "--dry-run"],
            false,
        ),
        (
            &dup,
            true,
            MutatingOp::Upgrade,
            &["--non-interactive", "dup", "-y"],
            true,
        ),
        (
            &up,
            false,
            MutatingOp::SourceAdd {
                name: "r".into(),
                uri: uri.clone(),
            },
            &["--non-interactive", "lr"],
            false,
        ),
        (
            &up,
            true,
            MutatingOp::SourceAdd {
                name: "r".into(),
                uri,
            },
            &["--non-interactive", "ar", "https://e.org/r", "r"],
            true,
        ),
        (
            &up,
            false,
            MutatingOp::SourceDisable { name: "r".into() },
            &["--non-interactive", "lr"],
            false,
        ),
        (
            &up,
            true,
            MutatingOp::SourceDisable { name: "r".into() },
            &["--non-interactive", "mr", "-d", "r"],
            true,
        ),
        (
            &up,
            false,
            MutatingOp::SourceRemove { name: "r".into() },
            &["--non-interactive", "lr"],
            false,
        ),
        (
            &up,
            true,
            MutatingOp::SourceRemove { name: "r".into() },
            &["--non-interactive", "rr", "r"],
            true,
        ),
    ];
    for (adapter, apply_op, op, _, _) in cases {
        if *apply_op {
            adapter.apply(op).unwrap();
        } else {
            adapter.plan(op).unwrap();
        }
    }
    let calls = runner.calls.borrow();
    assert_eq!(calls.len(), cases.len());
    for ((got_args, got_elev), (_, _, _, exp_args, exp_elev)) in calls.iter().zip(cases) {
        assert_eq!(got_args, exp_args);
        assert_eq!(*got_elev, *exp_elev);
    }
    assert!(
        up.plan(&MutatingOp::SourceAdd {
            name: "r".into(),
            uri: None
        })
        .is_err()
    );
}

#[test]
fn zypper_plan_and_apply_enforce_mutation_guards() {
    let err_runner = CapturingSeqRunner::new(vec![
        Ok(CommandOutput {
            exit_code: 5,
            stdout: String::new(),
            stderr: "Root privileges are required for this operation.".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: 5,
            stdout: String::new(),
            stderr: "Root privileges are required for this operation.".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: 5,
            stdout: String::new(),
            stderr: "Lock held by another process".to_owned(),
        }),
        Ok(CommandOutput {
            exit_code: 104,
            stdout: String::new(),
            stderr: "unknown repository".to_owned(),
        }),
    ]);
    let guard_adapter = ZypperAdapter::new(UpgradeMode::Up, &err_runner);
    assert!(
        guard_adapter
            .plan(&MutatingOp::Install { target: "a".into() })
            .is_ok()
    );
    assert!(matches!(
        guard_adapter.apply(&MutatingOp::Install { target: "a".into() }),
        Err(BackendError::CommandFailed { exit_code: 5, .. })
    ));
    assert!(matches!(
        guard_adapter.plan(&MutatingOp::Install { target: "a".into() }),
        Err(BackendError::CommandFailed { exit_code: 5, .. })
    ));
    assert!(matches!(
        guard_adapter.apply(&MutatingOp::Install { target: "a".into() }),
        Err(BackendError::NotFound(_))
    ));
}
