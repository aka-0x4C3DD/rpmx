use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rpmx_core::adapter::{MutatingOp, PackageSummary};
use rpmx_core::config::{RpmxConfig, ScopeSetting};
use rpmx_core::diagnostics::IssueTemplate;
use rpmx_core::events::PlannedChange;
use rpmx_core::scheduler::{
    ConfirmPlan, PlanDelta, ResourceLock, SchedulerEvent, SchedulerSnapshot, ScopeChoice, TaskId,
    TaskSnapshot, TaskState,
};
use rpmx_gui::bridge::{BridgeProbe, CliBridge, resolve_bridge_with};
use rpmx_gui::catalog::{
    AppStreamCatalog, AppStreamComponent, IconResolution, parse_appstream_xml, resolve_icon_policy,
};
use rpmx_gui::model::{
    ActionAvailability, ArtifactKind, ConfirmationDraft, FeedbackDraft, GuiModel, LayoutMode,
    MAX_ACTIVITY_LOG_LINES, PreferencesPageId, TwoStepRepoTrust, UiBanner, ViewTab,
    action_availability_for_locks, classify_local_artifact, filter_preferences_entries,
    render_systemd_user_units, should_refresh_updates_cache,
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
