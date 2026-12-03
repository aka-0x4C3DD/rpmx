#![cfg(feature = "gtk")]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use relm4::adw::prelude::*;
use relm4::gtk::{glib, graphene, gsk};
use relm4::{Component, ComponentController, adw, gtk};
use rpmx_core::adapter::{HistoryRecord, PackageSummary, RepoSource};
use rpmx_core::config::{RpmxConfig, ScopeSetting, UpdatesConfig};
use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};
use rpmx_core::events::{Event, EventEnvelope, PlannedChange};
use rpmx_core::scheduler::{
    CancelHandle, CommandExecutor, CommandInvocation, ConfirmPlan, ExecutionScheduler, PlanDelta,
    RunningCommand, SchedulerConfig, SchedulerEvent, TaskId,
};
use rpmx_gui::bridge::CliBridge;
use rpmx_gui::catalog::{AppStreamCatalog, AppStreamComponent};
use rpmx_gui::model::{ConfirmationDraft, GuiModel, ViewTab};
use rpmx_gui::ui::{AppInit, AppModel, AppMsg, dialogs};

struct ScriptedDummyHandle;

struct DummyHandleCancel;
impl CancelHandle for DummyHandleCancel {
    fn cancel(&self) {}
}

impl RunningCommand for ScriptedDummyHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(DummyHandleCancel)
    }

    fn wait(self: Box<Self>) -> Result<i32, String> {
        Ok(0)
    }
}

struct MockUiExecutor;
impl CommandExecutor for MockUiExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        let cmd = invocation
            .args
            .iter()
            .find(|a| *a != "--output" && *a != "json" && *a != "--yes")
            .cloned()
            .unwrap_or_default();
        if cmd == "search" {
            on_event(EventEnvelope::now(Event::Start {
                command: "search".to_owned(),
                dry_run: false,
                elevated: false,
            }));
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Listed 0 result(s)".to_owned()),
            }));
        } else {
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Completed".to_owned()),
            }));
        }
        Ok(Box::new(ScriptedDummyHandle))
    }
}

fn flush_events(rounds: usize) {
    let ctx = glib::MainContext::default();
    for _ in 0..rounds {
        while ctx.pending() {
            ctx.iteration(false);
        }
        thread::sleep(Duration::from_millis(12));
    }
    while ctx.pending() {
        ctx.iteration(false);
    }
}

fn button_contains_label(root: &gtk::Widget, target: &str) -> bool {
    if let Ok(lbl) = root.clone().downcast::<gtk::Label>()
        && lbl.text() == target
    {
        return true;
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if button_contains_label(&c, target) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

fn find_button_by_label(root: &gtk::Widget, target: &str) -> Option<gtk::Button> {
    if let Ok(btn) = root.clone().downcast::<gtk::Button>()
        && (btn.label().as_deref() == Some(target)
            || button_contains_label(btn.upcast_ref(), target))
    {
        return Some(btn);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_button_by_label(&c, target) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_status_title(root: &gtk::Widget, target: &str) -> bool {
    if let Ok(st) = root.clone().downcast::<adw::StatusPage>()
        && st.title() == target
    {
        return true;
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if find_status_title(&c, target) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

fn collect_all_labels(root: &gtk::Widget, out: &mut Vec<String>) {
    if let Ok(lbl) = root.clone().downcast::<gtk::Label>() {
        let t = lbl.text().to_string();
        if !t.is_empty() {
            out.push(t);
        }
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        collect_all_labels(&c, out);
        child = c.next_sibling();
    }
}

fn capture_png(widget: &gtk::Widget, path: &Path, width: i32, height: i32) {
    flush_events(12);
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
    let Some(node) = snapshot.to_node() else {
        return;
    };
    let renderer = gsk::CairoRenderer::new();
    let realized = widget.native().and_then(|n| n.surface()).map_or_else(
        || {
            let d = widget.display();
            renderer.realize_for_display(&d)
        },
        |s| renderer.realize(Some(&s)),
    );
    if realized.is_err() {
        return;
    }
    #[allow(clippy::cast_precision_loss)]
    let rect = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let tex = renderer.render_texture(&node, Some(&rect));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = tex.save_to_png(path);
    renderer.unrealize();
}

fn set_test_color_scheme(win: &adw::ApplicationWindow, dark: bool) {
    let scheme = if dark {
        adw::ColorScheme::ForceDark
    } else {
        adw::ColorScheme::ForceLight
    };
    let disp = gtk::prelude::WidgetExt::display(win);
    adw::StyleManager::default().set_color_scheme(scheme);
    adw::StyleManager::for_display(&disp).set_color_scheme(scheme);
    flush_events(12);
}

fn seed_demo_model(icon_dir: &Path) -> GuiModel {
    let svg_icon = icon_dir.join("demo-app.svg");
    let _ = fs::write(
        &svg_icon,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><rect width="64" height="64" rx="14" fill="#3584e4"/><path d="M20 34l8 8 16-18" stroke="#ffffff" stroke-width="5" fill="none" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
    );

    let cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        tarball_scope_setting: ScopeSetting::Ask,
        updates: UpdatesConfig {
            ignored: vec!["firefox-ignored".to_owned()],
            ..UpdatesConfig::default()
        },
        ..RpmxConfig::default()
    };

    let mut model = GuiModel::new(
        cfg,
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(vec![AppStreamComponent {
        id: "org.example.Demo".to_owned(),
        pkgname: Some("pkg-000".to_owned()),
        name: "Demo & Tools <GTK>".to_owned(),
        summary: Some("A & B safe markup check <v1>".to_owned()),
        stock_icon: None,
        cached_icon: Some("demo-app.svg".to_owned()),
        remote_icon: None,
        categories: vec!["Development".to_owned(), "Utility".to_owned()],
        homepage: Some("https://example.org/demo".to_owned()),
        license: Some("MIT".to_owned()),
    }]);
    model.set_catalog(catalog);

    let detect_id = TaskId(10);
    model.set_active_detect_task(Some(detect_id));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: detect_id,
        kind: "distro".to_owned(),
        data: serde_json::to_value(DistroInfo {
            id: "fedora".to_owned(),
            family: DistroFamily::Fedora,
            variant: Some("workstation".to_owned()),
            pretty_name: "Fedora Linux 42 (Workstation)".to_owned(),
            version_id: Some("42".to_owned()),
            is_immutable: false,
            package_manager: PackageManager::Dnf5,
            upgrade_mode: UpgradeMode::Upgrade,
            supports_rollback: true,
        })
        .expect("distro"),
    }]);

    seed_demo_browse_and_updates(&mut model);
    seed_demo_installed_sources_history(&mut model);
    model
}

fn seed_demo_browse_and_updates(model: &mut GuiModel) {
    let browse_id = TaskId(11);
    let upd_id = TaskId(12);
    model.begin_browse_search("pkg", Some(browse_id));
    let mut events: Vec<SchedulerEvent> = (0..150)
        .map(|i| SchedulerEvent::Item {
            task_id: browse_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: format!("pkg-{i:03}"),
                version: Some("1.4.2".to_owned()),
                source: if i % 2 == 0 { "native" } else { "flatpak" }.to_owned(),
                installed: i == 1,
                summary: Some(format!("Package & summary <{i}>")),
            })
            .expect("browse item"),
        })
        .collect();
    events.push(SchedulerEvent::Finished {
        task_id: browse_id,
        state: rpmx_core::scheduler::TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 150 result(s)".to_owned()),
    });
    model.ingest_events(&events);

    model.set_active_updates_task(Some(upd_id));
    let upd_events: Vec<SchedulerEvent> = [
        "ripgrep",
        "fd-find",
        "org.gnome.Calculator",
        "firefox-ignored",
    ]
    .into_iter()
    .map(|name| SchedulerEvent::Item {
        task_id: upd_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(PackageSummary {
            name: name.to_owned(),
            version: Some("2.0.0".to_owned()),
            source: if name.contains('.') {
                "flatpak"
            } else {
                "native"
            }
            .to_owned(),
            installed: true,
            summary: Some("Available update".to_owned()),
        })
        .expect("upd"),
    })
    .collect();
    model.ingest_events(&upd_events);
}

fn seed_demo_installed_sources_history(model: &mut GuiModel) {
    let inst_id = TaskId(13);
    let src_id = TaskId(14);
    let hist_id = TaskId(15);

    model.set_active_installed_task(Some(inst_id));
    let inst_events: Vec<SchedulerEvent> = ["bash", "curl", "firefox"]
        .into_iter()
        .map(|name| SchedulerEvent::Item {
            task_id: inst_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: name.to_owned(),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
            })
            .expect("inst"),
        })
        .collect();
    model.ingest_events(&inst_events);

    model.set_active_sources_task(Some(src_id));
    let src_events: Vec<SchedulerEvent> = [
        RepoSource {
            id: "fedora".to_owned(),
            name: "Fedora 42".to_owned(),
            enabled: true,
            uri: Some("https://mirrors.fedoraproject.org".to_owned()),
            source: Some("native".to_owned()),
        },
        RepoSource {
            id: "flathub".to_owned(),
            name: "Flathub".to_owned(),
            enabled: true,
            uri: Some("https://dl.flathub.org/repo/".to_owned()),
            source: Some("flatpak".to_owned()),
        },
        RepoSource {
            id: "appimage-user".to_owned(),
            name: "User AppImage directory".to_owned(),
            enabled: true,
            uri: Some("/home/user/.local/share/rpmx/appimages".to_owned()),
            source: Some("appimage".to_owned()),
        },
        RepoSource {
            id: "copr-disabled".to_owned(),
            name: "Disabled COPR Repo".to_owned(),
            enabled: false,
            uri: Some("https://copr.fedorainfracloud.org".to_owned()),
            source: Some("copr".to_owned()),
        },
    ]
    .into_iter()
    .map(|s| SchedulerEvent::Item {
        task_id: src_id,
        kind: "source".to_owned(),
        data: serde_json::to_value(s).expect("src"),
    })
    .collect();
    model.ingest_events(&src_events);

    model.set_active_history_task(Some(hist_id));
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: hist_id,
            kind: "history-entry".to_owned(),
            data: serde_json::to_value(HistoryRecord {
                id: "42".to_owned(),
                timestamp: Some("2026-12-02 22:00".to_owned()),
                command: "install ripgrep".to_owned(),
                summary: Some("Installed ripgrep".to_owned()),
                source: None,
                rollback_id: None,
            })
            .expect("hist"),
        },
        SchedulerEvent::Item {
            task_id: hist_id,
            kind: "history-entry".to_owned(),
            data: serde_json::to_value(HistoryRecord {
                id: "7".to_owned(),
                timestamp: Some("2026-12-03 01:00".to_owned()),
                command: "update org.example.App".to_owned(),
                summary: Some("previous: a1b2c3d4e5f6".to_owned()),
                source: Some("flatpak".to_owned()),
                rollback_id: Some("7".to_owned()),
            })
            .expect("hist rollback"),
        },
    ]);
}

#[allow(clippy::too_many_lines)]
fn run_widget_checks() {
    let dir = env::temp_dir().join(format!("rpmx-gtk-test-{}", std::process::id()));
    let icon_dir = dir.join("icons");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&icon_dir).expect("mkdir icon_dir");

    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let model = seed_demo_model(&icon_dir);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            open_file: None,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            ..Default::default()
        })
        .detach();

    let win = controller.widgets().window.clone();
    win.present();
    flush_events(12);

    let shots_dir = env::var_os("RPMX_SHOTS_DIR").map(PathBuf::from);
    set_test_color_scheme(&win, false);

    // 1. Desktop (1280x800) checks + screenshots
    win.set_default_size(1280, 800);
    flush_events(12);
    assert!(
        controller.widgets().nav_updates_badge.is_visible(),
        "sidebar Updates count pill must appear when updates are pending"
    );
    assert_eq!(controller.widgets().nav_updates_badge.text().as_str(), "3");
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("dashboard-light-1280.png"),
            1280,
            800,
        );
    }

    let inst_stat =
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Installed")
            .expect("clickable Installed stat strip cell on Dashboard");
    inst_stat.emit_clicked();
    flush_events(10);
    assert_eq!(controller.model().state().tab(), ViewTab::Installed);
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("installed-light-1280.png"),
            1280,
            800,
        );
    }

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(12);
    assert_eq!(controller.model().state().browse_page(), 0);
    let mut labels = Vec::new();
    collect_all_labels(controller.widgets().content_box.upcast_ref(), &mut labels);
    assert!(
        labels.iter().any(|l| l == "Demo & Tools <GTK>"),
        "expected unescaped literal title in ExpanderRow: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l == "MIT"),
        "expected license detail row inside ExpanderRow: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l == "Development, Utility"),
        "expected AppStream categories detail row inside ExpanderRow: {labels:?}"
    );
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Website").is_some(),
        "expected Website LinkButton inside ExpanderRow"
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("browse-light-1280.png"),
            1280,
            800,
        );
    }

    let next_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Next")
        .expect("Browse Next button");
    next_btn.emit_clicked();
    flush_events(8);
    assert_eq!(controller.model().state().browse_page(), 1);
    let prev_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Previous")
        .expect("Browse Previous button");
    prev_btn.emit_clicked();
    flush_events(8);
    assert_eq!(controller.model().state().browse_page(), 0);

    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Update All").is_some(),
        "Update All button missing on Updates page"
    );
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Ignore").is_some(),
        "Ignore button missing on Updates page"
    );
    let mut upd_labels = Vec::new();
    collect_all_labels(
        controller.widgets().content_box.upcast_ref(),
        &mut upd_labels,
    );
    assert!(
        upd_labels.iter().any(|l| l.contains("1 ignored update")),
        "expected hidden ignored update count hint on Updates page: {upd_labels:?}"
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("updates-light-1280.png"),
            1280,
            800,
        );
    }

    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Remove").is_some(),
        "Remove button missing on Sources page"
    );
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Enable").is_some(),
        "Enable button missing for disabled source on Sources page"
    );
    let add_src_btn =
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Add Source")
            .expect("Add Source button");
    add_src_btn.emit_clicked();
    flush_events(6);
    let mut src_labels = Vec::new();
    collect_all_labels(
        controller.widgets().content_box.upcast_ref(),
        &mut src_labels,
    );
    assert!(
        src_labels.iter().any(|l| l.contains("Enter a repository")),
        "expected inline validation message when submitting empty Add Source form: {src_labels:?}"
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("sources-light-1280.png"),
            1280,
            800,
        );
    }

    // Check Day-1 Browse category suggestions & ClearSearch flow
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Development")
            .is_some(),
        "expected AppStream category suggestion button on Day-1 Browse page"
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("browse-empty-light-1280.png"),
            1280,
            800,
        );
    }

    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("activity-light-1280.png"),
            1280,
            800,
        );
    }
    let mut act_labels = Vec::new();
    collect_all_labels(
        controller.widgets().content_box.upcast_ref(),
        &mut act_labels,
    );
    assert!(
        !act_labels
            .iter()
            .any(|l| l.contains("AwaitingAuthorization"))
    );
    let rb_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Roll Back")
        .expect("expected Roll Back button on eligible history row");
    rb_btn.emit_clicked();
    flush_events(12);
    assert!(
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.label.contains("Rollback")),
        "clicking Roll Back must submit a two-phase rollback task"
    );

    // Zero search results state vs empty initial prompt
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::Search {
        query: "nonexistent-rpmx-pkg".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(15);
    assert!(
        find_status_title(
            controller.widgets().content_box.upcast_ref(),
            "No Packages Matched"
        ),
        "expected distinct 'No Packages Matched' StatusPage"
    );

    // 2. Dark mode at 1280x800 + Confirmation Dialog + Phone (320x700) reflow check
    set_test_color_scheme(&win, true);
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(12);
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("dashboard-dark-1280.png"),
            1280,
            800,
        );
    }

    win.set_default_size(320, 700);
    flush_events(18);
    assert!(
        controller.widgets().split_view.is_collapsed(),
        "sidebar must collapse under 720sp breakpoint at 320px width"
    );
    assert!(
        controller.widgets().split_view.shows_content(),
        "collapsed split_view must display active content rather than trapping on sidebar"
    );
    let (dash_min_w, _, _, _) = controller
        .widgets()
        .content_box
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(
        dash_min_w <= 300,
        "dashboard content_box min width {dash_min_w} exceeds 320px phone floor"
    );
    assert!(
        win.width() <= 360,
        "window exceeded Libadwaita mobile viewport floor: width={}",
        win.width()
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("dashboard-dark-320.png"),
            360,
            700,
        );
        set_test_color_scheme(&win, false);
        flush_events(10);
        capture_png(
            win.upcast_ref(),
            &sd.join("dashboard-light-320.png"),
            360,
            700,
        );
        controller.emit(AppMsg::SelectTab(ViewTab::Updates));
        flush_events(10);
        let (upd_min_w, _, _, _) = controller
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            upd_min_w <= 320,
            "updates content_box min width {upd_min_w} exceeds 320px phone floor"
        );
        capture_png(
            win.upcast_ref(),
            &sd.join("updates-light-320.png"),
            360,
            700,
        );
        controller.emit(AppMsg::SelectTab(ViewTab::Browse));
        flush_events(12);
        let (search_min_w, _, _, _) = controller
            .widgets()
            .search_bar
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            search_min_w <= 320,
            "collapsed search_bar min width {search_min_w} exceeds 320px phone floor"
        );
        assert!(
            win.width() <= 360,
            "Browse page exceeded Libadwaita mobile floor: width={}",
            win.width()
        );
        capture_png(win.upcast_ref(), &sd.join("browse-light-320.png"), 360, 700);
    }

    // 3. Exercise Confirmation, Task Centre, Preferences, Feedback dialogs without errors
    let cfg_snap = controller.model().state().config().clone();
    let draft = ConfirmationDraft::from_plan(
        TaskId(99),
        ConfirmPlan {
            action: "install".to_owned(),
            source: "tarball".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Install demo & tool".to_owned(),
            changes: vec![PlannedChange {
                action: "install".to_owned(),
                name: "demo.tar.zst".to_owned(),
                version: Some("1.0".to_owned()),
                source: "tarball".to_owned(),
            }],
        },
        Some(PlanDelta {
            added: vec![PlannedChange {
                action: "install".to_owned(),
                name: "helper-bin".to_owned(),
                version: Some("1.0".to_owned()),
                source: "tarball".to_owned(),
            }],
            removed: Vec::new(),
            version_changed: Vec::new(),
            elevation_changed: false,
            reboot_changed: false,
        }),
        &cfg_snap,
    );
    win.set_default_size(1024, 720);
    set_test_color_scheme(&win, true);
    dialogs::present_confirmation_dialog(&win, &draft, &scheduler, |_| {});
    flush_events(12);
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("confirm-dark-1024.png"),
            1024,
            720,
        );
    }
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
    }
    flush_events(8);
    let prefs = dialogs::present_preferences_dialog(&win, &cfg_snap, |_| {});
    flush_events(12);
    assert!(
        find_button_by_label(prefs.upcast_ref(), "Save Configuration").is_none(),
        "instant-apply Preferences must not hide a Save Configuration button inside Advanced"
    );
    assert!(
        find_button_by_label(prefs.upcast_ref(), "Choose Folder…").is_some(),
        "expected appimage.dir folder chooser button in Preferences"
    );
    assert!(
        find_button_by_label(prefs.upcast_ref(), "Un-ignore").is_some(),
        "expected structured Un-ignore button for ignored updates in Preferences"
    );
    assert!(
        find_button_by_label(prefs.upcast_ref(), "Export Config…").is_some(),
        "expected Export Config… button in Preferences"
    );
    assert!(
        find_button_by_label(prefs.upcast_ref(), "Import Config…").is_some(),
        "expected Import Config… button in Preferences"
    );
    let mut pref_labels = Vec::new();
    collect_all_labels(prefs.upcast_ref(), &mut pref_labels);
    for expected in [
        "Startup Tab",
        "Color Scheme",
        "Theme",
        "Surface Style",
        "Custom Accent Color",
        "Layout Density",
        "Command Timeout (seconds)",
        "Automatic Snapshots",
    ] {
        assert!(
            pref_labels.iter().any(|l| l == expected),
            "missing appearance preference label {expected}: {pref_labels:?}"
        );
    }
    if let Some(ref sd) = shots_dir {
        capture_png(win.upcast_ref(), &sd.join("prefs-dark-1024.png"), 1024, 720);
        prefs.set_visible_page_name("updates");
        flush_events(10);
        capture_png(
            win.upcast_ref(),
            &sd.join("prefs-appearance-dark-1024.png"),
            1024,
            720,
        );
    }
    prefs.close();

    // Verify Vivid Catppuccin theme live re-application
    let mut themed_cfg = cfg_snap.clone();
    themed_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    themed_cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Vivid;
    controller.emit(AppMsg::ApplySavedConfig(Box::new(themed_cfg)));
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    win.set_default_size(1280, 800);
    set_test_color_scheme(&win, true);
    flush_events(14);
    assert!(
        win.has_css_class("rpmx-vivid"),
        "Vivid surface style must attach .rpmx-vivid class to root window"
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join("dashboard-catppuccin-vivid-dark-1280.png"),
            1280,
            800,
        );
    }
    dialogs::present_task_centre_dialog(&win, &scheduler);
    flush_events(8);
    dialogs::present_feedback_dialog(&win, &cfg_snap);
    flush_events(8);
    dialogs::present_shortcuts_dialog(&win);
    flush_events(8);
    verify_timer_row_error_propagation();

    win.close();
    controller.detach_runtime();
    let _ = fs::remove_dir_all(&dir);
}

fn verify_timer_row_error_propagation() {
    use std::process::Command;

    let interval = adw::SpinRow::with_range(15.0, 1440.0, 15.0);
    interval.set_value(60.0);
    let row = dialogs::build_timer_row(&interval);
    let install_btn =
        find_button_by_label(row.upcast_ref(), "Enable Timer").expect("Enable Timer btn");
    let disable_btn = find_button_by_label(row.upcast_ref(), "Disable").expect("Disable btn");
    let remove_btn = find_button_by_label(row.upcast_ref(), "Remove").expect("Remove btn");

    let err = match Command::new("systemctl")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/rpmx-bus",
        )
        .env("XDG_RUNTIME_DIR", "/nonexistent/rpmx-runtime")
        .args(["--user", "daemon-reload"])
        .output()
    {
        Ok(out) => {
            assert!(!out.status.success());
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            format!("`systemctl --user daemon-reload` failed: {stderr}")
        }
        Err(_) => "`systemctl --user daemon-reload` failed: systemctl unavailable".to_owned(),
    };

    dialogs::apply_timer_ui_status(
        &row,
        &install_btn,
        &disable_btn,
        &remove_btn,
        &Err(err),
        Some(&rpmx_gui::systemd::TimerStatus::NotInstalled),
    );
    let sub = row.subtitle().expect("timer subtitle after error");
    assert!(
        sub.contains("systemctl --user daemon-reload") && !sub.ends_with("failed: "),
        "expected real systemctl error in Preferences row subtitle: {sub}"
    );
    assert!(
        install_btn.is_sensitive(),
        "recoverable timer error must keep Enable Timer button interactive for retry"
    );

    dialogs::apply_timer_ui_status(
        &row,
        &install_btn,
        &disable_btn,
        &remove_btn,
        &Ok(rpmx_gui::systemd::TimerStatus::Unsupported(
            "Unsupported environment".to_owned(),
        )),
        None,
    );
    assert_eq!(row.subtitle().as_deref(), Some("Unsupported environment"));
    assert!(!install_btn.is_sensitive());
}

fn main() {
    if adw::init().is_err() {
        assert!(
            env::var_os("RPMX_REQUIRE_DISPLAY").is_none(),
            "RPMX_REQUIRE_DISPLAY is set, but libadwaita failed to initialize a display"
        );
        eprintln!("skipping gtk_widgets live display checks (no Wayland/X11 socket reachable)");
        return;
    }
    run_widget_checks();
}
