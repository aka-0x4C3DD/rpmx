use std::cell::RefCell;
use std::collections::VecDeque;

use rpmx_core::adapter::{
    BackendError, CommandOutput, CommandRequest, CommandRunner, DistroAdapter, DnfAdapter,
    ListFilter, MutatingOp, adapter_for,
};
use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

struct MockResponse {
    expect_program: &'static str,
    expect_args_contain: &'static [&'static str],
    expect_elevate: Option<bool>,
    output: CommandOutput,
}

struct StubRunner {
    responses: RefCell<VecDeque<MockResponse>>,
    recorded: RefCell<Vec<CommandRequest>>,
}

impl StubRunner {
    fn new(responses: Vec<MockResponse>) -> Self {
        Self {
            responses: RefCell::new(VecDeque::from(responses)),
            recorded: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<CommandRequest> {
        self.recorded.borrow().clone()
    }
}

impl CommandRunner for StubRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.recorded.borrow_mut().push(req.clone());
        let expected = self
            .responses
            .borrow_mut()
            .pop_front()
            .expect("unexpected command call");
        assert_eq!(req.program, expected.expect_program);
        for arg in expected.expect_args_contain {
            assert!(
                req.args.iter().any(|a| a == arg),
                "expected arg `{arg}` in {:?} for {}",
                req.args,
                req.program
            );
        }
        if let Some(elevate) = expected.expect_elevate {
            assert_eq!(req.elevate, elevate);
        }
        Ok(expected.output)
    }
}

fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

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
    assert_eq!(runner.calls().len(), 5);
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
    assert_eq!(installed.len(), 2);
    assert_eq!(installed[0].name, "htop");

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
    let runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["search", "tree"],
        expect_elevate: Some(false),
        output: ok(raw),
    }]);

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
    let runner = StubRunner::new(vec![]);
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

    assert_eq!(runner.calls(), Vec::new());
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
            expect_program: "transactional-update",
            expect_args_contain: &["--non-interactive", "dup"],
            expect_elevate: Some(true),
            output: ok("Please reboot your machine to activate the changes.\n"),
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
    let dnf_runner = StubRunner::new(vec![MockResponse {
        expect_program: "dnf5",
        expect_args_contain: &["-C", "search", "-q", "ripgrep"],
        expect_elevate: Some(false),
        output: ok("ripgrep.x86_64 : Search tool\n"),
    }]);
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
