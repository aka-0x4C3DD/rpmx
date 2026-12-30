use std::borrow::Cow;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rpmx_core::adapter::{MutatingOp, OstreeOverridesSummary, PackageSummary};
use rpmx_core::config::{
    DownloadsConfig, FlatpakScope, RpmxConfig, ScopeSetting, StartupTab, UiColorScheme, UiDensity,
    UiSurfaceStyle, UiTheme,
};
use rpmx_core::diagnostics::{DiagnosticReport, IssueTemplate, RedactionContext};
use rpmx_core::events::{Event, EventEnvelope, PlannedChange};
use rpmx_core::scheduler::{
    CancelHandle, CommandExecutor, CommandInvocation, ConfirmPlan, ExecutionScheduler, PlanDelta,
    ResourceLock, RunningCommand, SchedulerConfig, SchedulerEvent, SchedulerSnapshot, ScopeChoice,
    TaskId, TaskRequest, TaskSnapshot, TaskState,
};
use rpmx_gui::bridge::{BridgeProbe, CliBridge, resolve_bridge_with};
use rpmx_gui::catalog::{
    AppStreamCatalog, AppStreamComponent, IconResolution, IconResolveQuery, cached_icon_filename,
    default_icon_cache_dirs, fetch_flathub_appstream_icon_with_program, load_catalog_from_dirs,
    load_catalog_from_env, load_default_catalog, parse_appstream_xml, parse_appstream_yaml,
    resolve_cached_or_effective, resolve_cached_or_policy, resolve_icon_policy,
    resolve_package_icon_with, spawn_remote_and_flathub_icon_downloads,
};
use rpmx_gui::model::{
    ActionAvailability, ArtifactKind, BatchSelectionTarget, ConfirmationDraft,
    ExternalAppImageMeta, FeedbackDraft, GuiModel, InstalledFilterChip, InstalledRowRole,
    LayoutMode, MAX_ACTIVITY_LOG_LINES, PackageSortOrder, PreferencesPageId, TwoStepRepoTrust,
    UiBanner, ViewTab, action_availability_for_locks, build_opt_out_report_with_context,
    classify_installed_row, classify_local_artifact, clear_local_caches_at,
    fetch_host_diagnostics_via_bridge, filter_preferences_entries, format_package_row_subtitle,
    format_package_source_subtext, format_task_state_label, ignore_update_package,
    is_batch_selectable, local_cache_root_with_inputs, locks_for_updates, measure_cache_bytes_at,
    merge_redacted_activity_logs, move_source_priority, normalize_scope_label,
    parse_diagnostics_ndjson_output, render_systemd_user_units, should_refresh_updates_cache,
    source_provider_id, source_supports_toggle, supports_delete_data_for, third_party_repo_id,
    toggle_enabled_source, unignore_update_package, verification_badge_label,
    verification_detail_text,
};
use rpmx_gui::systemd::{
    FlatpakHostProbe, TimerOperation, TimerProbe, TimerStatus, TimerTarget,
    apply_native_timer_op_with, detect_timer_probe, detect_timer_probe_with_bin,
    query_timer_status, query_timer_status_for, resolve_timer_target_with, run_systemctl_user,
    send_headless_update_notification,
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
            verified: None,
            scope: None,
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
    assert!(stdout.contains("1 update available."));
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

#[cfg(unix)]
#[test]
fn incomplete_update_check_cannot_mark_the_cache_fresh() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("truncated-update-check");
    let cli = dir.join("rpmx");
    fs::write(&cli, r#"#!/bin/sh
echo '{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rpmx-gui"))
        .env("RPMX_CLI_BIN", &cli)
        .env("XDG_CACHE_HOME", &dir)
        .arg("--check-updates")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("up to date"));
    assert!(!dir.join("rpmx/updates-check.json").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn headless_offline_check_updates_propagates_rpmx_config() {
    use std::process::Command;

    let dir = temp_dir("offline-check-updates");
    let offline_cli = dir.join("rpmx-offline-check");
    let offline_cache = dir.join("offline-cache");
    fs::create_dir_all(&offline_cache).expect("mkdir offline cache");
    fs::write(
        &offline_cli,
        r#"#!/bin/sh
if [ -z "$RPMX_CONFIG" ] || ! grep -q "offline = true" "$RPMX_CONFIG"; then
  echo "missing offline=true in RPMX_CONFIG=$RPMX_CONFIG" >&2
  exit 42
fi
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}\n'
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"item","kind":"package","data":{"name":"ripgrep","version":"14.1.1","source":"native","installed":false,"summary":"fast grep"}}\n'
printf '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}\n'
"#,
    )
    .expect("write offline mock cli");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&offline_cli, fs::Permissions::from_mode(0o755))
            .expect("chmod offline mock cli");
    }
    let off_out = Command::new(env!("CARGO_BIN_EXE_rpmx-gui"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("RPMX_CONFIG")
        .env("RPMX_CLI_BIN", &offline_cli)
        .env("XDG_CACHE_HOME", &offline_cache)
        .args(["--offline", "--check-updates"])
        .output()
        .expect("run rpmx-gui --offline --check-updates");
    assert!(
        off_out.status.success(),
        "offline check-updates must pass RPMX_CONFIG with offline=true: stderr={}",
        String::from_utf8_lossy(&off_out.stderr)
    );
    assert!(String::from_utf8_lossy(&off_out.stdout).contains("1 update available."));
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
            verified: None,
            scope: None,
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
                verified: None,
                scope: None,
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
                verified: None,
                scope: None,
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
                verified: None,
                scope: None,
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
                verified: None,
                scope: None,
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

    let theme_descs = filter_preferences_entries("ui.theme");
    assert!(
        theme_descs
            .iter()
            .any(|d| d.key == "ui.theme" && d.subtitle.contains("System")),
        "ui.theme preference subtitle must document System default"
    );

    let mut cfg = RpmxConfig::default();
    cfg.ui.theme = UiTheme::Nord;
    cfg.ui.surface = UiSurfaceStyle::Vivid;
    cfg.ui.accent_color = Some("#1f883d".to_owned());
    cfg.updates.check_interval = 720;
    rpmx_gui::model::reset_preferences_page(&mut cfg, PreferencesPageId::Appearance);
    assert_eq!(cfg.ui.theme, UiTheme::System);
    assert_eq!(cfg.ui.surface, UiSurfaceStyle::Subtle);
    assert_eq!(cfg.ui.accent_color, None);
    assert_eq!(
        cfg.updates.check_interval, 720,
        "resetting Appearance must not clobber updates settings"
    );
    cfg.ui.theme = UiTheme::Cobalt;
    rpmx_gui::model::reset_preferences_page(&mut cfg, PreferencesPageId::UpdatesAndBehavior);
    assert_eq!(cfg.updates.check_interval, 360);
    assert_eq!(
        cfg.ui.theme,
        UiTheme::Cobalt,
        "resetting UpdatesAndBehavior must not clobber UI appearance"
    );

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
                verified: None,
                scope: None,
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

#[test]
fn per_view_query_errors_track_and_clear_independently() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    let upd_id = TaskId(101);
    let inst_id = TaskId(102);
    let browse_id = TaskId(103);
    let src_id = TaskId(104);
    let hist_id = TaskId(105);

    model.set_active_updates_task(Some(upd_id));
    model.set_active_installed_task(Some(inst_id));
    model.begin_browse_search("ripgrep", Some(browse_id));
    model.set_active_sources_task(Some(src_id));
    model.set_active_history_task(Some(hist_id));

    model.ingest_events(&[
        SchedulerEvent::Error {
            task_id: upd_id,
            code: "network_error".to_owned(),
            message: "Mirror unreachable".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: upd_id,
            state: TaskState::Failed,
            exit_code: 10,
            staged: false,
            reboot_required: false,
            summary: Some("Update metadata failed".to_owned()),
        },
        SchedulerEvent::Finished {
            task_id: inst_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: Some("RPM DB locked".to_owned()),
        },
        SchedulerEvent::Error {
            task_id: browse_id,
            code: "search_err".to_owned(),
            message: "Search timed out".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: browse_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: None,
        },
        SchedulerEvent::Finished {
            task_id: src_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: None,
        },
        SchedulerEvent::Finished {
            task_id: hist_id,
            state: TaskState::Cancelled,
            exit_code: 130,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);

    assert_eq!(model.updates_error(), Some("Mirror unreachable"));
    assert_eq!(model.installed_error(), Some("RPM DB locked"));
    assert_eq!(model.browse_error(), Some("Search timed out"));
    assert!(model.sources_error().is_some());
    assert!(model.history_error().is_some());

    // Starting a new query on one view clears only that view's error.
    model.set_active_updates_task(Some(TaskId(106)));
    assert_eq!(model.updates_error(), None);
    assert_eq!(model.installed_error(), Some("RPM DB locked"));

    model.clear_browse_search();
    assert_eq!(model.browse_error(), None);

    model.set_active_installed_task(Some(TaskId(107)));
    assert_eq!(model.installed_error(), None);
    model.set_active_sources_task(Some(TaskId(108)));
    assert_eq!(model.sources_error(), None);
    model.set_active_history_task(Some(TaskId(109)));
    assert_eq!(model.history_error(), None);

    model.dismiss_banner();
    assert_eq!(model.banner(), &UiBanner::None);
}

#[test]
fn third_party_repo_id_extracts_copr_and_obs_ids_without_prose() {
    let copr_pkg = PackageSummary {
        name: "atim/lazygit".to_owned(),
        version: None,
        source: "copr".to_owned(),
        installed: false,
        summary: Some("Terminal UI for git commands".to_owned()),
        verified: None,
        scope: None,
    };
    assert_eq!(
        third_party_repo_id(&copr_pkg).as_deref(),
        Some("atim/lazygit")
    );

    let copr_bad = PackageSummary {
        name: "not a repo".to_owned(),
        version: None,
        source: "copr".to_owned(),
        installed: false,
        summary: None,
        verified: None,
        scope: None,
    };
    assert_eq!(third_party_repo_id(&copr_bad), None);

    let obs_collection = PackageSummary {
        name: "lazygit".to_owned(),
        version: None,
        source: "obs".to_owned(),
        installed: false,
        summary: Some("OBS project devel:tools".to_owned()),
        verified: None,
        scope: None,
    };
    assert_eq!(
        third_party_repo_id(&obs_collection).as_deref(),
        Some("devel:tools")
    );

    let obs_prose = PackageSummary {
        name: "lazygit".to_owned(),
        version: Some("0.40".to_owned()),
        source: "obs".to_owned(),
        installed: false,
        summary: Some("A simple terminal UI for git commands".to_owned()),
        verified: None,
        scope: None,
    };
    assert_eq!(third_party_repo_id(&obs_prose), None);

    let native_pkg = PackageSummary {
        name: "ripgrep".to_owned(),
        version: Some("14.1".to_owned()),
        source: "native".to_owned(),
        installed: false,
        summary: Some("Fast line-oriented search tool".to_owned()),
        verified: None,
        scope: None,
    };
    assert_eq!(third_party_repo_id(&native_pkg), None);
}

#[test]
fn two_step_repo_trust_bound_to_task_id_and_clears_on_failure_or_cancel() {
    let mut cfg = RpmxConfig::default();
    cfg.security.confirm_third_party_repos = true;
    let flow = TwoStepRepoTrust::plan_if_needed("copr", "atim/lazygit", "atim/lazygit", &cfg)
        .expect("two-step flow");

    let mut model = GuiModel::new(
        cfg,
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let step1 = TaskId(10);
    let unrelated = TaskId(11);
    model.register_two_step(step1, flow.clone());
    assert!(model.has_pending_two_step(step1));

    // Unrelated task finishing must NOT consume step1's two-step flow.
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: unrelated,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: None,
    }]);
    assert!(model.has_pending_two_step(step1));
    assert!(model.take_ready_two_step(unrelated).is_none());

    // Step 1 failing, cancelling, or authorization-denied must clear it cleanly.
    for fail_state in [
        TaskState::Failed,
        TaskState::Cancelled,
        TaskState::ElevationDenied,
    ] {
        let tid = TaskId(12);
        model.register_two_step(tid, flow.clone());
        model.ingest_events(&[SchedulerEvent::Finished {
            task_id: tid,
            state: fail_state,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: None,
        }]);
        assert!(!model.has_pending_two_step(tid));
        assert!(model.take_ready_two_step(tid).is_none());
    }

    // Step 1 succeeding moves flow into ready_two_steps for that exact TaskId.
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: step1,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Added COPR repo".to_owned()),
    }]);
    assert!(!model.has_pending_two_step(step1));
    assert_eq!(model.take_ready_two_step(step1), Some(flow));
    assert!(model.take_ready_two_step(step1).is_none());
}

#[test]
fn confirmation_queue_preserves_concurrent_drafts_in_fifo_order() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let plan = |summary: &str| ConfirmPlan {
        action: "update".to_owned(),
        source: "native".to_owned(),
        requires_elevation: false,
        reboot_required: false,
        summary: summary.to_owned(),
        changes: vec![PlannedChange {
            action: "update".to_owned(),
            name: summary.to_owned(),
            version: None,
            source: "native".to_owned(),
        }],
    };

    model.ingest_events(&[
        SchedulerEvent::PlanReady {
            task_id: TaskId(20),
            plan: plan("first"),
            delta: None,
        },
        SchedulerEvent::PlanReady {
            task_id: TaskId(21),
            plan: plan("second"),
            delta: None,
        },
        SchedulerEvent::PlanReady {
            task_id: TaskId(22),
            plan: plan("cancelled"),
            delta: None,
        },
        SchedulerEvent::Finished {
            task_id: TaskId(22),
            state: TaskState::Cancelled,
            exit_code: 130,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);

    assert_eq!(model.pending_confirmation_count(), 2);
    assert_eq!(
        model.take_pending_confirmation().map(|d| d.task_id),
        Some(TaskId(20))
    );
    assert_eq!(
        model.take_pending_confirmation().map(|d| d.task_id),
        Some(TaskId(21))
    );
    assert!(model.take_pending_confirmation().is_none());
}

#[test]
fn select_browse_category_prefers_native_when_pkgname_present() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(vec![
        AppStreamComponent {
            id: "org.mozilla.firefox".to_owned(),
            pkgname: Some("firefox".to_owned()),
            name: "Firefox".to_owned(),
            summary: Some("Web browser".to_owned()),
            categories: vec!["Internet".to_owned()],
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.gnome.Calculator".to_owned(),
            pkgname: None,
            name: "Calculator".to_owned(),
            summary: Some("Math tool".to_owned()),
            categories: vec!["Internet".to_owned()],
            ..Default::default()
        },
    ]);
    model.set_catalog(catalog);
    model.select_browse_category("Internet");

    let items = model.browse_visible_page();
    let firefox = items
        .iter()
        .find(|p| p.name == "firefox")
        .expect("firefox item");
    assert_eq!(firefox.source, "native");

    let calc = items
        .iter()
        .find(|p| p.name == "org.gnome.Calculator")
        .expect("calculator item");
    assert_eq!(calc.source, "flatpak");
}

#[test]
fn dashboard_queried_flags_distinguish_unqueried_from_zero() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert!(!model.has_queried_installed());
    assert!(!model.has_queried_updates());
    assert!(!model.has_queried_sources());
    assert!(!model.has_queried_history());

    // Failing query with 0 items keeps queried false.
    let fail_upd = TaskId(30);
    model.set_active_updates_task(Some(fail_upd));
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: fail_upd,
        state: TaskState::Failed,
        exit_code: 1,
        staged: false,
        reboot_required: false,
        summary: None,
    }]);
    assert!(!model.has_queried_updates());

    // Succeeded query with 0 items sets queried true.
    let ok_upd = TaskId(31);
    model.set_active_updates_task(Some(ok_upd));
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: ok_upd,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: None,
    }]);
    assert!(model.has_queried_updates());

    // Item arrival sets queried true even without Finished (preserves seed_demo_model).
    let inst_id = TaskId(32);
    model.set_active_installed_task(Some(inst_id));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: inst_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(PackageSummary {
            name: "bash".to_owned(),
            version: Some("5.2".to_owned()),
            source: "native".to_owned(),
            installed: true,
            summary: None,
            verified: None,
            scope: None,
        })
        .expect("pkg"),
    }]);
    assert!(model.has_queried_installed());
}

#[test]
fn transient_offline_clear_restores_none_banner_without_mutating_config() {
    let mut model = GuiModel::new_with_startup(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        None,
        true,
    );
    assert!(model.is_transient_offline());
    assert!(matches!(model.banner(), UiBanner::Offline));

    model.clear_transient_offline();
    assert!(!model.is_transient_offline());
    assert!(!model.is_effective_offline());
    assert!(!model.config().offline);
    assert_eq!(model.banner(), &UiBanner::None);
}

#[test]
fn locks_for_updates_covers_exact_pending_sources() {
    let cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::User,
        ..Default::default()
    };

    let flatpak_only = vec![PackageSummary {
        name: "org.gnome.Calculator".to_owned(),
        version: Some("47.0".to_owned()),
        source: "flatpak".to_owned(),
        installed: true,
        summary: None,
        verified: None,
        scope: None,
    }];
    assert_eq!(
        locks_for_updates(&flatpak_only, &cfg),
        vec![ResourceLock::FlatpakUser]
    );

    let mixed = vec![
        flatpak_only[0].clone(),
        PackageSummary {
            name: "krita".to_owned(),
            version: Some("5.2".to_owned()),
            source: "appimage".to_owned(),
            installed: true,
            summary: None,
            verified: None,
            scope: None,
        },
        PackageSummary {
            name: "ripgrep".to_owned(),
            version: Some("14.1".to_owned()),
            source: "native".to_owned(),
            installed: true,
            summary: None,
            verified: None,
            scope: None,
        },
    ];
    let mixed_locks = locks_for_updates(&mixed, &cfg);
    assert!(mixed_locks.contains(&ResourceLock::FlatpakUser));
    assert!(mixed_locks.contains(&ResourceLock::AppImageTarget("krita".to_owned())));
    assert!(mixed_locks.contains(&ResourceLock::NativeSystem));

    let tarball_only = vec![PackageSummary {
        name: "helix".to_owned(),
        version: Some("25.01".to_owned()),
        source: "tarball".to_owned(),
        installed: true,
        summary: None,
        verified: None,
        scope: None,
    }];
    assert_eq!(locks_for_updates(&tarball_only, &cfg), Vec::new());
}

#[test]
fn clear_browse_search_invalidates_active_task_and_ignores_stale_events() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let stale_id = TaskId(88);
    model.begin_browse_search("ripgrep", Some(stale_id));
    assert!(model.is_browse_task(stale_id));
    assert!(model.is_browse_loading());

    model.clear_browse_search();
    assert!(
        !model.is_browse_task(stale_id),
        "F7: clear_browse_search must clear active_browse_task"
    );
    assert!(!model.browse_has_searched());
    assert!(!model.is_browse_loading());

    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: stale_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "ripgrep".to_owned(),
                version: Some("14.1".to_owned()),
                source: "native".to_owned(),
                installed: false,
                summary: Some("Stale result".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("pkg"),
        },
        SchedulerEvent::Error {
            task_id: stale_id,
            code: "cancelled".to_owned(),
            message: "Stale error".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: stale_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: Some("Stale failure".to_owned()),
        },
    ]);

    assert_eq!(
        model.browse_total_items(),
        0,
        "F7: stale Item events after clear_browse_search must be ignored"
    );
    assert_eq!(
        model.browse_error(),
        None,
        "F7: stale Error/Finished events after clear_browse_search must not set browse_error"
    );
    assert!(!model.browse_has_searched());
    assert!(!model.is_browse_loading());
}

#[test]
fn cleared_and_superseded_browse_tasks_stay_query_tasks_until_finished() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    // Case 1: Cleared via clear_browse_search() before TaskState::Succeeded arrives.
    let cleared_id = TaskId(201);
    model.begin_browse_search("ripgrep", Some(cleared_id));
    model.clear_browse_search();
    assert!(
        model.is_query_task(cleared_id),
        "F7: cleared browse task must still be recognized as a query task before Finished"
    );
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: cleared_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 6 result(s)".to_owned()),
    }]);
    assert_eq!(
        model.banner(),
        &UiBanner::None,
        "F7: cleared browse task finishing Succeeded must not set Success banner"
    );
    assert!(
        !model.is_query_task(cleared_id),
        "F7: cleared browse task must be cleaned up once Finished completes"
    );

    // Case 2: Cleared via select_browse_category() before TaskState::Succeeded arrives.
    let category_preempted_id = TaskId(202);
    model.begin_browse_search("fd", Some(category_preempted_id));
    model.select_browse_category("Development");
    assert!(
        model.is_query_task(category_preempted_id),
        "F7: category-preempted browse task must remain a query task before Finished"
    );
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: category_preempted_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 6 result(s)".to_owned()),
    }]);
    assert_eq!(model.banner(), &UiBanner::None);
    assert!(!model.is_query_task(category_preempted_id));

    // Case 3: Superseded by a second search before TaskState::Succeeded arrives for the first.
    let first_id = TaskId(203);
    let second_id = TaskId(204);
    model.begin_browse_search("bat", Some(first_id));
    model.begin_browse_search("eza", Some(second_id));
    assert!(
        model.is_query_task(first_id),
        "F7: superseded browse task must remain a query task before Finished"
    );
    assert!(model.is_query_task(second_id));
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: first_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 6 result(s)".to_owned()),
    }]);
    assert_eq!(model.banner(), &UiBanner::None);
    assert!(
        model.is_browse_loading(),
        "F7: stale Finished for superseded task must not clear loading for active search"
    );
    assert!(
        !model.is_query_task(first_id),
        "F7: superseded browse task must be cleaned up once Finished completes"
    );
    assert!(model.is_query_task(second_id));
}

#[test]
fn layout_mode_switches_at_720px_boundary_for_compact_stat_grid() {
    assert_eq!(LayoutMode::for_width(320), LayoutMode::Compact);
    assert_eq!(LayoutMode::for_width(719), LayoutMode::Compact);
    assert_eq!(LayoutMode::for_width(720), LayoutMode::Desktop);

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert_eq!(model.layout(), LayoutMode::Desktop);
    model.set_width(360);
    assert_eq!(model.layout(), LayoutMode::Compact);
    model.set_width(1024);
    assert_eq!(model.layout(), LayoutMode::Desktop);
}

#[test]
fn stat_strip_wraps_at_narrow_desktop_width_while_keeping_desktop_sidebar() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert!(!model.is_stat_strip_compact());
    model.set_width(740);
    assert_eq!(model.layout(), LayoutMode::Desktop);
    assert!(model.is_stat_strip_compact());
    model.set_width(1280);
    assert!(!model.is_stat_strip_compact());

    // Widening from collapsed compact (360x700) to narrow desktop (740x700)
    // must keep stat_strip_compact independent of ViewportCollapsed(false).
    model.set_stat_strip_compact(true);
    model.set_layout_collapsed(true);
    assert_eq!(model.layout(), LayoutMode::Compact);
    assert!(model.is_stat_strip_compact());
    model.set_layout_collapsed(false);
    assert_eq!(model.layout(), LayoutMode::Desktop);
    assert!(model.is_stat_strip_compact());
}

#[test]
fn preferences_descriptors_split_appearance_into_fourth_page() {
    let pages: std::collections::HashSet<_> = filter_preferences_entries("")
        .iter()
        .map(|d| std::mem::discriminant(&d.page))
        .collect();
    assert_eq!(
        pages.len(),
        4,
        "Preferences descriptors must cover 4 distinct pages (Sources, Appearance, Updates, Advanced)"
    );
    let theme_hits = filter_preferences_entries("ui.theme");
    assert_eq!(theme_hits.len(), 1);
    assert_ne!(
        theme_hits[0].page,
        PreferencesPageId::UpdatesAndBehavior,
        "ui.theme must live on Appearance rather than UpdatesAndBehavior"
    );
}

#[test]
fn succeeded_query_clears_stale_query_error_banner_while_preserving_other_banners() {
    let finished_ok = |task_id: TaskId| SchedulerEvent::Finished {
        task_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: None,
    };
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    // 1. Failing search sets UiBanner::Error, then succeeding query clears it.
    let fail_id = TaskId(301);
    model.begin_browse_search("fail", Some(fail_id));
    model.ingest_events(&[
        SchedulerEvent::Error {
            task_id: fail_id,
            code: "search_timeout".to_owned(),
            message: "Search backend timed out".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: fail_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);
    assert!(matches!(model.banner(), UiBanner::Error { .. }));

    let ok_id = TaskId(302);
    model.begin_browse_search("empty", Some(ok_id));
    model.ingest_events(&[finished_ok(ok_id)]);
    assert_eq!(
        model.banner(),
        &UiBanner::None,
        "succeeding query must dismiss stale query UiBanner::Error"
    );

    // 2. config_save_failed banner must NOT be cleared by a succeeding query.
    model.set_error_banner("config_save_failed", "Read-only filesystem", None);
    let upd_id = TaskId(303);
    model.set_active_updates_task(Some(upd_id));
    model.ingest_events(&[finished_ok(upd_id)]);
    assert!(matches!(
        model.banner(),
        UiBanner::Error { code, .. } if code == "config_save_failed"
    ));

    // 3. RebootRequired banner must NOT be cleared by a succeeding query.
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(304),
        state: TaskState::RebootRequired,
        exit_code: 0,
        staged: true,
        reboot_required: true,
        summary: Some("Reboot required".to_owned()),
    }]);
    let src_id = TaskId(305);
    model.set_active_sources_task(Some(src_id));
    model.ingest_events(&[finished_ok(src_id)]);
    assert!(matches!(model.banner(), UiBanner::RebootRequired { .. }));

    // 4. Offline banner is restored (not erased to None) when a query error is dismissed.
    model.apply_config(RpmxConfig {
        offline: true,
        ..Default::default()
    });
    let off_fail = TaskId(306);
    model.set_active_installed_task(Some(off_fail));
    model.ingest_events(&[
        SchedulerEvent::Error {
            task_id: off_fail,
            code: "offline_err".to_owned(),
            message: "Offline".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: off_fail,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);
    let off_ok = TaskId(307);
    model.set_active_installed_task(Some(off_ok));
    model.ingest_events(&[finished_ok(off_ok)]);
    assert_eq!(model.banner(), &UiBanner::Offline);
}

#[test]
fn activity_log_state_transition_uses_unicode_arrow() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    model.ingest_events(&[SchedulerEvent::StateChanged {
        task_id: TaskId(99),
        from: TaskState::Queued,
        to: TaskState::Running,
    }]);
    let log = model.activity_logs().back().expect("logged state change");
    assert!(
        log.contains("→") && !log.contains("->"),
        "activity log state transition must use '→': {log}"
    );
}

#[test]
fn offline_invocation_attaches_transient_config_for_direct_and_flatpak_without_mutating_config() {
    let dir = temp_dir("offline-inv");
    let mut model = GuiModel::new_with_startup(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        None,
        true,
    );
    assert!(model.is_effective_offline());
    assert!(!model.config().offline);

    let direct_inv = model
        .invocation_with_cache_root(&["search", "ripgrep"], &dir)
        .expect("direct offline invocation");
    let expected_cfg_path = dir.join("transient-offline-config.toml");
    assert!(expected_cfg_path.is_file());
    let written = fs::read_to_string(&expected_cfg_path).expect("read transient config");
    assert!(written.contains("offline = true"));
    assert!(
        direct_inv
            .env
            .iter()
            .any(|(k, v)| k == "RPMX_CONFIG" && Path::new(v) == expected_cfg_path),
        "Direct offline invocation must attach RPMX_CONFIG env: {:?}",
        direct_inv.env
    );

    let flatpak_model =
        GuiModel::new_with_startup(RpmxConfig::default(), CliBridge::FlatpakHost, None, true);
    let fp_inv = flatpak_model
        .invocation_with_cache_root(&["list", "--updates"], &dir)
        .expect("flatpak offline invocation");
    let expected_arg = format!("--env=RPMX_CONFIG={}", expected_cfg_path.display());
    let env_pos = fp_inv
        .args
        .iter()
        .position(|a| a == &expected_arg)
        .expect("FlatpakHost must pass --env=RPMX_CONFIG=...");
    let rpmx_pos = fp_inv
        .args
        .iter()
        .position(|a| a == "rpmx")
        .expect("FlatpakHost args must include rpmx");
    assert!(
        env_pos < rpmx_pos,
        "--env=RPMX_CONFIG must precede 'rpmx' in flatpak-spawn args: {:?}",
        fp_inv.args
    );

    model.clear_transient_offline();
    let online_inv = model
        .invocation_with_cache_root(&["search", "ripgrep"], &dir)
        .expect("online invocation");
    assert!(
        online_inv.env.iter().all(|(k, _)| k != "RPMX_CONFIG"),
        "online invocation after Go Online must not inject transient RPMX_CONFIG"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn active_browse_category_tracks_selection_and_resets_on_search_or_clear() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert_eq!(model.active_browse_category(), None);

    model.select_browse_category("Development");
    assert_eq!(model.active_browse_category(), Some("Development"));

    model.begin_browse_search_with_opts(
        "ripgrep",
        true,
        Some("native".to_owned()),
        Some(TaskId(401)),
    );
    assert_eq!(
        model.active_browse_category(),
        None,
        "starting a CLI search must clear active_browse_category"
    );

    model.select_browse_category("Internet");
    assert_eq!(model.active_browse_category(), Some("Internet"));
    model.clear_browse_search();
    assert_eq!(
        model.active_browse_category(),
        None,
        "clearing browse search must reset active_browse_category"
    );
}

#[test]
fn reboot_banner_honors_ask_for_reboot_and_polkit_denial_avoids_duplicate_cancelled() {
    let mut cfg = RpmxConfig::default();
    cfg.updates.ask_for_reboot = false;
    let mut model = GuiModel::new(
        cfg,
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(501),
        state: TaskState::RebootRequired,
        exit_code: 0,
        staged: true,
        reboot_required: true,
        summary: Some("Staged deployment ready".to_owned()),
    }]);
    assert!(
        !matches!(model.banner(), UiBanner::RebootRequired { .. }),
        "updates.ask_for_reboot = false must suppress RebootRequired banner (got {:?})",
        model.banner()
    );

    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(502),
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: true,
        summary: Some("Kernel updated".to_owned()),
    }]);
    assert!(
        !matches!(model.banner(), UiBanner::RebootRequired { .. }),
        "updates.ask_for_reboot = false must suppress Succeeded+reboot_required banner"
    );

    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(503),
        state: TaskState::ElevationDenied,
        exit_code: 12,
        staged: false,
        reboot_required: false,
        summary: None,
    }]);
    match model.banner() {
        UiBanner::PermissionDenied { message } => {
            assert!(
                !message.to_ascii_lowercase().contains("cancelled"),
                "default PermissionDenied message must not duplicate 'cancelled': {message}"
            );
        }
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
}

fn make_delete_data_test_plan(action: &str, source: &str, requires_elevation: bool) -> ConfirmPlan {
    ConfirmPlan {
        action: action.to_owned(),
        source: source.to_owned(),
        requires_elevation,
        reboot_required: false,
        summary: format!("{action} {source}"),
        changes: vec![PlannedChange {
            action: action.to_owned(),
            name: "demo".to_owned(),
            version: Some("1.0".to_owned()),
            source: source.to_owned(),
        }],
    }
}

#[test]
fn confirmation_draft_delete_data_defaults_false_and_matches_source_scope_matrix() {
    for (action, source, scope, expected) in [
        ("remove", "appimage", ScopeSetting::User, true),
        (" REMOVE ", "github-releases", ScopeSetting::User, true),
        ("remove", "flatpak", ScopeSetting::User, true),
        ("remove", "flatpak", ScopeSetting::Ask, true),
        ("remove", "flatpak", ScopeSetting::System, false),
        ("remove", "tarball", ScopeSetting::User, true),
        ("remove", "tarball", ScopeSetting::Ask, true),
        ("remove", "tarball", ScopeSetting::System, false),
        ("remove", "native", ScopeSetting::User, false),
        ("remove", "copr", ScopeSetting::User, false),
        ("remove", "obs", ScopeSetting::User, false),
        ("remove", "cargo-binstall", ScopeSetting::User, false),
        ("install", "appimage", ScopeSetting::User, false),
        ("update", "flatpak", ScopeSetting::User, false),
        ("upgrade", "native", ScopeSetting::User, false),
        ("rollback", "tarball", ScopeSetting::User, false),
        ("sources-remove", "copr", ScopeSetting::User, false),
    ] {
        assert_eq!(
            supports_delete_data_for(action, source, scope),
            expected,
            "supports_delete_data_for({action:?}, {source:?}, {scope:?})"
        );
    }

    for source in ["appimage", "github-releases"] {
        for scope in [ScopeSetting::User, ScopeSetting::System] {
            let cfg = RpmxConfig {
                flatpak_scope_setting: scope,
                tarball_scope_setting: scope,
                ..Default::default()
            };
            let mut draft = ConfirmationDraft::from_plan(
                TaskId(1),
                make_delete_data_test_plan("remove", source, false),
                None,
                &cfg,
            );
            assert!(draft.supports_delete_data() && draft.can_delete_data());
            assert!(!draft.delete_data && !draft.effective_delete_data());
            draft.set_delete_data(true);
            assert!(draft.delete_data && draft.effective_delete_data());
        }
        let elevated = ConfirmationDraft::from_plan(
            TaskId(2),
            make_delete_data_test_plan("remove", source, true),
            None,
            &RpmxConfig::default(),
        );
        assert!(!elevated.supports_delete_data() && !elevated.effective_delete_data());
    }
}

#[test]
fn confirmation_draft_delete_data_respects_flatpak_and_tarball_configured_scopes() {
    let fp_user_cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::User,
        flatpak_scope: FlatpakScope::User,
        ..Default::default()
    };
    let mut fp_user = ConfirmationDraft::from_plan(
        TaskId(3),
        make_delete_data_test_plan("remove", "flatpak", false),
        None,
        &fp_user_cfg,
    );
    assert!(fp_user.supports_delete_data() && fp_user.can_delete_data());
    assert!(!fp_user.effective_delete_data());
    fp_user.set_delete_data(true);
    assert!(fp_user.effective_delete_data());

    for (flatpak_scope_setting, flatpak_scope) in [
        (ScopeSetting::System, FlatpakScope::User),
        (ScopeSetting::User, FlatpakScope::System),
    ] {
        let cfg = RpmxConfig {
            flatpak_scope_setting,
            flatpak_scope,
            ..Default::default()
        };
        let mut fp_sys = ConfirmationDraft::from_plan(
            TaskId(4),
            make_delete_data_test_plan("remove", "flatpak", false),
            None,
            &cfg,
        );
        assert!(!fp_sys.supports_delete_data() && !fp_sys.can_delete_data());
        fp_sys.delete_data = true;
        assert!(!fp_sys.effective_delete_data());
    }

    let tb_user_cfg = RpmxConfig {
        tarball_scope_setting: ScopeSetting::User,
        ..Default::default()
    };
    let mut tb_user = ConfirmationDraft::from_plan(
        TaskId(6),
        make_delete_data_test_plan("remove", "tarball", false),
        None,
        &tb_user_cfg,
    );
    assert!(tb_user.supports_delete_data());
    tb_user.set_delete_data(true);
    assert!(tb_user.effective_delete_data());

    let tb_sys_cfg = RpmxConfig {
        tarball_scope_setting: ScopeSetting::System,
        ..Default::default()
    };
    let mut tb_sys = ConfirmationDraft::from_plan(
        TaskId(7),
        make_delete_data_test_plan("remove", "tarball", false),
        None,
        &tb_sys_cfg,
    );
    assert!(!tb_sys.supports_delete_data());
    tb_sys.set_delete_data(true);
    assert!(!tb_sys.delete_data && !tb_sys.effective_delete_data());
}

#[test]
fn confirmation_draft_delete_data_resets_on_scope_switch_and_plan_delta() {
    for source in ["flatpak", "tarball"] {
        let ask_cfg = RpmxConfig {
            flatpak_scope_setting: ScopeSetting::Ask,
            tarball_scope_setting: ScopeSetting::Ask,
            ..Default::default()
        };
        let mut ask_draft = ConfirmationDraft::from_plan(
            TaskId(8),
            make_delete_data_test_plan("remove", source, false),
            None,
            &ask_cfg,
        );
        assert_eq!(ask_draft.selected_scope, Some(ScopeChoice::User));
        assert!(ask_draft.supports_delete_data() && ask_draft.can_delete_data());
        ask_draft.set_delete_data(true);
        assert!(ask_draft.effective_delete_data());

        ask_draft.set_selected_scope(Some(ScopeChoice::System));
        assert!(ask_draft.supports_delete_data() && !ask_draft.can_delete_data());
        assert!(!ask_draft.delete_data && !ask_draft.effective_delete_data());

        ask_draft.set_selected_scope(Some(ScopeChoice::User));
        assert!(ask_draft.can_delete_data());
        assert!(!ask_draft.delete_data && !ask_draft.effective_delete_data());
    }

    for (action, source) in [
        ("remove", "native"),
        ("remove", "copr"),
        ("remove", "obs"),
        ("remove", "cargo-binstall"),
        ("install", "appimage"),
        ("update", "flatpak"),
        ("upgrade", "native"),
        ("rollback", "tarball"),
        ("sources-remove", "copr"),
    ] {
        let mut d = ConfirmationDraft::from_plan(
            TaskId(10),
            make_delete_data_test_plan(action, source, false),
            None,
            &RpmxConfig::default(),
        );
        assert!(!d.supports_delete_data());
        d.set_delete_data(true);
        assert!(!d.effective_delete_data());
    }

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    model.ingest_events(&[SchedulerEvent::PlanReady {
        task_id: TaskId(11),
        plan: make_delete_data_test_plan("remove", "appimage", false),
        delta: Some(PlanDelta {
            added: vec![PlannedChange {
                action: "remove".to_owned(),
                name: "demo".to_owned(),
                version: Some("1.0".to_owned()),
                source: "appimage".to_owned(),
            }],
            removed: Vec::new(),
            version_changed: Vec::new(),
            elevation_changed: false,
            reboot_changed: false,
        }),
    }]);
    let reprompt = model
        .take_pending_confirmation()
        .expect("reprompt confirmation draft");
    assert!(reprompt.supports_delete_data());
    assert!(!reprompt.delete_data && !reprompt.effective_delete_data());
}

struct MockCaptureHandle(i32);
struct MockCaptureCancel;
impl CancelHandle for MockCaptureCancel {
    fn cancel(&self) {}
}
impl RunningCommand for MockCaptureHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(MockCaptureCancel)
    }

    fn wait(self: Box<Self>) -> Result<i32, String> {
        Ok(self.0)
    }
}

struct MockCaptureExecutor {
    calls: Arc<Mutex<Vec<CommandInvocation>>>,
}

impl CommandExecutor for MockCaptureExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.calls
            .lock()
            .expect("capture lock")
            .push(invocation.clone());
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        if !is_yes {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: "remove".to_owned(),
                source: "appimage".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Remove krita".to_owned(),
                changes: vec![PlannedChange {
                    action: "remove".to_owned(),
                    name: "krita".to_owned(),
                    version: None,
                    source: "appimage".to_owned(),
                }],
            }));
        }
        let exit_code = if is_yes { 0 } else { 10 };
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code,
            staged: false,
            reboot_required: false,
            summary: Some("Done".to_owned()),
        }));
        Ok(Box::new(MockCaptureHandle(exit_code)))
    }
}

#[test]
fn confirmation_delete_data_wires_confirm_with_options_into_scheduler_invocations() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sched = ExecutionScheduler::new(
        Arc::new(MockCaptureExecutor {
            calls: Arc::clone(&calls),
        }),
        SchedulerConfig::default(),
    );

    for (opt_in, expect_flag) in [(false, false), (true, true)] {
        calls.lock().expect("clear lock").clear();
        let rx = sched.subscribe();
        let tid = sched.submit(TaskRequest::two_phase(
            "Remove krita".to_owned(),
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec![
                    "--output".into(),
                    "json".into(),
                    "remove".into(),
                    "--from".into(),
                    "appimage".into(),
                    "krita".into(),
                ],
                env: Vec::new(),
            },
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec![
                    "--output".into(),
                    "json".into(),
                    "--yes".into(),
                    "remove".into(),
                    "--from".into(),
                    "appimage".into(),
                    "krita".into(),
                ],
                env: Vec::new(),
            },
            vec![ResourceLock::AppImageTarget("krita".into())],
            false,
        ));

        let mut plan = None;
        for _ in 0..50 {
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(SchedulerEvent::PlanReady {
                    task_id,
                    plan: p,
                    delta: _,
                }) if task_id == tid => {
                    plan = Some(p);
                    break;
                }
                Ok(_) => {}
                Err(e) => panic!("timed out waiting for PlanReady: {e}"),
            }
        }
        let mut draft = ConfirmationDraft::from_plan(
            tid,
            plan.expect("ConfirmPlan"),
            None,
            &RpmxConfig::default(),
        );
        if opt_in {
            draft.set_delete_data(true);
        }
        let overrides = draft.validate_before_confirm().expect("valid overrides");
        sched
            .confirm_with_options(tid, &overrides, draft.effective_delete_data())
            .expect("confirm_with_options");

        for _ in 0..50 {
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(SchedulerEvent::Finished { task_id, .. }) if task_id == tid => break,
                Ok(_) => {}
                Err(e) => panic!("timed out waiting for Finished: {e}"),
            }
        }

        let recorded = calls.lock().expect("recorded lock");
        let apply_inv = recorded
            .iter()
            .find(|inv| inv.args.iter().any(|a| a == "--yes"))
            .expect("apply invocation");
        assert_eq!(
            apply_inv.args.iter().any(|a| a == "--delete-data"),
            expect_flag,
            "unexpected --delete-data state in apply args: {:?}",
            apply_inv.args
        );
        if expect_flag {
            let rm_idx = apply_inv
                .args
                .iter()
                .position(|a| a == "remove")
                .expect("remove arg");
            assert_eq!(
                apply_inv.args.get(rm_idx + 1).map(String::as_str),
                Some("--delete-data")
            );
        }
    }
}

#[test]
fn confirmation_draft_normalizes_source_and_action_for_sha256_requirement() {
    let mut cfg = RpmxConfig::default();
    cfg.security.require_sha256 = true;

    let plan = ConfirmPlan {
        action: " Install ".to_owned(),
        source: " Tarball ".to_owned(),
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

    let draft = ConfirmationDraft::from_plan(TaskId(42), plan, None, &cfg);
    assert!(
        draft.requires_sha256,
        "unnormalized source/action tarball install must require SHA256 when policy enabled"
    );
    assert!(
        draft.validate_before_confirm().is_err(),
        "tarball install missing SHA256 must fail validation even with unnormalized action/source"
    );
}

#[test]
fn verification_presentation_helpers_cover_all_three_states() {
    assert_eq!(verification_badge_label(Some(true)), Some("Verified"));
    assert_eq!(verification_badge_label(Some(false)), None);
    assert_eq!(verification_badge_label(None), None);

    assert_eq!(
        verification_detail_text(Some(true)),
        "Verified publisher or official distribution repository"
    );
    assert_eq!(
        verification_detail_text(Some(false)),
        "Unverified or third-party source"
    );
    assert_eq!(
        verification_detail_text(None),
        "Unavailable (offline or missing metadata)"
    );
}

#[test]
fn select_browse_category_keeps_verified_none() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(vec![AppStreamComponent {
        id: "org.example.DevTool".to_owned(),
        pkgname: Some("dev-tool".to_owned()),
        name: "Dev Tool".to_owned(),
        summary: Some("Local catalog app".to_owned()),
        categories: vec!["Development".to_owned()],
        ..Default::default()
    }]);
    model.set_catalog(catalog);

    model.select_browse_category("Development");
    assert_eq!(model.browse_visible_page().len(), 1);
    assert_eq!(model.browse_visible_page()[0].name, "dev-tool");
    assert_eq!(
        model.browse_visible_page()[0].verified,
        None,
        "Day-1 category catalog entries must stay verified: None (no false positives)"
    );
}

#[test]
fn verified_status_survives_ndjson_ingest_filter_and_sort() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    let sample_items = |task_id: TaskId, installed: bool| -> Vec<SchedulerEvent> {
        vec![
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "zeta-verified",
                    "version": "1.0.0",
                    "source": "flatpak",
                    "installed": installed,
                    "summary": "Verified Flatpak",
                    "verified": true
                }),
            },
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "alpha-unverified",
                    "version": "2.0.0",
                    "source": "copr",
                    "installed": installed,
                    "summary": "Unverified COPR",
                    "verified": false
                }),
            },
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "beta-unknown",
                    "version": "3.0.0",
                    "source": "native",
                    "installed": installed,
                    "summary": "Unknown metadata"
                }),
            },
        ]
    };

    let browse_id = TaskId(101);
    let inst_id = TaskId(102);
    let upd_id = TaskId(103);
    model.begin_browse_search("app", Some(browse_id));
    model.set_active_installed_task(Some(inst_id));
    model.set_active_updates_task(Some(upd_id));

    let mut events = Vec::new();
    events.extend(sample_items(browse_id, false));
    events.extend(sample_items(inst_id, true));
    events.extend(sample_items(upd_id, true));
    model.ingest_events(&events);

    let to_states = |items: &[PackageSummary]| -> Vec<(String, Option<bool>)> {
        items.iter().map(|p| (p.name.clone(), p.verified)).collect()
    };

    assert_eq!(
        to_states(model.browse_visible_page()),
        vec![
            ("zeta-verified".to_owned(), Some(true)),
            ("alpha-unverified".to_owned(), Some(false)),
            ("beta-unknown".to_owned(), None),
        ]
    );

    model.set_installed_sort(PackageSortOrder::SourceThenName);
    assert_eq!(
        to_states(model.installed_items()),
        vec![
            ("alpha-unverified".to_owned(), Some(false)),
            ("zeta-verified".to_owned(), Some(true)),
            ("beta-unknown".to_owned(), None),
        ]
    );

    model.set_installed_filter("verified");
    assert_eq!(
        to_states(model.installed_items()),
        vec![
            ("alpha-unverified".to_owned(), Some(false)),
            ("zeta-verified".to_owned(), Some(true)),
        ]
    );

    model.set_updates_sort(PackageSortOrder::SourceThenName);
    model.set_updates_filter("beta");
    assert_eq!(
        to_states(model.updates_items()),
        vec![("beta-unknown".to_owned(), None)]
    );

    model.set_updates_filter("");
    assert_eq!(
        to_states(model.updates_items()),
        vec![
            ("alpha-unverified".to_owned(), Some(false)),
            ("zeta-verified".to_owned(), Some(true)),
            ("beta-unknown".to_owned(), None),
        ]
    );
}

#[test]
fn ingest_item_coerces_malformed_non_boolean_verified_to_none_without_dropping_row() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );

    let browse_id = TaskId(201);
    let inst_id = TaskId(202);
    let upd_id = TaskId(203);
    model.begin_browse_search("pkg", Some(browse_id));
    model.set_active_installed_task(Some(inst_id));
    model.set_active_updates_task(Some(upd_id));

    let make_items = |task_id: TaskId| {
        vec![
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "pkg-bool",
                    "version": "1.0",
                    "source": "flatpak",
                    "installed": true,
                    "summary": "Bool true",
                    "verified": true
                }),
            },
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "pkg-str",
                    "version": "1.0",
                    "source": "native",
                    "installed": true,
                    "summary": "String true",
                    "verified": "true"
                }),
            },
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "pkg-int",
                    "version": "1.0",
                    "source": "native",
                    "installed": true,
                    "summary": "Int 1",
                    "verified": 1
                }),
            },
            SchedulerEvent::Item {
                task_id,
                kind: "package".to_owned(),
                data: json!({
                    "name": "pkg-null",
                    "version": "1.0",
                    "source": "native",
                    "installed": true,
                    "summary": "Null",
                    "verified": null
                }),
            },
        ]
    };

    let mut events = Vec::new();
    events.extend(make_items(browse_id));
    events.extend(make_items(inst_id));
    events.extend(make_items(upd_id));
    model.ingest_events(&events);

    let to_states = |items: &[PackageSummary]| -> Vec<(String, Option<bool>)> {
        items.iter().map(|p| (p.name.clone(), p.verified)).collect()
    };

    assert_eq!(
        to_states(model.browse_visible_page()),
        vec![
            ("pkg-bool".to_owned(), Some(true)),
            ("pkg-str".to_owned(), None),
            ("pkg-int".to_owned(), None),
            ("pkg-null".to_owned(), None),
        ]
    );
    assert_eq!(model.installed_items().len(), 4);
    assert_eq!(model.updates_items().len(), 4);
}

#[test]
fn immutable_confirmation_subtitle_reboot_banner_and_delete_data_matrix() {
    let cfg = RpmxConfig::default();

    let imm_plan = ConfirmPlan {
        action: "remove".to_owned(),
        source: "native".to_owned(),
        requires_elevation: true,
        reboot_required: true,
        summary: "Remove htop (staged; reboot required)".to_owned(),
        changes: vec![PlannedChange {
            action: "remove".to_owned(),
            name: "htop".to_owned(),
            version: None,
            source: "native".to_owned(),
        }],
    };
    let imm_draft = ConfirmationDraft::from_plan(TaskId(70), imm_plan, None, &cfg);
    assert_eq!(
        imm_draft.header_subtitle(),
        "Source: Native • Elevation: Administrator (Polkit) • Restart required"
    );
    assert_eq!(
        ConfirmationDraft::header_subtitle_for("flatpak", false, false),
        "Source: Flatpak • Elevation: Unprivileged"
    );
    assert!(!imm_draft.supports_delete_data());
    assert!(!imm_draft.can_delete_data());
}

#[test]
fn catalog_parses_yaml_launchables_and_normalizes_desktop_ids() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.14">
  <component type="desktop-application">
    <id>org.mozilla.firefox.desktop</id>
    <launchable type="desktop-id">firefox.desktop</launchable>
    <name>Firefox</name>
    <summary>Web Browser</summary>
    <categories><category>Network</category></categories>
    <icon type="cached" width="48" height="48">firefox_48.png</icon>
    <icon type="cached" width="128" height="128">firefox_128.png</icon>
    <icon type="remote" width="64" height="64">https://example.invalid/ff64.png</icon>
    <icon type="remote" width="128" height="128">https://example.invalid/ff128.png</icon>
  </component>
</components>"#;

    let xml_comps = parse_appstream_xml(xml);
    assert_eq!(xml_comps.len(), 1);
    assert_eq!(
        xml_comps[0].cached_icon.as_deref(),
        Some("firefox_128.png"),
        "XML parser must prefer 128x128 cached icon over 48x48"
    );
    assert_eq!(
        xml_comps[0].remote_icon.as_deref(),
        Some("https://example.invalid/ff128.png"),
        "XML parser must prefer 128x128 remote icon over 64x64"
    );
    assert_eq!(
        xml_comps[0].launchables,
        vec!["firefox.desktop".to_owned()],
        "XML parser must extract desktop-id launchables"
    );

    let yaml = r"---
File: DEP-11
Version: '0.14'
MediaBaseUrl: https://media.example.invalid/icons
---
Type: desktop-application
ID: org.kde.krita.desktop
Package: krita
Name:
  C: Krita
  de: Krita DE
Summary:
  C: Digital Painting
Categories:
  - Graphics
Launchable:
  desktop-id:
    - krita.desktop
Icon:
  cached:
    - name: krita_48.png
      width: 48
      height: 48
    - name: krita_128.png
      width: 128
      height: 128
  remote:
    - url: 64x64/org.kde.krita.png
      width: 64
      height: 64
  stock: krita
";
    let yaml_comps = rpmx_gui::catalog::parse_appstream_yaml(yaml);
    assert_eq!(yaml_comps.len(), 1);
    let krita = &yaml_comps[0];
    assert_eq!(krita.id, "org.kde.krita.desktop");
    assert_eq!(krita.pkgname.as_deref(), Some("krita"));
    assert_eq!(krita.name, "Krita");
    assert_eq!(krita.summary.as_deref(), Some("Digital Painting"));
    assert_eq!(krita.cached_icon.as_deref(), Some("krita_128.png"));
    assert_eq!(
        krita.remote_icon.as_deref(),
        Some("https://media.example.invalid/icons/64x64/org.kde.krita.png")
    );
    assert_eq!(krita.stock_icon.as_deref(), Some("krita"));
    assert_eq!(krita.categories, vec!["Graphics".to_owned()]);
    assert_eq!(krita.launchables, vec!["krita.desktop".to_owned()]);

    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(xml_comps);
    catalog.insert_components(yaml_comps);
    assert_eq!(catalog.len(), 2, "indices must not double-count components");
    assert!(catalog.find_for_package("firefox").is_some());
    assert!(catalog.find_for_package("firefox.desktop").is_some());
    assert!(catalog.find_for_package("org.mozilla.firefox").is_some());
    assert!(
        catalog
            .find_for_package("ORG.MOZILLA.FIREFOX.DESKTOP")
            .is_some()
    );
    assert!(catalog.find_for_package("org.kde.krita").is_some());
}

struct DesktopIconFixture {
    catalog: AppStreamCatalog,
    icons_48: PathBuf,
    icons_128: PathBuf,
    icon_128_path: PathBuf,
    custom_png: PathBuf,
}

fn setup_desktop_icon_fixture(dir: &Path) -> DesktopIconFixture {
    let apps_dir = dir.join("applications");
    let icons_48 = dir.join("swcatalog/icons/48x48");
    let icons_128 = dir.join("swcatalog/icons/128x128");
    fs::create_dir_all(&apps_dir).expect("mkdir apps");
    fs::create_dir_all(&icons_48).expect("mkdir 48");
    fs::create_dir_all(&icons_128).expect("mkdir 128");

    let custom_png = dir.join("custom-goose.png");
    fs::write(&custom_png, b"PNG_GOOSE").expect("write custom png");
    fs::write(
        apps_dir.join("code-oss.desktop"),
        "[Desktop Entry]\nType=Application\nName=Code OSS\nIcon=com.visualstudio.code.oss\nExec=/usr/bin/code-oss %F\n\n[Desktop Action new-empty-window]\nName=New Window\nIcon=should-not-overwrite\n",
    )
    .expect("write code-oss.desktop");
    fs::write(
        apps_dir.join("goose-desktop.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nName=Goose\nIcon={}\n",
            custom_png.display()
        ),
    )
    .expect("write goose.desktop");
    fs::write(
        apps_dir.join("hidden-app.desktop"),
        "[Desktop Entry]\nType=Application\nHidden=true\nIcon=hidden-icon\n",
    )
    .expect("write hidden.desktop");

    let icon_48_path = icons_48.join("demo.png");
    let icon_128_path = icons_128.join("demo.png");
    fs::write(&icon_48_path, b"48").expect("write 48");
    fs::write(&icon_128_path, b"128").expect("write 128");

    let mut catalog = AppStreamCatalog::default();
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&apps_dir));
    assert_eq!(
        catalog
            .find_desktop_icon("code-oss")
            .map(|d| d.icon.as_str()),
        Some("com.visualstudio.code.oss")
    );
    assert!(catalog.find_desktop_icon("hidden-app").is_none());

    catalog.insert_components(vec![
        AppStreamComponent {
            id: "org.example.Demo".to_owned(),
            pkgname: Some("demo".to_owned()),
            name: "Demo".to_owned(),
            cached_icon: Some("demo.png".to_owned()),
            stock_icon: Some("demo-symbolic".to_owned()),
            remote_icon: Some("https://example.invalid/demo.png".to_owned()),
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.example.ThemeOnly".to_owned(),
            pkgname: Some("theme-only".to_owned()),
            name: "ThemeOnly".to_owned(),
            stock_icon: Some("theme-only-symbolic".to_owned()),
            remote_icon: Some("https://example.invalid/theme.png".to_owned()),
            ..Default::default()
        },
    ]);

    DesktopIconFixture {
        catalog,
        icons_48,
        icons_128,
        icon_128_path,
        custom_png,
    }
}

#[test]
fn catalog_scans_desktop_files_and_resolves_cached_priority() {
    let dir = temp_dir("desktop-icons-cache");
    let fx = setup_desktop_icon_fixture(&dir);
    let cfg = RpmxConfig::default();
    let dirs = vec![fx.icons_48, fx.icons_128];

    // 1. High-res 128x128 beats 48x48 even when 48x48 appears first in icon_dirs.
    let res_hi = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &fx.catalog,
            pkg_name: "demo",
            icon_dirs: &dirs,
            config: &cfg,
            force_offline: false,
        },
        |_| true,
        |_| None,
    );
    assert_eq!(res_hi, IconResolution::CachedFile(fx.icon_128_path));

    // 2. Corrupt cached files fall through cleanly to remote download when theme fails.
    let res_corrupt = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &fx.catalog,
            pkg_name: "demo",
            icon_dirs: &dirs,
            config: &cfg,
            force_offline: false,
        },
        |_| false,
        |_| None,
    );
    assert_eq!(
        res_corrupt,
        IconResolution::RemoteDownload("https://example.invalid/demo.png".to_owned())
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn catalog_resolves_desktop_entries_and_rejects_symbolic_fallthrough() {
    let dir = temp_dir("desktop-icons-theme");
    let fx = setup_desktop_icon_fixture(&dir);
    let cfg = RpmxConfig::default();

    // 3. .desktop Icon= path & theme resolution works without AppStream XML.
    let res_goose = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &fx.catalog,
            pkg_name: "goose-desktop",
            icon_dirs: &[],
            config: &cfg,
            force_offline: false,
        },
        |p| p == fx.custom_png,
        |_| None,
    );
    assert_eq!(res_goose, IconResolution::CachedFile(fx.custom_png));

    let res_code = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &fx.catalog,
            pkg_name: "code-oss",
            icon_dirs: &[],
            config: &cfg,
            force_offline: false,
        },
        |_| false,
        |name| (name == "com.visualstudio.code.oss").then(|| name.to_owned()),
    );
    assert_eq!(
        res_code,
        IconResolution::ThemeIcon("com.visualstudio.code.oss".to_owned())
    );

    // 4. Rejecting symbolic-only stock icon allows fallback to remote/generic.
    let res_sym_reject = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &fx.catalog,
            pkg_name: "theme-only",
            icon_dirs: &[],
            config: &cfg,
            force_offline: true,
        },
        |_| false,
        |_| None,
    );
    assert_eq!(
        res_sym_reject,
        IconResolution::FallbackIcon("package-x-generic".to_owned())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn flathub_api_v2_icon_fetch_validates_id_parses_json_and_caches_atomically() {
    assert!(rpmx_gui::catalog::is_valid_flatpak_app_id(
        "org.mozilla.firefox"
    ));
    assert!(!rpmx_gui::catalog::is_valid_flatpak_app_id("../escape"));
    assert!(!rpmx_gui::catalog::is_valid_flatpak_app_id("-bad-flag"));
    assert!(!rpmx_gui::catalog::is_valid_flatpak_app_id("nodot"));

    let dir = temp_dir("flathub-api");
    let bin_dir = dir.join("bin");
    let cache_dir = dir.join("cache");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let curl_stub = bin_dir.join("curl");
    fs::write(
        &curl_stub,
        r#"#!/bin/sh
out=""
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output|-o) out="$2"; shift 2 ;;
    --max-time|--max-filesize|--connect-timeout|--proto) shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
case "$url" in
  https://flathub.invalid/api/v2/appstream/org.mozilla.firefox)
    printf '{"icon":"https://dl.flathub.invalid/media/icons/128x128/org.mozilla.firefox.png"}'
    ;;
  https://flathub.invalid/api/v2/appstream/org.bad.Insecure)
    printf '{"icon":"http://dl.flathub.invalid/insecure.png"}'
    ;;
  https://dl.flathub.invalid/media/icons/128x128/org.mozilla.firefox.png)
    printf 'PNG_ICON_DATA' > "$out"
    ;;
  *)
    exit 22
    ;;
esac
"#,
    )
    .expect("write curl stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&curl_stub, fs::Permissions::from_mode(0o755)).expect("chmod curl");
    }

    let curl_path = curl_stub.to_str().expect("utf8 curl");
    let fetched = rpmx_gui::catalog::fetch_flathub_appstream_icon_with_program(
        curl_path,
        "https://flathub.invalid/api/v2/appstream",
        "org.mozilla.firefox",
        &cache_dir,
    )
    .expect("valid flathub icon cached");
    assert_eq!(
        fetched.file_name().and_then(|s| s.to_str()),
        Some("flathub-org.mozilla.firefox.png")
    );
    assert!(fetched.is_file());

    assert!(
        rpmx_gui::catalog::fetch_flathub_appstream_icon_with_program(
            curl_path,
            "https://flathub.invalid/api/v2/appstream",
            "org.bad.Insecure",
            &cache_dir,
        )
        .is_none(),
        "non-HTTPS icon URLs in Flathub API JSON must be rejected"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_cached_flathub_and_https_icons_are_overwritten_by_curl() {
    let dir = temp_dir("corrupt-cache-overwrite");
    let bin_dir = dir.join("bin");
    let cache_dir = dir.join("cache");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&cache_dir).expect("mkdir cache");

    let valid_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let valid_png_path = dir.join("valid.png");
    fs::write(&valid_png_path, valid_png).expect("write valid.png");

    let curl_log = dir.join("curl.log");
    let curl_stub = bin_dir.join("curl");
    fs::write(
        &curl_stub,
        format!(
            r#"#!/bin/sh
out=""
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output|-o) out="$2"; shift 2 ;;
    --max-time|--max-filesize|--connect-timeout|--proto) shift 2 ;;
    https://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
printf '%s\n' "$url" >> "{log}"
case "$url" in
  https://flathub.invalid/api/v2/appstream/org.example.FlathubBadCache)
    printf '{{"icon":"https://dl.flathub.invalid/media/org.example.FlathubBadCache.png"}}'
    ;;
  https://dl.flathub.invalid/media/org.example.FlathubBadCache.png|https://example.invalid/bad-cached.png)
    cat "{valid}" > "$out"
    ;;
  *)
    exit 22
    ;;
esac
"#,
            log = curl_log.display(),
            valid = valid_png_path.display()
        ),
    )
    .expect("write curl stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&curl_stub, fs::Permissions::from_mode(0o755)).expect("chmod curl");
    }

    let flathub_cached = cache_dir.join("flathub-org.example.flathubbadcache.png");
    fs::write(&flathub_cached, b"CORRUPT_HTML_404_PAGE").expect("write corrupt flathub cache");

    let remote_url = "https://example.invalid/bad-cached.png";
    let https_cached = cache_dir.join(rpmx_gui::catalog::cached_icon_filename(remote_url));
    fs::write(&https_cached, b"\x89PNG\r\n").expect("write <8 byte truncated png cache");

    let curl_path = curl_stub.to_str().expect("utf8 curl");
    let fetched_flathub = rpmx_gui::catalog::fetch_flathub_appstream_icon_with_program(
        curl_path,
        "https://flathub.invalid/api/v2/appstream",
        "org.example.FlathubBadCache",
        &cache_dir,
    )
    .expect("corrupt flathub cache must be overwritten");
    assert_eq!(
        fs::read(&fetched_flathub).expect("read overwritten flathub icon"),
        valid_png
    );

    let fetched_https =
        rpmx_gui::catalog::fetch_https_icon_with_program(curl_path, remote_url, &cache_dir)
            .expect("corrupt https cache must be overwritten");
    assert_eq!(
        fs::read(&fetched_https).expect("read overwritten https icon"),
        valid_png
    );

    let logged = fs::read_to_string(&curl_log).expect("read curl log");
    assert!(
        logged.contains("https://flathub.invalid/api/v2/appstream/org.example.FlathubBadCache"),
        "curl must be called for corrupt flathub cache: {logged}"
    );
    assert!(
        logged.contains(remote_url),
        "curl must be called for corrupt https cache: {logged}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resolve_package_icon_step2_skips_appstream_size_subdirs() {
    let dir = temp_dir("step2-skip-size");
    let size_128 = dir.join("swcatalog/icons/128x128");
    let size_scalable = dir.join("swcatalog/icons/scalable");
    let custom_dir = dir.join("custom-top");
    fs::create_dir_all(&size_128).expect("mkdir 128");
    fs::create_dir_all(&size_scalable).expect("mkdir scalable");
    fs::create_dir_all(&custom_dir).expect("mkdir custom");

    let probed_in_128 = size_128.join("flathub-org.example.unfoundapp.png");
    let probed_in_scalable = size_scalable.join("flathub-org.example.unfoundapp.svg");
    fs::write(&probed_in_128, b"DUMMY").expect("write dummy in 128");
    fs::write(&probed_in_scalable, b"DUMMY").expect("write dummy in scalable");

    let mut probed_paths = Vec::new();
    let probe_dirs = [size_128.clone(), size_scalable.clone(), custom_dir];
    let res = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &AppStreamCatalog::default(),
            pkg_name: "org.example.UnfoundApp",
            icon_dirs: &probe_dirs,
            config: &RpmxConfig::default(),
            force_offline: true,
        },
        |p| {
            probed_paths.push(p.to_path_buf());
            false
        },
        |_| None,
    );
    assert_eq!(
        res,
        IconResolution::FallbackIcon("package-x-generic".to_owned())
    );
    assert!(
        !probed_paths
            .iter()
            .any(|p| p.starts_with(&size_128) || p.starts_with(&size_scalable)),
        "Step 2 must not probe flathub-<id> inside AppStream size subdirs: {probed_paths:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn collect_icon_cache_dirs_discovers_depth_5_and_6_flatpak_appstream_offline() {
    let dir = temp_dir("flatpak-depth-5-6");
    let appstream_root = dir.join("flatpak/appstream");
    let commit_dir = appstream_root.join("flathub/x86_64/abc123commit");
    let depth5_128 = commit_dir.join("icons/128x128");
    let depth5_64 = commit_dir.join("icons/64x64");
    let depth6_128 = commit_dir.join("icons/flatpak/128x128");
    fs::create_dir_all(&depth5_128).expect("mkdir depth5 128");
    fs::create_dir_all(&depth5_64).expect("mkdir depth5 64");
    fs::create_dir_all(&depth6_128).expect("mkdir depth6 128");

    let local_png_64 = depth5_64.join("org.example.LocalFlatpak.png");
    let local_png_128 = depth5_128.join("org.example.LocalFlatpak.png");
    let nested_png = depth6_128.join("org.example.NestedFlatpak.png");
    fs::write(&local_png_64, b"\x89PNG\r\n\x1a\n64").expect("write 64");
    fs::write(&local_png_128, b"\x89PNG\r\n\x1a\n128").expect("write 128");
    fs::write(&nested_png, b"\x89PNG\r\n\x1a\nnested").expect("write nested");

    fs::write(
        commit_dir.join("appstream.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.14">
  <component type="desktop-application">
    <id>org.example.LocalFlatpak</id>
    <name>Local Flatpak</name>
    <icon type="cached" width="128" height="128">org.example.LocalFlatpak.png</icon>
  </component>
  <component type="desktop-application">
    <id>org.example.NestedFlatpak</id>
    <name>Nested Flatpak</name>
    <icon type="cached" width="128" height="128">org.example.NestedFlatpak.png</icon>
  </component>
</components>"#,
    )
    .expect("write appstream.xml");

    let icon_dirs = rpmx_gui::catalog::collect_icon_cache_dirs_from_roots(std::slice::from_ref(
        &appstream_root,
    ));
    assert!(icon_dirs.contains(&depth5_128));
    assert!(icon_dirs.contains(&depth6_128));

    let catalog = rpmx_gui::catalog::load_catalog_from_dirs(std::slice::from_ref(&appstream_root));
    let cfg = RpmxConfig::default();

    let res_depth5 = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &catalog,
            pkg_name: "org.example.LocalFlatpak",
            icon_dirs: &icon_dirs,
            config: &cfg,
            force_offline: true,
        },
        |_| true,
        |_| None,
    );
    assert_eq!(res_depth5, IconResolution::CachedFile(local_png_128));

    let res_depth6 = rpmx_gui::catalog::resolve_package_icon_with(
        IconResolveQuery {
            catalog: &catalog,
            pkg_name: "org.example.NestedFlatpak",
            icon_dirs: &icon_dirs,
            config: &cfg,
            force_offline: true,
        },
        |_| true,
        |_| None,
    );
    assert_eq!(res_depth6, IconResolution::CachedFile(nested_png));

    // Also verify looks_like_valid_cached_image signature checks directly.
    let html_file = dir.join("404.png");
    let short_file = dir.join("short.png");
    let jpeg_file = dir.join("ok.jpg");
    let webp_file = dir.join("ok.webp");
    let jxl_file = dir.join("ok.jxl");
    let svg_file = dir.join("ok.svg");
    fs::write(&html_file, b"<!DOCTYPE html><html>404</html>").expect("write html");
    fs::write(&short_file, b"\x89PNG\r\n").expect("write short");
    fs::write(&jpeg_file, b"\xFF\xD8\xFF\xE0\x00\x10JFIF").expect("write jpeg");
    fs::write(&webp_file, b"RIFF\x24\x00\x00\x00WEBPVP8 ").expect("write webp");
    fs::write(&jxl_file, b"\xFF\x0A\x00\x00\x00\x00\x00\x00").expect("write jxl");
    fs::write(
        &svg_file,
        b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    )
    .expect("write svg");

    assert!(!rpmx_gui::catalog::looks_like_valid_cached_image(
        &html_file
    ));
    assert!(!rpmx_gui::catalog::looks_like_valid_cached_image(
        &short_file
    ));
    assert!(rpmx_gui::catalog::looks_like_valid_cached_image(&jpeg_file));
    assert!(rpmx_gui::catalog::looks_like_valid_cached_image(&webp_file));
    assert!(rpmx_gui::catalog::looks_like_valid_cached_image(&jxl_file));
    assert!(rpmx_gui::catalog::looks_like_valid_cached_image(&svg_file));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn feedback_draft_merges_redacted_activity_logs_and_redacts_opt_out_log_dir() {
    let cfg = RpmxConfig::default();
    let ctx = RedactionContext {
        username: Some("alice".to_owned()),
        home_dir: Some("/home/alice".to_owned()),
    };
    let fake_tok = ["ghp", "0123456789abcdef0123"].join("_");
    let raw_logs = vec![
        "[task 1] fetch https://alice:pw123@example.com/repo from /home/alice/pkgs".to_owned(),
        format!("[task 2] error token={fake_tok}\nsecond line"),
        format!("[task 2] error token={fake_tok}\nsecond line"),
        "   ".to_owned(),
    ];

    let opt_out = build_opt_out_report_with_context(
        &cfg,
        Path::new("/home/alice/.local/state/rpmx/logs"),
        &ctx,
    );
    assert!(!opt_out.log_dir.contains("/home/alice"), "{opt_out:?}");
    assert!(!opt_out.log_dir.contains("alice"), "{opt_out:?}");
    assert!(opt_out.log_dir.contains("~/.local/state/rpmx/logs"));

    let mut base = opt_out.clone();
    merge_redacted_activity_logs(&mut base, &raw_logs, &ctx);
    assert_eq!(base.recent_logs.len(), 2);
    for line in &base.recent_logs {
        assert!(!line.contains("pw123"), "{line}");
        assert!(!line.contains(&fake_tok), "{line}");
        assert!(!line.contains("/home/alice"), "{line}");
        assert!(!line.contains("alice"), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }

    let bug_draft = FeedbackDraft::for_template(IssueTemplate::BugReport);
    let (bug_url, bug_report_opt, _) = bug_draft.build_url_and_report_with_logs(
        &cfg,
        Some(&base),
        &["[task 3] warning X-API-Key: super_key_999".to_owned()],
    );
    let bug_report = bug_report_opt.expect("bug draft attaches diagnostics");
    assert!(bug_url.contains("template=bug_report.yml"));
    assert!(bug_url.contains("&diagnostics="));
    assert!(!bug_url.contains("super_key_999"));
    assert!(
        bug_report
            .recent_logs
            .iter()
            .any(|l| l.contains("X-API-Key: <REDACTED>"))
    );

    for tmpl in [IssueTemplate::FeatureRequest, IssueTemplate::Feedback] {
        let draft = FeedbackDraft::for_template(tmpl);
        let (url, report_opt, _) = draft.build_url_and_report_with_logs(
            &cfg,
            Some(&base),
            &[format!("[task 4] token={fake_tok}")],
        );
        assert!(report_opt.is_none());
        assert!(!url.contains("&diagnostics="), "{url}");
        assert!(!url.contains("ghp_"));
        let full = draft.build_full_report_with_logs(
            &cfg,
            Some(&base),
            &[format!("[task 4] token={fake_tok}")],
        );
        assert!(!full.to_markdown().contains(&fake_tok));
        assert!(
            full.recent_logs
                .iter()
                .any(|l| l.contains("token=<REDACTED>"))
        );
    }
}

#[test]
fn feedback_export_bundle_uses_local_cache_root_instead_of_tmp_when_xdg_cache_unset() {
    assert_eq!(
        local_cache_root_with_inputs(None, Some("/home/tester")),
        PathBuf::from("/home/tester/.cache/rpmx")
    );
    assert_eq!(
        local_cache_root_with_inputs(Some("/xdg/cache"), Some("/home/tester")),
        PathBuf::from("/xdg/cache/rpmx")
    );
    assert_eq!(
        local_cache_root_with_inputs(Some("  "), Some("/home/tester")),
        PathBuf::from("/home/tester/.cache/rpmx")
    );

    let dir = temp_dir("export-bundle-cache");
    let cfg = RpmxConfig::default();
    let draft = FeedbackDraft::for_template(IssueTemplate::BugReport);
    let out_path = draft
        .export_bundle_to_dir(&cfg, &dir)
        .expect("export bundle to dir");
    assert_eq!(out_path, dir.join("rpmx-diagnostics.md"));
    let body = fs::read_to_string(&out_path).expect("read exported bundle");
    assert!(body.starts_with("# YAPA Diagnostics Report"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&out_path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let _ = fs::remove_dir_all(&dir);
}

fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(name);
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, body).expect("write mock script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).expect("chmod mock script");
    }
    fs::rename(&tmp, &path).expect("rename mock script");
    path
}

fn retry_etxtbsy<T>(mut op: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for attempt in 0..5 {
        match op() {
            Err(err)
                if attempt < 4
                    && (err.contains("Text file busy") || err.contains("os error 26")) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            res => return res,
        }
    }
    unreachable!("loop always returns on final attempt")
}

#[test]
fn host_diagnostics_bridge_parses_ndjson_merges_activity_logs_and_falls_back_on_error() {
    let sample_report = DiagnosticReport {
        app_version: "0.1.0".to_owned(),
        distro: "Fedora Linux 42 (Silverblue)".to_owned(),
        package_manager: "rpm-ostree".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: true,
        enabled_sources: vec!["native".to_owned(), "flatpak".to_owned()],
        priority: vec!["native".to_owned(), "flatpak".to_owned()],
        parallel_downloads: 4,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: vec!["rpmx.log".to_owned()],
        recent_logs: vec!["[INFO] host log line".to_owned()],
        redacted_config: "enabled = [\"native\", \"flatpak\"]".to_owned(),
    };

    let ndjson = format!(
        "{}\n{}\n{}\n",
        serde_json::to_string(&EventEnvelope::now(Event::Start {
            command: "diagnostics".to_owned(),
            dry_run: false,
            elevated: false,
        }))
        .expect("start"),
        serde_json::to_string(&EventEnvelope::now(Event::Item {
            kind: "diagnostics".to_owned(),
            data: json!({
                "issue_url": "https://github.com/aka-0x4C3DD/rpmx/issues/new",
                "report": sample_report,
            }),
        }))
        .expect("item"),
        serde_json::to_string(&EventEnvelope::now(Event::Done {
            ok: true,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: Some("Collected redacted diagnostics.".to_owned()),
        }))
        .expect("done"),
    );

    let parsed = parse_diagnostics_ndjson_output(&ndjson).expect("parse diagnostics ndjson");
    assert_eq!(parsed.package_manager, "rpm-ostree");
    assert!(parsed.is_immutable);

    let (partial, done) = ndjson.trim_end().rsplit_once('\n').expect("done");
    assert!(parse_diagnostics_ndjson_output(partial).is_err());
    let item = partial.lines().nth(1).expect("diagnostics item");
    assert!(parse_diagnostics_ndjson_output(&format!("{partial}\n{item}\n{done}")).is_err());
    assert!(parse_diagnostics_ndjson_output(&ndjson.replace("\"v1\"", "\"v2\"")).is_err());
    let future = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"future"}"#;
    assert!(parse_diagnostics_ndjson_output(&format!("{future}\n{ndjson}")).is_ok());
    let error = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"error","code":"failed","message":"failed collection"}"#;
    assert!(parse_diagnostics_ndjson_output(&format!("{partial}\n{error}\n{done}")).is_err());

    assert!(parse_diagnostics_ndjson_output("").is_err());
    assert!(fetch_host_diagnostics_via_bridge(&CliBridge::MissingHostCli, 80).is_err());

    let dir = temp_dir("host-diag-bridge");
    let args_log = dir.join("args.log");
    let ndjson_file = dir.join("diag.ndjson");
    fs::write(&ndjson_file, &ndjson).expect("write ndjson");

    let ok_script = write_executable_script(
        &dir,
        "mock-rpmx-ok",
        &format!(
            "#!/bin/sh\necho \"$@\" > \"{}\"\ncat \"{}\"\n",
            args_log.display(),
            ndjson_file.display()
        ),
    );
    let fail_script = write_executable_script(
        &dir,
        "mock-rpmx-fail",
        "#!/bin/sh\necho boom >&2\nexit 15\n",
    );

    let ok_bridge = CliBridge::Direct {
        program: ok_script.to_string_lossy().into_owned(),
    };
    let mut fetched =
        retry_etxtbsy(|| fetch_host_diagnostics_via_bridge(&ok_bridge, 80)).expect("bridge fetch");
    let recorded_args = fs::read_to_string(&args_log).expect("read recorded args");
    assert_eq!(recorded_args.trim(), "--output json diagnostics --tail 80");

    let ctx = RedactionContext {
        username: Some("bob".to_owned()),
        home_dir: Some("/home/bob".to_owned()),
    };
    merge_redacted_activity_logs(
        &mut fetched,
        &["[task 9] failed /home/bob/app.rpm for bob".to_owned()],
        &ctx,
    );
    assert_eq!(fetched.recent_logs.len(), 2);
    assert!(fetched.recent_logs.iter().any(|l| l.contains("~/app.rpm")));

    let fail_bridge = CliBridge::Direct {
        program: fail_script.to_string_lossy().into_owned(),
    };
    assert!(retry_etxtbsy(|| fetch_host_diagnostics_via_bridge(&fail_bridge, 80)).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn merge_redacted_activity_logs_preserves_lines_after_cookie_newline() {
    let cfg = RpmxConfig::default();
    let ctx = RedactionContext {
        username: Some("alice".to_owned()),
        home_dir: Some("/home/alice".to_owned()),
    };
    let mut report = build_opt_out_report_with_context(
        &cfg,
        Path::new("/home/alice/.local/state/rpmx/logs"),
        &ctx,
    );
    merge_redacted_activity_logs(
        &mut report,
        &["Cookie: a=1; b=2\nnormal error message".to_owned()],
        &ctx,
    );
    assert_eq!(report.recent_logs.len(), 1);
    let line = &report.recent_logs[0];
    assert!(
        line.contains("Cookie: <REDACTED>"),
        "expected Cookie redacted in: {line}"
    );
    assert!(
        line.contains("normal error message"),
        "expected text after newline preserved in: {line}"
    );
    assert!(!line.contains("a=1"), "cookie value leaked in: {line}");
}

fn make_reboot_test_model(immutable: bool) -> GuiModel {
    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".into(),
        },
    );
    let distro = DistroInfo {
        id: if immutable {
            "fedora-silverblue"
        } else {
            "fedora"
        }
        .to_owned(),
        family: DistroFamily::Fedora,
        variant: immutable.then(|| "silverblue".to_owned()),
        version_id: Some("42".to_owned()),
        pretty_name: "Fedora".to_owned(),
        logo: None,
        is_immutable: immutable,
        package_manager: if immutable {
            PackageManager::RpmOstree
        } else {
            PackageManager::Dnf5
        },
        upgrade_mode: UpgradeMode::Upgrade,
        supports_rollback: true,
    };
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: TaskId(1),
        kind: "distro".to_owned(),
        data: serde_json::to_value(&distro).expect("distro json"),
    }]);
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(2),
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: immutable,
        reboot_required: true,
        summary: Some("Staged reboot".to_owned()),
    }]);
    assert!(matches!(model.banner(), UiBanner::RebootRequired { .. }));
    model
}

#[test]
fn stacked_immutable_reboot_warning_only_triggers_when_immutable_reboot_pending_and_system_op() {
    let mut imm = make_reboot_test_model(true);
    imm.ingest_events(&[
        SchedulerEvent::PlanReady {
            task_id: TaskId(10),
            plan: ConfirmPlan {
                action: "install".to_owned(),
                source: "native".to_owned(),
                requires_elevation: true,
                reboot_required: true,
                summary: "Install htop".to_owned(),
                changes: vec![],
            },
            delta: None,
        },
        SchedulerEvent::PlanReady {
            task_id: TaskId(11),
            plan: ConfirmPlan {
                action: "install".to_owned(),
                source: "tarball".to_owned(),
                requires_elevation: true,
                reboot_required: false,
                summary: "Install demo system".to_owned(),
                changes: vec![],
            },
            delta: None,
        },
        SchedulerEvent::PlanReady {
            task_id: TaskId(12),
            plan: ConfirmPlan {
                action: "remove".to_owned(),
                source: "flatpak".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Remove user flatpak".to_owned(),
                changes: vec![],
            },
            delta: None,
        },
    ]);
    let native_draft = imm.take_pending_confirmation().expect("native draft");
    assert!(
        native_draft
            .pending_reboot_warning
            .as_deref()
            .is_some_and(|w| w.contains("reboot")),
        "expected stacked reboot warning on immutable native draft: {native_draft:?}"
    );
    let tarball_sys_draft = imm.take_pending_confirmation().expect("tarball draft");
    assert!(tarball_sys_draft.pending_reboot_warning.is_some());
    let flatpak_user_draft = imm.take_pending_confirmation().expect("flatpak user draft");
    assert_eq!(flatpak_user_draft.pending_reboot_warning, None);

    let mut mut_model = make_reboot_test_model(false);
    mut_model.ingest_events(&[SchedulerEvent::PlanReady {
        task_id: TaskId(20),
        plan: ConfirmPlan {
            action: "install".to_owned(),
            source: "native".to_owned(),
            requires_elevation: true,
            reboot_required: false,
            summary: "Install ripgrep".to_owned(),
            changes: vec![],
        },
        delta: None,
    }]);
    let mut_draft = mut_model
        .take_pending_confirmation()
        .expect("mutable draft");
    assert_eq!(mut_draft.pending_reboot_warning, None);
}

/// Verifies `homebrew` badge labels, CSS class, resource locks, and default `priority` slot.
#[test]
fn homebrew_model_badges_locks_and_default_priority() {
    assert_eq!(rpmx_gui::model::source_badge_label("homebrew"), "Homebrew");
    assert_eq!(rpmx_gui::model::source_badge_label("brew"), "Homebrew");
    assert_eq!(
        rpmx_gui::model::source_css_class("homebrew"),
        "rpmx-src-homebrew"
    );
    assert_eq!(
        rpmx_gui::model::source_icon_name("homebrew"),
        "utilities-terminal-symbolic"
    );
    assert!(
        RpmxConfig::default()
            .priority
            .iter()
            .any(|s| s == "homebrew")
    );

    let pkg = PackageSummary {
        name: "jq".to_owned(),
        version: Some("1.7 -> 1.7.1".to_owned()),
        source: "homebrew".to_owned(),
        installed: true,
        summary: Some("JSON processor".to_owned()),
        verified: Some(false),
        scope: Some("user".to_owned()),
    };
    let locks = locks_for_updates(&[pkg], &RpmxConfig::default());
    assert!(!locks.contains(&ResourceLock::NativeSystem));
    assert_eq!(
        locks,
        vec![ResourceLock::TarballTarget("homebrew".to_owned())]
    );
}

#[test]
fn force_offline_blocks_remote_icon_downloads_even_when_config_allows_icons() {
    let cfg = RpmxConfig {
        offline: false,
        downloads: DownloadsConfig {
            icons: true,
            ..DownloadsConfig::default()
        },
        ..RpmxConfig::default()
    };

    let url = format!(
        "https://example.invalid/rpmx-transient-offline-{}.png",
        std::process::id()
    );
    let comp = AppStreamComponent {
        id: "io.example.TransientOffline".to_owned(),
        name: "Transient Offline App".to_owned(),
        remote_icon: Some(url.clone()),
        ..AppStreamComponent::default()
    };

    assert_eq!(
        resolve_cached_or_policy(&comp, &[], &cfg),
        IconResolution::RemoteDownload(url.clone())
    );
    assert_eq!(
        resolve_cached_or_effective(&comp, &[], &cfg, false),
        IconResolution::RemoteDownload(url)
    );
    assert_eq!(
        resolve_cached_or_effective(&comp, &[], &cfg, true),
        IconResolution::FallbackIcon("package-x-generic".to_owned())
    );

    let icon_dir = temp_dir("cat-offline-icon");
    let cached_file = icon_dir.join("local.png");
    fs::write(&cached_file, b"PNG").expect("write cached icon");
    let cached_comp = AppStreamComponent {
        cached_icon: Some("local.png".to_owned()),
        ..comp
    };
    assert_eq!(
        resolve_cached_or_effective(&cached_comp, std::slice::from_ref(&icon_dir), &cfg, true),
        IconResolution::CachedFile(cached_file)
    );
    let _ = fs::remove_dir_all(&icon_dir);
}

#[test]
fn catalog_load_from_env_scans_mock_and_xdg_dirs() {
    let dir = temp_dir("cat-env-scan");
    let mock = dir.join("mock");
    let appstream_dir = mock.join("appstream");
    let desktop_dir = mock.join("applications");
    let xdg = dir.join("xdg");
    let xdg_appstream = xdg.join("flatpak/appstream");
    let xdg_desktop = xdg.join("applications");
    for sub in [&appstream_dir, &desktop_dir, &xdg_appstream, &xdg_desktop] {
        fs::create_dir_all(sub).expect("mkdir sub");
    }
    fs::write(
        appstream_dir.join("mock.xml"),
        r#"<components version="0.12">
  <component type="desktop-application">
    <id>org.example.MockXml</id>
    <pkgname>mock-xml</pkgname>
    <name>Mock XML</name>
    <icon type="stock">mock-xml-icon</icon>
  </component>
</components>"#,
    )
    .expect("write mock.xml");
    fs::write(
        desktop_dir.join("hidden.desktop"),
        "[Desktop Entry]\nType=Application\nHidden=true\nIcon=hidden-ico\n",
    )
    .expect("write hidden.desktop");
    fs::write(
        desktop_dir.join("link.desktop"),
        "[Desktop Entry]\nType=Link\nIcon=link-ico\n",
    )
    .expect("write link.desktop");
    fs::write(desktop_dir.join("ignored.txt"), "not a desktop entry").expect("write txt");
    fs::write(
        xdg_desktop.join("app.desktop"),
        "[Desktop Entry]\nType=Application\nNoDisplay=true\nX-Flatpak=org.example.Flat\nIcon=flat-nodisplay\n[Desktop Action New]\nIcon=wrong-action-icon\n",
    )
    .expect("write nodisplay desktop");
    fs::write(
        desktop_dir.join("app.desktop"),
        "[Desktop Entry]\nType=Application\nNoDisplay=false\nX-Flatpak=org.example.Flat\nIcon=flat-visible\nExec=\"/usr/bin/flat-cli\" %U\n",
    )
    .expect("write visible desktop");

    let catalog = load_catalog_from_env(Some(mock.as_os_str()), xdg.to_str(), None);
    assert!(catalog.find_for_package("mock-xml").is_some());
    assert_eq!(catalog.find_desktop_icon("hidden"), None);
    assert_eq!(catalog.find_desktop_icon("link"), None);
    assert_eq!(catalog.find_desktop_icon(""), None);
    let vis = catalog
        .find_desktop_icon("org.example.flat")
        .expect("visible desktop overrides nodisplay");
    assert_eq!(vis.icon, "flat-visible");
    assert!(!vis.no_display);
    assert_eq!(
        catalog
            .find_desktop_icon("flat-cli")
            .map(|e| e.icon.as_str()),
        Some("flat-visible")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn catalog_parse_appstream_yaml_handles_media_base_url_and_inline_docs() {
    let yaml = r"---
File: DEP-11
Version: '0.12'
MediaBaseUrl: 'https://cdn.example.org/media/'
---
Type: desktop-application
ID: org.example.YamlRich
Packages:
  - yaml-primary
  - yaml-secondary
Name:
  de_DE: 'Deutsch App'
  C: 'Default Fallback Name'
Summary:
  en_US: 'English summary'
  C: 'Base summary'
License: MIT
Categories:
  - Utility
  - Network
Url:
  homepage: 'https://example.org/yaml'
Launchable:
  desktop-id:
    - org.example.YamlRich.desktop
Icon:
  cached:
    - name: small.png
      width: 32
      height: 32
    - name: large.png
      width: 64
      height: 64
      scale: 2
  remote:
    - url: 'http://insecure.example.org/bad.png'
      width: 128
      height: 128
    - url: 'icons/64x64/rich.png'
      width: 64
      height: 64
  stock: yaml-stock
malformed-no-colon
";
    let comps = parse_appstream_yaml(yaml);
    assert_eq!(comps.len(), 1);
    let rich = &comps[0];
    assert_eq!(rich.pkgname.as_deref(), Some("yaml-primary"));
    assert_eq!(rich.name, "Default Fallback Name");
    assert_eq!(rich.summary.as_deref(), Some("Base summary"));
    assert_eq!(rich.homepage.as_deref(), Some("https://example.org/yaml"));
    assert_eq!(rich.license.as_deref(), Some("MIT"));
    assert_eq!(rich.cached_icon.as_deref(), Some("large.png"));
    assert_eq!(
        rich.remote_icon.as_deref(),
        Some("https://cdn.example.org/media/icons/64x64/rich.png")
    );
    assert_eq!(rich.stock_icon.as_deref(), Some("yaml-stock"));
    assert_eq!(
        rich.launchables,
        vec!["org.example.YamlRich.desktop".to_owned()]
    );

    let no_base = parse_appstream_yaml(
        "---\nFile: DEP-11\nMediaBaseUrl: 'http://insecure-base.example.org'\n---\nType: desktop-application\nID: org.example.YamlInline\nPackages: [inline-pkg]\nName: Plain Scalar Name\nSummary: Plain Scalar Summary\nIcon:\n  remote:\n    - url: 'relative/without-base.png'\n      width: 64\n      height: 64\n",
    );
    assert_eq!(no_base.len(), 1);
    assert_eq!(no_base[0].pkgname.as_deref(), Some("inline-pkg"));
    assert_eq!(no_base[0].name, "Plain Scalar Name");
    assert_eq!(no_base[0].summary.as_deref(), Some("Plain Scalar Summary"));
    assert_eq!(no_base[0].remote_icon, None);
}

#[test]
fn catalog_parse_appstream_yaml_handles_tiebreaks_and_separator_tags() {
    let edge_yaml = r"---
ID: org.example.YamlEdge
ID:
Package: keep-pkg
Package:
ProjectLicense: Apache-2.0
License:
Name:
  # comment: BogusName
  en_US: First English
  en_GB: Second English
Summary:
  de_DE: Erste Deutsch
  fr_FR: Deuxieme Francais
Categories: []
  - BogusAfterEmptyList
Icon:
  cached:
    - name: cached-first.png
      width: 64
      height: 64
    - name: cached-second.png
      width: 64
      height: 64
  local:
    - name: /usr/share/icons/local-override.png
      width: 128
      height: 128
  remote:
    - url: http://insecure.example.org/only-insecure.png
      width: 128
      height: 128
...
ID: org.example.YamlCatsAndTie
Categories:
  - ''
  - Network
  - Network
Name:
  # comment-only: BadCommentName
Icon:
  remote:
    - url: https://cdn.example.org/first-64.png
      width: 64
      height: 64
    - url: https://cdn.example.org/second-64.png
      width: 64
      height: 64
--- # tag-after-sep
ID: org.example.AfterTaggedSep
Categories: [Audio, Video]
";
    let edge = parse_appstream_yaml(edge_yaml);
    assert_eq!(edge.len(), 3);
    assert_eq!(edge[0].id, "org.example.YamlEdge");
    assert_eq!(edge[0].pkgname.as_deref(), Some("keep-pkg"));
    assert_eq!(edge[0].license.as_deref(), Some("Apache-2.0"));
    assert_eq!(edge[0].name, "First English");
    assert_eq!(edge[0].summary.as_deref(), Some("Erste Deutsch"));
    assert_eq!(edge[0].categories, Vec::<String>::new());
    assert_eq!(edge[0].cached_icon.as_deref(), Some("cached-first.png"));
    assert_eq!(edge[0].remote_icon, None);
    assert_eq!(edge[1].categories, vec!["Network".to_owned()]);
    assert_eq!(edge[1].name, "org.example.YamlCatsAndTie");
    assert_eq!(
        edge[1].remote_icon.as_deref(),
        Some("https://cdn.example.org/first-64.png")
    );
    assert_eq!(edge[2].id, "org.example.AfterTaggedSep");
    assert_eq!(
        edge[2].categories,
        vec!["Audio".to_owned(), "Video".to_owned()]
    );
}

fn write_gzip_fixture(path: &Path, content: &[u8]) {
    use std::io::Write;
    let mut child = std::process::Command::new("gzip")
        .arg("-c")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn gzip");
    child
        .stdin
        .take()
        .expect("gzip stdin")
        .write_all(content)
        .expect("write gzip stdin");
    let output = child.wait_with_output().expect("wait gzip");
    assert!(output.status.success());
    fs::write(path, output.stdout).expect("write gz file");
}

#[test]
fn catalog_and_desktop_dir_recursion_gzip_and_size_guards() {
    let dir = temp_dir("cat-dir-rec");
    let cat_root = dir.join("cat");
    let d4 = cat_root.join("d1/d2/d3/d4");
    let d5 = d4.join("d5");
    fs::create_dir_all(&d5).expect("mkdir d5");
    fs::write(
        d4.join("depth4.xml"),
        "<components><component><id>org.example.D4</id><pkgname>depth4-ok</pkgname></component></components>",
    )
    .expect("write d4");
    fs::write(
        d5.join("depth5.xml"),
        "<components><component><id>org.example.D5</id><pkgname>depth5-skip</pkgname></component></components>",
    )
    .expect("write d5");
    write_gzip_fixture(
        &cat_root.join("only.yml.gz"),
        b"---\nType: desktop-application\nID: org.example.GzYml\nPackage: gz-yml-pkg\n",
    );
    write_gzip_fixture(
        &cat_root.join("only.yaml.gz"),
        b"---\nType: desktop-application\nID: org.example.GzYaml\nPackage: gz-yaml-pkg\n",
    );
    fs::write(
        cat_root.join("dup.yaml"),
        "---\nID: org.example.DupPlain\nPackage: dup-plain\n",
    )
    .expect("write dup.yaml");
    write_gzip_fixture(
        &cat_root.join("dup.yaml.gz"),
        b"---\nID: org.example.DupGz\nPackage: dup-gz\n",
    );
    write_gzip_fixture(
        &cat_root.join("notes.txt.gz"),
        b"---\nType: desktop-application\nID: org.example.BogusTxtGz\nPackage: bogus-txt-gz\n",
    );

    let desk_root = dir.join("apps");
    let sub2 = desk_root.join("sub1/sub2");
    let sub3 = sub2.join("sub3");
    fs::create_dir_all(&sub3).expect("mkdir sub3");
    fs::write(
        sub2.join("depth2-ok.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=d2-ico\n",
    )
    .expect("write d2 desktop");
    fs::write(
        sub3.join("depth3-skip.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=d3-ico\n",
    )
    .expect("write d3 desktop");
    fs::write(
        desk_root.join("not-a-desktop.txt"),
        "[Desktop Entry]\nType=Application\nIcon=txt-ico\n",
    )
    .expect("write txt");
    let mut padded = String::from("[Desktop Entry]\nType=Application\nIcon=big-ico\n");
    padded.push_str(&"# padded desktop comment line\n".repeat(120));
    assert!(padded.len() > 2048);
    fs::write(desk_root.join("big-desktop.desktop"), padded).expect("write big desktop");

    let mut catalog = load_catalog_from_dirs(std::slice::from_ref(&cat_root));
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&desk_root));

    assert!(catalog.find_for_package("depth4-ok").is_some());
    assert!(catalog.find_for_package("depth5-skip").is_none());
    assert!(catalog.find_for_package("gz-yml-pkg").is_some());
    assert!(catalog.find_for_package("gz-yaml-pkg").is_some());
    assert!(catalog.find_for_package("dup-plain").is_some());
    assert!(catalog.find_for_package("dup-gz").is_none());
    assert!(catalog.find_for_package("bogus-txt-gz").is_none());
    assert!(catalog.find_desktop_icon("depth2-ok").is_some());
    assert!(catalog.find_desktop_icon("depth3-skip").is_none());
    assert!(catalog.find_desktop_icon("not-a-desktop.txt").is_none());
    assert!(catalog.find_desktop_icon("big-desktop").is_some());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "child helper for load_default_catalog_reads_mock_backend_env"]
fn load_default_catalog_child_helper() {
    if env::var_os("RPMX_CAT_DEFAULT_CHILD").is_none() {
        return;
    }
    let cat = load_default_catalog();
    assert!(cat.find_for_package("rpmx-default-cat-pkg").is_some());
    assert!(cat.find_desktop_icon("rpmx-default-cat").is_some());
    let dirs = default_icon_cache_dirs();
    let expected_user = env::var_os("RPMX_EXPECT_USER_ICON").expect("expect user icon dir");
    let expected_fp = env::var_os("RPMX_EXPECT_FP_ICON").expect("expect fp icon dir");
    assert!(dirs.contains(&PathBuf::from(expected_user)));
    assert!(dirs.contains(&PathBuf::from(expected_fp)));
}

#[test]
fn load_catalog_from_env_filters_and_load_default_catalog_child() {
    let dir = temp_dir("cat-env-filters");
    let mock = dir.join("mock");
    let xdg = dir.join("xdg");
    fs::create_dir_all(mock.join("appstream")).expect("mkdir mock app");
    fs::create_dir_all(mock.join("applications")).expect("mkdir mock desk");
    fs::create_dir_all(xdg.join("flatpak/appstream")).expect("mkdir xdg app");
    fs::create_dir_all(xdg.join("applications")).expect("mkdir xdg desk");

    fs::write(
        mock.join("appstream/def.xml"),
        "<components><component><id>org.example.DefCat</id><pkgname>rpmx-default-cat-pkg</pkgname></component></components>",
    )
    .expect("write mock def");
    fs::write(
        mock.join("applications/rpmx-default-cat.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=def-ico\n",
    )
    .expect("write mock desktop");
    fs::write(
        xdg.join("flatpak/appstream/xdg.xml"),
        "<components><component><id>org.example.XdgOnly</id><pkgname>xdg-unique-pkg-91</pkgname></component></components>",
    )
    .expect("write xdg xml");
    fs::write(
        xdg.join("applications/xdg-unique-91.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=xdg-ico\n",
    )
    .expect("write xdg desktop");

    let with_xdg = load_catalog_from_env(Some(mock.as_os_str()), xdg.to_str(), None);
    assert!(with_xdg.find_for_package("xdg-unique-pkg-91").is_some());
    assert!(with_xdg.find_desktop_icon("xdg-unique-91").is_some());

    let cache_icon_dir = dir.join("cache/rpmx/icons/64x64");
    let xdg_fp_dir = xdg.join("flatpak/appstream/128x128");
    fs::create_dir_all(&cache_icon_dir).expect("mkdir cache icon");
    fs::create_dir_all(&xdg_fp_dir).expect("mkdir xdg fp");

    let exe = env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "load_default_catalog_child_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("RPMX_CAT_DEFAULT_CHILD", "1")
        .env("MOCK_BACKEND", &mock)
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_DATA_HOME", &xdg)
        .env("RPMX_EXPECT_USER_ICON", &cache_icon_dir)
        .env("RPMX_EXPECT_FP_ICON", &xdg_fp_dir)
        .env_remove("HOME")
        .output()
        .expect("spawn default catalog child");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn catalog_desktop_rejects_missing_and_probes_theme_icons() {
    let dir = temp_dir("cat-desk-reject");
    let apps_dir = dir.join("apps");
    fs::create_dir_all(&apps_dir).expect("mkdir apps");
    let real_path_icon = dir.join("real-desk.png");
    fs::write(&real_path_icon, b"PNG").expect("write desk png");
    fs::write(
        apps_dir.join("missing-path.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=/nonexistent/rpmx-missing-icon-999.png\n",
    )
    .expect("write missing desktop");
    fs::write(
        apps_dir.join("corrupt-path.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nIcon={}\n",
            real_path_icon.display()
        ),
    )
    .expect("write corrupt desktop");
    fs::write(
        apps_dir.join("pixmap-miss.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=rpmx-no-such-pixmap-999\n",
    )
    .expect("write pixmap miss");

    let mut catalog = AppStreamCatalog::default();
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&apps_dir));
    for pkg in ["missing-path", "corrupt-path", "pixmap-miss"] {
        assert_eq!(
            resolve_package_icon_with(
                IconResolveQuery {
                    catalog: &catalog,
                    pkg_name: pkg,
                    icon_dirs: &[],
                    config: &RpmxConfig::default(),
                    force_offline: true,
                },
                |_| pkg != "corrupt-path",
                |_| None,
            ),
            IconResolution::FallbackIcon("package-x-generic".to_owned())
        );
    }
    assert_eq!(
        resolve_package_icon_with(
            IconResolveQuery {
                catalog: &AppStreamCatalog::default(),
                pkg_name: "ProbePkg.desktop",
                icon_dirs: &[],
                config: &RpmxConfig::default(),
                force_offline: true,
            },
            |_| false,
            |n| (n == "probepkg").then(|| n.to_owned()),
        ),
        IconResolution::ThemeIcon("probepkg".to_owned())
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn catalog_flathub_batch_and_failing_curl_handle_status() {
    let dir = temp_dir("cat-fh-curl");
    let cache = dir.join("cache");
    fs::create_dir_all(&cache).expect("mkdir cache");
    let valid_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let u1 = "https://example.invalid/job-1.png";
    let u2 = "https://example.invalid/job-2.png";
    fs::write(cache.join(cached_icon_filename(u1)), valid_png).expect("write job-1");
    fs::write(cache.join(cached_icon_filename(u2)), valid_png).expect("write job-2");
    fs::write(cache.join("flathub-org.example.cachedjob.png"), valid_png).expect("write fh");

    let (tx, rx) = std::sync::mpsc::channel();
    spawn_remote_and_flathub_icon_downloads(
        vec![
            u1.to_owned(),
            u2.to_owned(),
            "http://insecure.invalid/skip.png".to_owned(),
        ],
        vec!["org.example.CachedJob".to_owned()],
        cache.clone(),
        2,
        move |count| {
            let _ = tx.send(count);
        },
    );
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("batch worker"),
        3
    );

    let fail_curl = dir.join("fail-json-curl.sh");
    fs::write(
        &fail_curl,
        "#!/bin/sh\nprintf '%s' '{\"icon\":\"https://dl.flathub.org/media/fail.svg\"}'\nexit 22\n",
    )
    .expect("write fail curl");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fail_curl, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    assert_eq!(
        fetch_flathub_appstream_icon_with_program(
            fail_curl.to_str().expect("utf8 path"),
            "https://flathub.org/api/v2/appstream",
            "org.example.FailStatus",
            &cache,
        ),
        None
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn systemd_resolve_timer_target_covers_all_error_and_success_branches() {
    let fp_probe = || TimerProbe {
        flatpak_host: Some(FlatpakHostProbe {
            host_flatpak_bin: Some(PathBuf::from("/usr/bin/flatpak")),
            host_xdg_config_home: Some(PathBuf::from("/home/u/.config")),
            host_systemd_available: true,
        }),
        current_exe: None,
        current_exe_is_executable: false,
        rpm_binary_valid: false,
        user_xdg_config_home: None,
        local_systemd_available: false,
    };
    let nat_probe = || TimerProbe {
        flatpak_host: None,
        current_exe: Some(PathBuf::from("/tmp/target/debug/rpmx-gui")),
        current_exe_is_executable: true,
        rpm_binary_valid: true,
        user_xdg_config_home: Some(PathBuf::from("/tmp/cfg")),
        local_systemd_available: true,
    };

    let mut p = fp_probe();
    p.flatpak_host.as_mut().unwrap().host_flatpak_bin = None;
    assert!(
        resolve_timer_target_with(p)
            .unwrap_err()
            .contains("flatpak")
    );

    let mut p = fp_probe();
    p.flatpak_host.as_mut().unwrap().host_systemd_available = false;
    assert!(
        resolve_timer_target_with(p)
            .unwrap_err()
            .contains("systemd --user")
    );

    let mut p = fp_probe();
    p.flatpak_host.as_mut().unwrap().host_xdg_config_home = None;
    assert!(
        resolve_timer_target_with(p)
            .unwrap_err()
            .contains("XDG config")
    );

    let mut n = nat_probe();
    n.local_systemd_available = false;
    assert!(resolve_timer_target_with(n).is_err());

    let mut n = nat_probe();
    n.user_xdg_config_home = None;
    assert!(resolve_timer_target_with(n).is_err());

    assert!(matches!(
        resolve_timer_target_with(nat_probe()),
        Ok(TimerTarget::Native { .. })
    ));
    let _ = detect_timer_probe();
    let _ = query_timer_status();
}

#[cfg(unix)]
#[test]
#[ignore = "child helper for systemd_fake_path_covers_notification_and_systemctl"]
fn systemd_fake_path_child_helper() {
    if env::var_os("RPMX_SD_FAKE_PATH_CHILD").is_none() {
        return;
    }
    send_headless_update_notification(0);
    send_headless_update_notification(4);

    let ctl_ok = run_systemctl_user(&[
        "--user".to_owned(),
        "is-enabled".to_owned(),
        "rpmx-update-check.timer".to_owned(),
    ])
    .expect("mock systemctl ok");
    assert_eq!(
        ctl_ok,
        "mock-systemctl:--user is-enabled rpmx-update-check.timer\n"
    );
    let ctl_err = run_systemctl_user(&["--user".to_owned(), "fail-now".to_owned()])
        .expect_err("mock systemctl err");
    assert!(ctl_err.contains("mock-ctl-err"));
    let mock_bin = env::var_os("RPMX_SD_MOCK_BIN").expect("mock rpmx bin");
    assert!(detect_timer_probe().local_systemd_available);
    let probed = detect_timer_probe_with_bin(Path::new(&mock_bin));
    assert!(probed.local_systemd_available && probed.rpm_binary_valid);
    assert!(!detect_timer_probe_with_bin(Path::new("/nonexistent/rpmx-gui")).rpm_binary_valid);
    let ok_host = TimerTarget::FlatpakHost {
        exec_start: "flatpak run org.rpmx.Yapa --check-updates".to_owned(),
        host_unit_dir: PathBuf::from("/ok-units"),
    };
    assert_eq!(query_timer_status_for(&ok_host), TimerStatus::Enabled);
    let miss_host = TimerTarget::FlatpakHost {
        exec_start: "flatpak run org.rpmx.Yapa --check-updates".to_owned(),
        host_unit_dir: PathBuf::from("/miss-units"),
    };
    assert_eq!(
        query_timer_status_for(&miss_host),
        TimerStatus::NotInstalled
    );
}

#[cfg(unix)]
#[test]
fn systemd_fake_path_covers_notification_and_systemctl() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("sd-path");
    let write_mock = |name: &str, body: &str| {
        let p = dir.join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).expect("write mock script");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod mock script");
    };
    write_mock("gdbus", "printf '%s\\n' \"$*\" >> \"${0%/*}/gdbus.log\"");
    write_mock(
        "systemctl",
        "case \"$*\" in *fail-now*) printf 'mock-ctl-err\\n' >&2; exit 3;; esac\nprintf 'mock-systemctl:%s\\n' \"$*\"",
    );
    write_mock("rpm", "exit 0");
    write_mock("mock-rpmx-gui", "exit 0");
    write_mock(
        "flatpak-spawn",
        "case \"$*\" in *miss-units*) exit 4;; *is-enabled*) printf 'enabled\\n';; esac",
    );

    let exe = env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "systemd_fake_path_child_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("RPMX_SD_FAKE_PATH_CHILD", "1")
        .env("RPMX_SD_MOCK_BIN", dir.join("mock-rpmx-gui"))
        .env("PATH", &dir)
        .output()
        .expect("spawn child test");
    let gdbus_log = fs::read_to_string(dir.join("gdbus.log")).unwrap_or_default();
    let _ = fs::remove_dir_all(&dir);

    assert!(
        out.status.success(),
        "child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(gdbus_log.lines().count(), 1);
    assert!(gdbus_log.contains("org.freedesktop.Notifications.Notify"));
    assert!(gdbus_log.contains("4 software update(s) ready in YAPA."));
}

#[test]
fn normalize_scope_label_handles_known_custom_and_empty_scopes() {
    assert_eq!(normalize_scope_label(None), None);
    assert_eq!(normalize_scope_label(Some("")), None);
    assert_eq!(normalize_scope_label(Some("   \t\n ")), None);

    assert_eq!(
        normalize_scope_label(Some("user")),
        Some(Cow::Borrowed("User"))
    );
    assert_eq!(
        normalize_scope_label(Some(" USER ")),
        Some(Cow::Borrowed("User"))
    );
    assert_eq!(
        normalize_scope_label(Some("System")),
        Some(Cow::Borrowed("System"))
    );
    assert_eq!(
        normalize_scope_label(Some("EXTERNAL")),
        Some(Cow::Borrowed("External"))
    );
    assert_eq!(
        normalize_scope_label(Some("base")),
        Some(Cow::Borrowed("Base Image"))
    );
    assert_eq!(
        normalize_scope_label(Some("Base-Image")),
        Some(Cow::Borrowed("Base Image"))
    );
    assert_eq!(
        normalize_scope_label(Some("layered")),
        Some(Cow::Borrowed("Layered"))
    );

    assert_eq!(
        normalize_scope_label(Some("  customRepo  ")),
        Some(Cow::Owned("CustomRepo".to_owned()))
    );
    assert_eq!(
        normalize_scope_label(Some("sandbox")),
        Some(Cow::Owned("Sandbox".to_owned()))
    );
}

#[test]
fn format_package_source_subtext_combines_provider_and_normalized_scope() {
    assert_eq!(format_package_source_subtext("native", None), "Native");
    assert_eq!(
        format_package_source_subtext("native", Some("   ")),
        "Native"
    );
    assert_eq!(
        format_package_source_subtext("flatpak", Some("user")),
        "Flatpak · User"
    );
    assert_eq!(
        format_package_source_subtext("flatpak", Some("SYSTEM")),
        "Flatpak · System"
    );
    assert_eq!(
        format_package_source_subtext("appimage", Some("external")),
        "AppImage · External"
    );
    assert_eq!(
        format_package_source_subtext("rpm-ostree", Some("base-image")),
        "Native · Base Image"
    );
    assert_eq!(
        format_package_source_subtext("rpm-ostree", Some("layered")),
        "Native · Layered"
    );
    assert_eq!(format_package_source_subtext("unknown", None), "Source");
    assert_eq!(
        format_package_source_subtext("tarball", Some(" local ")),
        "Tarball · Local"
    );
}

#[test]
fn format_package_row_subtitle_desktop_and_compact_omit_empty_and_never_fabricate() {
    // Desktop: only non-empty version + description, never provider/scope or fabricated placeholders.
    assert_eq!(
        format_package_row_subtitle(
            Some(" 14.1.0 "),
            "flatpak",
            Some("user"),
            Some("  Fast search tool  "),
            false,
        ),
        "14.1.0 · Fast search tool"
    );
    assert_eq!(
        format_package_row_subtitle(None, "flatpak", Some("user"), Some("Fast search"), false),
        "Fast search"
    );
    assert_eq!(
        format_package_row_subtitle(Some("  "), "flatpak", Some("user"), Some("Fast"), false),
        "Fast"
    );
    assert_eq!(
        format_package_row_subtitle(Some("1.0"), "native", Some("system"), None, false),
        "1.0"
    );
    assert_eq!(
        format_package_row_subtitle(Some("1.0"), "native", Some("system"), Some("   "), false),
        "1.0"
    );
    assert_eq!(
        format_package_row_subtitle(None, "native", Some("user"), None, false),
        ""
    );

    // Compact: version + provider + scope + description joined with middle dot, omitting empties.
    assert_eq!(
        format_package_row_subtitle(
            Some("14.1.0"),
            "flatpak",
            Some("user"),
            Some("Fast search tool"),
            true,
        ),
        "14.1.0 · Flatpak · User · Fast search tool"
    );
    assert_eq!(
        format_package_row_subtitle(None, "native", Some("   "), Some("Fast search"), true),
        "Native · Fast search"
    );
    assert_eq!(
        format_package_row_subtitle(None, "unknown", None, None, true),
        "Source"
    );
    assert_eq!(
        format_package_row_subtitle(Some("2.0"), "tarball", Some(" local "), None, true),
        "2.0 · Tarball · Local"
    );

    for compact in [false, true] {
        let out = format_package_row_subtitle(None, "native", None, None, compact);
        assert!(
            !out.contains("latest"),
            "must never fabricate latest: {out}"
        );
        assert!(
            !out.contains("No summary available"),
            "must never fabricate summary: {out}"
        );
    }
}

#[test]
fn gui_model_package_row_compact_tracks_width_and_layout_breakpoints() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert!(!model.is_package_row_compact());
    assert_eq!(model.layout(), LayoutMode::Desktop);

    // 599px sets both LayoutMode::Compact and package_row_compact = true.
    model.set_width(599);
    assert_eq!(model.layout(), LayoutMode::Compact);
    assert!(model.is_package_row_compact());
    model.set_layout_collapsed(false);
    assert_eq!(model.layout(), LayoutMode::Desktop);
    assert!(model.is_package_row_compact());

    // 600px clears package_row_compact (< 600 is false), while < 720 keeps LayoutMode::Compact.
    model.set_width(600);
    assert_eq!(model.layout(), LayoutMode::Compact);
    assert!(model.is_package_row_compact());
    model.set_layout_collapsed(false);
    assert_eq!(model.layout(), LayoutMode::Desktop);
    assert!(!model.is_package_row_compact());

    // 720px is LayoutMode::Desktop and package_row_compact = false.
    model.set_width(720);
    assert_eq!(model.layout(), LayoutMode::Desktop);
    assert!(!model.is_package_row_compact());

    // Independent breakpoint override and sidebar collapse interaction.
    model.set_package_row_compact(true);
    assert!(model.is_package_row_compact());
    model.set_package_row_compact(false);
    assert!(!model.is_package_row_compact());
    model.set_layout_collapsed(true);
    assert!(model.is_package_row_compact());
    model.set_layout_collapsed(false);
    assert!(!model.is_package_row_compact());
}

fn make_pkg(
    name: &str,
    source: &str,
    scope: Option<&str>,
    summary: Option<&str>,
) -> PackageSummary {
    PackageSummary {
        name: name.to_owned(),
        version: Some("1.0".to_owned()),
        source: source.to_owned(),
        installed: true,
        summary: summary.map(str::to_owned),
        verified: None,
        scope: scope.map(str::to_owned),
    }
}

#[test]
fn installed_meta_parses_and_fallback_preserves_native_packages_before_meta_arrives() {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let tid = TaskId(701);
    model.set_active_installed_task(Some(tid));
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(make_pkg("curl", "native", None, Some("HTTP tool")))
                .expect("curl"),
        },
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(make_pkg("kernel-core", "native", Some("base"), None))
                .expect("base"),
        },
    ]);
    assert!(model.installed_meta().is_none());
    let before_meta: Vec<&str> = model
        .installed_items()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(before_meta, vec!["curl"]);

    model.ingest_events(&[SchedulerEvent::Item {
        task_id: tid,
        kind: "installed-meta".to_owned(),
        data: serde_json::json!({
            "user_installed_known": true,
            "user_installed_native": ["ripgrep"],
            "protected_native": ["systemd", "rpm"],
            "external_appimages": [{
                "id": "kdenlive",
                "binary_path": "/home/user/Downloads/Kdenlive.AppImage",
                "desktop_paths": ["/home/user/.local/share/applications/kdenlive.desktop"]
            }],
            "ostree_overrides": {
                "layered_packages": ["htop"],
                "base_removals": ["toolbox"],
                "base_local_replacements": ["mesa-dri-drivers"],
                "base_remote_replacements": [],
                "staged_pending": true,
                "staged_summary": "Deployment staged for next boot",
                "rollback_available": true
            }
        }),
    }]);
    let meta = model.installed_meta().expect("installed-meta ingested");
    assert!(meta.user_installed_known);
    assert!(meta.is_user_installed("ripgrep"));
    assert!(meta.is_protected_native("systemd"));
    assert!(!meta.is_user_installed("curl"));
    assert!(model.is_rpm_ostree_host());
    assert_eq!(
        model.ostree_overrides().map(|o| o.staged_pending),
        Some(true)
    );
    assert_eq!(
        model.external_appimage_for(&make_pkg("kdenlive#2", "appimage", Some("external"), None)),
        Some(&ExternalAppImageMeta {
            id: "kdenlive".to_owned(),
            binary_path: "/home/user/Downloads/Kdenlive.AppImage".to_owned(),
            desktop_paths: vec!["/home/user/.local/share/applications/kdenlive.desktop".to_owned()],
        })
    );
    assert_eq!(
        model.external_appimage_for(&make_pkg(
            "OtherName",
            "appimage",
            Some("external"),
            Some("External AppImage (/home/user/Downloads/Kdenlive.AppImage)")
        )),
        Some(&ExternalAppImageMeta {
            id: "kdenlive".to_owned(),
            binary_path: "/home/user/Downloads/Kdenlive.AppImage".to_owned(),
            desktop_paths: vec!["/home/user/.local/share/applications/kdenlive.desktop".to_owned()],
        })
    );
}

fn seed_part1_chip_and_batch_model() -> GuiModel {
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(parse_appstream_xml(
        r#"<components version="0.8"><component type="desktop-application">
            <id>org.mozilla.firefox</id><name>Firefox</name><pkgname>firefox</pkgname>
        </component></components>"#,
    ));
    model.set_catalog(catalog);

    let tid = TaskId(702);
    model.set_active_installed_task(Some(tid));
    let pkgs = [
        make_pkg("firefox", "native", None, Some("Web Browser")),
        make_pkg("libfoo", "native", None, Some("Auto dep library")),
        make_pkg("bash", "native", None, Some("Bourne shell")),
        make_pkg("toolbox", "native", Some("base"), Some("Base tool")),
        make_pkg(
            "org.gnome.Calculator",
            "flatpak",
            Some("user"),
            Some("Calc"),
        ),
        make_pkg(
            "Obsidian",
            "appimage",
            Some("external"),
            Some("External AppImage: /home/u/Obsidian.AppImage"),
        ),
        make_pkg("bat", "tarball", Some("user"), Some("Cat clone")),
    ];
    let mut events: Vec<SchedulerEvent> = pkgs
        .into_iter()
        .map(|p| SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(p).expect("pkg"),
        })
        .collect();
    events.push(SchedulerEvent::Item {
        task_id: tid,
        kind: "installed-meta".to_owned(),
        data: serde_json::json!({
            "user_installed_known": true,
            "user_installed_native": ["firefox"],
            "protected_native": ["rpm"],
            "external_appimages": [{
                "id": "Obsidian",
                "binary_path": "/home/u/Obsidian.AppImage",
                "desktop_paths": []
            }],
            "ostree_overrides": OstreeOverridesSummary::default()
        }),
    });
    events.push(SchedulerEvent::Finished {
        task_id: tid,
        state: TaskState::Succeeded,
        staged: false,
        reboot_required: false,
        exit_code: 0,
        summary: None,
    });
    model.ingest_events(&events);
    model
}

#[test]
fn installed_filter_chips_filter_expected_package_sets() {
    let mut model = seed_part1_chip_and_batch_model();

    assert_eq!(model.installed_chip(), InstalledFilterChip::UserInstalled);
    let user_names: Vec<&str> = model
        .installed_items()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        user_names,
        vec!["bat", "firefox", "Obsidian", "org.gnome.Calculator"]
    );

    model.set_installed_chip(InstalledFilterChip::Apps);
    let app_names: Vec<&str> = model
        .installed_items()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(
        app_names,
        vec!["bat", "firefox", "Obsidian", "org.gnome.Calculator"]
    );

    model.set_installed_chip(InstalledFilterChip::All);
    assert_eq!(model.installed_items().len(), 7);
}

#[test]
fn installed_row_classification_and_batch_selection_work_end_to_end() {
    let mut model = seed_part1_chip_and_batch_model();
    let meta = model.installed_meta();
    assert_eq!(
        classify_installed_row(
            &make_pkg("Obsidian", "appimage", Some("external"), None),
            meta
        ),
        InstalledRowRole::ExternalAppImage
    );
    assert_eq!(
        classify_installed_row(&make_pkg("toolbox", "native", Some("base"), None), meta),
        InstalledRowRole::BaseImage
    );
    assert_eq!(
        classify_installed_row(&make_pkg("bash", "native", None, None), meta),
        InstalledRowRole::ProtectedSystem
    );
    for ineligible in [
        make_pkg("bash", "native", None, None),
        make_pkg("Obsidian", "appimage", Some("external"), None),
        make_pkg("toolbox", "native", Some("base"), None),
    ] {
        assert!(!is_batch_selectable(&ineligible, meta));
    }

    assert!(!model.is_installed_select_mode());
    model.set_installed_select_mode(true);
    assert!(model.is_installed_select_mode());
    let ff = make_pkg("firefox", "native", None, Some("Browser"));
    let calc = make_pkg(
        "org.gnome.Calculator",
        "flatpak",
        Some("user"),
        Some("Calc"),
    );
    let bash = make_pkg("bash", "native", None, Some("Bourne shell"));
    model.set_installed_pkg_selected(&BatchSelectionTarget::from_package(&bash), true);
    assert_eq!(model.selected_installed_count(), 0);
    assert!(!model.is_installed_pkg_selected(&bash));
    model.set_installed_pkg_selected(&BatchSelectionTarget::from_package(&ff), true);
    model.set_installed_pkg_selected(&BatchSelectionTarget::from_package(&calc), true);
    assert!(model.is_installed_pkg_selected(&ff));
    let selected: Vec<String> = model
        .selected_installed_targets()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(selected, vec!["firefox", "org.gnome.Calculator"]);

    // Mid-stream reload must keep prior selections until Finished triggers pruning.
    let reload = TaskId(90);
    model.set_active_installed_task(Some(reload));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: reload,
        kind: "package".to_owned(),
        data: serde_json::to_value(&ff).expect("ff item"),
    }]);
    assert_eq!(model.selected_installed_count(), 2);
    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: reload,
        state: TaskState::Succeeded,
        staged: false,
        reboot_required: false,
        exit_code: 0,
        summary: None,
    }]);
    let pruned: Vec<String> = model
        .selected_installed_targets()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(pruned, vec!["firefox"]);
    model.clear_installed_selection();
    assert_eq!(model.selected_installed_count(), 0);

    model.set_installed_select_mode(true);
    model.set_installed_pkg_selected(&BatchSelectionTarget::from_package(&ff), true);
    assert_eq!(model.selected_installed_count(), 1);
    model.set_installed_select_mode(false);
    assert!(!model.is_installed_select_mode());
    assert_eq!(model.selected_installed_count(), 0);
}

#[test]
fn confirmation_draft_lifecycle_actions_preserve_delete_data_rules() {
    let cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::User,
        tarball_scope_setting: ScopeSetting::User,
        ..Default::default()
    };
    let base_plan = |action: &str, source: &str| ConfirmPlan {
        action: action.to_owned(),
        source: source.to_owned(),
        summary: format!("{action} preview"),
        changes: vec![PlannedChange {
            action: action.to_owned(),
            name: "demo".to_owned(),
            version: None,
            source: source.to_owned(),
        }],
        requires_elevation: false,
        reboot_required: false,
    };

    let adopt = ConfirmationDraft::from_plan(TaskId(1), base_plan("adopt", "appimage"), None, &cfg);
    assert!(!adopt.supports_delete_data());

    let appimage_rm =
        ConfirmationDraft::from_plan(TaskId(2), base_plan("remove", "appimage"), None, &cfg);
    assert!(appimage_rm.supports_delete_data());
    assert!(appimage_rm.can_delete_data());

    let fp_single =
        ConfirmationDraft::from_plan(TaskId(30), base_plan("remove", "flatpak"), None, &cfg);
    assert!(fp_single.supports_delete_data());
    let mut fp_batch_plan = base_plan("remove", "flatpak");
    fp_batch_plan.changes.push(PlannedChange {
        action: "remove".to_owned(),
        name: "demo2".to_owned(),
        version: None,
        source: "flatpak".to_owned(),
    });
    let fp_batch = ConfirmationDraft::from_plan(TaskId(31), fp_batch_plan, None, &cfg);
    assert!(!fp_batch.supports_delete_data());

    let cleanup =
        ConfirmationDraft::from_plan(TaskId(3), base_plan("cleanup", "native"), None, &cfg);
    assert!(!cleanup.supports_delete_data());

    let ovr = ConfirmationDraft::from_plan(
        TaskId(4),
        base_plan("ostree-override-remove", "native"),
        None,
        &cfg,
    );
    assert!(!ovr.supports_delete_data());
}

#[test]
fn set_catalog_mixed_badge_and_ostree_host_detection() {
    assert_eq!(
        rpmx_gui::model::source_badge_label("mixed"),
        "Multiple Sources"
    );

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    assert!(!model.is_rpm_ostree_host());

    let tid = TaskId(77);
    model.set_active_installed_task(Some(tid));
    model.set_installed_chip(InstalledFilterChip::Apps);
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "libfoo".to_owned(),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: Some("Demo app".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("pkg"),
        },
        SchedulerEvent::Finished {
            task_id: tid,
            state: TaskState::Succeeded,
            staged: false,
            reboot_required: false,
            exit_code: 0,
            summary: None,
        },
    ]);
    assert_eq!(model.installed_items(), []);

    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(vec![AppStreamComponent {
        id: "org.example.LibFoo".to_owned(),
        pkgname: Some("libfoo".to_owned()),
        name: "LibFoo".to_owned(),
        summary: Some("Demo app".to_owned()),
        ..Default::default()
    }]);
    model.set_catalog(catalog);
    assert_eq!(model.installed_items().len(), 1);
    assert_eq!(model.installed_items()[0].name, "libfoo");

    assert!(!make_reboot_test_model(false).is_rpm_ostree_host());
    assert!(make_reboot_test_model(true).is_rpm_ostree_host());
}

#[test]
fn installed_state_meta_labels_widget_keys_and_clean_locks() {
    let meta = rpmx_gui::model::InstalledMeta::from_json_value(&serde_json::json!({
        "user_installed_known": true,
        "user_installed_native": ["firefox"],
        "protected_native": ["rpm"],
        "external_appimages": [
            {"id": "no-bin", "binary_path": " "},
            {"id": " ", "binary_path": "/a"},
            {"id": "ok", "binary_path": "/b"}
        ]
    }))
    .expect("meta");
    assert_eq!(meta.external_appimages.len(), 1);
    assert_eq!(meta.external_appimages[0].id, "ok");
    assert!(meta.is_user_installed("Firefox-128.0-1.fc41.x86_64"));
    assert!(meta.is_protected_native("rpm-4.19.1-1.fc41.x86_64"));

    assert_eq!(InstalledFilterChip::UserInstalled.label(), "User-Installed");
    assert_eq!(InstalledFilterChip::Apps.label(), "Apps");
    assert_eq!(InstalledFilterChip::All.label(), "All Packages");
    assert_eq!(
        InstalledFilterChip::UserInstalled.widget_name(),
        "installed-chip-user"
    );
    assert_eq!(
        InstalledFilterChip::Apps.widget_name(),
        "installed-chip-apps"
    );
    assert_eq!(InstalledFilterChip::All.widget_name(), "installed-chip-all");

    let fp_target =
        BatchSelectionTarget::from_package(&make_pkg("app", "flatpak", Some("user"), None));
    let cli_target = BatchSelectionTarget::from_package(&make_pkg("cli", "native", None, None));
    assert_eq!(fp_target.widget_key(), "flatpak::app::user");
    assert_eq!(cli_target.widget_key(), "native::cli::default");

    assert_eq!(
        rpmx_gui::model::clean_unused_locks(ScopeSetting::System),
        vec![ResourceLock::NativeSystem]
    );
    assert_eq!(
        rpmx_gui::model::clean_unused_locks(ScopeSetting::User),
        vec![ResourceLock::NativeSystem, ResourceLock::FlatpakUser]
    );
    assert_eq!(
        rpmx_gui::model::clean_unused_locks(ScopeSetting::Ask),
        vec![ResourceLock::NativeSystem, ResourceLock::FlatpakUser]
    );
}

#[test]
fn installed_apps_chip_respects_nodisplay_and_summary_text_filter() {
    let dir = env::temp_dir().join(format!("rpmx-nodisplay-filter-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(
        dir.join("visapp.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=vis\nNoDisplay=false\n",
    )
    .expect("write visapp");
    fs::write(
        dir.join("hidapp.desktop"),
        "[Desktop Entry]\nType=Application\nIcon=hid\nNoDisplay=true\n",
    )
    .expect("write hidapp");

    let mut catalog = AppStreamCatalog::default();
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&dir));

    let mut model = seed_part1_chip_and_batch_model();
    let tid = TaskId(92);
    model.set_active_installed_task(Some(tid));
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(make_pkg("visapp", "native", None, Some("Visible")))
                .expect("vis"),
        },
        SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(make_pkg("hidapp", "native", None, Some("Hidden")))
                .expect("hid"),
        },
        SchedulerEvent::Finished {
            task_id: tid,
            state: TaskState::Succeeded,
            staged: false,
            reboot_required: false,
            exit_code: 0,
            summary: None,
        },
    ]);
    model.set_catalog(catalog);
    model.set_installed_chip(InstalledFilterChip::Apps);
    let app_names: Vec<&str> = model
        .installed_items()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert!(app_names.contains(&"visapp"));
    assert!(!app_names.contains(&"hidapp"));

    model.set_installed_chip(InstalledFilterChip::All);
    model.set_installed_filter("visible");
    assert_eq!(model.installed_items().len(), 1);
    assert_eq!(model.installed_items()[0].name, "visapp");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn batch_remove_plan_args_preserve_exact_source_and_scope() {
    let mixed_same_name = vec![
        BatchSelectionTarget {
            source: "cargo-binstall".to_owned(),
            name: "ripgrep".to_owned(),
            scope: None,
        },
        BatchSelectionTarget {
            source: "native".to_owned(),
            name: "ripgrep".to_owned(),
            scope: None,
        },
    ];
    assert_eq!(
        rpmx_gui::model::build_batch_remove_plan_args(&mixed_same_name),
        vec![
            "remove",
            "--target-spec",
            "cargo-binstall=ripgrep",
            "--target-spec",
            "native=ripgrep",
        ]
    );

    let mixed_scope_flatpak = vec![
        BatchSelectionTarget {
            source: "flatpak".to_owned(),
            name: "org.example.UserApp".to_owned(),
            scope: Some("user".to_owned()),
        },
        BatchSelectionTarget {
            source: "flatpak".to_owned(),
            name: "org.example.SysApp".to_owned(),
            scope: Some("system".to_owned()),
        },
        BatchSelectionTarget {
            source: "tarball".to_owned(),
            name: "demo".to_owned(),
            scope: Some("custom".to_owned()),
        },
    ];
    assert_eq!(
        rpmx_gui::model::build_batch_remove_plan_args(&mixed_scope_flatpak),
        vec![
            "remove",
            "--target-spec",
            "flatpak:user=org.example.UserApp",
            "--target-spec",
            "flatpak:system=org.example.SysApp",
            "--target-spec",
            "tarball=demo",
        ]
    );
}

fn sample_cleanup_plan(source: &str) -> ConfirmPlan {
    ConfirmPlan {
        action: "cleanup".to_owned(),
        source: source.to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Clean Unused".to_owned(),
        changes: vec![PlannedChange {
            action: "remove".to_owned(),
            name: "liborphan".to_owned(),
            version: None,
            source: "native".to_owned(),
        }],
    }
}

#[test]
fn confirmation_draft_cleanup_ask_scope_for_mixed_and_native() {
    let ask_with_fp = RpmxConfig {
        enabled: vec!["native".to_owned(), "flatpak".to_owned()],
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let ask_no_fp = RpmxConfig {
        enabled: vec!["native".to_owned()],
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };

    for src in ["mixed", "native"] {
        let mut draft =
            ConfirmationDraft::from_plan(TaskId(50), sample_cleanup_plan(src), None, &ask_with_fp);
        assert!(draft.allow_scope_choice);
        assert_eq!(draft.selected_scope, Some(ScopeChoice::User));
        assert!(draft.header_subtitle().contains("Administrator (Polkit)"));
        let ov_user = draft.validate_before_confirm().expect("valid user");
        assert_eq!(ov_user.scope, Some(ScopeChoice::User));
        assert_eq!(ov_user.requires_elevation, Some(true));
        assert_eq!(
            ov_user.locks,
            Some(vec![ResourceLock::NativeSystem, ResourceLock::FlatpakUser])
        );

        draft.set_selected_scope(Some(ScopeChoice::System));
        let ov_sys = draft.validate_before_confirm().expect("valid sys");
        assert_eq!(ov_sys.scope, Some(ScopeChoice::System));
        assert_eq!(ov_sys.requires_elevation, Some(true));
        assert_eq!(ov_sys.locks, Some(vec![ResourceLock::NativeSystem]));

        let disabled_draft =
            ConfirmationDraft::from_plan(TaskId(51), sample_cleanup_plan(src), None, &ask_no_fp);
        assert!(!disabled_draft.allow_scope_choice);
        assert_eq!(disabled_draft.selected_scope, None);
    }
}

#[test]
fn scheduler_cleanup_injects_flatpak_scope_without_global_user() {
    let ask_with_fp = RpmxConfig {
        enabled: vec!["native".to_owned(), "flatpak".to_owned()],
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let seen = Arc::new(Mutex::new(Vec::<CommandInvocation>::new()));
    let exec = Arc::new(CaptureCleanupExec(Arc::clone(&seen)));
    let sched = ExecutionScheduler::new(exec, SchedulerConfig::default());
    let rx = sched.subscribe();
    let tid = sched.submit(TaskRequest::two_phase(
        "Clean unused".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "cleanup".to_owned(),
            ],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "--yes".to_owned(),
                "cleanup".to_owned(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::NativeSystem, ResourceLock::FlatpakUser],
        false,
    ));
    let mut ready = false;
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(3)) {
        if matches!(ev, SchedulerEvent::PlanReady { task_id, .. } if task_id == tid) {
            ready = true;
            break;
        }
    }
    assert!(ready, "cleanup plan must reach PlanReady");
    let draft = ConfirmationDraft::from_plan(
        TaskId(tid.0),
        sample_cleanup_plan("mixed"),
        None,
        &ask_with_fp,
    );
    let overrides = draft.validate_before_confirm().expect("overrides");
    sched
        .confirm_with_options(tid, &overrides, false)
        .expect("confirm cleanup");
    let mut finished = false;
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(3)) {
        if matches!(ev, SchedulerEvent::Finished { task_id, .. } if task_id == tid) {
            finished = true;
            break;
        }
    }
    assert!(finished, "cleanup apply must finish");
    let calls = seen.lock().expect("calls");
    let apply_call = calls.last().expect("apply invocation");
    assert!(!apply_call.args.iter().any(|a| a == "--user"));
    assert!(
        apply_call
            .args
            .windows(2)
            .any(|w| w[0] == "--flatpak-scope" && w[1] == "user"),
        "expected --flatpak-scope user in {:?}",
        apply_call.args
    );
}

#[test]
fn confirmation_draft_scope_and_elevation_edge_cases() {
    let user_fp_cfg = RpmxConfig {
        enabled: vec!["native".to_owned(), "flatpak".to_owned()],
        flatpak_scope_setting: ScopeSetting::User,
        flatpak_scope: FlatpakScope::User,
        ..Default::default()
    };
    let cleanup_no_ask =
        ConfirmationDraft::from_plan(TaskId(60), sample_cleanup_plan("mixed"), None, &user_fp_cfg);
    assert!(!cleanup_no_ask.allow_scope_choice);

    let fp_elev = ConfirmPlan {
        action: "remove".to_owned(),
        source: "flatpak".to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Rm".to_owned(),
        changes: Vec::new(),
    };
    let fp_draft_elev =
        ConfirmationDraft::from_plan(TaskId(61), fp_elev.clone(), None, &user_fp_cfg);
    assert_eq!(fp_draft_elev.configured_scope, ScopeSetting::System);

    let fp_user = ConfirmPlan {
        requires_elevation: false,
        ..fp_elev.clone()
    };
    let fp_draft_user = ConfirmationDraft::from_plan(TaskId(62), fp_user, None, &user_fp_cfg);
    assert_eq!(fp_draft_user.configured_scope, ScopeSetting::User);

    let ask_fp_cfg = RpmxConfig {
        enabled: vec!["native".to_owned(), "flatpak".to_owned()],
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let mut rm_fp_ask = ConfirmationDraft::from_plan(TaskId(63), fp_elev, None, &ask_fp_cfg);
    rm_fp_ask.set_selected_scope(Some(ScopeChoice::User));
    assert!(
        !rm_fp_ask
            .header_subtitle()
            .contains("Administrator (Polkit)")
    );
    assert_eq!(
        rm_fp_ask
            .validate_before_confirm()
            .unwrap()
            .requires_elevation,
        Some(false)
    );

    let mut clean_user_only = sample_cleanup_plan("flatpak");
    clean_user_only.requires_elevation = false;
    let mut clean_draft =
        ConfirmationDraft::from_plan(TaskId(64), clean_user_only, None, &ask_fp_cfg);
    assert!(
        !clean_draft
            .header_subtitle()
            .contains("Administrator (Polkit)")
    );
    assert_eq!(
        clean_draft
            .validate_before_confirm()
            .unwrap()
            .requires_elevation,
        Some(false)
    );
    clean_draft.set_selected_scope(Some(ScopeChoice::System));
    assert!(
        clean_draft
            .header_subtitle()
            .contains("Administrator (Polkit)")
    );
    assert_eq!(
        clean_draft
            .validate_before_confirm()
            .unwrap()
            .requires_elevation,
        Some(true)
    );
}

#[test]
fn confirmation_draft_tarball_non_ask_and_native_configured_scope() {
    let tb_user_cfg = RpmxConfig {
        tarball_scope_setting: ScopeSetting::User,
        ..Default::default()
    };
    let tb_plan = ConfirmPlan {
        action: "remove".to_owned(),
        source: "tarball".to_owned(),
        requires_elevation: false,
        reboot_required: false,
        summary: "Rm tb".to_owned(),
        changes: Vec::new(),
    };
    assert!(
        !ConfirmationDraft::from_plan(TaskId(65), tb_plan, None, &tb_user_cfg).allow_scope_choice
    );

    let native_elev = ConfirmPlan {
        action: "remove".to_owned(),
        source: "native".to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Rm nat".to_owned(),
        changes: Vec::new(),
    };
    assert_eq!(
        ConfirmationDraft::from_plan(TaskId(66), native_elev.clone(), None, &tb_user_cfg)
            .configured_scope,
        ScopeSetting::System
    );
    let native_no_elev = ConfirmPlan {
        requires_elevation: false,
        ..native_elev
    };
    assert_eq!(
        ConfirmationDraft::from_plan(TaskId(67), native_no_elev, None, &tb_user_cfg)
            .configured_scope,
        ScopeSetting::User
    );
}

#[test]
fn explicit_scope_batch_suppresses_confirmation_scope_override_under_flatpak_ask() {
    let cfg = RpmxConfig {
        enabled: vec!["native".to_owned(), "flatpak".to_owned()],
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let bridge = CliBridge::Direct {
        program: "rpmx".to_owned(),
    };
    let mut model = GuiModel::new(cfg, bridge);
    let tid = TaskId(90);
    model.mark_explicit_scope_task(tid);

    let fp_plan = ConfirmPlan {
        action: "remove".to_owned(),
        source: "flatpak".to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Remove 2 Flatpak apps".to_owned(),
        changes: vec![
            PlannedChange {
                action: "remove".to_owned(),
                name: "org.example.UserApp".to_owned(),
                version: None,
                source: "flatpak".to_owned(),
            },
            PlannedChange {
                action: "remove".to_owned(),
                name: "org.example.SysApp".to_owned(),
                version: None,
                source: "flatpak".to_owned(),
            },
        ],
    };
    for _ in 0..2 {
        model.ingest_events(&[SchedulerEvent::PlanReady {
            task_id: tid,
            plan: fp_plan.clone(),
            delta: None,
        }]);
        let draft = model.pending_confirmation().expect("confirm draft");
        assert!(!draft.allow_scope_choice);
        assert_eq!(draft.selected_scope, None);
        let ov = draft.validate_before_confirm().expect("valid");
        assert_eq!(ov.scope, None);
        assert_eq!(ov.locks, None);
        assert_eq!(ov.requires_elevation, None);
    }

    model.ingest_events(&[SchedulerEvent::Finished {
        task_id: tid,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Done".to_owned()),
    }]);
    model.ingest_events(&[SchedulerEvent::PlanReady {
        task_id: tid,
        plan: fp_plan,
        delta: None,
    }]);
    let reused_draft = model.pending_confirmation().expect("reused task id");
    assert!(reused_draft.allow_scope_choice);
}

#[test]
fn confirmation_draft_tarball_ask_preserves_system_scope_when_elevated() {
    let ask_cfg = RpmxConfig {
        enabled: vec![
            "native".to_owned(),
            "flatpak".to_owned(),
            "tarball".to_owned(),
        ],
        flatpak_scope_setting: ScopeSetting::Ask,
        tarball_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let sys_tb_plan = ConfirmPlan {
        action: "remove".to_owned(),
        source: "tarball".to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Remove system tarball".to_owned(),
        changes: Vec::new(),
    };
    let sys_draft = ConfirmationDraft::from_plan(TaskId(91), sys_tb_plan.clone(), None, &ask_cfg);
    assert!(sys_draft.allow_scope_choice);
    assert_eq!(sys_draft.selected_scope, Some(ScopeChoice::System));
    let sys_ov = sys_draft
        .validate_before_confirm()
        .expect("valid sys draft");
    assert_eq!(sys_ov.scope, Some(ScopeChoice::System));
    assert_eq!(sys_ov.requires_elevation, Some(true));

    let user_tb_plan = ConfirmPlan {
        requires_elevation: false,
        ..sys_tb_plan
    };
    let user_draft = ConfirmationDraft::from_plan(TaskId(92), user_tb_plan, None, &ask_cfg);
    assert!(user_draft.allow_scope_choice);
    assert_eq!(user_draft.selected_scope, Some(ScopeChoice::User));

    let cleanup_plan = ConfirmPlan {
        action: "cleanup".to_owned(),
        source: "mixed".to_owned(),
        requires_elevation: true,
        reboot_required: false,
        summary: "Cleanup mixed".to_owned(),
        changes: Vec::new(),
    };
    let cleanup_draft = ConfirmationDraft::from_plan(TaskId(93), cleanup_plan, None, &ask_cfg);
    assert!(cleanup_draft.allow_scope_choice);
    assert_eq!(cleanup_draft.selected_scope, Some(ScopeChoice::User));
}

struct CaptureCleanupExec(Arc<Mutex<Vec<CommandInvocation>>>);
impl CommandExecutor for CaptureCleanupExec {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.0.lock().expect("lock").push(invocation.clone());
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let code = if is_yes {
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Cleaned".to_owned()),
            }));
            0
        } else {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: "cleanup".to_owned(),
                source: "mixed".to_owned(),
                requires_elevation: true,
                reboot_required: false,
                summary: "Clean Unused".to_owned(),
                changes: vec![PlannedChange {
                    action: "remove".to_owned(),
                    name: "liborphan".to_owned(),
                    version: None,
                    source: "native".to_owned(),
                }],
            }));
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 10,
                staged: false,
                reboot_required: false,
                summary: None,
            }));
            10
        };
        Ok(Box::new(ImmediateRunning(code)))
    }
}

struct ImmediateRunning(i32);
impl RunningCommand for ImmediateRunning {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(NoopCancel)
    }
    fn wait(self: Box<Self>) -> Result<i32, String> {
        Ok(self.0)
    }
}
struct NoopCancel;
impl CancelHandle for NoopCancel {
    fn cancel(&self) {}
}
