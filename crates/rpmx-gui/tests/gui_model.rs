use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rpmx_core::adapter::{MutatingOp, PackageSummary};
use rpmx_core::config::{
    RpmxConfig, ScopeSetting, StartupTab, UiColorScheme, UiDensity, UiSurfaceStyle, UiTheme,
};
use rpmx_core::diagnostics::IssueTemplate;
use rpmx_core::events::PlannedChange;
use rpmx_core::scheduler::{
    ConfirmPlan, PlanDelta, ResourceLock, SchedulerEvent, SchedulerSnapshot, ScopeChoice, TaskId,
    TaskSnapshot, TaskState,
};
use rpmx_gui::bridge::{BridgeProbe, CliBridge, resolve_bridge_with};
use rpmx_gui::catalog::{
    AppStreamCatalog, AppStreamComponent, IconResolution, load_catalog_from_dirs,
    parse_appstream_xml, resolve_icon_policy,
};
use rpmx_gui::model::{
    ActionAvailability, ArtifactKind, ConfirmationDraft, FeedbackDraft, GuiModel, LayoutMode,
    MAX_ACTIVITY_LOG_LINES, PackageSortOrder, PreferencesPageId, TwoStepRepoTrust, UiBanner,
    ViewTab, action_availability_for_locks, classify_local_artifact, clear_local_caches_at,
    filter_preferences_entries, format_task_state_label, ignore_update_package,
    measure_cache_bytes_at, move_source_priority, render_systemd_user_units,
    should_refresh_updates_cache, source_provider_id, source_supports_toggle,
    toggle_enabled_source, unignore_update_package,
};
use rpmx_gui::systemd::{
    FlatpakHostProbe, TimerOperation, TimerProbe, TimerStatus, TimerTarget,
    apply_native_timer_op_with, detect_timer_probe, resolve_timer_target_with,
};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "rpmx-gui-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn host_bridge_resolution_env_sibling_path_and_flatpak_info() {
    let dir = temp_dir("bridge");
    let fake_bin = dir.join("rpmx-custom");
    fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").expect("write custom bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let env_res = resolve_bridge_with(BridgeProbe {
        env_cli_bin: Some(fake_bin.to_string_lossy().into_owned()),
        flatpak_info_exists: true,
        sibling_cli: None,
        path_has_rpmx: false,
        host_rpmx_reachable: false,
    });
    assert_eq!(
        env_res,
        CliBridge::Direct {
            program: fake_bin.to_string_lossy().into_owned()
        }
    );

    let flatpak_missing = resolve_bridge_with(BridgeProbe {
        env_cli_bin: None,
        flatpak_info_exists: true,
        sibling_cli: Some(PathBuf::from("/app/bin/rpmx")),
        path_has_rpmx: true,
        host_rpmx_reachable: false,
    });
    assert_eq!(flatpak_missing, CliBridge::MissingHostCli);

    let flatpak_ready = resolve_bridge_with(BridgeProbe {
        env_cli_bin: None,
        flatpak_info_exists: true,
        sibling_cli: None,
        path_has_rpmx: false,
        host_rpmx_reachable: true,
    });
    assert_eq!(flatpak_ready, CliBridge::FlatpakHost);
    let inv = flatpak_ready
        .invocation(&["search", "ripgrep"])
        .expect("invocation");
    assert_eq!(inv.program, "flatpak-spawn");
    assert_eq!(
        inv.args,
        vec!["--host", "rpmx", "--output", "json", "search", "ripgrep"]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn catalog_parses_appstream_xml_and_respects_icon_download_policy() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.14">
  <component type="desktop-application">
    <id>org.mozilla.firefox</id>
    <pkgname>firefox</pkgname>
    <name>Firefox</name>
    <summary>Browse the Web</summary>
    <icon type="stock">firefox</icon>
    <icon type="remote">https://dl.flathub.org/repo/appstream/firefox.png</icon>
  </component>
</components>"#;

    let components = parse_appstream_xml(xml);
    assert_eq!(components.len(), 1);
    let c: &AppStreamComponent = &components[0];
    assert_eq!(c.id, "org.mozilla.firefox");
    assert_eq!(c.pkgname.as_deref(), Some("firefox"));
    assert_eq!(c.stock_icon.as_deref(), Some("firefox"));
    assert_eq!(
        c.remote_icon.as_deref(),
        Some("https://dl.flathub.org/repo/appstream/firefox.png")
    );

    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(components);
    let matched = catalog
        .find_for_package("firefox")
        .expect("lookup by pkgname");
    assert_eq!(matched.name, "Firefox");

    let mut cfg = RpmxConfig::default();
    cfg.downloads.icons = false;
    cfg.offline = false;
    assert_eq!(
        resolve_icon_policy(matched, &[], &cfg),
        IconResolution::ThemeIcon("firefox".to_owned())
    );

    cfg.downloads.icons = true;
    cfg.offline = true;
    assert_eq!(
        resolve_icon_policy(matched, &[], &cfg),
        IconResolution::ThemeIcon("firefox".to_owned())
    );

    cfg.offline = false;
    let only_remote = AppStreamComponent {
        id: "io.example.Remote".to_owned(),
        pkgname: Some("remote-app".to_owned()),
        name: "Remote App".to_owned(),
        summary: None,
        stock_icon: None,
        cached_icon: None,
        remote_icon: Some("https://example.invalid/icon.png".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        resolve_icon_policy(&only_remote, &[], &cfg),
        IconResolution::RemoteDownload("https://example.invalid/icon.png".to_owned())
    );
    // Reject non-HTTPS remote icons cleanly.
    let insecure_remote = AppStreamComponent {
        remote_icon: Some("http://example.invalid/icon.png".to_owned()),
        ..only_remote
    };
    assert_eq!(
        resolve_icon_policy(&insecure_remote, &[], &cfg),
        IconResolution::FallbackIcon("package-x-generic".to_owned())
    );
}

#[test]
fn backpressure_handles_10000_items_and_coalesces_progress_without_dropping_terminal_events() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".into(),
        },
    );
    let search_id = TaskId(1);
    let tx_id = TaskId(2);
    model.set_active_browse_task(Some(search_id));

    let mut batch = Vec::with_capacity(12_005);
    batch.push(SchedulerEvent::TaskSubmitted {
        task_id: search_id,
        label: "search *".to_owned(),
    });
    for i in 0..10_000 {
        let item = PackageSummary {
            name: format!("pkg-{i:05}"),
            version: Some("1.0".to_owned()),
            source: "native".to_owned(),
            installed: false,
            summary: Some(format!("Summary {i}")),
        };
        batch.push(SchedulerEvent::Item {
            task_id: search_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(item).expect("serialize pkg"),
        });
    }
    for i in 0..2_000_u16 {
        batch.push(SchedulerEvent::Progress {
            task_id: tx_id,
            stage: "dnf5".to_owned(),
            message: format!("Step {i}"),
            percent: Some(f32::from(i % 100)),
            cancellable: Some(i < 1950),
        });
    }
    batch.push(SchedulerEvent::Error {
        task_id: tx_id,
        code: "partial_warn".to_owned(),
        message: "checksum hint".to_owned(),
        hint: Some("retry".to_owned()),
    });
    batch.push(SchedulerEvent::Finished {
        task_id: tx_id,
        state: TaskState::RebootRequired,
        exit_code: 0,
        staged: true,
        reboot_required: true,
        summary: Some("Staged update; reboot required".to_owned()),
    });

    model.ingest_events(&batch);

    assert_eq!(model.browse_total_items(), 10_000);
    assert!(model.browse_visible_page().len() <= 100);
    assert!(model.activity_logs().len() <= MAX_ACTIVITY_LOG_LINES);
    assert!(matches!(
        model.banner(),
        UiBanner::RebootRequired { summary } if summary.contains("Staged update")
    ));
    assert_eq!(model.latest_progress_message(tx_id), Some("Step 1999"));
}

#[test]
fn lock_conflict_masks_only_overlapping_controls() {
    let mut held = BTreeSet::new();
    held.insert(ResourceLock::NativeSystem);
    let snap = SchedulerSnapshot {
        tasks: vec![TaskSnapshot {
            id: TaskId(1),
            label: "dnf upgrade".to_owned(),
            state: TaskState::Running,
            locks: vec![ResourceLock::NativeSystem],
            requires_elevation: true,
            progress_message: Some("Installing".to_owned()),
            progress_percent: Some(50.0),
            cancellable: true,
        }],
        held_locks: held,
        auth_busy: true,
    };

    assert_eq!(
        action_availability_for_locks(&snap, &[ResourceLock::NativeSystem]),
        ActionAvailability::Busy("Waiting for active system transaction")
    );
    assert_eq!(
        action_availability_for_locks(&snap, &[ResourceLock::FlatpakUser]),
        ActionAvailability::Available
    );
    assert_eq!(
        action_availability_for_locks(&snap, &[ResourceLock::AppImageTarget("krita".into())]),
        ActionAvailability::Available
    );

    let mut held_ai = BTreeSet::new();
    held_ai.insert(ResourceLock::AppImageTarget("krita".into()));
    let snap_ai = SchedulerSnapshot {
        tasks: Vec::new(),
        held_locks: held_ai,
        auth_busy: false,
    };
    assert!(matches!(
        action_availability_for_locks(&snap_ai, &[ResourceLock::AppImageTarget("krita".into())]),
        ActionAvailability::Busy(_)
    ));
    assert_eq!(
        action_availability_for_locks(&snap_ai, &[ResourceLock::AppImageTarget("obsidian".into())]),
        ActionAvailability::Available
    );
}

#[test]
fn confirmation_sheet_handles_ask_scope_sha256_validation_and_plan_delta() {
    let mut cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        tarball_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    cfg.security.require_sha256 = true;

    let plan = ConfirmPlan {
        action: "install".to_owned(),
        source: "tarball".to_owned(),
        requires_elevation: false,
        reboot_required: false,
        summary: "Install helix 25.01".to_owned(),
        changes: vec![PlannedChange {
            action: "install".to_owned(),
            name: "helix".to_owned(),
            version: Some("25.01".to_owned()),
            source: "tarball".to_owned(),
        }],
    };
    let updated_plan = ConfirmPlan {
        requires_elevation: true,
        changes: vec![
            plan.changes[0].clone(),
            PlannedChange {
                action: "install".to_owned(),
                name: "tree-sitter".to_owned(),
                version: Some("0.24".to_owned()),
                source: "tarball".to_owned(),
            },
        ],
        ..plan.clone()
    };
    let delta = PlanDelta::diff(&plan, &updated_plan);

    let mut draft = ConfirmationDraft::from_plan(TaskId(9), plan, delta, &cfg);
    assert!(draft.allow_scope_choice);
    assert!(draft.requires_sha256);
    assert!(draft.selected_scope.is_some());
    assert!(draft.delta.is_some());
    assert!(draft.validate_before_confirm().is_err());

    draft.sha256_hex = "not-valid-hex".to_owned();
    assert!(draft.validate_before_confirm().is_err());

    draft.sha256_hex = "a".repeat(64);
    draft.selected_scope = Some(ScopeChoice::System);
    let overrides = draft.validate_before_confirm().expect("valid draft");
    assert_eq!(overrides.scope, Some(ScopeChoice::System));
    assert_eq!(overrides.sha256, Some("a".repeat(64)));
    assert!(
        overrides
            .locks
            .as_ref()
            .is_some_and(|l| l.contains(&ResourceLock::NativeSystem))
    );
}

#[test]
fn guided_copr_obs_trust_flow_chains_source_add_before_install() {
    let mut cfg = RpmxConfig::default();
    cfg.security.confirm_third_party_repos = true;

    let flow = TwoStepRepoTrust::plan_if_needed("copr", "atim/lazygit", "lazygit", &cfg)
        .expect("third-party trust confirmation required");
    assert_eq!(flow.repo_source, "copr");
    assert_eq!(flow.repo_id, "atim/lazygit");
    assert_eq!(flow.package_target, "lazygit");
    assert_eq!(
        flow.op_step_1(),
        MutatingOp::SourceAdd {
            name: "atim/lazygit".to_owned(),
            uri: None
        }
    );
    assert_eq!(
        flow.op_step_2(),
        MutatingOp::Install {
            target: "lazygit".to_owned()
        }
    );

    cfg.security.confirm_third_party_repos = false;
    assert!(TwoStepRepoTrust::plan_if_needed("copr", "atim/lazygit", "lazygit", &cfg).is_none());
}

#[test]
fn drag_and_drop_classifier_routes_supported_files_and_rejects_unknown() {
    assert_eq!(
        classify_local_artifact("/tmp/tool.rpm").expect("rpm"),
        ArtifactKind::LocalRpm
    );
    assert_eq!(
        classify_local_artifact("/tmp/Editor.AppImage").expect("appimage"),
        ArtifactKind::AppImage
    );
    assert_eq!(
        classify_local_artifact("/tmp/cli-1.2.3.tar.zst").expect("tarball"),
        ArtifactKind::Tarball
    );
    assert_eq!(
        classify_local_artifact("/tmp/app.flatpakref").expect("flatpak"),
        ArtifactKind::FlatpakBundle
    );
    assert!(classify_local_artifact("/tmp/notes.txt").is_err());
}

#[test]
fn ui_states_and_responsive_layout_handle_phone_and_error_cases() {
    assert_eq!(LayoutMode::for_width(360), LayoutMode::Compact);
    assert_eq!(LayoutMode::for_width(720), LayoutMode::Desktop);

    let missing_model = GuiModel::new(RpmxConfig::default(), CliBridge::MissingHostCli);
    assert_eq!(missing_model.banner(), &UiBanner::MissingHostCli);

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let cfg_off = RpmxConfig {
        offline: true,
        ..Default::default()
    };
    model.apply_config(cfg_off);
    assert!(matches!(model.banner(), UiBanner::Offline));

    model.set_tab(ViewTab::Browse);
    model.set_loading(true);
    assert!(model.is_loading());
    model.set_loading(false);
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(4),
        state: TaskState::ElevationDenied,
        exit_code: 12,
        staged: false,
        reboot_required: false,
        summary: Some("Polkit cancelled".to_owned()),
    }]);
    assert!(matches!(model.banner(), UiBanner::PermissionDenied { .. }));
}

#[test]
fn preferences_search_cache_ttl_systemd_units_and_feedback_defaults_work() {
    let hits = filter_preferences_entries("parallel");
    assert!(
        hits.iter()
            .any(|e| e.key == "downloads.parallel" && e.page == PreferencesPageId::Advanced)
    );
    let source_hits = filter_preferences_entries("priority");
    assert!(
        source_hits
            .iter()
            .any(|e| e.key == "sources.priority" && e.page == PreferencesPageId::Sources)
    );
    let update_hits = filter_preferences_entries("reboot");
    assert!(
        update_hits.iter().any(|e| e.key == "updates.ask_for_reboot"
            && e.page == PreferencesPageId::UpdatesAndBehavior)
    );

    assert!(should_refresh_updates_cache(None, 1_000, 60));
    assert!(!should_refresh_updates_cache(Some(900), 1_000, 60));
    assert!(should_refresh_updates_cache(Some(100), 4_000, 60));
    // interval=0 disables stale refresh trigger cleanly
    assert!(!should_refresh_updates_cache(Some(100), 4_000, 0));

    let (service, timer) = render_systemd_user_units(360);
    assert!(service.contains("--check-updates"));
    assert!(timer.contains("OnUnitActiveSec=360m"));

    let bug_draft = FeedbackDraft::for_template(IssueTemplate::BugReport);
    assert!(bug_draft.attach_diagnostics);
    let feedback_draft = FeedbackDraft::for_template(IssueTemplate::Feedback);
    assert!(!feedback_draft.attach_diagnostics);
    let empty_diag = json!({ "ignored": true });
    let _ = empty_diag;
}

#[test]
fn catalog_loads_gzip_appstream_cached_icons_and_bounded_https_cache() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let dir = temp_dir("catalog-gz");
    let sw_dir = dir.join("swcatalog/xml");
    let icon_dir = dir.join("swcatalog/icons/fedora/64x64");
    fs::create_dir_all(&sw_dir).expect("mkdir swcatalog");
    fs::create_dir_all(&icon_dir).expect("mkdir icon_dir");

    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components>
  <component type="desktop-application">
    <id>org.example.Editor</id>
    <pkgname>ed-gui</pkgname>
    <name>Example Editor</name>
    <summary>Edit files cleanly</summary>
    <icon type="cached">editor.png</icon>
    <icon type="remote">https://example.invalid/editor.png</icon>
  </component>
</components>"#;

    let gz_path = sw_dir.join("fedora.xml.gz");
    let mut gzip = Command::new("gzip")
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn gzip");
    gzip.stdin
        .take()
        .expect("gzip stdin")
        .write_all(xml.as_bytes())
        .expect("write xml to gzip");
    let output = gzip.wait_with_output().expect("wait gzip");
    assert!(output.status.success());
    fs::write(&gz_path, &output.stdout).expect("write xml.gz");

    let cached_png = icon_dir.join("editor.png");
    fs::write(&cached_png, b"PNG_BYTES").expect("write dummy icon");

    let catalog = load_catalog_from_dirs(std::slice::from_ref(&sw_dir));
    let comp = catalog
        .find_for_package("ed-gui")
        .expect("gzip AppStream component should be indexed");
    assert_eq!(comp.name, "Example Editor");

    let cfg = RpmxConfig::default();
    assert_eq!(
        resolve_icon_policy(comp, std::slice::from_ref(&icon_dir), &cfg),
        IconResolution::CachedFile(cached_png)
    );

    let key = rpmx_gui::catalog::cached_icon_filename("https://example.invalid/editor.svg?v=1");
    assert!(
        std::path::Path::new(&key)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
            && !key.contains('/')
            && !key.contains("..")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn systemd_timer_resolves_native_rpm_flatpak_and_rejects_dev_builds() {
    let dev_only = resolve_timer_target_with(TimerProbe {
        flatpak_host: None,
        current_exe: Some(PathBuf::from("/home/dev/rpmx/target/debug/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: false,
        user_xdg_config_home: Some(PathBuf::from("/home/dev/.config")),
        local_systemd_available: true,
    });
    assert!(
        dev_only.is_err(),
        "must reject cargo target/debug binary when no valid RPM install exists"
    );

    let dev_with_rpm = resolve_timer_target_with(TimerProbe {
        flatpak_host: None,
        current_exe: Some(PathBuf::from("/home/dev/rpmx/target/debug/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: true,
        user_xdg_config_home: Some(PathBuf::from("/home/dev/.config")),
        local_systemd_available: true,
    })
    .expect("valid RPM binary fallback");
    assert_eq!(
        dev_with_rpm,
        TimerTarget::Native {
            exec_start: "/usr/bin/rpmx-gui --check-updates".to_owned(),
            unit_dir: PathBuf::from("/home/dev/.config/systemd/user"),
        }
    );

    let installed_custom = resolve_timer_target_with(TimerProbe {
        flatpak_host: None,
        current_exe: Some(PathBuf::from("/usr/local/bin/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: false,
        user_xdg_config_home: Some(PathBuf::from("/home/alice/.config")),
        local_systemd_available: true,
    })
    .expect("installed non-RPM native prefix");
    assert_eq!(
        installed_custom,
        TimerTarget::Native {
            exec_start: "/usr/local/bin/rpmx-gui --check-updates".to_owned(),
            unit_dir: PathBuf::from("/home/alice/.config/systemd/user"),
        }
    );

    let flatpak_ok = resolve_timer_target_with(TimerProbe {
        flatpak_host: Some(FlatpakHostProbe {
            host_flatpak_bin: Some(PathBuf::from("/usr/bin/flatpak")),
            host_xdg_config_home: Some(PathBuf::from("/home/alice/.config")),
            host_systemd_available: true,
        }),
        current_exe: Some(PathBuf::from("/app/bin/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: false,
        user_xdg_config_home: Some(PathBuf::from("/home/alice/.var/app/rpmx/config")),
        local_systemd_available: false,
    })
    .expect("flatpak host timer");
    assert_eq!(
        flatpak_ok,
        TimerTarget::FlatpakHost {
            exec_start:
                "/usr/bin/flatpak run --command=rpmx-gui io.github.aka_0x4C3DD.rpmx --check-updates"
                    .to_owned(),
            host_unit_dir: PathBuf::from("/home/alice/.config/systemd/user"),
        }
    );

    let flatpak_blocked = resolve_timer_target_with(TimerProbe {
        flatpak_host: Some(FlatpakHostProbe {
            host_flatpak_bin: Some(PathBuf::from("/usr/bin/flatpak")),
            host_xdg_config_home: None,
            host_systemd_available: false,
        }),
        current_exe: Some(PathBuf::from("/app/bin/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: false,
        user_xdg_config_home: Some(PathBuf::from("/home/alice/.var/app/rpmx/config")),
        local_systemd_available: false,
    });
    assert!(
        flatpak_blocked.is_err(),
        "must fail cleanly when host config/systemd access is absent"
    );
}

#[test]
fn systemd_timer_installer_runs_daemon_reload_atomically_and_handles_failures() {
    let dir = temp_dir("systemd-atomic");
    let unit_dir = dir.join("config/systemd/user");
    let target = TimerTarget::Native {
        exec_start: "/usr/local/bin/rpmx-gui --check-updates".to_owned(),
        unit_dir: unit_dir.clone(),
    };

    let mut real_calls: Vec<Vec<String>> = Vec::new();
    let status = apply_native_timer_op_with(
        TimerOperation::Install {
            interval_minutes: 90,
        },
        &target,
        |args| {
            real_calls.push(args.to_vec());
            Ok(String::new())
        },
    )
    .expect("atomic install succeeds");
    assert_eq!(status, TimerStatus::Enabled);
    assert!(unit_dir.join("rpmx-update-check.service").is_file());
    assert!(unit_dir.join("rpmx-update-check.timer").is_file());
    assert_eq!(
        real_calls,
        vec![
            vec!["--user".to_owned(), "daemon-reload".to_owned()],
            vec![
                "--user".to_owned(),
                "enable".to_owned(),
                "--now".to_owned(),
                "rpmx-update-check.timer".to_owned()
            ],
        ]
    );
    for entry in fs::read_dir(&unit_dir).expect("read unit dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".rpmx-tmp"), "leftover tmp file: {name}");
    }

    // Failure in systemctl enable cleans up newly written unit files and surfaces stderr.
    let fail_dir = dir.join("fail/systemd/user");
    let fail_target = TimerTarget::Native {
        exec_start: "/usr/bin/rpmx-gui --check-updates".to_owned(),
        unit_dir: fail_dir.clone(),
    };
    let err = apply_native_timer_op_with(
        TimerOperation::Install {
            interval_minutes: 60,
        },
        &fail_target,
        |args| {
            if args.contains(&"enable".to_owned()) {
                Err("systemctl stderr: Failed to connect to user scope bus".to_owned())
            } else {
                Ok(String::new())
            }
        },
    )
    .expect_err("enable failure must return Err");
    assert!(err.contains("Failed to connect to user scope bus"));
    assert!(!fail_dir.join("rpmx-update-check.service").exists());
    assert!(!fail_dir.join("rpmx-update-check.timer").exists());

    let mut dis_calls = Vec::new();
    let dis = apply_native_timer_op_with(TimerOperation::Disable, &target, |args| {
        dis_calls.push(args.to_vec());
        Ok(String::new())
    })
    .expect("disable timer");
    assert_eq!(dis, TimerStatus::Disabled);
    assert!(dis_calls[0].contains(&"disable".to_owned()));

    let mut rm_calls = Vec::new();
    let rm = apply_native_timer_op_with(TimerOperation::Remove, &target, |args| {
        rm_calls.push(args.to_vec());
        Ok(String::new())
    })
    .expect("remove timer");
    assert_eq!(rm, TimerStatus::NotInstalled);
    assert!(
        rm_calls
            .last()
            .is_some_and(|a| a.contains(&"daemon-reload".to_owned()))
    );
    assert!(!unit_dir.join("rpmx-update-check.timer").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn headless_check_updates_runs_without_display_or_gtk_and_updates_cache() {
    use std::process::Command;

    let dir = temp_dir("check-updates-nodisplay");
    let mock_cli = dir.join("rpmx");
    let cache_dir = dir.join("cache");
    fs::create_dir_all(&cache_dir).expect("mkdir cache");
    fs::write(
        &mock_cli,
        r#"#!/bin/sh
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}\n'
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"item","kind":"package","data":{"name":"ripgrep","version":"14.1.1","source":"native","installed":false,"summary":"fast grep"}}\n'
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}\n'
"#,
    )
    .expect("write mock cli");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&mock_cli, fs::Permissions::from_mode(0o755)).expect("chmod mock cli");
    }

    let out = Command::new(env!("CARGO_BIN_EXE_rpmx-gui"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("RPMX_CLI_BIN", &mock_cli)
        .env("XDG_CACHE_HOME", &cache_dir)
        .arg("--check-updates")
        .output()
        .expect("run rpmx-gui --check-updates without display");
    assert!(
        out.status.success(),
        "must succeed without display: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("1 update(s) available."));
    assert!(cache_dir.join("rpmx/updates-check.json").is_file());

    // Failing check must propagate non-zero exit without claiming up-to-date or poisoning cache.
    let fail_cli = dir.join("rpmx-fail");
    let fail_cache = dir.join("fail-cache");
    fs::create_dir_all(&fail_cache).expect("mkdir fail cache");
    fs::write(
        &fail_cli,
        r#"#!/bin/sh
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"error","code":"unsupported_distro","message":"Unsupported Linux distribution"}\n'
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"done","ok":false,"exit_code":11,"staged":false,"reboot_required":false}\n'
exit 11
"#,
    )
    .expect("write failing mock cli");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fail_cli, fs::Permissions::from_mode(0o755))
            .expect("chmod failing mock cli");
    }
    let fail_out = Command::new(env!("CARGO_BIN_EXE_rpmx-gui"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("RPMX_CLI_BIN", &fail_cli)
        .env("XDG_CACHE_HOME", &fail_cache)
        .arg("--check-updates")
        .output()
        .expect("run rpmx-gui --check-updates failing");
    assert_eq!(fail_out.status.code(), Some(11));
    assert!(
        !String::from_utf8_lossy(&fail_out.stdout).contains("System is up to date"),
        "failed check must not report up-to-date"
    );
    assert!(
        !fail_cache.join("rpmx/updates-check.json").exists(),
        "failed check must not write cache marker"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn model_tracks_per_query_loading_no_results_pagination_ignore_priority_and_plain_labels() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    // Background detect completing must NOT clear active Browse loading.
    let detect_id = TaskId(1);
    let browse_id = TaskId(2);
    model.set_active_detect_task(Some(detect_id));
    model.begin_browse_search("nonexistent-pkg", Some(browse_id));
    assert!(model.is_browse_loading());
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: detect_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Detected Fedora".to_owned()),
    }]);
    assert!(model.is_browse_loading());

    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: browse_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 0 result(s)".to_owned()),
    }]);
    assert!(!model.is_browse_loading());
    assert!(model.browse_has_searched());
    assert_eq!(model.last_browse_query(), Some("nonexistent-pkg"));

    // Paginate installed and updates beyond 100 items cleanly.
    let upd_id = TaskId(3);
    model.set_active_updates_task(Some(upd_id));
    let mut upd_events = Vec::new();
    for i in 0..150 {
        let pkg = PackageSummary {
            name: format!("upd-{i:03}"),
            version: Some("2.0".to_owned()),
            source: "native".to_owned(),
            installed: true,
            summary: None,
        };
        upd_events.push(SchedulerEvent::Item {
            task_id: upd_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(pkg).expect("upd json"),
        });
    }
    model.ingest_events(&upd_events);
    assert_eq!(model.updates_total_pages(), 2);
    assert_eq!(model.updates_visible_page().len(), 100);
    model.set_updates_page(1);
    assert_eq!(model.updates_visible_page().len(), 50);

    // Ignore updates package deduplicates case-insensitively and updates in-memory list.
    assert!(ignore_update_package(model.config_mut(), "upd-000"));
    assert!(!ignore_update_package(model.config_mut(), "UPD-000"));
    model.drop_ignored_update("upd-000");
    assert!(!model.updates_items().iter().any(|p| p.name == "upd-000"));

    // Priority movement stays bounded cleanly.
    let mut cfg = RpmxConfig::default();
    let orig_first = cfg.priority[0].clone();
    let orig_second = cfg.priority[1].clone();
    assert!(!move_source_priority(&mut cfg, 0, -1));
    assert!(move_source_priority(&mut cfg, 0, 1));
    assert_eq!(cfg.priority[0], orig_second);
    assert_eq!(cfg.priority[1], orig_first);

    // Plain-English state formatting avoids debug variant strings.
    assert_eq!(
        format_task_state_label(TaskState::AwaitingAuthorization),
        "Waiting for administrator permission"
    );
    assert_eq!(
        format_task_state_label(TaskState::RunningNonInterruptible),
        "Committing changes"
    );

    // Provider resolution & toggleability.
    let native_src = rpmx_core::adapter::RepoSource {
        id: "fedora".to_owned(),
        name: "Fedora".to_owned(),
        enabled: true,
        uri: None,
        source: Some("native".to_owned()),
    };
    let virtual_src = rpmx_core::adapter::RepoSource {
        id: "appimage-user".to_owned(),
        name: "AppImage".to_owned(),
        enabled: true,
        uri: None,
        source: Some("appimage".to_owned()),
    };
    assert_eq!(source_provider_id(&native_src), "native");
    assert!(source_supports_toggle(&native_src));
    assert!(!source_supports_toggle(&virtual_src));
}

#[test]
fn fetch_https_icon_caches_via_curl_and_blocks_insecure_or_empty() {
    let dir = temp_dir("icon-curl");
    let bin_dir = dir.join("bin");
    let cache_dir = dir.join("cache");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let curl_stub = bin_dir.join("curl");
    fs::write(
        &curl_stub,
        r#"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output|-o) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '<svg xmlns="http://www.w3.org/2000/svg"></svg>' > "$out"
"#,
    )
    .expect("write mock curl");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&curl_stub, fs::Permissions::from_mode(0o755)).expect("chmod curl");
    }

    assert!(rpmx_gui::catalog::fetch_https_icon("http://bad.example/a.svg", &cache_dir).is_none());
    let fetched = rpmx_gui::catalog::fetch_https_icon_with_program(
        curl_stub.to_str().expect("utf8 curl"),
        "https://example.invalid/app.svg",
        &cache_dir,
    )
    .expect("mock https icon cached");
    assert!(fetched.is_file());
    let _ = fs::remove_dir_all(&dir);
}

struct RealTimerCleanup {
    svc: PathBuf,
    tmr: PathBuf,
    flatpak: bool,
}

impl Drop for RealTimerCleanup {
    fn drop(&mut self) {
        if self.flatpak {
            let _ = rpmx_gui::systemd::apply_timer_operation(TimerOperation::Remove);
            return;
        }
        let _ = rpmx_gui::systemd::run_systemctl_user(&[
            "--user".to_owned(),
            "disable".to_owned(),
            "--now".to_owned(),
            "rpmx-update-check.timer".to_owned(),
        ]);
        let _ = fs::remove_file(&self.svc);
        let _ = fs::remove_file(&self.tmr);
        let _ = rpmx_gui::systemd::run_systemctl_user(&[
            "--user".to_owned(),
            "daemon-reload".to_owned(),
        ]);
    }
}

fn verify_real_native_systemd_lifecycle() {
    let cfg_dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .expect("HOME or XDG_CONFIG_HOME for systemd --user");
    let unit_dir = cfg_dir.join("systemd/user");
    let svc = unit_dir.join("rpmx-update-check.service");
    let tmr = unit_dir.join("rpmx-update-check.timer");
    assert!(
        !svc.exists() && !tmr.exists(),
        "refusing to overwrite pre-existing user timer units in {}",
        unit_dir.display()
    );
    let _cleanup = RealTimerCleanup {
        svc: svc.clone(),
        tmr: tmr.clone(),
        flatpak: false,
    };
    let target = TimerTarget::Native {
        exec_start: "/bin/true --check-updates".to_owned(),
        unit_dir,
    };

    verify_native_install_and_update(&target, &tmr);
    verify_native_dbus_failure_disable_and_remove(&target, &svc, &tmr);
}

fn verify_native_install_and_update(target: &TimerTarget, tmr: &Path) {
    let installed = apply_native_timer_op_with(
        TimerOperation::Install {
            interval_minutes: 30,
        },
        target,
        rpmx_gui::systemd::run_systemctl_user,
    )
    .expect("real systemd timer install + daemon-reload + enable --now");
    assert_eq!(installed, TimerStatus::Enabled);
    assert_eq!(
        rpmx_gui::systemd::run_systemctl_user(&[
            "--user".to_owned(),
            "is-enabled".to_owned(),
            "rpmx-update-check.timer".to_owned(),
        ])
        .expect("is-enabled")
        .trim(),
        "enabled"
    );
    assert_eq!(
        rpmx_gui::systemd::run_systemctl_user(&[
            "--user".to_owned(),
            "is-active".to_owned(),
            "rpmx-update-check.timer".to_owned(),
        ])
        .expect("is-active")
        .trim(),
        "active"
    );
    let timers_out = rpmx_gui::systemd::run_systemctl_user(&[
        "--user".to_owned(),
        "list-timers".to_owned(),
        "--all".to_owned(),
        "--no-pager".to_owned(),
    ])
    .expect("list-timers");
    assert!(
        timers_out.contains("rpmx-update-check.timer"),
        "expected rpmx-update-check.timer in real list-timers: {timers_out}"
    );

    apply_native_timer_op_with(
        TimerOperation::Install {
            interval_minutes: 45,
        },
        target,
        rpmx_gui::systemd::run_systemctl_user,
    )
    .expect("update interval");
    assert!(
        fs::read_to_string(tmr)
            .expect("read timer")
            .contains("OnUnitActiveSec=45m")
    );
}

fn verify_native_dbus_failure_disable_and_remove(target: &TimerTarget, svc: &Path, tmr: &Path) {
    use std::process::Command;

    let broken_err = apply_native_timer_op_with(
        TimerOperation::Install {
            interval_minutes: 20,
        },
        target,
        |args| {
            let out = Command::new("systemctl")
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    "unix:path=/nonexistent/rpmx-bus",
                )
                .env("XDG_RUNTIME_DIR", "/nonexistent/rpmx-runtime")
                .args(args)
                .output()
                .map_err(|e| format!("spawn systemctl: {e}"))?;
            assert!(
                !out.status.success(),
                "broken user session runtime/bus must fail real systemctl"
            );
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(format!("`systemctl {}` failed: {err}", args.join(" ")))
        },
    )
    .expect_err("broken user bus failure must propagate");
    assert!(
        broken_err.contains("Failed")
            || broken_err.contains("bus")
            || broken_err.contains("connect"),
        "unexpected real systemctl error: {broken_err}"
    );
    assert!(
        fs::read_to_string(tmr)
            .expect("timer rolled back")
            .contains("OnUnitActiveSec=45m"),
        "failed reload must roll back to prior 45m timer unit"
    );

    let disabled = apply_native_timer_op_with(
        TimerOperation::Disable,
        target,
        rpmx_gui::systemd::run_systemctl_user,
    )
    .expect("real disable");
    assert_eq!(disabled, TimerStatus::Disabled);
    let dis_out = Command::new("systemctl")
        .args(["--user", "is-enabled", "rpmx-update-check.timer"])
        .output()
        .expect("is-enabled disabled");
    assert_eq!(String::from_utf8_lossy(&dis_out.stdout).trim(), "disabled");

    let removed = apply_native_timer_op_with(
        TimerOperation::Remove,
        target,
        rpmx_gui::systemd::run_systemctl_user,
    )
    .expect("real remove + daemon-reload");
    assert_eq!(removed, TimerStatus::NotInstalled);
    assert!(!svc.exists() && !tmr.exists());
    let rm_out = Command::new("systemctl")
        .args(["--user", "is-enabled", "rpmx-update-check.timer"])
        .output()
        .expect("is-enabled after remove");
    assert!(!rm_out.status.success());
}

fn verify_real_flatpak_host_systemd_lifecycle() {
    use rpmx_gui::systemd::{apply_timer_operation, query_timer_status};

    let probe = detect_timer_probe();
    assert!(
        probe.flatpak_host.is_some(),
        "expected /.flatpak-info host probe"
    );
    let target = resolve_timer_target_with(probe).expect("resolve FlatpakHost target");
    assert!(matches!(target, TimerTarget::FlatpakHost { .. }));
    assert_eq!(
        query_timer_status(),
        TimerStatus::NotInstalled,
        "refusing to overwrite pre-existing host timer from Flatpak"
    );

    let _cleanup = RealTimerCleanup {
        svc: PathBuf::new(),
        tmr: PathBuf::new(),
        flatpak: true,
    };

    assert_eq!(
        apply_timer_operation(TimerOperation::Install {
            interval_minutes: 30,
        })
        .expect("FlatpakHost timer install"),
        TimerStatus::Enabled
    );
    assert_eq!(query_timer_status(), TimerStatus::Enabled);
    assert_eq!(
        apply_timer_operation(TimerOperation::Disable).expect("FlatpakHost timer disable"),
        TimerStatus::Disabled
    );
    assert_eq!(query_timer_status(), TimerStatus::Disabled);
    assert_eq!(
        apply_timer_operation(TimerOperation::Remove).expect("FlatpakHost timer remove"),
        TimerStatus::NotInstalled
    );
    assert_eq!(query_timer_status(), TimerStatus::NotInstalled);
}

#[test]
fn real_systemd_user_timer_and_dbus_integration() {
    if env::var_os("RPMX_REAL_FLATPAK_SYSTEMD_TEST").is_some() {
        verify_real_flatpak_host_systemd_lifecycle();
        return;
    }
    if env::var_os("RPMX_REAL_SYSTEMD_TEST").is_none() {
        eprintln!(
            "skipping real systemd --user timer lifecycle check (set RPMX_REAL_SYSTEMD_TEST=1 on a live systemd user session)"
        );
        return;
    }
    verify_real_native_systemd_lifecycle();
}

#[test]
fn gui_model_startup_tab_and_toggle_helpers() {
    let mut cfg = RpmxConfig::default();
    cfg.ui.startup_tab = StartupTab::Updates;
    cfg.ui.density = UiDensity::Compact;
    cfg.ui.color_scheme = UiColorScheme::Dark;
    cfg.updates.ignored = vec!["kernel".to_owned()];

    let model = GuiModel::new_with_startup(
        cfg.clone(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        None,
        true,
    );
    assert_eq!(model.tab(), ViewTab::Updates);
    assert!(matches!(model.banner(), UiBanner::Offline));
    assert!(
        !model.config().offline,
        "transient --offline must not mutate saved config"
    );

    let overridden = GuiModel::new_with_startup(
        cfg.clone(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        Some(ViewTab::Installed),
        false,
    );
    assert_eq!(overridden.tab(), ViewTab::Installed);

    let mut mut_cfg = cfg;
    assert!(unignore_update_package(&mut mut_cfg, "KERNEL"));
    assert!(!unignore_update_package(&mut mut_cfg, "kernel"));
    assert!(toggle_enabled_source(&mut mut_cfg, "copr", true));
    assert!(mut_cfg.is_enabled("copr"));
    assert!(toggle_enabled_source(&mut mut_cfg, "copr", false));
    assert!(!mut_cfg.is_enabled("copr"));
}

#[test]
fn gui_model_filtering_sorting_and_ignored_count() {
    let mut work = GuiModel::new(
        RpmxConfig {
            updates: rpmx_core::config::UpdatesConfig {
                ignored: vec!["bash".to_owned()],
                ..Default::default()
            },
            ..RpmxConfig::default()
        },
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let tid = TaskId(77);
    work.set_active_installed_task(Some(tid));
    work.ingest_events(&[
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "zstd".to_owned(),
                version: Some("1.5".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
            })
            .expect("pkg"),
        },
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "app-b".to_owned(),
                version: Some("2.0".to_owned()),
                source: "flatpak".to_owned(),
                installed: true,
                summary: None,
            })
            .expect("pkg"),
        },
    ]);
    work.set_installed_sort(PackageSortOrder::SourceThenName);
    assert_eq!(work.installed_visible_page()[0].name, "app-b");
    work.set_installed_filter("zst");
    assert_eq!(work.installed_visible_page().len(), 1);
    assert_eq!(work.installed_visible_page()[0].name, "zstd");

    let utid = TaskId(78);
    work.set_active_updates_task(Some(utid));
    work.ingest_events(&[
        SchedulerEvent::Item {
            task_id: utid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "bash".to_owned(),
                version: Some("5.2".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
            })
            .expect("pkg"),
        },
        SchedulerEvent::Item {
            task_id: utid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "vim".to_owned(),
                version: Some("9.1".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
            })
            .expect("pkg"),
        },
    ]);
    assert_eq!(work.hidden_ignored_updates_count(), 1);
    assert_eq!(work.updates_visible_page().len(), 1);
    work.set_updates_filter("missing");
    assert_eq!(work.updates_visible_page(), []);
}

#[test]
fn catalog_metadata_descriptors_and_cache_helpers_work() {
    for expected in [
        "appimage.dir",
        "updates.check_on_startup",
        "ui.startup_tab",
        "ui.density",
        "ui.color_scheme",
        "ui.browse_suggestions",
    ] {
        assert!(
            !filter_preferences_entries(expected).is_empty(),
            "missing searchable preference descriptor {expected}"
        );
    }

    let xml = r#"<components><component type="desktop-application">
        <id>org.example.DevTool</id>
        <pkgname>devtool</pkgname>
        <name>DevTool</name>
        <summary>Build cleanly</summary>
        <project_license>Apache-2.0</project_license>
        <url type="homepage">https://example.org/devtool</url>
        <categories><category>Development</category><category>Utility</category></categories>
    </component></components>"#;
    let parsed = parse_appstream_xml(xml);
    assert_eq!(parsed[0].license.as_deref(), Some("Apache-2.0"));
    assert_eq!(
        parsed[0].homepage.as_deref(),
        Some("https://example.org/devtool")
    );
    assert_eq!(parsed[0].categories, vec!["Development", "Utility"]);
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(parsed);
    let chips = catalog.category_chips();
    assert!(chips.iter().any(|(cat, _)| cat == "Development"));

    let cache_dir = temp_dir("cache-bytes");
    let icons = cache_dir.join("icons");
    fs::create_dir_all(&icons).expect("mkdir icons");
    fs::write(icons.join("a.png"), vec![1_u8; 64]).expect("write icon");
    fs::write(cache_dir.join("updates-check.json"), b"{}").expect("write marker");
    assert_eq!(measure_cache_bytes_at(&cache_dir), 66);
    clear_local_caches_at(&cache_dir).expect("clear cache");
    assert_eq!(measure_cache_bytes_at(&cache_dir), 0);
    let _ = fs::remove_dir_all(&cache_dir);
}

#[test]
fn phase4_preferences_and_reset_handle_network_and_rollback() {
    for expected in ["network.timeout_secs", "rollback.auto_snapshot"] {
        assert!(
            !filter_preferences_entries(expected).is_empty(),
            "missing searchable preference descriptor {expected}"
        );
    }

    let mut cfg = RpmxConfig::default();
    cfg.network.timeout_secs = 420;
    cfg.rollback.auto_snapshot = false;
    rpmx_gui::model::reset_preferences_page(&mut cfg, PreferencesPageId::Advanced);
    assert_eq!(cfg.network.timeout_secs, 120);
    assert!(cfg.rollback.auto_snapshot);
}

#[test]
fn ui_theme_preferences_and_source_presentation_helpers_work() {
    for expected in ["ui.theme", "ui.surface", "ui.accent_color"] {
        assert!(
            !filter_preferences_entries(expected).is_empty(),
            "missing searchable theme preference descriptor {expected}"
        );
    }

    let mut cfg = RpmxConfig::default();
    cfg.ui.theme = UiTheme::Nord;
    cfg.ui.surface = UiSurfaceStyle::Vivid;
    cfg.ui.accent_color = Some("#1f883d".to_owned());
    rpmx_gui::model::reset_preferences_page(&mut cfg, PreferencesPageId::UpdatesAndBehavior);
    assert_eq!(cfg.ui.theme, UiTheme::Distro);
    assert_eq!(cfg.ui.surface, UiSurfaceStyle::Subtle);
    assert_eq!(cfg.ui.accent_color, None);

    assert_eq!(rpmx_gui::model::source_badge_label("native"), "Native");
    assert_eq!(rpmx_gui::model::source_badge_label("flatpak"), "Flatpak");
    assert_eq!(rpmx_gui::model::source_badge_label("copr"), "COPR");
    assert_eq!(rpmx_gui::model::source_badge_label("obs"), "OBS");
    assert_eq!(rpmx_gui::model::source_badge_label("appimage"), "AppImage");
    assert_eq!(rpmx_gui::model::source_badge_label("tarball"), "Tarball");
    assert_eq!(
        rpmx_gui::model::source_badge_label("cargo-binstall"),
        "Cargo"
    );
    assert_eq!(
        rpmx_gui::model::source_badge_label("github-releases"),
        "GitHub"
    );
    assert_eq!(
        rpmx_gui::model::source_css_class("cargo-binstall"),
        "rpmx-src-cargo-binstall"
    );
    assert_eq!(
        rpmx_gui::model::source_css_class("github-releases"),
        "rpmx-src-github-releases"
    );
    assert_ne!(
        rpmx_gui::model::source_icon_name("flatpak"),
        rpmx_gui::model::source_icon_name("appimage")
    );
    assert_ne!(
        rpmx_gui::model::source_icon_name("native"),
        rpmx_gui::model::source_icon_name("tarball")
    );
}

#[test]
fn soak_25000_package_gui_model_pagination_and_filter_stays_responsive() {
    use std::time::{Duration, Instant};

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".into(),
        },
    );
    let task_id = TaskId(77);
    model.set_active_installed_task(Some(task_id));

    let mut batch = Vec::with_capacity(25_002);
    for i in 0..25_000 {
        batch.push(SchedulerEvent::Item {
            task_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: format!("pkg-{i:05}"),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: Some(format!("Tool {i}")),
            })
            .expect("pkg"),
        });
    }
    batch.push(SchedulerEvent::Finished {
        task_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: None,
    });

    let t0 = Instant::now();
    model.ingest_events(&batch);
    assert_eq!(model.installed_items().len(), 25_000);
    model.set_installed_filter("pkg-2499");
    let filtered = model.installed_visible_page();
    assert_eq!(filtered.len(), 10);
    let elapsed = t0.elapsed();
    eprintln!("gui soak_25000 elapsed: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(10),
        "25k GUI model soak exceeded budget: {elapsed:?}"
    );
}
