#![cfg(feature = "gtk")]

use std::cell::Cell;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use relm4::adw::prelude::*;
use relm4::gtk::{gio, glib, graphene, gsk};
use relm4::{Component, ComponentController, adw, gtk};
use rpmx_core::adapter::{HistoryRecord, PackageSummary, RepoSource};
use rpmx_core::config::{RpmxConfig, ScopeSetting, UpdatesConfig};
use rpmx_core::diagnostics::{DiagnosticReport, MAX_GITHUB_URL_LEN};
use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};
use rpmx_core::events::{Event, EventEnvelope, PlannedChange};
use rpmx_core::scheduler::{
    CancelHandle, CommandExecutor, CommandInvocation, ConfirmPlan, ExecutionScheduler, PlanDelta,
    ResourceLock, RunningCommand, SchedulerConfig, SchedulerEvent, TaskId, TaskRequest, TaskState,
};
use rpmx_gui::bridge::CliBridge;
use rpmx_gui::catalog::{AppStreamCatalog, AppStreamComponent};
use rpmx_gui::model::{
    ConfirmationDraft, GuiModel, LayoutMode, PackageSortOrder, UiBanner, ViewTab,
    parse_diagnostics_ndjson_output,
};
use rpmx_gui::ui::{
    AppInit, AppModel, AppMsg, dialogs,
    source_logos::{self, BundledSourceSvg},
};

struct ScriptedDummyHandle(i32);

struct DummyHandleCancel;
impl CancelHandle for DummyHandleCancel {
    fn cancel(&self) {}
}

impl RunningCommand for ScriptedDummyHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(DummyHandleCancel)
    }

    fn wait(self: Box<Self>) -> Result<i32, String> {
        Ok(self.0)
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
        Ok(Box::new(ScriptedDummyHandle(0)))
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

fn wait_for_condition(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        flush_events(2);
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

fn present_and_settle(win: &adw::ApplicationWindow) {
    win.present();
    for _ in 0..20 {
        flush_events(2);
        if win.is_active() {
            break;
        }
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
    if let Ok(pg) = root.clone().downcast::<adw::PreferencesGroup>()
        && pg.title() == target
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
    let prefer_cairo = env::var_os("GSK_RENDERER").is_some_and(|v| v == "cairo");
    let gpu_renderer = if prefer_cairo {
        None
    } else {
        widget
            .native()
            .and_then(|n| n.surface())
            .and_then(|s| gsk::Renderer::for_surface(&s))
    };
    let renderer: gsk::Renderer = if let Some(r) = gpu_renderer {
        r
    } else {
        let cairo = gsk::CairoRenderer::new();
        let realized = widget.native().and_then(|n| n.surface()).map_or_else(
            || {
                let d = widget.display();
                cairo.realize_for_display(&d)
            },
            |s| cairo.realize(Some(&s)),
        );
        if realized.is_err() {
            return;
        }
        cairo.upcast()
    };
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
    adw::StyleManager::for_display(&disp).set_color_scheme(adw::ColorScheme::Default);
    adw::StyleManager::default().set_color_scheme(scheme);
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
        ..Default::default()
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
            logo: None,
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
                verified: None,
                scope: None,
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
            verified: None,
            scope: None,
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
                verified: None,
                scope: None,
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

    verify_f3_system_theme_and_icon_adherence(&dir);
    verify_distro_calm_typography_and_startup_icon(&dir);
    verify_sidebar_brand_icon_and_stale_cache_refresh(&dir);
    verify_immutable_root_status_muted(&dir);
    verify_distro_green_host_about_and_expander_neutrality(&dir);
    verify_system_selected_sidebar_badge_and_swatch_sync(&dir);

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
            config_path: Some(dir.join("main-config.toml")),
            cache_dir: Some(dir.join("cache")),
            ..Default::default()
        })
        .detach();

    let win = controller.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);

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
        upd_labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("1 ignored update hidden")),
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
        find_button_by_label(
            controller.widgets().content_stack.upcast_ref(),
            "Development"
        )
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
            controller.widgets().content_stack.upcast_ref(),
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
    let mut mobile_fallback = None;
    let collapsed = wait_for_condition(Duration::from_secs(3), || {
        controller.widgets().split_view.is_collapsed()
            && controller.widgets().split_view.shows_content()
            && win.width() <= 360
    });
    if !collapsed {
        let m_icon_dir = dir.join("icons-mobile");
        let _ = fs::create_dir_all(&m_icon_dir);
        let mc = AppModel::builder()
            .launch(AppInit {
                headless_smoke: false,
                model: Some(seed_demo_model(&m_icon_dir)),
                scheduler: Some(Arc::clone(&scheduler)),
                icon_cache_dirs: Some(vec![m_icon_dir]),
                skip_startup_queries: true,
                config_path: Some(dir.join("mobile-config.toml")),
                cache_dir: Some(dir.join("cache-mobile")),
                ..Default::default()
            })
            .detach();
        let mw = mc.widgets().window.clone();
        mw.set_default_size(320, 700);
        present_and_settle(&mw);
        let _ = wait_for_condition(Duration::from_secs(5), || {
            mc.widgets().split_view.is_collapsed()
                && mc.widgets().split_view.shows_content()
                && mw.width() <= 360
        });
        mobile_fallback = Some(mc);
    }
    let m_ctrl = mobile_fallback.as_ref().unwrap_or(&controller);
    let m_win = m_ctrl.widgets().window.clone();
    assert!(
        m_ctrl.widgets().split_view.is_collapsed(),
        "sidebar must collapse under 720sp breakpoint at 320px width"
    );
    assert!(
        m_ctrl.widgets().split_view.shows_content(),
        "collapsed split_view must display active content rather than trapping on sidebar"
    );
    let (dash_min_w, _, _, _) = m_ctrl
        .widgets()
        .content_box
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(
        dash_min_w <= 300,
        "dashboard content_box min width {dash_min_w} exceeds 320px phone floor"
    );
    assert!(
        m_win.width() <= 360,
        "window exceeded Libadwaita mobile viewport floor: width={}",
        m_win.width()
    );
    if let Some(ref sd) = shots_dir {
        capture_png(
            m_win.upcast_ref(),
            &sd.join("dashboard-dark-320.png"),
            360,
            700,
        );
        set_test_color_scheme(&m_win, false);
        flush_events(10);
        capture_png(
            m_win.upcast_ref(),
            &sd.join("dashboard-light-320.png"),
            360,
            700,
        );
        m_ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
        flush_events(10);
        let (upd_min_w, _, _, _) = m_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            upd_min_w <= 320,
            "updates content_box min width {upd_min_w} exceeds 320px phone floor"
        );
        capture_png(
            m_win.upcast_ref(),
            &sd.join("updates-light-320.png"),
            360,
            700,
        );
        m_ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
        flush_events(12);
        let (search_min_w, _, _, _) = m_ctrl
            .widgets()
            .search_bar
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            search_min_w <= 320,
            "collapsed search_bar min width {search_min_w} exceeds 320px phone floor"
        );
        assert!(
            m_win.width() <= 360,
            "Browse page exceeded Libadwaita mobile floor: width={}",
            m_win.width()
        );
        capture_png(
            m_win.upcast_ref(),
            &sd.join("browse-light-320.png"),
            360,
            700,
        );
    }
    if let Some(mut mc) = mobile_fallback {
        mc.widgets().window.close();
        mc.detach_runtime();
        flush_events(6);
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
    let prefs = dialogs::present_preferences_dialog(&win, &cfg_snap, None, |_| {});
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
    assert!(
        find_switch_row_by_title(prefs.upcast_ref(), "Automatic Snapshots").is_none(),
        "Preferences cannot offer to create snapshots without a backend that honors the setting"
    );
    assert!(
        pref_labels
            .iter()
            .any(|l| l.contains("Deleted app data is excluded"))
    );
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
    if let Some(d) = win.visible_dialog() {
        d.close();
        flush_events(4);
    }
    dialogs::present_feedback_dialog(&win, &cfg_snap);
    flush_events(8);
    if let Some(d) = win.visible_dialog() {
        d.close();
        flush_events(4);
    }
    dialogs::present_shortcuts_dialog(&win);
    flush_events(8);
    if let Some(d) = win.visible_dialog() {
        d.close();
        flush_events(4);
    }

    win.close();
    controller.detach_runtime();
    flush_events(8);

    verify_m5_s1_gui_a11y_and_layout_fixes(&dir);
    verify_timer_row_error_propagation();
    verify_m1_ux_audit_regressions(&dir);
    verify_m2_polish_regressions(&dir);
    verify_m2_r2_regressions(&dir);
    verify_m3_r1_remediations(&dir);
    verify_m4_slice3_slice5_ux_remediations(&dir);
    verify_m3_a11y_stat_strip_contrast_and_layout(&dir);
    verify_r3_gui_uninstall_delete_data(&dir);
    verify_m3_f14_verified_search_badge(&dir);
    verify_f2_desktop_single_line_buttons(&dir);
    verify_f2_narrow_row_suffix_buttons_no_midword_wrap(&dir);
    verify_f4_dashboard_os_logo(&dir);
    verify_f5_full_color_search_icons(&dir);
    verify_r2_r3_feedback_and_about_dialog(&dir);
    verify_dual_scope_installed_and_reboot_warning(&dir);
    verify_real_gtk_drop_target(&dir);
    verify_sources_provider_logos(&dir);
    verify_app_model_dispatch_and_source_logos(&dir);

    let _ = fs::remove_dir_all(&dir);
}

fn find_widget_by_name(root: &gtk::Widget, target: &str) -> Option<gtk::Widget> {
    if root.widget_name() == target {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_widget_by_name(&c, target) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_toolbar_view(root: &gtk::Widget) -> Option<adw::ToolbarView> {
    if let Ok(tv) = root.clone().downcast::<adw::ToolbarView>() {
        return Some(tv);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_toolbar_view(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_entry_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::EntryRow> {
    if let Ok(row) = root.clone().downcast::<adw::EntryRow>()
        && row.title() == title
    {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_entry_row_by_title(&c, title) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_entry_inner_text(entry: &adw::EntryRow) -> Option<gtk::Text> {
    fn find_gtk_text(w: &gtk::Widget) -> Option<gtk::Text> {
        if let Ok(t) = w.clone().downcast::<gtk::Text>() {
            return Some(t);
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            if let Some(found) = find_gtk_text(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }
    find_gtk_text(entry.upcast_ref())
}

fn activate_entry_row(entry: &adw::EntryRow) {
    if let Some(txt) = find_entry_inner_text(entry) {
        txt.emit_activate();
    } else {
        entry.emit_by_name::<()>("entry-activated", &[]);
    }
}

fn find_first_expander_row(root: &gtk::Widget) -> Option<adw::ExpanderRow> {
    if let Ok(row) = root.clone().downcast::<adw::ExpanderRow>() {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_first_expander_row(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_text_view(root: &gtk::Widget) -> Option<gtk::TextView> {
    if let Ok(tv) = root.clone().downcast::<gtk::TextView>() {
        return Some(tv);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_text_view(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

struct TwoPhaseMockExecutor;
impl CommandExecutor for TwoPhaseMockExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let action = invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && *a != "json")
            .cloned()
            .unwrap_or_else(|| "install".to_owned());
        let preview = !is_yes
            && matches!(
                action.as_str(),
                "install" | "remove" | "update" | "rollback"
            );
        if preview {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: action.clone(),
                source: "native".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: format!("{action} preview"),
                changes: vec![PlannedChange {
                    action,
                    name: "demo".to_owned(),
                    version: Some("1.0".to_owned()),
                    source: "native".to_owned(),
                }],
            }));
        }
        let exit_code = if preview { 10 } else { 0 };
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code,
            staged: false,
            reboot_required: false,
            summary: Some(
                (if preview {
                    "Preview complete"
                } else {
                    "Completed"
                })
                .to_owned(),
            ),
        }));
        Ok(Box::new(ScriptedDummyHandle(exit_code)))
    }
}

struct FailingHandle;
impl RunningCommand for FailingHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(DummyHandleCancel)
    }

    fn wait(self: Box<Self>) -> Result<i32, String> {
        Ok(1)
    }
}

struct FailingQueryExecutor;
impl CommandExecutor for FailingQueryExecutor {
    fn spawn(
        &self,
        _invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        on_event(EventEnvelope::now(Event::Error {
            code: "network_unreachable".to_owned(),
            message: "Network unreachable".to_owned(),
            hint: None,
        }));
        on_event(EventEnvelope::now(Event::Done {
            ok: false,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: Some("Failed".to_owned()),
        }));
        Ok(Box::new(FailingHandle))
    }
}

struct DelayedGate {
    pair: std::sync::Mutex<(bool, bool)>,
    cv: std::sync::Condvar,
}

struct DelayedCancel(Arc<DelayedGate>);
impl CancelHandle for DelayedCancel {
    fn cancel(&self) {
        let mut st = self.0.pair.lock().expect("gate lock");
        st.1 = true;
        self.0.cv.notify_all();
    }
}

struct DelayedHandle {
    gate: Arc<DelayedGate>,
    emit_stale: Box<dyn FnMut(EventEnvelope) + Send>,
}
impl RunningCommand for DelayedHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(DelayedCancel(Arc::clone(&self.gate)))
    }

    fn wait(mut self: Box<Self>) -> Result<i32, String> {
        let mut st = self.gate.pair.lock().expect("gate lock");
        while !st.0 && !st.1 {
            let (next, timeout) = self
                .gate
                .cv
                .wait_timeout(st, Duration::from_secs(15))
                .expect("gate wait");
            st = next;
            if timeout.timed_out() {
                break;
            }
        }
        let cancelled = st.1;
        drop(st);

        (self.emit_stale)(EventEnvelope::now(Event::Item {
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "ripgrep".to_owned(),
                version: Some("14.1.0".to_owned()),
                source: "native".to_owned(),
                installed: false,
                summary: Some("Fast line-oriented search tool".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("pkg"),
        }));
        (self.emit_stale)(EventEnvelope::now(Event::Done {
            ok: !cancelled,
            exit_code: if cancelled { 130 } else { 0 },
            staged: false,
            reboot_required: false,
            summary: Some("Listed 1 result(s)".to_owned()),
        }));
        Ok(if cancelled { 130 } else { 0 })
    }
}

struct DelayedSearchExecutor(Arc<DelayedGate>);
impl CommandExecutor for DelayedSearchExecutor {
    fn spawn(
        &self,
        _invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        on_event(EventEnvelope::now(Event::Start {
            command: "search".to_owned(),
            dry_run: false,
            elevated: false,
        }));
        Ok(Box::new(DelayedHandle {
            gate: Arc::clone(&self.0),
            emit_stale: on_event,
        }))
    }
}

fn verify_m1_ux_audit_regressions(base_dir: &Path) {
    verify_f1_f6_f10_confirmation_and_task_centre(base_dir);
    verify_f2_per_view_errors_and_dismissible_banner(base_dir);
    verify_f2_updates_error_not_masked_by_active_filter(base_dir);
    verify_f3_sources_entry_focus_preserved_across_rebuild(base_dir);
    verify_f7_clear_search_ignores_stale_inflight_results(base_dir);
    verify_f7_superseded_search_cancels_and_never_triggers_mutation_refresh(base_dir);
    verify_f9_config_save_error_rollback(base_dir);
    verify_f3_f5_f7_f8_f9_f10_shell_flows(base_dir);
}

#[allow(clippy::too_many_lines)]
fn verify_f1_f6_f10_confirmation_and_task_centre(base_dir: &Path) {
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(TwoPhaseMockExecutor),
        SchedulerConfig::default(),
    ));
    let win = adw::ApplicationWindow::builder()
        .title("Test Window")
        .default_width(1024)
        .default_height(720)
        .build();
    present_and_settle(&win);

    // F1 + F10: Closing Confirmation dialog via dlg.close() cancels awaiting task & frees lock.
    let tid = scheduler.submit(TaskRequest::two_phase(
        "Remove demo".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "remove".into(),
                "demo".into(),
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
                "demo".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::NativeSystem],
        false,
    ));
    for _ in 0..30 {
        flush_events(3);
        if scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == tid && t.state == TaskState::AwaitingConfirmation)
        {
            break;
        }
    }
    let done_flag = Rc::new(Cell::new(None));
    let done_ref = Rc::clone(&done_flag);
    let draft = ConfirmationDraft::from_plan(
        tid,
        ConfirmPlan {
            action: "remove".to_owned(),
            source: "native".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Remove demo".to_owned(),
            changes: (0..18)
                .map(|i| PlannedChange {
                    action: "remove".to_owned(),
                    name: format!("pkg-{i}"),
                    version: Some("1.0".to_owned()),
                    source: "native".to_owned(),
                })
                .collect(),
        },
        None,
        &RpmxConfig::default(),
    );
    dialogs::present_confirmation_dialog(&win, &draft, &scheduler, move |confirmed| {
        done_ref.set(Some(confirmed));
    });
    flush_events(10);

    let dlg = win.visible_dialog().expect("confirmation dialog visible");
    let rm_btn = find_button_by_label(dlg.upcast_ref(), "Remove")
        .expect("F10: expected 'Remove' action verb on Confirmation dialog");
    assert!(
        rm_btn.has_css_class("destructive-action"),
        "F10: destructive remove action must have .destructive-action"
    );
    let mut dlg_labels = Vec::new();
    collect_all_labels(dlg.upcast_ref(), &mut dlg_labels);
    assert!(
        dlg_labels.iter().any(|l| l == "and 3 more changes"),
        "F10: expected overflow row 'and 3 more changes': {dlg_labels:?}"
    );
    let tv = find_toolbar_view(dlg.upcast_ref()).expect("ToolbarView in confirmation dialog");
    assert_eq!(tv.top_bar_style(), adw::ToolbarStyle::Raised);
    assert_eq!(tv.bottom_bar_style(), adw::ToolbarStyle::Raised);

    dlg.close();
    for _ in 0..30 {
        flush_events(3);
        if win.visible_dialog().is_none() {
            break;
        }
    }
    let snap = scheduler.snapshot();
    assert!(
        snap.held_locks.is_empty(),
        "F1: closing dialog must release held locks"
    );
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == tid && t.state == TaskState::Cancelled),
        "F1: closing confirmation dialog must cancel awaiting task"
    );
    assert_eq!(done_flag.get(), Some(false));

    // F10: Roll Back destructive verb
    let rb_tid = scheduler.submit(TaskRequest::two_phase(
        "Rollback #7".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "rollback".into(),
                "7".into(),
            ],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "--yes".into(),
                "rollback".into(),
                "7".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::NativeSystem],
        false,
    ));
    for _ in 0..30 {
        flush_events(3);
        if scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == rb_tid && t.state == TaskState::AwaitingConfirmation)
        {
            break;
        }
    }
    let rb_draft = ConfirmationDraft::from_plan(
        rb_tid,
        ConfirmPlan {
            action: "rollback".to_owned(),
            source: "native".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Rollback #7".to_owned(),
            changes: vec![PlannedChange {
                action: "rollback".to_owned(),
                name: "txn-7".to_owned(),
                version: None,
                source: "native".to_owned(),
            }],
        },
        None,
        &RpmxConfig::default(),
    );
    dialogs::present_confirmation_dialog(&win, &rb_draft, &scheduler, |_| {});
    flush_events(10);
    let rb_dlg = win.visible_dialog().expect("rollback confirmation visible");
    let rollback_btn = find_button_by_label(rb_dlg.upcast_ref(), "Roll Back")
        .expect("F10: expected 'Roll Back' action verb");
    assert!(rollback_btn.has_css_class("destructive-action"));
    rb_dlg.close();
    for _ in 0..30 {
        flush_events(3);
        if win.visible_dialog().is_none() {
            break;
        }
    }

    // F10: sha_row Enter validation + valid Enter submit
    let sha_tid = scheduler.submit(TaskRequest::two_phase(
        "Install tarball".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "install".into(),
                "tool.tar.zst".into(),
            ],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "--yes".into(),
                "install".into(),
                "tool.tar.zst".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::TarballTarget("tool.tar.zst".to_owned())],
        false,
    ));
    for _ in 0..30 {
        flush_events(3);
        if scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == sha_tid && t.state == TaskState::AwaitingConfirmation)
        {
            break;
        }
    }
    let mut sec_cfg = RpmxConfig::default();
    sec_cfg.security.require_sha256 = true;
    let sha_draft = ConfirmationDraft::from_plan(
        sha_tid,
        ConfirmPlan {
            action: "install".to_owned(),
            source: "tarball".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Install tool.tar.zst".to_owned(),
            changes: vec![PlannedChange {
                action: "install".to_owned(),
                name: "tool.tar.zst".to_owned(),
                version: Some("1.0".to_owned()),
                source: "tarball".to_owned(),
            }],
        },
        None,
        &sec_cfg,
    );
    let sha_done = Rc::new(Cell::new(None));
    let sha_done_ref = Rc::clone(&sha_done);
    dialogs::present_confirmation_dialog(&win, &sha_draft, &scheduler, move |c| {
        sha_done_ref.set(Some(c));
    });
    flush_events(10);
    let sha_dlg = win.visible_dialog().expect("tarball confirmation visible");
    let sha_row = find_entry_row_by_title(sha_dlg.upcast_ref(), "SHA256 Checksum (Required)")
        .expect("sha_row in tarball confirmation");
    sha_row.set_text("bad");
    activate_entry_row(&sha_row);
    flush_events(6);
    assert!(win.visible_dialog().is_some());
    sha_row.set_text(&"a".repeat(64));
    activate_entry_row(&sha_row);
    for _ in 0..30 {
        flush_events(3);
        if win.visible_dialog().is_none() {
            break;
        }
    }
    assert_eq!(
        sha_done.get(),
        Some(true),
        "F10: pressing Enter in sha_row must submit valid confirmation"
    );
    assert!(
        win.visible_dialog().is_none(),
        "confirmation dialog should close after valid Enter submit"
    );

    // F6: Concurrent confirmation queue presents second dialog when first closes
    let mut q_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let t1 = scheduler.submit(TaskRequest::two_phase(
        "Update git".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "update".into(),
                "git".into(),
            ],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "--yes".into(),
                "update".into(),
                "git".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::NativeSystem],
        false,
    ));
    let t2 = scheduler.submit(TaskRequest::two_phase(
        "Update krita".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "update".into(),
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
                "update".into(),
                "krita".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::AppImageTarget("krita".to_owned())],
        false,
    ));
    for _ in 0..40 {
        flush_events(3);
        let snap = scheduler.snapshot();
        let ready1 = snap
            .tasks
            .iter()
            .any(|t| t.id == t1 && t.state == TaskState::AwaitingConfirmation);
        let ready2 = snap
            .tasks
            .iter()
            .any(|t| t.id == t2 && t.state == TaskState::AwaitingConfirmation);
        if ready1 && ready2 {
            break;
        }
    }
    q_model.ingest_events(&[
        SchedulerEvent::PlanReady {
            task_id: t1,
            plan: ConfirmPlan {
                action: "update".to_owned(),
                source: "native".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Update git".to_owned(),
                changes: vec![PlannedChange {
                    action: "update".to_owned(),
                    name: "git".to_owned(),
                    version: Some("2.49".to_owned()),
                    source: "native".to_owned(),
                }],
            },
            delta: None,
        },
        SchedulerEvent::PlanReady {
            task_id: t2,
            plan: ConfirmPlan {
                action: "update".to_owned(),
                source: "appimage".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Update krita".to_owned(),
                changes: vec![PlannedChange {
                    action: "update".to_owned(),
                    name: "krita".to_owned(),
                    version: Some("5.2".to_owned()),
                    source: "appimage".to_owned(),
                }],
            },
            delta: None,
        },
    ]);
    let mut app_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(q_model),
            scheduler: Some(Arc::clone(&scheduler)),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f6-queue-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let app_win = app_ctrl.widgets().window.clone();
    present_and_settle(&app_win);
    app_ctrl.emit(AppMsg::RefreshAfterConfirm);
    flush_events(10);
    let first_dlg = app_win.visible_dialog().expect("first confirmation dialog");
    first_dlg.close();
    for _ in 0..35 {
        flush_events(3);
        if app_win.visible_dialog().is_some() {
            break;
        }
    }
    assert!(
        app_win.visible_dialog().is_some(),
        "F6: second queued confirmation dialog must appear after first closes"
    );
    let second_dlg = app_win
        .visible_dialog()
        .expect("second confirmation dialog");
    second_dlg.close();
    for _ in 0..30 {
        flush_events(3);
        if app_win.visible_dialog().is_none() {
            break;
        }
    }
    app_win.close();
    app_ctrl.detach_runtime();

    // F9: Task Centre Cancel updates in place without closing
    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let delayed_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let _slow_tid = delayed_sched.submit(TaskRequest::direct(
        "Slow search".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "search".into(),
                "rg".into(),
            ],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    flush_events(8);
    dialogs::present_task_centre_dialog(&win, &delayed_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre visible");
    let cancel_btn =
        find_button_by_label(tc_dlg.upcast_ref(), "Cancel").expect("Task Centre Cancel button");
    cancel_btn.emit_clicked();
    flush_events(14);
    assert!(
        win.visible_dialog().is_some(),
        "F9: Task Centre must remain open and update in place after Cancel"
    );
    let mut tc_labels = Vec::new();
    collect_all_labels(tc_dlg.upcast_ref(), &mut tc_labels);
    assert!(
        tc_labels.iter().any(|l| l.contains("Cancelled")),
        "F9: Task Centre row must show Cancelled after Cancel: {tc_labels:?}"
    );
    tc_dlg.close();
    flush_events(8);
    win.close();
}

#[allow(clippy::too_many_lines)]
fn verify_f2_per_view_errors_and_dismissible_banner(base_dir: &Path) {
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(FailingQueryExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    model.set_tab(ViewTab::Updates);
    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            initial_tab: Some(ViewTab::Updates),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f2-errors-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    controller.emit(AppMsg::CheckUpdates);
    flush_events(15);
    assert!(
        !find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "System Is Up to Date"
        ),
        "F2: failed update check must NEVER display 'System Is Up to Date'"
    );
    assert!(
        find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "Could Not Check for Updates"
        ),
        "F2: failed update check must show error StatusPage"
    );
    assert!(
        find_button_by_label(controller.widgets().content_stack.upcast_ref(), "Try Again")
            .is_some(),
        "F2: error StatusPage must include Try Again button"
    );
    assert!(controller.widgets().banner.is_revealed());
    assert_eq!(
        controller.widgets().banner.button_label().as_deref(),
        Some("Dismiss"),
        "F2: UiBanner::Error button must be 'Dismiss'"
    );
    controller.emit(AppMsg::BannerAction);
    flush_events(6);
    assert!(
        !controller.widgets().banner.is_revealed(),
        "F2: BannerAction on UiBanner::Error must dismiss banner"
    );

    for (tab, msg, title) in [
        (
            ViewTab::Installed,
            Some(AppMsg::RefreshInstalled),
            "Could Not Load Installed Packages",
        ),
        (
            ViewTab::Browse,
            Some(AppMsg::Search {
                query: "ripgrep".to_owned(),
                provides: false,
                source: None,
            }),
            "Search Failed",
        ),
        (
            ViewTab::Sources,
            Some(AppMsg::RefreshSources),
            "Could Not Load Sources",
        ),
        (
            ViewTab::Activity,
            Some(AppMsg::RefreshHistory),
            "Could Not Load Activity History",
        ),
    ] {
        controller.emit(AppMsg::SelectTab(tab));
        if let Some(m) = msg {
            controller.emit(m);
        }
        flush_events(15);
        assert!(
            find_status_title(controller.widgets().content_stack.upcast_ref(), title),
            "F2: expected error StatusPage '{title}'"
        );
        assert!(
            find_button_by_label(controller.widgets().content_stack.upcast_ref(), "Try Again")
                .is_some(),
            "F2: expected Try Again button on {title}"
        );
    }

    win.close();
    controller.detach_runtime();
}

fn verify_f2_updates_error_not_masked_by_active_filter(base_dir: &Path) {
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(FailingQueryExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let upd_id = TaskId(601);
    model.set_active_updates_task(Some(upd_id));
    model.ingest_events(&[
        SchedulerEvent::Error {
            task_id: upd_id,
            code: "network_unreachable".to_owned(),
            message: "Network unreachable".to_owned(),
            hint: None,
        },
        SchedulerEvent::Finished {
            task_id: upd_id,
            state: TaskState::Failed,
            exit_code: 1,
            staged: false,
            reboot_required: false,
            summary: Some("Failed".to_owned()),
        },
    ]);
    model.set_updates_filter("mesa");
    model.set_tab(ViewTab::Updates);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(scheduler),
            initial_tab: Some(ViewTab::Updates),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f2-filter-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    assert!(
        find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "Could Not Check for Updates"
        ),
        "F2: Updates error with non-empty filter must still render 'Could Not Check for Updates'"
    );
    assert!(
        !find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "No Matching Updates"
        ),
        "F2: Updates error must never be masked by 'No Matching Updates'"
    );
    assert!(
        find_button_by_label(controller.widgets().content_stack.upcast_ref(), "Try Again")
            .is_some(),
        "F2: Updates error with active filter must include 'Try Again' button"
    );

    win.close();
    controller.detach_runtime();
}

#[allow(clippy::too_many_lines)]
fn verify_f3_sources_entry_focus_preserved_across_rebuild(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-sources-focus");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = seed_demo_model(&icon_dir);
    model.set_tab(ViewTab::Sources);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(scheduler),
            initial_tab: Some(ViewTab::Sources),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("sources-focus-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    let name_entry = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "sources-name-entry",
    )
    .and_then(|w| w.downcast::<adw::EntryRow>().ok())
    .expect("Sources name_entry");
    let name_text = find_entry_inner_text(&name_entry).expect("name_entry inner GtkText");
    name_text.grab_focus();
    name_entry.set_text("atim/lazygit");
    flush_events(6);
    assert!(
        name_text.is_focus(),
        "precondition: Sources name_entry inner GtkText must be focused"
    );

    controller.emit(AppMsg::RefreshSources);
    flush_events(12);
    assert!(
        name_text.is_focus(),
        "F3: Sources name_entry must retain is_focus() across F5 rebuilds without jumping into AdwComboRow popover"
    );

    controller.emit(AppMsg::MoveSourcePriority { index: 0, delta: 1 });
    flush_events(10);
    assert!(
        name_text.is_focus(),
        "F3: Sources name_entry must retain is_focus() across priority move rebuilds"
    );

    let uri_entry = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "sources-uri-entry",
    )
    .and_then(|w| w.downcast::<adw::EntryRow>().ok())
    .expect("Sources uri_entry");
    let uri_text = find_entry_inner_text(&uri_entry).expect("uri_entry inner GtkText");
    uri_text.grab_focus();
    uri_entry.set_text("https://example.com");
    flush_events(6);
    assert!(
        uri_text.is_focus(),
        "precondition: Sources uri_entry inner GtkText must be focused"
    );

    controller.emit(AppMsg::RefreshSources);
    flush_events(12);
    assert!(
        uri_text.is_focus(),
        "F3: Sources uri_entry must retain is_focus() across F5 rebuilds without jumping into AdwComboRow popover"
    );

    controller.emit(AppMsg::MoveSourcePriority {
        index: 1,
        delta: -1,
    });
    flush_events(10);
    assert!(
        uri_text.is_focus(),
        "F3: Sources uri_entry must retain is_focus() across priority move rebuilds"
    );

    let dn0 = find_widget_by_name(controller.widgets().content_box.upcast_ref(), "prio-dn:0")
        .expect("prio-dn:0");
    dn0.grab_focus();
    flush_events(4);
    dn0.downcast::<gtk::Button>()
        .expect("prio-dn:0 gtk::Button")
        .emit_clicked();
    flush_events(10);
    let moved_dn = gtk::prelude::RootExt::focus(&win)
        .map(|w| w.widget_name().to_string())
        .unwrap_or_default();
    assert_eq!(
        moved_dn, "prio-dn:1",
        "F3: focus must follow moved priority row (got '{moved_dn}')"
    );

    let up1 = find_widget_by_name(controller.widgets().content_box.upcast_ref(), "prio-up:1")
        .expect("prio-up:1");
    up1.grab_focus();
    flush_events(4);
    up1.downcast::<gtk::Button>()
        .expect("prio-up:1 gtk::Button")
        .emit_clicked();
    flush_events(10);
    let moved_up = gtk::prelude::RootExt::focus(&win)
        .map(|w| w.widget_name().to_string())
        .unwrap_or_default();
    assert_eq!(
        moved_up, "prio-dn:0",
        "F3: prio-up:1 move to index 0 must focus prio-dn:0 (got '{moved_up}')"
    );

    win.close();
    controller.detach_runtime();
}

fn verify_f7_clear_search_ignores_stale_inflight_results(base_dir: &Path) {
    use std::sync::{Condvar, Mutex};

    let gate = Arc::new(DelayedGate {
        pair: Mutex::new((false, false)),
        cv: Condvar::new(),
    });
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.insert_components(vec![AppStreamComponent {
        id: "org.example.Demo".to_owned(),
        pkgname: Some("demo".to_owned()),
        name: "Demo".to_owned(),
        summary: Some("Demo tool".to_owned()),
        categories: vec!["Development".to_owned()],
        ..Default::default()
    }]);
    model.set_catalog(catalog);
    model.set_tab(ViewTab::Browse);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            initial_tab: Some(ViewTab::Browse),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f7-clear-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    controller.widgets().search_entry.set_text("ripgrep");
    controller.emit(AppMsg::Search {
        query: "ripgrep".to_owned(),
        provides: false,
        source: None,
    });
    for _ in 0..30 {
        flush_events(2);
        if controller.model().state().is_browse_loading() {
            break;
        }
    }
    assert!(
        controller.model().state().is_browse_loading(),
        "precondition: search task should be in-flight"
    );

    // Clear via search_entry (triggers ClearSearchIfSearched).
    controller.widgets().search_entry.set_text("");
    flush_events(6);
    assert!(
        find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "Browse and Search Packages"
        ),
        "clearing search should immediately restore Day-1 Browse chips"
    );

    // Release delayed search task if it wasn't cancelled yet, then flush events.
    {
        let mut st = gate.pair.lock().expect("gate lock");
        st.0 = true;
        gate.cv.notify_all();
    }
    flush_events(20);

    assert_eq!(
        controller.model().state().browse_total_items(),
        0,
        "F7: stale in-flight search items must not repopulate Browse after clear"
    );
    assert!(
        !controller.model().state().browse_has_searched(),
        "F7: browse_has_searched must remain false after stale search finishes"
    );
    assert!(
        find_status_title(
            controller.widgets().content_stack.upcast_ref(),
            "Browse and Search Packages"
        ),
        "F7: Day-1 Browse chips must remain intact after stale search completes"
    );
    assert!(
        find_button_by_label(
            controller.widgets().content_stack.upcast_ref(),
            "Development"
        )
        .is_some(),
        "F7: Day-1 category chip must still be rendered"
    );

    win.close();
    controller.detach_runtime();
}

fn verify_f7_superseded_search_cancels_and_never_triggers_mutation_refresh(base_dir: &Path) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    let gate = Arc::new(RaceGate {
        release_first: Mutex::new(false),
        cv: Condvar::new(),
        first_cancelled: AtomicBool::new(false),
        spawns: AtomicUsize::new(0),
    });
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(RaceSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    model.set_tab(ViewTab::Browse);
    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            initial_tab: Some(ViewTab::Browse),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f7-clear-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    controller.emit(AppMsg::Search {
        query: "ripgrep".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(6);
    controller.emit(AppMsg::Search {
        query: "fd".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(8);

    assert!(
        gate.first_cancelled.load(Ordering::SeqCst),
        "F7: superseding search must cancel prior active_browse_task"
    );

    {
        let mut rel = gate.release_first.lock().expect("race lock");
        *rel = true;
        gate.cv.notify_all();
    }
    flush_events(20);

    let tasks = scheduler.snapshot().tasks;
    assert!(
        !tasks.iter().any(|t| t.label == "Check updates"),
        "F7: superseded search finishing Succeeded must NOT trigger refresh_lists_after_mutation"
    );
    assert_eq!(
        controller.model().state().banner(),
        &UiBanner::None,
        "F7: superseded search must not set Success banner"
    );

    win.close();
    controller.detach_runtime();
}

struct RaceGate {
    release_first: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
    first_cancelled: std::sync::atomic::AtomicBool,
    spawns: std::sync::atomic::AtomicUsize,
}

struct RaceCancel(Arc<RaceGate>, bool);
impl CancelHandle for RaceCancel {
    fn cancel(&self) {
        if self.1 {
            self.0
                .first_cancelled
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

struct RaceHandle {
    gate: Arc<RaceGate>,
    is_first: bool,
    emit: Box<dyn FnMut(EventEnvelope) + Send>,
}
impl RunningCommand for RaceHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(RaceCancel(Arc::clone(&self.gate), self.is_first))
    }

    fn wait(mut self: Box<Self>) -> Result<i32, String> {
        if self.is_first {
            let mut rel = self.gate.release_first.lock().expect("race lock");
            while !*rel {
                let (next, to) = self
                    .gate
                    .cv
                    .wait_timeout(rel, Duration::from_secs(15))
                    .expect("race wait");
                rel = next;
                if to.timed_out() {
                    break;
                }
            }
        }
        (self.emit)(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: Some(if self.is_first {
                "Listed 6 result(s)".to_owned()
            } else {
                "Listed 1 result(s)".to_owned()
            }),
        }));
        Ok(0)
    }
}

struct RaceSearchExecutor(Arc<RaceGate>);
impl CommandExecutor for RaceSearchExecutor {
    fn spawn(
        &self,
        _invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        let idx = self
            .0
            .spawns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        on_event(EventEnvelope::now(Event::Start {
            command: "search".to_owned(),
            dry_run: false,
            elevated: false,
        }));
        Ok(Box::new(RaceHandle {
            gate: Arc::clone(&self.0),
            is_first: idx == 0,
            emit: on_event,
        }))
    }
}

fn verify_f9_config_save_error_rollback(base_dir: &Path) {
    let blocker = base_dir.join("unwritable-config-parent");
    fs::write(&blocker, b"not-a-directory").expect("write config blocker file");
    let unwritable_cfg = blocker.join("config.toml");

    let icon_dir = base_dir.join("icons-save-err");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = seed_demo_model(&icon_dir);
    model.set_tab(ViewTab::Sources);
    let initial_priority = model.config().priority.clone();
    let initial_ignored = model.config().updates.ignored.clone();

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(scheduler),
            initial_tab: Some(ViewTab::Sources),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(unwritable_cfg),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    // 1. MoveSourcePriority save failure rolls back order, shows error banner, keeps focus at index 0.
    let dn0 = find_widget_by_name(controller.widgets().content_box.upcast_ref(), "prio-dn:0")
        .expect("prio-dn:0 button");
    dn0.grab_focus();
    flush_events(4);
    dn0.downcast::<gtk::Button>()
        .expect("prio-dn:0 button")
        .emit_clicked();
    flush_events(10);

    assert_eq!(
        controller.model().state().config().priority,
        initial_priority,
        "F9: failed config save must roll back MoveSourcePriority"
    );
    assert!(
        controller.widgets().banner.is_revealed(),
        "F9: failed config save must reveal error banner"
    );
    assert!(
        matches!(
            controller.model().state().banner(),
            UiBanner::Error { code, .. } if code == "config_save_failed"
        ),
        "F9: expected config_save_failed banner on MoveSourcePriority error"
    );
    let focused_after_err = gtk::prelude::RootExt::focus(&win)
        .map(|w| w.widget_name().to_string())
        .unwrap_or_default();
    assert_eq!(
        focused_after_err, "prio-dn:0",
        "F3/F9: failed MoveSourcePriority must keep focus at original index (got '{focused_after_err}')"
    );

    // Dismiss banner, switch to Updates, and verify IgnoreUpdate save failure rolls back too.
    controller.emit(AppMsg::BannerAction);
    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);
    let before_updates = controller.model().state().updates_items().len();
    controller.emit(AppMsg::IgnoreUpdate("ripgrep".to_owned()));
    flush_events(10);
    assert_eq!(
        controller.model().state().config().updates.ignored,
        initial_ignored,
        "F9: failed config save must roll back IgnoreUpdate"
    );
    assert_eq!(
        controller.model().state().updates_items().len(),
        before_updates,
        "F9: failed IgnoreUpdate must not drop update from visible list"
    );
    assert!(
        matches!(
            controller.model().state().banner(),
            UiBanner::Error { code, .. } if code == "config_save_failed"
        ),
        "F9: expected config_save_failed banner on IgnoreUpdate error"
    );

    win.close();
    controller.detach_runtime();
}

#[allow(clippy::too_many_lines)]
fn verify_f3_f5_f7_f8_f9_f10_shell_flows(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-shell");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));

    // F8 + F9: unqueried Dashboard displays '—' & does not show 'Up to Date', transient --offline shows 'Go Online'
    let fresh_model = GuiModel::new_with_startup(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        None,
        true,
    );
    let mut fresh_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(fresh_model),
            scheduler: Some(Arc::clone(&scheduler)),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("fresh-offline-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let fresh_win = fresh_ctrl.widgets().window.clone();
    fresh_win.set_default_size(1024, 720);
    present_and_settle(&fresh_win);
    let mut fresh_labels = Vec::new();
    collect_all_labels(
        fresh_ctrl.widgets().content_box.upcast_ref(),
        &mut fresh_labels,
    );
    assert!(
        !fresh_labels.iter().any(|l| l == "Up to Date"),
        "F8: unqueried Dashboard must not show 'Up to Date': {fresh_labels:?}"
    );
    assert!(
        fresh_labels.iter().any(|l| l == "—"),
        "F8: unqueried Dashboard must display '—': {fresh_labels:?}"
    );
    assert_eq!(
        fresh_ctrl.widgets().banner.button_label().as_deref(),
        Some("Go Online")
    );
    fresh_ctrl.emit(AppMsg::BannerAction);
    flush_events(6);
    assert!(!fresh_ctrl.widgets().banner.is_revealed());
    fresh_win.close();
    fresh_ctrl.detach_runtime();

    // Shell flows with seeded model + isolated config_path
    let mut model = seed_demo_model(&icon_dir);
    let hist_id = TaskId(77);
    model.set_active_history_task(Some(hist_id));
    let many_history: Vec<SchedulerEvent> = (0..45)
        .map(|i| SchedulerEvent::Item {
            task_id: hist_id,
            kind: "history-entry".to_owned(),
            data: serde_json::to_value(HistoryRecord {
                id: format!("h-{i}"),
                timestamp: Some("2026-12-03 02:00".to_owned()),
                command: format!("install pkg-{i}"),
                summary: Some(format!("Installed pkg-{i}")),
                source: None,
                rollback_id: None,
            })
            .expect("hist"),
        })
        .collect();
    model.ingest_events(&many_history);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("shell-flows-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    // F9: Installed exposes Refresh button
    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(8);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Refresh").is_some(),
        "F9: populated Installed page must expose Refresh button"
    );

    // F7: Browse results expose Clear button, and clearing search_entry returns to Day-1
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(8);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Clear").is_some(),
        "F7: Browse results must have Clear button"
    );
    controller.widgets().search_entry.set_text("pkg");
    flush_events(4);
    controller.widgets().search_entry.set_text("");
    flush_events(8);
    assert!(
        !controller.model().state().browse_has_searched(),
        "F7: clearing search_entry to empty must return to Day-1 Browse state"
    );

    // F3: Updates ExpanderRow expanded state survives background detect event; ignore focus preserved; Check Again disabled while loading
    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    let exp = find_first_expander_row(controller.widgets().content_box.upcast_ref())
        .expect("ExpanderRow on Updates");
    exp.set_expanded(true);
    flush_events(4);
    assert!(exp.is_expanded());
    let _ = scheduler.submit(TaskRequest::direct(
        "Background detect".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["--output".into(), "json".into(), "detect".into()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    flush_events(12);
    let exp_after = find_first_expander_row(controller.widgets().content_box.upcast_ref())
        .expect("ExpanderRow on Updates after background event");
    assert!(
        exp_after.is_expanded(),
        "F3: ExpanderRow expanded state must survive unrelated background events"
    );

    let ign0 = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "ignore-btn:0",
    )
    .expect("ignore-btn:0 on Updates");
    ign0.grab_focus();
    flush_events(4);
    ign0.downcast::<gtk::Button>()
        .expect("ignore-btn:0 button")
        .emit_clicked();
    flush_events(10);
    let focused_ign = gtk::prelude::RootExt::focus(&win)
        .map(|w| w.widget_name().to_string())
        .unwrap_or_default();
    assert_eq!(
        focused_ign, "ignore-btn:0",
        "F3: focus must remain on next ignore button after ignoring a row"
    );

    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let slow_upd_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let mut loading_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    loading_model.set_tab(ViewTab::Dashboard);
    let mut loading_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(loading_model),
            scheduler: Some(Arc::clone(&slow_upd_sched)),
            initial_tab: Some(ViewTab::Dashboard),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("loading-dash-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let loading_win = loading_ctrl.widgets().window.clone();
    present_and_settle(&loading_win);
    loading_ctrl.emit(AppMsg::CheckUpdates);
    flush_events(6);
    let chk_btn = find_button_by_label(
        loading_ctrl.widgets().content_box.upcast_ref(),
        "Check Updates",
    )
    .expect("Dashboard Check Updates button");
    assert!(
        !chk_btn.is_sensitive(),
        "F9: Check Updates must be disabled while updates are loading"
    );
    {
        let mut st = gate.pair.lock().expect("gate lock");
        st.0 = true;
        gate.cv.notify_all();
    }
    flush_events(10);
    loading_win.close();
    loading_ctrl.detach_runtime();

    // F3 + F10: Sources form input survives background events, Enter submits, prio-dn:0 exists
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    let src_name = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "sources-name-entry",
    )
    .and_then(|w| w.downcast::<adw::EntryRow>().ok())
    .expect("Sources name_entry");
    src_name.set_text("atim/lazygit");
    let _ = scheduler.submit(TaskRequest::direct(
        "Background detect sources".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["--output".into(), "json".into(), "detect".into()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    flush_events(12);
    assert_eq!(
        src_name.text().as_str(),
        "atim/lazygit",
        "F3: Sources form input must survive background scheduler events"
    );
    assert!(
        find_widget_by_name(controller.widgets().content_box.upcast_ref(), "prio-dn:0").is_some(),
        "F3: priority button must have deterministic widget_name 'prio-dn:0'"
    );
    activate_entry_row(&src_name);
    flush_events(12);
    assert!(
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.label.contains("Add source")),
        "F10: pressing Enter in Sources name_entry must submit Add source task"
    );

    // F9: Activity empty placeholder + >40 truncation + Diagnostics & Feedback label
    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    let diag_btn = find_button_by_label(
        controller.widgets().content_box.upcast_ref(),
        "Diagnostics & Feedback",
    )
    .expect("F9: Activity diagnostics button label must be 'Diagnostics & Feedback' without trailing ellipsis");
    let diag_lbl = diag_btn
        .child()
        .and_downcast::<gtk::Label>()
        .expect("Diagnostics & Feedback button label");
    assert!(
        !diag_lbl.wraps() && diag_lbl.layout().line_count() == 1,
        "F2: Diagnostics & Feedback must stay single-line at desktop width (wraps={}, lines={})",
        diag_lbl.wraps(),
        diag_lbl.layout().line_count()
    );
    let mut act_trunc_labels = Vec::new();
    collect_all_labels(
        controller.widgets().content_box.upcast_ref(),
        &mut act_trunc_labels,
    );
    assert!(
        act_trunc_labels
            .iter()
            .any(|l| l.contains("Showing most recent 40 of 45")),
        "F9: Activity history > 40 must show truncation indicator: {act_trunc_labels:?}"
    );
    let act_tv =
        find_text_view(controller.widgets().content_box.upcast_ref()).expect("Activity TextView");
    let buf = act_tv.buffer();
    let txt = buf.text(&buf.start_iter(), &buf.end_iter(), false);
    assert!(
        !txt.trim().is_empty(),
        "F9: Activity log view should not be blank when empty"
    );

    // F9: Enable Timer with interval=0 shows validation hint instead of clamping
    let zero_interval = adw::SpinRow::with_range(0.0, 1440.0, 15.0);
    zero_interval.set_value(0.0);
    let timer_row = dialogs::build_timer_row(&zero_interval);
    flush_events(8);
    let enable_btn =
        find_button_by_label(timer_row.upcast_ref(), "Enable Timer").expect("Enable Timer btn");
    enable_btn.set_sensitive(true);
    enable_btn.emit_clicked();
    flush_events(4);
    let timer_sub = timer_row.subtitle().unwrap_or_default().to_string();
    assert!(
        timer_sub.contains("Check Interval is 0"),
        "F9: Enable Timer with interval=0 must show validation hint instead of clamping: {timer_sub}"
    );

    // F5: Collapsed 360x700 sidebar does not yank on background events, activating selected row opens content
    win.set_default_size(360, 700);
    let mut f5_ctrl = None;
    let f5_collapsed = wait_for_condition(Duration::from_secs(2), || {
        controller.widgets().split_view.is_collapsed()
    });
    if !f5_collapsed {
        win.close();
        controller.detach_runtime();
        flush_events(6);
        let c = AppModel::builder()
            .launch(AppInit {
                headless_smoke: false,
                model: Some(seed_demo_model(&base_dir.join("icons-f5"))),
                scheduler: Some(Arc::clone(&scheduler)),
                icon_cache_dirs: Some(vec![base_dir.join("icons-f5")]),
                skip_startup_queries: true,
                config_path: Some(base_dir.join("m1-f5-config.toml")),
                cache_dir: Some(base_dir.join("cache-f5")),
                ..Default::default()
            })
            .detach();
        let w = c.widgets().window.clone();
        w.set_default_size(360, 700);
        present_and_settle(&w);
        assert!(
            wait_for_condition(Duration::from_secs(5), || {
                c.widgets().split_view.is_collapsed()
            }),
            "F5: 360x700 must collapse split_view"
        );
        f5_ctrl = Some(c);
    }
    let active_f5 = f5_ctrl.as_ref().unwrap_or(&controller);
    active_f5.widgets().split_view.set_show_content(false);
    flush_events(6);
    assert!(
        !active_f5.widgets().split_view.shows_content(),
        "precondition: set_show_content(false) should show sidebar"
    );
    let _ = scheduler.submit(TaskRequest::direct(
        "Background check mobile".to_owned(),
        CommandInvocation {
            program: "rpmx".into(),
            args: vec!["--output".into(), "json".into(), "detect".into()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    flush_events(12);
    assert!(
        !active_f5.widgets().split_view.shows_content(),
        "F5: background events must NOT yank mobile user off sidebar"
    );
    let selected_row = active_f5
        .widgets()
        .nav_list
        .selected_row()
        .expect("selected nav row");
    selected_row.emit_activate();
    flush_events(8);
    assert!(
        active_f5.widgets().split_view.shows_content(),
        "F5: activating already-selected sidebar row must reveal content"
    );

    if let Some(mut c) = f5_ctrl {
        c.widgets().window.close();
        c.detach_runtime();
    } else {
        win.close();
        controller.detach_runtime();
    }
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

fn has_flowbox_descendant(root: &gtk::Widget) -> bool {
    if root.is::<gtk::FlowBox>() {
        return true;
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if has_flowbox_descendant(&c) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

fn find_action_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::ActionRow> {
    if let Ok(row) = root.clone().downcast::<adw::ActionRow>()
        && row.title() == title
    {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_action_row_by_title(&c, title) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn has_scrolled_ancestor(widget: &gtk::Widget) -> bool {
    let mut cur = widget.parent();
    while let Some(p) = cur {
        if p.is::<gtk::ScrolledWindow>() {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn has_clamp_ancestor(widget: &gtk::Widget, max_size: i32) -> bool {
    let mut cur = widget.parent();
    while let Some(p) = cur {
        if let Ok(clamp) = p.clone().downcast::<adw::Clamp>()
            && clamp.maximum_size() == max_size
        {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn find_first_status_page(root: &gtk::Widget) -> Option<adw::StatusPage> {
    if let Ok(sp) = root.clone().downcast::<adw::StatusPage>() {
        return Some(sp);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_first_status_page(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_first_scrolled_window(root: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
    if let Ok(sw) = root.clone().downcast::<gtk::ScrolledWindow>() {
        return Some(sw);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_first_scrolled_window(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_first_grid(root: &gtk::Widget) -> Option<gtk::Grid> {
    if let Ok(g) = root.clone().downcast::<gtk::Grid>() {
        return Some(g);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_first_grid(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

#[allow(clippy::too_many_lines)]
fn verify_m2_polish_regressions(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let model = seed_demo_model(&icon_dir);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    // F11 + F15: Dashboard has zero FlowBox, Clamp(860), activatable Mirror Policy row, pill margins
    assert!(
        !has_flowbox_descendant(win.upcast_ref()),
        "F11: Dashboard must not use gtk::FlowBox"
    );
    assert!(
        has_clamp_ancestor(controller.widgets().content_box.upcast_ref(), 860),
        "F15: content_box must be wrapped in adw::Clamp(maximum_size=860)"
    );
    let mirror_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "Mirror Policy & Resolution Order",
    )
    .expect("Mirror Policy row");
    assert!(
        mirror_row.activatable_widget().is_some(),
        "F11: single-action Mirror Policy row must set activatable_widget"
    );
    let mirror_lb =
        find_ancestor_listbox(mirror_row.upcast_ref()).expect("Mirror Policy boxed list");
    let dash_src_pill =
        find_all_matching(mirror_lb.upcast_ref(), |w| w.has_css_class("rpmx-pill-tag"))
            .into_iter()
            .next()
            .expect("Dashboard source resolution pills must sit inside Mirror Policy boxed list");
    assert!(dash_src_pill.is_visible());
    let install_local_btn = find_button_by_label(
        controller.widgets().content_box.upcast_ref(),
        "Install Local File…",
    )
    .expect("Dashboard Install Local File button");
    let mirror_lb_x = mirror_lb
        .compute_bounds(&controller.widgets().content_box)
        .expect("Mirror Policy boxed list bounds")
        .x();
    let install_local_x = install_local_btn
        .compute_bounds(&controller.widgets().content_box)
        .expect("Install Local File button bounds")
        .x();
    assert!(
        (install_local_x - mirror_lb_x).abs() <= 1.0,
        "Dashboard Install Local File button (x={install_local_x}) must align flush with Mirror Policy card left edge (x={mirror_lb_x})"
    );
    let pill_btn = controller
        .widgets()
        .pill_label
        .parent()
        .and_then(|p| p.parent())
        .expect("pill_btn");
    assert_eq!(
        pill_btn.margin_start(),
        12,
        "F15: pill_btn must have 12px outer start margin"
    );

    // F16 + F18: Installed has no destructive-action on Remove, list_filter_bar is GtkSearchBar, Ctrl+F stays on Installed
    controller.emit(AppMsg::ViewportCollapsed(false));
    flush_events(10);
    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(10);
    let rm_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Remove")
        .expect("Installed Remove button");
    assert!(
        !rm_btn.has_css_class("destructive-action"),
        "F16: Installed per-row Remove buttons must not use .destructive-action"
    );
    assert!(
        controller
            .widgets()
            .list_filter_bar
            .upcast_ref::<gtk::Widget>()
            .is::<gtk::SearchBar>(),
        "F15: list_filter_bar must be a gtk::SearchBar"
    );
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(
        controller.model().state().tab(),
        ViewTab::Installed,
        "F18: Ctrl+F on populated Installed must keep focus on Installed filter"
    );

    // F16: ExpanderRow suffix order [SourcePill] [Action]
    let exp = find_first_expander_row(controller.widgets().content_box.upcast_ref())
        .expect("Installed ExpanderRow");
    let source_pill = find_all_matching(exp.upcast_ref(), |w| w.has_css_class("rpmx-pill-tag"))
        .into_iter()
        .next()
        .expect("source_pill inside ExpanderRow");
    let (_, pill_bounds) = source_pill
        .compute_bounds(&exp)
        .map(|b| (true, b))
        .expect("pill bounds");
    let (_, btn_bounds) = rm_btn
        .compute_bounds(&exp)
        .map(|b| (true, b))
        .expect("rm_btn bounds");
    assert!(
        pill_bounds.x() < btn_bounds.x(),
        "F16: source_pill (x={}) must appear to the left of action button (x={})",
        pill_bounds.x(),
        btn_bounds.x()
    );

    // F12 + F17: Sources tooltips, Presentation role on decorative icons, provider placeholders & error clear on edit
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    for idx in 0..7 {
        let dn = find_widget_by_name(
            controller.widgets().content_box.upcast_ref(),
            &format!("prio-dn:{idx}"),
        )
        .expect("prio-dn button");
        let tip = dn
            .tooltip_text()
            .expect("F12: prio-dn button must have tooltip_text");
        assert!(
            tip.starts_with("Move "),
            "unexpected prio-dn tooltip: {tip}"
        );
    }
    let up1 = find_widget_by_name(controller.widgets().content_box.upcast_ref(), "prio-up:1")
        .expect("prio-up:1");
    assert!(
        up1.tooltip_text()
            .is_some_and(|t| t.starts_with("Move ") && t.ends_with(" up")),
        "F12: prio-up button must have human tooltip"
    );
    let icon_frames = find_all_matching(controller.widgets().content_box.upcast_ref(), |w| {
        w.has_css_class("rpmx-icon-frame")
    });
    assert_ne!(icon_frames, [] as [gtk::Widget; 0]);
    for frame in icon_frames {
        let img = frame.first_child().expect("icon inside rpmx-icon-frame");
        assert_eq!(
            img.accessible_role(),
            gtk::AccessibleRole::Presentation,
            "F12: decorative icon_frame image must have AccessibleRole::Presentation"
        );
    }

    // F17: Add Repository switches provider description/title & clears .error on edit
    let src_combo = find_all_matching(controller.widgets().content_box.upcast_ref(), |w| {
        w.is::<adw::ComboRow>()
    })
    .into_iter()
    .find_map(|w| w.downcast::<adw::ComboRow>().ok())
    .expect("Add Repository Source Provider ComboRow");
    src_combo.set_selected(2); // Flatpak
    flush_events(4);
    let src_name_row = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "sources-name-entry",
    )
    .and_then(|w| w.downcast::<adw::EntryRow>().ok())
    .expect("sources-name-entry");
    assert_eq!(
        src_name_row.title(),
        "Flatpak Remote Name",
        "F17: Add Repository must update field title for Flatpak"
    );
    let add_src_btn =
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Add Source")
            .expect("Add Source button");
    add_src_btn.emit_clicked();
    flush_events(4);
    assert!(
        src_name_row.has_css_class("error"),
        "F12: empty Add Repository submit must mark EntryRow with .error"
    );
    src_name_row.set_text("flathub");
    flush_events(4);
    assert!(
        !src_name_row.has_css_class("error"),
        "F12: editing sources-name-entry must clear .error CSS class"
    );

    // F11 + F14: Browse zero-results StatusPage has NO ScrolledWindow ancestor and no FlowBox
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(
        !has_flowbox_descendant(win.upcast_ref()),
        "F11: Day-1 Browse category cards must not use gtk::FlowBox"
    );
    let sp = find_first_status_page(controller.widgets().content_stack.upcast_ref())
        .expect("Day-1 Browse StatusPage");
    assert!(
        !has_scrolled_ancestor(sp.upcast_ref()),
        "F14: full-page adw::StatusPage must not be nested inside GtkScrolledWindow"
    );
    let dev_chip = find_button_by_label(
        controller.widgets().content_stack.upcast_ref(),
        "Development",
    )
    .expect("Development category chip");
    let cat_icon = find_all_matching(
        dev_chip.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::Image>,
    )
    .into_iter()
    .next()
    .expect("category card icon");
    assert_eq!(
        cat_icon.accessible_role(),
        gtk::AccessibleRole::Presentation,
        "F12: category card icon must be Presentation"
    );

    // F15 + F18: Updates filter bar visible when populated; Ctrl+F keeps Updates filter focused; Ctrl+F on Dashboard switches to Browse
    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);
    assert!(
        controller.widgets().list_filter_bar.is_visible()
            && controller.widgets().list_filter_bar.is_search_mode(),
        "F15: list_filter_bar must be visible & in search_mode on populated Updates"
    );
    let upd_exp = find_first_expander_row(controller.widgets().content_box.upcast_ref())
        .expect("Updates ExpanderRow");
    let upd_pill = find_all_matching(upd_exp.upcast_ref(), |w| w.has_css_class("rpmx-pill-tag"))
        .into_iter()
        .next()
        .expect("source_pill in Updates ExpanderRow");
    let ign_btn = find_button_by_label(upd_exp.upcast_ref(), "Ignore").expect("Ignore button");
    assert!(
        upd_pill.compute_bounds(&upd_exp).expect("b1").x()
            < ign_btn.compute_bounds(&upd_exp).expect("b2").x(),
        "F16: Updates ExpanderRow must place source_pill before action buttons"
    );
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(
        controller.model().state().tab(),
        ViewTab::Updates,
        "F18: Ctrl+F on populated Updates must stay on Updates"
    );
    let lf_text = find_all_matching(controller.widgets().list_filter_bar.upcast_ref(), |w| {
        w.is::<gtk::Text>()
    })
    .into_iter()
    .next()
    .expect("list_filter_entry GtkText");
    assert!(
        lf_text.is_focus(),
        "F18: Ctrl+F on populated Updates must focus list_filter_entry"
    );

    // F18: Ctrl+F on Dashboard switches to Browse and focuses search_entry
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(8);
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(
        controller.model().state().tab(),
        ViewTab::Browse,
        "F18: Ctrl+F on Dashboard must switch to Browse"
    );
    let se_text = find_all_matching(controller.widgets().search_bar.upcast_ref(), |w| {
        w.is::<gtk::Text>()
    })
    .into_iter()
    .next()
    .expect("search_entry GtkText");
    assert!(
        se_text.is_focus(),
        "F18: Ctrl+F on Dashboard must focus search_entry after switching to Browse"
    );

    // F11: Activity informational row is not focusable and has no FlowBox
    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    assert!(
        !has_flowbox_descendant(win.upcast_ref()),
        "F11: Activity action bar must not use gtk::FlowBox"
    );

    // F16 + F15: Compact 320x700 switches Dashboard stat strip to 2x2 gtk::Grid & shrinks pill_progress
    // Launch a fresh window sized 320x700 before present() so WM-less Xvfb cannot ignore post-present shrinks.
    let f16_icon_dir = base_dir.join("icons-m2-f16");
    let _ = fs::create_dir_all(&f16_icon_dir);
    let mut f16_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_demo_model(&f16_icon_dir)),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![f16_icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-f16-config.toml")),
            cache_dir: Some(base_dir.join("cache-f16")),
            ..Default::default()
        })
        .detach();
    let f16_win = f16_ctrl.widgets().window.clone();
    f16_win.set_default_size(320, 700);
    present_and_settle(&f16_win);
    assert!(
        wait_for_condition(Duration::from_secs(5), || {
            f16_ctrl.widgets().split_view.is_collapsed()
                && f16_ctrl.model().state().is_stat_strip_compact()
                && f16_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Compact
        }),
        "F16: 320x700 must collapse split_view and reach LayoutMode::Compact (width={}, collapsed={}, layout={:?})",
        f16_win.width(),
        f16_ctrl.widgets().split_view.is_collapsed(),
        f16_ctrl.model().state().layout()
    );
    let grid = find_first_grid(f16_ctrl.widgets().content_box.upcast_ref())
        .expect("Dashboard stat strip must use gtk::Grid");
    let cell = grid.child_at(1, 1);
    assert!(
        cell.is_some(),
        "F16: Compact Dashboard stat strip must arrange cells in 2x2 grid (cell (1,1) present)"
    );
    assert!(
        f16_ctrl.widgets().pill_progress.width_request() < 110,
        "F15: Compact mode must shrink pill_progress width_request ({})",
        f16_ctrl.widgets().pill_progress.width_request()
    );
    f16_ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let (src_min_w, _, _, _) = f16_ctrl
        .widgets()
        .content_box
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(
        src_min_w <= 320,
        "F16: Compact Sources min width {src_min_w} exceeds 320px"
    );
    f16_win.close();
    f16_ctrl.detach_runtime();
    flush_events(6);

    // F17 + F12: 4-page Preferences, openSUSE Sage swatch sync, Default button sensitivity, Ignored error clear on edit
    win.set_default_size(1024, 720);
    flush_events(10);
    let mut cfg_snap = controller.model().state().config().clone();
    cfg_snap.ui.theme = rpmx_core::config::UiTheme::Distro;
    cfg_snap.ui.accent_color = None;
    cfg_snap.appimage.dir = None;
    let opensuse = DistroInfo {
        id: "opensuse-tumbleweed".to_owned(),
        family: DistroFamily::OpenSuse,
        variant: None,
        pretty_name: "openSUSE Tumbleweed".to_owned(),
        logo: None,
        version_id: None,
        is_immutable: false,
        package_manager: PackageManager::Zypper,
        upgrade_mode: UpgradeMode::Dup,
        supports_rollback: true,
    };
    let prefs = dialogs::present_preferences_dialog(&win, &cfg_snap, Some(&opensuse), |_| {});
    flush_events(12);
    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let default_btns = find_all_matching(prefs.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Button>()
            .is_ok_and(|b| b.label().as_deref() == Some("Default"))
    });
    assert_eq!(default_btns.len(), 2, "expected 2 Default reset buttons");
    assert!(
        default_btns.iter().all(|b| !b.is_sensitive()),
        "F17: Default buttons must be insensitive when accent_color/appimage.dir are None"
    );
    let accent_swatch = find_all_matching(
        prefs.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::ColorDialogButton>,
    )
    .into_iter()
    .find_map(|w| w.downcast::<gtk::ColorDialogButton>().ok())
    .expect("ColorDialogButton");
    let rgba = accent_swatch.rgba();
    assert!(
        rgba.green() > rgba.blue(),
        "F17: openSUSE DistroInfo must sync swatch to Sage green (r={}, g={}, b={})",
        rgba.red(),
        rgba.green(),
        rgba.blue()
    );
    let prio_dn_pref = find_widget_by_name(prefs.upcast_ref(), "prio-dn:0")
        .expect("prio-dn:0 in Preferences -> Sources");
    assert!(
        prio_dn_pref.tooltip_text().is_some(),
        "F12: Preferences priority buttons must have tooltip_text"
    );
    let ign_entry = find_entry_row_by_title(prefs.upcast_ref(), "Add Package Name to Ignore")
        .expect("Ignored entry row");
    let ign_add = find_button_by_label(ign_entry.upcast_ref(), "Add").expect("Ignored Add btn");
    ign_add.emit_clicked();
    flush_events(4);
    assert!(
        ign_entry.has_css_class("error"),
        "F12: empty Ignored submit must add .error CSS class"
    );
    ign_entry.set_text("vim");
    flush_events(4);
    assert!(
        !ign_entry.has_css_class("error"),
        "F12: editing ignored_add_entry must clear .error CSS class"
    );
    prefs.close();
    flush_events(6);

    // F17: Feedback uses ScrolledWindow + ToolbarStyle::Raised bottom bar; Shortcuts uses adw::Dialog
    dialogs::present_feedback_dialog(&win, &cfg_snap);
    flush_events(8);
    let fb_dlg = win.visible_dialog().expect("Feedback dialog");
    assert!(
        find_first_scrolled_window(fb_dlg.upcast_ref()).is_some(),
        "F17: Feedback dialog must wrap content in gtk::ScrolledWindow"
    );
    let fb_tv = find_toolbar_view(fb_dlg.upcast_ref()).expect("Feedback ToolbarView");
    assert_eq!(
        fb_tv.bottom_bar_style(),
        adw::ToolbarStyle::Raised,
        "F17: Feedback dialog must use ToolbarStyle::Raised bottom bar"
    );
    fb_dlg.close();
    flush_events(6);

    dialogs::present_shortcuts_dialog(&win);
    flush_events(8);
    let sc_dlg = win.visible_dialog().expect("Shortcuts adw::Dialog");
    let mut sc_labels = Vec::new();
    collect_all_labels(sc_dlg.upcast_ref(), &mut sc_labels);
    assert!(
        sc_labels.iter().any(|l| l.contains("Alt+1")),
        "F18: Shortcuts dialog must list Alt+1 – 6: {sc_labels:?}"
    );
    sc_dlg.close();
    flush_events(6);

    // F14 + F15: Empty Task Centre has no ScrolledWindow around StatusPage; empty Installed hides list_filter_bar
    let empty_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    dialogs::present_task_centre_dialog(&win, &empty_sched);
    flush_events(6);
    let tc_empty_dlg = win.visible_dialog().expect("empty Task Centre");
    let tc_sp =
        find_first_status_page(tc_empty_dlg.upcast_ref()).expect("empty Task Centre StatusPage");
    assert!(
        !has_scrolled_ancestor(tc_sp.upcast_ref()),
        "F14: empty Task Centre StatusPage must not be inside GtkScrolledWindow"
    );
    tc_empty_dlg.close();
    flush_events(6);

    // F18: Window ShortcutController contains Alt+1..6 and Ctrl+Shift+slash
    let controllers = win.observe_controllers();
    let mut triggers = Vec::new();
    for i in 0..controllers.n_items() {
        if let Some(obj) = controllers.item(i)
            && let Ok(sc) = obj.downcast::<gtk::ShortcutController>()
        {
            for j in 0..sc.n_items() {
                if let Some(s_obj) = sc.item(j)
                    && let Ok(shortcut) = s_obj.downcast::<gtk::Shortcut>()
                    && let Some(trig) = shortcut.trigger()
                {
                    triggers.push(trig.to_string());
                }
            }
        }
    }
    for expected in ["<Alt>1", "<Alt>6", "<Shift><Control>slash"] {
        assert!(
            triggers.iter().any(|t| t == expected),
            "F18: missing shortcut trigger {expected} in {triggers:?}"
        );
    }

    win.close();
    controller.detach_runtime();

    // F15: Empty Installed model hides list_filter_bar and puts StatusPage outside ScrolledWindow
    let mut empty_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    empty_model.set_tab(ViewTab::Installed);
    let mut empty_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(empty_model),
            scheduler: Some(empty_sched),
            initial_tab: Some(ViewTab::Installed),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("empty-installed-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let empty_win = empty_ctrl.widgets().window.clone();
    present_and_settle(&empty_win);
    assert!(
        !empty_ctrl.widgets().list_filter_bar.is_visible(),
        "F15: list_filter_bar must be hidden when Installed is unfiltered-empty"
    );
    let inst_sp = find_first_status_page(empty_ctrl.widgets().content_stack.upcast_ref())
        .expect("empty Installed StatusPage");
    assert!(
        !has_scrolled_ancestor(inst_sp.upcast_ref()),
        "F14: empty Installed StatusPage must not be inside GtkScrolledWindow"
    );
    empty_win.close();
    empty_ctrl.detach_runtime();
}

fn walk_focus_forward(
    win: &adw::ApplicationWindow,
    scope: &gtk::Widget,
    max_steps: usize,
) -> Vec<gtk::Widget> {
    gtk::prelude::GtkWindowExt::set_focus(win, None::<&gtk::Widget>);
    flush_events(4);
    let mut visited = Vec::new();
    for _ in 0..max_steps {
        if !scope.child_focus(gtk::DirectionType::TabForward) {
            break;
        }
        let Some(focused) = gtk::prelude::GtkWindowExt::focus(win) else {
            break;
        };
        if visited.iter().any(|w| w == &focused) {
            break;
        }
        visited.push(focused);
    }
    visited
}

fn find_ancestor_listbox(widget: &gtk::Widget) -> Option<gtk::ListBox> {
    let mut cur = widget.parent();
    while let Some(p) = cur {
        if let Ok(lb) = p.clone().downcast::<gtk::ListBox>() {
            return Some(lb);
        }
        cur = p.parent();
    }
    None
}

fn find_combo_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::ComboRow> {
    if let Ok(row) = root.clone().downcast::<adw::ComboRow>()
        && row.title() == title
    {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_combo_row_by_title(&c, title) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

struct TwoPhaseUpgradeMockExecutor;
impl CommandExecutor for TwoPhaseUpgradeMockExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let action = invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && *a != "json")
            .cloned()
            .unwrap_or_else(|| "upgrade".to_owned());
        let preview = !is_yes && action == "upgrade";
        if preview {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: action.clone(),
                source: "native".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "System upgrade preview".to_owned(),
                changes: vec![PlannedChange {
                    action,
                    name: "demo".to_owned(),
                    version: Some("2.0".to_owned()),
                    source: "native".to_owned(),
                }],
            }));
        }
        let exit_code = if preview { 10 } else { 0 };
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code,
            staged: false,
            reboot_required: false,
            summary: Some(
                (if preview {
                    "Preview complete"
                } else {
                    "Completed"
                })
                .to_owned(),
            ),
        }));
        Ok(Box::new(ScriptedDummyHandle(exit_code)))
    }
}

struct MixedTaskCentreExecutor(Arc<DelayedGate>);
impl CommandExecutor for MixedTaskCentreExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        if invocation.args.iter().any(|a| a == "hold") {
            on_event(EventEnvelope::now(Event::Start {
                command: "hold".to_owned(),
                dry_run: false,
                elevated: false,
            }));
            Ok(Box::new(DelayedHandle {
                gate: Arc::clone(&self.0),
                emit_stale: on_event,
            }))
        } else {
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Done fast".to_owned()),
            }));
            Ok(Box::new(ScriptedDummyHandle(0)))
        }
    }
}

#[allow(clippy::too_many_lines)]
fn verify_m2_r2_regressions(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m2-r2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let model = seed_demo_model(&icon_dir);
    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-r2-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    // 1. Defect 2 & 3b: Activity TextView accepts_tab(false) + Tab chain reaches Roll Back
    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    let act_tv =
        find_text_view(controller.widgets().content_box.upcast_ref()).expect("Activity TextView");
    assert!(
        !act_tv.accepts_tab(),
        "F11: Activity TextView must set accepts_tab(false) so Tab does not trap"
    );
    let rb_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Roll Back")
        .expect("Activity Roll Back button");
    let act_focus_chain =
        walk_focus_forward(&win, controller.widgets().content_stack.upcast_ref(), 48);
    assert!(
        act_focus_chain
            .iter()
            .any(|w| w == rb_btn.upcast_ref::<gtk::Widget>()),
        "F11: Tab traversal on Activity must reach Roll Back past TextView and non-rollback history rows"
    );
    let hist_lb =
        find_ancestor_listbox(rb_btn.upcast_ref()).expect("Package and Tarball History GtkListBox");
    let hist_lb_chain = walk_focus_forward(&win, hist_lb.upcast_ref(), 32);
    assert!(
        hist_lb_chain
            .iter()
            .any(|w| w == rb_btn.upcast_ref::<gtk::Widget>()),
        "F11: GtkListBox-scoped Tab traversal on Activity must reach Roll Back past non-rollback rows"
    );

    // 2. Defect 3a: Sources Configured Repositories Tab chain reaches Enable past User AppImage directory
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let enable_copr_btn =
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Enable")
            .expect("Disabled COPR Repo Enable button");
    let cfg_lb = find_ancestor_listbox(enable_copr_btn.upcast_ref())
        .expect("Configured Repositories GtkListBox");
    let src_focus_chain = walk_focus_forward(&win, cfg_lb.upcast_ref(), 32);
    assert!(
        src_focus_chain
            .iter()
            .any(|w| w == enable_copr_btn.upcast_ref::<gtk::Widget>()),
        "F11: Tab traversal in Configured Repositories must reach Enable past non-toggleable AppImage row"
    );

    // 3. Defect 3c: Expanded ExpanderRow Tab chain reaches Website LinkButton past informational rows
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(10);
    let demo_exp = find_widget_by_name(
        controller.widgets().content_box.upcast_ref(),
        "pkg-row::native::pkg-000",
    )
    .and_then(|w| w.downcast::<adw::ExpanderRow>().ok())
    .expect("Demo ExpanderRow");
    demo_exp.set_expanded(true);
    let website_btn = find_button_by_label(demo_exp.upcast_ref(), "Website")
        .expect("Homepage Website LinkButton");
    for _ in 0..25 {
        flush_events(2);
        if website_btn.is_mapped() && website_btn.height() > 0 && win.is_active() {
            break;
        }
    }
    assert!(
        win.is_active(),
        "F11: test window became inactive on display compositor before ExpanderRow Tab walk"
    );
    let exp_focus_chain =
        walk_focus_forward(&win, controller.widgets().content_stack.upcast_ref(), 48);
    assert!(
        exp_focus_chain
            .iter()
            .any(|w| w == website_btn.upcast_ref::<gtk::Widget>()),
        "F11: Tab traversal inside expanded ExpanderRow must reach Website LinkButton past informational rows"
    );

    // 4. Defect 3e: Preferences -> Updates visible ignored_err_row does not block Un-ignore button
    let opensuse = DistroInfo {
        id: "opensuse-tumbleweed".to_owned(),
        family: DistroFamily::OpenSuse,
        variant: None,
        pretty_name: "openSUSE Tumbleweed".to_owned(),
        logo: None,
        version_id: None,
        is_immutable: false,
        package_manager: PackageManager::Zypper,
        upgrade_mode: UpgradeMode::Dup,
        supports_rollback: true,
    };
    let mut cfg_prefs = controller.model().state().config().clone();
    cfg_prefs.ui.accent_color = Some("#123456".to_owned());
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg_prefs,
        Some(&opensuse),
        Some(base_dir.join("prefs-r2-ign.toml")),
        |_| {},
    );
    flush_events(10);
    prefs.set_visible_page_name("updates");
    flush_events(6);
    let ign_entry = find_entry_row_by_title(prefs.upcast_ref(), "Add Package Name to Ignore")
        .expect("Ignored entry row");
    let ign_add = find_button_by_label(ign_entry.upcast_ref(), "Add").expect("Ignored Add btn");
    ign_add.emit_clicked();
    flush_events(4);
    let unignore_btn =
        find_button_by_label(prefs.upcast_ref(), "Un-ignore").expect("Un-ignore button");
    let ign_lb = find_ancestor_listbox(unignore_btn.upcast_ref()).expect("Ignored GtkListBox");
    let ign_focus_chain = walk_focus_forward(&win, ign_lb.upcast_ref(), 16);
    assert!(
        ign_focus_chain
            .iter()
            .any(|w| w == unignore_btn.upcast_ref::<gtk::Widget>()),
        "F11: visible validation error row in Preferences -> Updates must not block Tab to Un-ignore"
    );
    prefs.close();
    flush_events(6);

    win.close();
    controller.detach_runtime();

    // 5. Defect 4: Active progress pill at 360x700 has pill_progress <= 72 and !pill_label.is_ellipsized()
    let upg_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(TwoPhaseUpgradeMockExecutor),
        SchedulerConfig::default(),
    ));
    let mut upg_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_demo_model(&base_dir.join("icons-m2-r2"))),
            scheduler: Some(Arc::clone(&upg_sched)),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-r2-upg.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let upg_win = upg_ctrl.widgets().window.clone();
    upg_win.set_default_size(360, 700);
    present_and_settle(&upg_win);
    flush_events(16);
    assert!(upg_ctrl.widgets().split_view.is_collapsed());
    upg_ctrl.emit(AppMsg::SystemUpgrade);
    for _ in 0..30 {
        flush_events(3);
        if upg_ctrl.widgets().pill_revealer.reveals_child() {
            break;
        }
    }
    assert!(
        upg_ctrl.widgets().pill_revealer.reveals_child(),
        "progress pill must be revealed during active SystemUpgrade"
    );
    let (pp_min_w, _, _, _) = upg_ctrl
        .widgets()
        .pill_progress
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(
        pp_min_w <= 72,
        "F15: mobile pill_progress minimum width {pp_min_w} must be <= 72px"
    );
    assert!(
        !upg_ctrl.widgets().pill_label.layout().is_ellipsized(),
        "F15: mobile progress pill label {:?} must not ellipsize at 360x700",
        upg_ctrl.widgets().pill_label.text()
    );
    if let Some(d) = upg_win.visible_dialog() {
        d.close();
        flush_events(6);
    }
    upg_win.close();
    upg_ctrl.detach_runtime();

    // 6. Reviewer Minor Note #1: Updates loading hides list_filter_bar even when updates_filter is non-empty
    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let delayed_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let mut upd_empty_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    upd_empty_model.set_tab(ViewTab::Updates);
    let mut filter_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(upd_empty_model),
            scheduler: Some(delayed_sched),
            initial_tab: Some(ViewTab::Updates),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-r2-upd.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let filter_win = filter_ctrl.widgets().window.clone();
    present_and_settle(&filter_win);
    flush_events(8);
    filter_ctrl.emit(AppMsg::UpdatesFilter("ripgrep".to_owned()));
    flush_events(6);
    assert!(
        filter_ctrl.widgets().list_filter_bar.is_visible(),
        "precondition: filtered empty Updates shows filter bar before loading"
    );
    filter_ctrl.emit(AppMsg::CheckUpdates);
    flush_events(6);
    assert!(
        filter_ctrl.model().state().is_updates_loading(),
        "precondition: CheckUpdates must put Updates into loading state"
    );
    assert!(
        !filter_ctrl.widgets().list_filter_bar.is_visible(),
        "list_filter_bar must be hidden while Updates is loading"
    );
    {
        let mut st = gate.pair.lock().expect("gate lock");
        st.0 = true;
        gate.cv.notify_all();
    }
    flush_events(8);
    filter_win.close();
    filter_ctrl.detach_runtime();

    // 7. Defect 1 & Reviewer Minor Note #2: Preferences RefCell re-entrancy + System scheme swatch sync
    let mut re_model = seed_demo_model(&base_dir.join("icons-m2-r2"));
    let mut re_cfg = re_model.config().clone();
    re_cfg.ui.accent_color = Some("#123456".to_owned());
    re_model.apply_config(re_cfg);
    re_model.ingest_events(&[SchedulerEvent::Item {
        task_id: TaskId(10),
        kind: "distro".to_owned(),
        data: serde_json::to_value(opensuse).expect("opensuse"),
    }]);
    let re_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut re_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(re_model),
            scheduler: Some(re_sched),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m2-r2-prefs.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let re_win = re_ctrl.widgets().window.clone();
    re_win.set_default_size(1024, 720);
    present_and_settle(&re_win);
    flush_events(10);
    adw::StyleManager::default().set_color_scheme(adw::ColorScheme::Default);
    flush_events(6);
    let system_is_dark = adw::StyleManager::default().is_dark();

    re_ctrl.emit(AppMsg::OpenPreferences);
    flush_events(10);
    let app_prefs = re_win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::PreferencesDialog>().ok())
        .expect("Preferences dialog");
    app_prefs.set_visible_page_name("appearance");
    flush_events(6);
    let cs_combo = find_combo_row_by_title(app_prefs.upcast_ref(), "Color Scheme")
        .expect("Color Scheme ComboRow");
    let theme_combo =
        find_combo_row_by_title(app_prefs.upcast_ref(), "Theme").expect("Theme ComboRow");
    let accent_swatch = find_all_matching(
        app_prefs.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::ColorDialogButton>,
    )
    .into_iter()
    .find_map(|w| w.downcast::<gtk::ColorDialogButton>().ok())
    .expect("ColorDialogButton");
    let accent_reset_btn = find_all_matching(app_prefs.upcast_ref(), |w| {
        w.tooltip_text().as_deref() == Some("Reset custom accent color to theme default")
    })
    .into_iter()
    .find_map(|w| w.downcast::<gtk::Button>().ok())
    .expect("Accent Default reset button");

    // Switch Color Scheme Light -> Dark -> Theme Catppuccin -> Accent Default reset (must not panic)
    cs_combo.set_selected(1); // Light
    flush_events(6);
    cs_combo.set_selected(2); // Dark
    flush_events(6);
    theme_combo.set_selected(5); // Catppuccin Mauve
    flush_events(6);
    accent_reset_btn.emit_clicked();
    flush_events(8);
    assert!(
        !accent_reset_btn.is_sensitive(),
        "F17: Accent Default button must become insensitive after reset"
    );
    let cat_rgba = accent_swatch.rgba();
    assert!(
        cat_rgba.red() > 0.7 && cat_rgba.blue() > 0.9,
        "F17: Catppuccin Dark swatch expected ~Mauve (r={}, b={})",
        cat_rgba.red(),
        cat_rgba.blue()
    );

    // Switch Theme back to Distro Auto (openSUSE Sage), pick opposite explicit scheme, then System
    theme_combo.set_selected(1); // Distro Auto
    flush_events(6);
    let opposite_idx = if system_is_dark { 1 } else { 2 };
    cs_combo.set_selected(opposite_idx);
    flush_events(8);
    cs_combo.set_selected(0); // System
    flush_events(12);
    assert_eq!(
        adw::StyleManager::default().is_dark(),
        system_is_dark,
        "F17: selecting System must restore StyleManager::is_dark() to host default"
    );
    let sys_rgba = accent_swatch.rgba();
    if system_is_dark {
        assert!(
            sys_rgba.green() > 0.8,
            "F17: System dark Sage swatch expected green > 0.8, got {}",
            sys_rgba.green()
        );
    } else {
        assert!(
            sys_rgba.green() < 0.6,
            "F17: System light Sage swatch expected green < 0.6, got {}",
            sys_rgba.green()
        );
    }
    app_prefs.close();
    flush_events(6);

    // 8. Defect 3d: Task Centre terminal task preceding an active task does not block Cancel
    let tc_gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let tc_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MixedTaskCentreExecutor(Arc::clone(&tc_gate))),
        SchedulerConfig::default(),
    ));
    let _t_hold = tc_sched.submit(TaskRequest::direct(
        "Active hold task".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["hold".to_owned()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    let _t_done = tc_sched.submit(TaskRequest::direct(
        "Finished fast task".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["done-fast".to_owned()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    for _ in 0..30 {
        flush_events(3);
        let snap = tc_sched.snapshot();
        if snap
            .tasks
            .iter()
            .any(|t| t.label == "Active hold task" && t.state == TaskState::Running)
            && snap
                .tasks
                .iter()
                .any(|t| t.label == "Finished fast task" && t.state.is_terminal())
        {
            break;
        }
    }
    dialogs::present_task_centre_dialog(&re_win, &tc_sched);
    flush_events(8);
    let tc_dlg = re_win.visible_dialog().expect("Task Centre dialog");
    let cancel_btn =
        find_button_by_label(tc_dlg.upcast_ref(), "Cancel").expect("Task Centre Cancel button");
    let tc_lb = find_ancestor_listbox(cancel_btn.upcast_ref()).expect("Task Centre GtkListBox");
    let tc_chain = walk_focus_forward(&re_win, tc_lb.upcast_ref(), 16);
    assert!(
        tc_chain
            .iter()
            .any(|w| w == cancel_btn.upcast_ref::<gtk::Widget>()),
        "F11: terminal task row in Task Centre must not block Tab to Cancel"
    );
    tc_dlg.close();
    flush_events(6);
    {
        let mut st = tc_gate.pair.lock().expect("tc_gate lock");
        st.0 = true;
        tc_gate.cv.notify_all();
    }
    flush_events(6);

    re_win.close();
    re_ctrl.detach_runtime();
}

fn rgba_contrast_ratio(fg: (u8, u8, u8), bg: (u8, u8, u8)) -> f64 {
    let lin = |c: u8| -> f64 {
        let v = f64::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = |(r, g, b)| 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    let (la, lb) = (lum(fg), lum(bg));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Verifies `Configured Repositories` row omits provider pills while exposing icon tooltip and ordering.
fn assert_configured_copr_row_without_provider_pill(copr_row: &adw::ActionRow) {
    let rm_btn = find_button_by_label(copr_row.upcast_ref(), "Remove").expect("Sources Remove");
    assert!(
        !rm_btn.has_css_class("destructive-action"),
        "Gap 2: Sources per-row Remove button must not use .destructive-action"
    );
    let enable_btn = find_button_by_label(copr_row.upcast_ref(), "Enable").expect("Sources Enable");
    let src_pills = find_all_matching(copr_row.upcast_ref(), |w| {
        w.css_classes()
            .iter()
            .any(|c| c.as_str().starts_with("rpmx-src-"))
    });
    assert!(
        src_pills.is_empty(),
        "Configured Repositories row must have zero .rpmx-src-* provider pills"
    );
    assert!(
        gtk::test_accessible_has_property(
            copr_row.upcast_ref::<gtk::Widget>(),
            gtk::AccessibleProperty::Description
        ),
        "Configured Repositories row must expose accessible provider description"
    );
    assert_eq!(
        rpmx_gui::ui::pages::configured_source_a11y_description("copr"),
        "Provider: COPR"
    );
    let icon_frame = find_all_matching(copr_row.upcast_ref(), |w| {
        w.has_css_class("rpmx-icon-frame")
    })
    .into_iter()
    .next()
    .expect("COPR logo icon frame");
    assert_eq!(
        icon_frame
            .first_child()
            .and_then(|w| w.tooltip_text())
            .as_deref(),
        Some("COPR"),
        "Configured Repositories row logo must expose provider tooltip"
    );
    for _ in 0..25 {
        if icon_frame.width() > 0 && rm_btn.width() > 0 {
            break;
        }
        flush_events(2);
    }
    let status_pill = find_all_matching(copr_row.upcast_ref(), |w| {
        w.has_css_class("rpmx-status-muted")
    })
    .into_iter()
    .next()
    .expect("Disabled status pill");
    let x_icon = icon_frame
        .compute_bounds(copr_row)
        .expect("icon bounds")
        .x();
    let x_st = status_pill
        .compute_bounds(copr_row)
        .expect("status bounds")
        .x();
    let x_en = enable_btn
        .compute_bounds(copr_row)
        .expect("enable bounds")
        .x();
    let x_rm = rm_btn.compute_bounds(copr_row).expect("remove bounds").x();
    assert!(
        x_icon < x_st && x_st < x_en && x_en < x_rm,
        "Sources row order must be [Icon] [Status] [Enable] [Remove] (got {x_icon} < {x_st} < {x_en} < {x_rm})"
    );
}

/// Verifies M3 round-1 layout, focus, lock, and widget remediation contracts.
#[allow(clippy::too_many_lines)]
fn verify_m3_r1_remediations(base_dir: &Path) {
    use relm4::gtk::gdk;
    use rpmx_core::config::{UiColorScheme, UiTheme};

    let icon_dir = base_dir.join("icons-m3-r1");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = seed_demo_model(&icon_dir);
    let mut sys_light_cfg = model.config().clone();
    sys_light_cfg.ui.theme = UiTheme::System;
    sys_light_cfg.ui.color_scheme = UiColorScheme::Light;
    sys_light_cfg.ui.accent_color = None;
    model.apply_config(sys_light_cfg.clone());
    model.set_tab(ViewTab::Updates);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir.clone()]),
            initial_tab: Some(ViewTab::Updates),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m3-r1-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(14);

    // Gap 1: System Adwaita Light selected sidebar badge retains high-contrast foreground
    assert!(
        !win.has_css_class("rpmx-custom-accent"),
        "precondition: UiTheme::System must not attach .rpmx-custom-accent"
    );
    let badge_fg = controller.widgets().nav_updates_badge.color();
    let win_fg = win.color();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let badge_rgb = (
        chan(badge_fg.red()),
        chan(badge_fg.green()),
        chan(badge_fg.blue()),
    );
    // If host ~/.config/gtk-4.0/gtk.css overrides @window_fg_color to light text even under ForceLight,
    // use the matching dark row background; otherwise standard Libadwaita Light selected row bg.
    let sel_bg = if win_fg.red() > 0.5 && win_fg.green() > 0.5 && win_fg.blue() > 0.5 {
        (58, 58, 62)
    } else {
        (235, 235, 237)
    };
    let cr = rgba_contrast_ratio(badge_rgb, sel_bg);
    assert!(
        !(badge_fg.red() > 0.9 && badge_fg.green() > 0.9 && badge_fg.blue() > 0.9),
        "Gap 1: System Light selected sidebar badge must not be white (got {badge_rgb:?})"
    );
    assert!(
        cr >= 4.5,
        "Gap 1: System Light selected sidebar badge contrast {cr:.2} < 4.5 (fg={badge_rgb:?}, bg={sel_bg:?})"
    );

    // Custom accent preset keeps selected sidebar badge foreground matched to selected row foreground
    let mut cobalt_cfg = sys_light_cfg;
    cobalt_cfg.ui.theme = UiTheme::Cobalt;
    controller.emit(AppMsg::ApplySavedConfig(Box::new(cobalt_cfg)));
    flush_events(10);
    assert!(win.has_css_class("rpmx-custom-accent"));
    let cobalt_badge_fg = controller.widgets().nav_updates_badge.color();
    let sel_row_fg = controller
        .widgets()
        .nav_list
        .selected_row()
        .expect("selected Updates row")
        .color();
    assert!(
        (cobalt_badge_fg.red() - sel_row_fg.red()).abs() < 0.05
            && (cobalt_badge_fg.green() - sel_row_fg.green()).abs() < 0.05
            && (cobalt_badge_fg.blue() - sel_row_fg.blue()).abs() < 0.05,
        "Gap 1: Cobalt Light selected sidebar badge fg {:?} must match selected row fg {:?}",
        (
            cobalt_badge_fg.red(),
            cobalt_badge_fg.green(),
            cobalt_badge_fg.blue()
        ),
        (sel_row_fg.red(), sel_row_fg.green(), sel_row_fg.blue()),
    );

    // Gap 6.2 (pages.rs:889): Updates ignored notice row is not focusable and has activatable_widget
    let ign_notice_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "1 Ignored Update Hidden",
    )
    .expect("Updates ignored notice ActionRow");
    assert!(
        !ign_notice_row.is_focusable(),
        "Gap 6: Updates ignored notice ActionRow must set focusable=false"
    );
    assert!(ign_notice_row.activatable_widget().is_some());

    // Gap 4 (pages.rs:839): Updates filtered empty Clear Filter button is centered
    controller.emit(AppMsg::UpdatesFilter("no-match-xyz".to_owned()));
    flush_events(8);
    let upd_clear = find_button_by_label(
        controller.widgets().content_stack.upcast_ref(),
        "Clear Filter",
    )
    .expect("Updates Clear Filter button");
    assert_eq!(
        upd_clear.halign(),
        gtk::Align::Center,
        "Gap 4: Updates Clear Filter button must have halign=Center"
    );
    controller.emit(AppMsg::UpdatesFilter(String::new()));
    flush_events(6);

    // Gap 4 (pages.rs:702): Installed filtered empty Clear Filter button is centered
    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    controller.emit(AppMsg::InstalledFilter("no-match-xyz".to_owned()));
    flush_events(8);
    let inst_clear = find_button_by_label(
        controller.widgets().content_stack.upcast_ref(),
        "Clear Filter",
    )
    .expect("Installed Clear Filter button");
    assert_eq!(
        inst_clear.halign(),
        gtk::Align::Center,
        "Gap 4: Installed Clear Filter button must have halign=Center"
    );
    controller.emit(AppMsg::InstalledFilter(String::new()));
    flush_events(6);

    // Gap 4 (pages.rs:750): Browse zero-results Clear Search button is centered
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::Search {
        query: "no-match-xyz".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(12);
    let browse_clear = find_button_by_label(
        controller.widgets().content_stack.upcast_ref(),
        "Clear Search",
    )
    .expect("Browse Clear Search button");
    assert_eq!(
        browse_clear.halign(),
        gtk::Align::Center,
        "Gap 4: Browse Clear Search button must have halign=Center"
    );

    // Gap 2 + Gap 6.2: Sources row suffix order [Source] [Status] [Action], no destructive-action on Remove, submit_row focusable=false
    controller.emit(AppMsg::ViewportCollapsed(false));
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let submit_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "Verify and Add Repository",
    )
    .expect("Sources Verify and Add Repository row");
    assert!(
        !submit_row.is_focusable(),
        "Gap 6: Sources submit_row must set focusable=false"
    );
    assert!(submit_row.activatable_widget().is_some());

    let copr_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "Disabled COPR Repo",
    )
    .expect("Disabled COPR Repo row");
    assert_configured_copr_row_without_provider_pill(&copr_row);

    // Gap 2: Activity row suffix order [Source] [Rollback ready] [Roll Back]
    controller.emit(AppMsg::ViewportCollapsed(false));
    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    let act_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "update org.example.App",
    )
    .expect("Activity rollback row");
    let act_src_pill = find_all_matching(act_row.upcast_ref(), |w| {
        w.has_css_class("rpmx-src-flatpak")
    })
    .into_iter()
    .next()
    .expect("Activity Flatpak source pill");
    let act_status_pill =
        find_all_matching(act_row.upcast_ref(), |w| w.has_css_class("rpmx-status-ok"))
            .into_iter()
            .next()
            .expect("Activity Rollback ready pill");
    let act_rb_btn =
        find_button_by_label(act_row.upcast_ref(), "Roll Back").expect("Activity Roll Back btn");
    for _ in 0..25 {
        if act_src_pill.width() > 0 && act_rb_btn.width() > 0 {
            break;
        }
        flush_events(2);
    }
    let ax_src = act_src_pill
        .compute_bounds(&act_row)
        .expect("act src bounds")
        .x();
    let ax_st = act_status_pill
        .compute_bounds(&act_row)
        .expect("act status bounds")
        .x();
    let ax_rb = act_rb_btn
        .compute_bounds(&act_row)
        .expect("act rb bounds")
        .x();
    assert!(
        ax_src < ax_st && ax_st < ax_rb,
        "Gap 2: Activity suffix order must be [Source] [Rollback ready] [Roll Back] (got {ax_src} < {ax_st} < {ax_rb})"
    );

    // Gap 4 + Gap 6.2 + Gap 6.5: Preferences Reset buttons valign=Center, 6 rows focusable=false, 1-stop Tab in Ignored, failed accent commit keeps subtitle
    let prefs_cfg = controller.model().state().config().clone();
    let blocker = base_dir.join("prefs-unwritable-file");
    fs::write(&blocker, b"not-a-dir").expect("write blocker");
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &prefs_cfg,
        None,
        Some(blocker.join("config.toml")),
        |_| {},
    );
    flush_events(10);
    for (reset_label, row_title) in [
        ("Reset Sources to Defaults", "Restore Source Defaults"),
        (
            "Reset Appearance to Defaults",
            "Restore Appearance Defaults",
        ),
        ("Reset Updates to Defaults", "Restore Updates Defaults"),
        ("Reset Advanced to Defaults", "Restore Advanced Defaults"),
    ] {
        let btn = find_button_by_label(prefs.upcast_ref(), reset_label)
            .unwrap_or_else(|| panic!("missing {reset_label}"));
        assert_eq!(
            btn.valign(),
            gtk::Align::Center,
            "Gap 4: {reset_label} must have valign=Center"
        );
        let row = find_action_row_by_title(prefs.upcast_ref(), row_title)
            .unwrap_or_else(|| panic!("missing {row_title}"));
        assert!(
            !row.is_focusable(),
            "Gap 6: {row_title} must set focusable=false"
        );
        assert!(row.activatable_widget().is_some());
    }
    let cache_row = find_action_row_by_title(prefs.upcast_ref(), "Local Metadata & Icon Cache")
        .expect("cache_row");
    assert!(
        !cache_row.is_focusable(),
        "Gap 6: cache_row must set focusable=false"
    );
    let ign_row =
        find_action_row_by_title(prefs.upcast_ref(), "firefox-ignored").expect("ignored row");
    assert!(
        !ign_row.is_focusable(),
        "Gap 6: ignored package ActionRow must set focusable=false"
    );
    prefs.set_visible_page_name("updates");
    flush_events(6);
    let unignore_btn =
        find_button_by_label(prefs.upcast_ref(), "Un-ignore").expect("Un-ignore btn");
    let ign_lb = find_ancestor_listbox(unignore_btn.upcast_ref()).expect("Ignored ListBox");
    let ign_chain = walk_focus_forward(&win, ign_lb.upcast_ref(), 16);
    assert!(
        !ign_chain
            .iter()
            .any(glib::object::ObjectExt::is::<adw::ActionRow>),
        "Gap 6: single-action ActionRows in Ignored list must not be Tab stops"
    );
    assert!(
        ign_chain
            .iter()
            .any(|w| w == unignore_btn.upcast_ref::<gtk::Widget>()),
        "Gap 6: Tab in Ignored list must reach Un-ignore button"
    );

    // Gap 6.5: Failed accent color commit does not overwrite Custom Accent Color subtitle
    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let accent_row =
        find_action_row_by_title(prefs.upcast_ref(), "Custom Accent Color").expect("accent_row");
    let swatch = find_all_matching(
        prefs.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::ColorDialogButton>,
    )
    .into_iter()
    .find_map(|w| w.downcast::<gtk::ColorDialogButton>().ok())
    .expect("ColorDialogButton");
    swatch.set_rgba(&gdk::RGBA::new(0.9, 0.1, 0.2, 1.0));
    flush_events(6);
    let sub_after_fail = accent_row.subtitle().unwrap_or_default().to_string();
    assert!(
        !sub_after_fail.contains("Custom override:"),
        "Gap 6: failed config save must not update accent_row subtitle to '{sub_after_fail}'"
    );
    prefs.close();
    flush_events(6);

    // Gap 6.1: Terminal-only Task Centre does not auto-highlight first terminal row label on open
    let term_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let _done_task = term_sched.submit(TaskRequest::direct(
        "Search ripgrep".to_owned(),
        CommandInvocation {
            program: "rpmx".into(),
            args: vec![
                "--output".into(),
                "json".into(),
                "search".into(),
                "rg".into(),
            ],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    for _ in 0..30 {
        flush_events(2);
        if term_sched
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.state.is_terminal())
        {
            break;
        }
    }
    dialogs::present_task_centre_dialog(&win, &term_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre visible");
    let any_selected_label = find_all_matching(tc_dlg.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Label>()
            .is_ok_and(|lbl| lbl.selection_bounds().is_some())
    });
    assert!(
        any_selected_label.is_empty(),
        "Gap 6: terminal-only Task Centre must not auto-select row label text on open"
    );
    tc_dlg.close();
    flush_events(6);

    // Gap 6.3: AboutDialog resolves a valid fallback icon
    dialogs::present_about_dialog(&win);
    flush_events(8);
    let about_dlg = win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AboutDialog>().ok())
        .expect("AboutDialog visible");
    let about_icon = about_dlg.application_icon();
    assert!(
        !about_icon.is_empty(),
        "Gap 6: AboutDialog must have non-empty application_icon"
    );
    assert_eq!(
        about_dlg.license_type(),
        gtk::License::Custom,
        "R3: AboutDialog must use gtk::License::Custom for dual MIT OR Apache-2.0"
    );
    let about_license = about_dlg.license();
    assert!(
        about_license.contains("MIT OR Apache-2.0")
            && about_license.contains("LICENSE-MIT")
            && about_license.contains("LICENSE-APACHE"),
        "R3: AboutDialog license text must cite MIT OR Apache-2.0, LICENSE-MIT, and LICENSE-APACHE, got: {about_license}"
    );
    about_dlg.close();
    flush_events(6);

    win.close();
    controller.detach_runtime();

    // Gap 3: Updates unqueried ("Updates Not Checked") vs queried-empty ("System Is Up to Date")
    let unq_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut unq_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    unq_model.set_tab(ViewTab::Updates);
    let mut unq_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(unq_model),
            scheduler: Some(unq_sched),
            initial_tab: Some(ViewTab::Updates),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m3-unqueried-updates.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let unq_win = unq_ctrl.widgets().window.clone();
    unq_win.set_default_size(1024, 720);
    present_and_settle(&unq_win);

    assert!(
        find_status_title(
            unq_ctrl.widgets().content_stack.upcast_ref(),
            "Updates Not Checked"
        ),
        "Gap 3: unqueried Updates page must display 'Updates Not Checked'"
    );
    assert!(
        !find_status_title(
            unq_ctrl.widgets().content_stack.upcast_ref(),
            "System Is Up to Date"
        ),
        "Gap 3: unqueried Updates page must NOT display 'System Is Up to Date'"
    );
    let check_updates_btn = find_button_by_label(
        unq_ctrl.widgets().content_stack.upcast_ref(),
        "Check Updates",
    )
    .expect("Gap 3: unqueried Updates page must have 'Check Updates' button");
    assert_eq!(
        check_updates_btn.halign(),
        gtk::Align::Center,
        "Gap 4: Check Updates button on StatusPage must have halign=Center"
    );
    check_updates_btn.emit_clicked();
    flush_events(14);
    assert!(
        unq_ctrl.model().state().has_queried_updates(),
        "Gap 3: clicking Check Updates must query updates"
    );
    assert!(
        find_status_title(
            unq_ctrl.widgets().content_stack.upcast_ref(),
            "System Is Up to Date"
        ),
        "Gap 3: queried empty Updates page must display 'System Is Up to Date'"
    );
    unq_win.close();
    unq_ctrl.detach_runtime();

    // Gap 6.2 (pages.rs:1581): inline_error_group Retry Request row is focusable=false
    let err_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(FailingQueryExecutor),
        SchedulerConfig::default(),
    ));
    let mut err_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    err_model.set_tab(ViewTab::Sources);
    let mut err_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(err_model),
            scheduler: Some(err_sched),
            initial_tab: Some(ViewTab::Sources),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m3-sources-err.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let err_win = err_ctrl.widgets().window.clone();
    present_and_settle(&err_win);
    err_ctrl.emit(AppMsg::RefreshSources);
    flush_events(14);
    let retry_row =
        find_action_row_by_title(err_ctrl.widgets().content_box.upcast_ref(), "Retry Request")
            .expect("inline_error_group Retry Request row");
    assert!(
        !retry_row.is_focusable(),
        "Gap 6: inline_error_group Retry Request row must set focusable=false"
    );
    assert!(retry_row.activatable_widget().is_some());
    err_win.close();
    err_ctrl.detach_runtime();
}

struct RecordingExecutor {
    calls: Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
}

impl CommandExecutor for RecordingExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.calls
            .lock()
            .expect("recording calls lock")
            .push(invocation.clone());
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let cmd = invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && *a != "json")
            .cloned()
            .unwrap_or_default();
        let preview =
            !is_yes && matches!(cmd.as_str(), "sources" | "rollback" | "install" | "update");
        if preview {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: cmd.clone(),
                source: "flatpak".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: format!("{cmd} preview"),
                changes: vec![PlannedChange {
                    action: cmd,
                    name: "target".to_owned(),
                    version: None,
                    source: "flatpak".to_owned(),
                }],
            }));
        }
        let exit_code = if preview { 10 } else { 0 };
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code,
            staged: false,
            reboot_required: false,
            summary: Some("Done".to_owned()),
        }));
        Ok(Box::new(ScriptedDummyHandle(exit_code)))
    }
}

#[allow(clippy::too_many_lines)]
fn verify_m4_slice3_slice5_ux_remediations(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m4");
    let _ = fs::create_dir_all(&icon_dir);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingExecutor {
            calls: Arc::clone(&calls),
        }),
        SchedulerConfig::default(),
    ));
    let mut model = seed_demo_model(&icon_dir);
    // Add a COPR repo row to Browse so we can verify R-22 ("Enable Repo")
    let copr_browse = TaskId(801);
    model.begin_browse_search("lazygit", Some(copr_browse));
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: copr_browse,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "atim/lazygit".to_owned(),
                version: None,
                source: "copr".to_owned(),
                installed: false,
                summary: Some("Terminal UI for git commands".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("copr pkg"),
        },
        SchedulerEvent::Finished {
            task_id: copr_browse,
            state: TaskState::Succeeded,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m4-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(12);

    // R-06: Zero "(s)" substrings across all 6 tabs
    for tab in [
        ViewTab::Dashboard,
        ViewTab::Browse,
        ViewTab::Installed,
        ViewTab::Updates,
        ViewTab::Sources,
        ViewTab::Activity,
    ] {
        controller.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        let mut lbls = Vec::new();
        collect_all_labels(controller.widgets().content_stack.upcast_ref(), &mut lbls);
        assert!(
            lbls.iter().all(|l| !l.contains("(s)")),
            "R-06: found forbidden '(s)' copy on {tab:?}: {lbls:?}"
        );
    }

    // R-22 + R-17: Browse COPR owner/project row shows "Enable Repo", collapsed subtitle_lines=2, expanded detail subtitle_selectable=true
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(8);
    assert!(
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Enable Repo")
            .is_some(),
        "R-22: COPR owner/project Browse hit must label CTA button 'Enable Repo'"
    );
    let copr_exp = find_first_expander_row(controller.widgets().content_box.upcast_ref())
        .expect("Browse ExpanderRow");
    assert_eq!(
        copr_exp.subtitle_lines(),
        2,
        "R-17: collapsed ExpanderRow must cap subtitle_lines at 2"
    );
    let desc_row = find_action_row_by_title(copr_exp.upcast_ref(), "Description")
        .expect("expanded Description ActionRow");
    assert!(
        desc_row.is_subtitle_selectable(),
        "R-17: expanded detail rows must have subtitle_selectable(true)"
    );

    // R-31 + R-19 + R-36: SearchBar stop-search clears text without hiding SearchBar; dropdowns have .rpmx-btn; live filter re-search
    assert!(
        controller
            .widgets()
            .source_dropdown
            .has_css_class("rpmx-btn"),
        "R-19: source_dropdown must carry .rpmx-btn"
    );
    assert!(
        controller
            .widgets()
            .list_sort_dropdown
            .has_css_class("rpmx-btn"),
        "R-19: list_sort_dropdown must carry .rpmx-btn"
    );
    let pill_btn = controller
        .widgets()
        .pill_label
        .parent()
        .and_then(|p| p.parent())
        .expect("pill_btn");
    assert_eq!(
        pill_btn.tooltip_text().as_deref(),
        Some("Open Task Centre"),
        "R-19: pill_btn must set tooltip_text('Open Task Centre')"
    );
    assert_eq!(pill_btn.margin_top(), 6);
    assert_eq!(pill_btn.margin_bottom(), 10);

    calls.lock().expect("calls lock").clear();
    controller.widgets().search_entry.set_text("ripgrep");
    flush_events(4);
    controller.widgets().provides_toggle.set_active(true);
    flush_events(10);
    assert!(
        calls
            .lock()
            .expect("calls lock")
            .iter()
            .any(|c| c.args.contains(&"--provides".to_owned())
                && c.args.contains(&"ripgrep".to_owned())),
        "R-36: toggling Match Files with non-empty search_entry must re-dispatch Search"
    );
    controller
        .widgets()
        .search_entry
        .emit_by_name::<()>("stop-search", &[]);
    flush_events(8);
    assert_eq!(controller.widgets().search_entry.text().as_str(), "");
    assert!(
        controller.widgets().search_bar.is_visible()
            && controller.widgets().search_bar.is_search_mode(),
        "R-31: stop-search on Browse must clear text without hiding search_bar"
    );

    // R-26: Selecting Browse category chip and pressing F5 (RefreshActiveTab) does NOT invoke CLI search "Category: ..."
    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::SelectBrowseCategory("Development".to_owned()));
    flush_events(8);
    assert_eq!(
        controller.model().state().active_browse_category(),
        Some("Development")
    );
    controller.emit(AppMsg::RefreshActiveTab);
    flush_events(10);
    assert!(
        calls
            .lock()
            .expect("calls lock")
            .iter()
            .all(|c| !c.args.iter().any(|a| a.starts_with("Category:"))),
        "R-26: F5 on category Browse view must not spawn CLI search 'Category: ...'"
    );
    assert_eq!(controller.model().state().browse_total_items(), 1);

    // R-31 on list_filter_entry (Updates) + R-08 ("Manage Ignored" opens Preferences onto "updates")
    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    controller.widgets().list_filter_entry.set_text("ripgrep");
    flush_events(6);
    controller
        .widgets()
        .list_filter_entry
        .emit_by_name::<()>("stop-search", &[]);
    flush_events(8);
    assert_eq!(controller.widgets().list_filter_entry.text().as_str(), "");
    assert!(
        controller.widgets().list_filter_bar.is_visible()
            && controller.widgets().list_filter_bar.is_search_mode(),
        "R-31: stop-search on Updates filter must clear text without hiding list_filter_bar"
    );
    let manage_ign_btn = find_button_by_label(
        controller.widgets().content_box.upcast_ref(),
        "Manage Ignored",
    )
    .expect("Manage Ignored button");
    manage_ign_btn.emit_clicked();
    flush_events(10);
    let prefs_dlg = win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::PreferencesDialog>().ok())
        .expect("PreferencesDialog opened from Manage Ignored");
    assert_eq!(
        prefs_dlg.visible_page_name().as_deref(),
        Some("updates"),
        "R-08: Manage Ignored must open Preferences onto 'updates' page"
    );
    prefs_dlg.close();
    flush_events(6);

    // R-16 + R-05 + R-23 + R-27: Sources priority rows have 0 duplicate source_pill, humanized provider labels, positional SourceAdd URI, FlatpakUser lock
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    let dup_src_pills = find_all_matching(
        controller
            .widgets()
            .sources_widgets
            .priority_slot
            .upcast_ref(),
        |w| {
            w.css_classes()
                .iter()
                .any(|c| c.as_str().starts_with("rpmx-src-"))
        },
    );
    assert!(
        dup_src_pills.is_empty(),
        "R-16: desktop Sources priority rows must not append duplicate source_pill"
    );
    let src_combo = find_combo_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "Source Provider",
    )
    .expect("Source Provider ComboRow");
    let combo_items = src_combo
        .model()
        .and_then(|m| m.downcast::<gtk::StringList>().ok())
        .expect("StringList model");
    assert_eq!(
        combo_items.string(0).as_deref(),
        Some("Fedora COPR"),
        "R-05: Source Provider item 0 must be 'Fedora COPR'"
    );
    assert_eq!(
        combo_items.string(1).as_deref(),
        Some("openSUSE OBS"),
        "R-05: Source Provider item 1 must be 'openSUSE OBS'"
    );

    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::SourceAdd {
        from: "flatpak".to_owned(),
        name: "flathub".to_owned(),
        uri: Some("https://dl.flathub.org/repo/flathub.flatpakrepo".to_owned()),
    });
    flush_events(12);
    if let Some(d) = win.visible_dialog() {
        d.close();
        flush_events(8);
    }
    let add_calls = calls.lock().expect("calls lock").clone();
    let src_add_inv = add_calls
        .iter()
        .find(|c| c.args.windows(2).any(|w| w == ["sources", "add"]))
        .expect("recorded sources add invocation");
    assert!(
        !src_add_inv.args.iter().any(|a| a == "--uri"),
        "R-23: SourceAdd must pass positional URI without invalid '--uri' flag: {:?}",
        src_add_inv.args
    );
    assert_eq!(
        src_add_inv.args.last().map(String::as_str),
        Some("https://dl.flathub.org/repo/flathub.flatpakrepo")
    );
    let src_add_task = scheduler
        .snapshot()
        .tasks
        .into_iter()
        .find(|t| t.label == "Add source flathub")
        .expect("Add source flathub task");
    assert_eq!(
        src_add_task.locks,
        vec![ResourceLock::FlatpakUser],
        "R-27: Flatpak user/ask SourceAdd must lock FlatpakUser rather than NativeSystem"
    );

    // R-29: ScopeSetting::Ask rollback omits --user / --system so confirmation sheet governs scope
    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::Rollback {
        source: "tarball".to_owned(),
        tx_id: "9".to_owned(),
    });
    flush_events(12);
    if let Some(d) = win.visible_dialog() {
        d.close();
        flush_events(8);
    }
    let rb_calls = calls.lock().expect("calls lock").clone();
    let rb_inv = rb_calls
        .iter()
        .find(|c| c.args.iter().any(|a| a == "rollback"))
        .expect("recorded rollback invocation");
    assert!(
        !rb_inv.args.iter().any(|a| a == "--user" || a == "--system"),
        "R-29: handle_rollback with ScopeSetting::Ask must omit --user/--system: {:?}",
        rb_inv.args
    );

    // R-32 + R-36: All 6 nav_list rows expose AccessibleProperty::Label (+ Updates count) and Ctrl+R shortcut registered
    for idx in 0..6 {
        let row = controller
            .widgets()
            .nav_list
            .row_at_index(idx)
            .expect("nav_list row");
        assert_eq!(row.accessible_role(), gtk::AccessibleRole::ListItem);
    }
    let controllers = win.observe_controllers();
    let mut triggers = Vec::new();
    for i in 0..controllers.n_items() {
        if let Some(obj) = controllers.item(i)
            && let Ok(sc) = obj.downcast::<gtk::ShortcutController>()
        {
            for j in 0..sc.n_items() {
                if let Some(s_obj) = sc.item(j)
                    && let Ok(shortcut) = s_obj.downcast::<gtk::Shortcut>()
                    && let Some(trig) = shortcut.trigger()
                {
                    triggers.push(trig.to_string());
                }
            }
        }
    }
    assert!(
        triggers.iter().any(|t| t == "<Control>r"),
        "R-36: ShortcutController must bind <Primary>r (<Control>r), got {triggers:?}"
    );

    win.close();
    controller.detach_runtime();

    // R-30 + R-29 + R-27: Empty Sources/History CTAs, Error hint in banner, Polkit banner dedup, and Roll Back lock gating
    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let lock_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    let _held_fp = lock_sched.submit(TaskRequest::direct(
        "Active Flatpak op".to_owned(),
        CommandInvocation {
            program: "rpmx".into(),
            args: vec![
                "--output".into(),
                "json".into(),
                "search".into(),
                "x".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::FlatpakUser],
        false,
    ));
    let mut empty_model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let empty_src_tid = TaskId(950);
    empty_model.set_active_sources_task(Some(empty_src_tid));
    let empty_hist_tid = TaskId(951);
    empty_model.set_active_history_task(Some(empty_hist_tid));
    empty_model.ingest_events(&[
        SchedulerEvent::Finished {
            task_id: empty_src_tid,
            state: TaskState::Succeeded,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: None,
        },
        SchedulerEvent::Finished {
            task_id: empty_hist_tid,
            state: TaskState::Succeeded,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);
    empty_model.set_error_banner(
        "mirror_down",
        "Mirror unreachable",
        Some("Check network connectivity.".to_owned()),
    );
    empty_model.set_tab(ViewTab::Sources);
    let mut empty_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(empty_model),
            scheduler: Some(Arc::clone(&lock_sched)),
            initial_tab: Some(ViewTab::Sources),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m4-empty-sources.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let empty_win = empty_ctrl.widgets().window.clone();
    empty_win.set_default_size(1024, 720);
    present_and_settle(&empty_win);

    // Error banner surfaces hint
    let err_banner_title = empty_ctrl.widgets().banner.title().to_string();
    assert!(
        err_banner_title.contains("Mirror unreachable")
            && err_banner_title.contains("Check network connectivity."),
        "R-29: UiBanner::Error must surface hint in banner title: {err_banner_title}"
    );
    assert!(
        find_button_by_label(empty_ctrl.widgets().content_box.upcast_ref(), "Refresh").is_some(),
        "R-30: empty Configured Repositories must offer Refresh button"
    );
    assert!(
        empty_ctrl.widgets().sources_widgets.add_btn.is_sensitive(),
        "R-27: Add Source (Fedora COPR) must remain available when only FlatpakUser lock is held"
    );
    empty_ctrl
        .widgets()
        .sources_widgets
        .src_combo
        .set_selected(2);
    flush_events(4);
    assert!(
        !empty_ctrl.widgets().sources_widgets.add_btn.is_sensitive(),
        "R-27: switching Source Provider to Flatpak must lock-gate Add Source while FlatpakUser is held"
    );

    empty_ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    assert!(
        find_status_title(
            empty_ctrl.widgets().content_box.upcast_ref(),
            "Transaction History"
        ),
        "R-06: Activity history group title must be 'Transaction History'"
    );
    assert!(
        find_button_by_label(
            empty_ctrl.widgets().content_box.upcast_ref(),
            "Load History"
        )
        .is_some(),
        "R-30: empty Transaction History must offer 'Load History' button"
    );

    {
        let mut st = gate.pair.lock().expect("gate lock");
        st.0 = true;
        gate.cv.notify_all();
    }
    flush_events(8);
    empty_win.close();
    empty_ctrl.detach_runtime();

    // Verify Roll Back button is disabled when matching lock is held
    let rb_gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let rb_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&rb_gate))),
        SchedulerConfig::default(),
    ));
    let _held_fp2 = rb_sched.submit(TaskRequest::direct(
        "Busy Flatpak task".to_owned(),
        CommandInvocation {
            program: "rpmx".into(),
            args: vec![
                "--output".into(),
                "json".into(),
                "search".into(),
                "x".into(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::FlatpakUser],
        false,
    ));
    let mut rb_model = seed_demo_model(&base_dir.join("icons-m4"));
    rb_model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(990),
        state: TaskState::ElevationDenied,
        exit_code: 12,
        staged: false,
        reboot_required: false,
        summary: Some("Polkit authorization was cancelled.".to_owned()),
    }]);
    rb_model.set_tab(ViewTab::Activity);
    let mut rb_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(rb_model),
            scheduler: Some(Arc::clone(&rb_sched)),
            initial_tab: Some(ViewTab::Activity),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m4-rb-lock.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let rb_win = rb_ctrl.widgets().window.clone();
    present_and_settle(&rb_win);
    let polkit_title = rb_ctrl.widgets().banner.title().to_string();
    assert_eq!(
        polkit_title
            .to_ascii_lowercase()
            .matches("cancelled")
            .count(),
        1,
        "R-30: Polkit PermissionDenied banner must not duplicate 'cancelled': {polkit_title}"
    );
    let locked_rb_btn =
        find_button_by_label(rb_ctrl.widgets().content_box.upcast_ref(), "Roll Back")
            .expect("Activity Roll Back button");
    assert!(
        !locked_rb_btn.is_sensitive(),
        "R-27: Roll Back button must be disabled when its resource lock (FlatpakUser) is held"
    );
    {
        let mut st = rb_gate.pair.lock().expect("rb_gate lock");
        st.0 = true;
        rb_gate.cv.notify_all();
    }
    flush_events(8);
    rb_win.close();
    rb_ctrl.detach_runtime();
}

fn find_all_matching<F>(root: &gtk::Widget, pred: F) -> Vec<gtk::Widget>
where
    F: Fn(&gtk::Widget) -> bool + Copy,
{
    let mut out = Vec::new();
    if pred(root) {
        out.push(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        out.extend(find_all_matching(&c, pred));
        child = c.next_sibling();
    }
    out
}

struct DpiResetGuard(gtk::Settings, i32);

impl Drop for DpiResetGuard {
    fn drop(&mut self) {
        self.0.set_gtk_xft_dpi(self.1);
    }
}

fn assert_stat_value_gpu_glyph_top_unclipped(win: &adw::ApplicationWindow) {
    let prefer_cairo = env::var_os("GSK_RENDERER").is_some_and(|v| v == "cairo");
    let gpu_renderer = if prefer_cairo {
        None
    } else {
        win.surface().and_then(|s| gsk::Renderer::for_surface(&s))
    };
    let renderer: gsk::Renderer = if let Some(r) = gpu_renderer {
        r
    } else {
        let cairo = gsk::CairoRenderer::new();
        let realized = win.surface().map_or_else(
            || cairo.realize_for_display(&gtk::prelude::WidgetExt::display(win)),
            |s| cairo.realize(Some(&s)),
        );
        if realized.is_err() {
            return;
        }
        cairo.upcast()
    };

    let lbl = gtk::Label::builder()
        .label("8")
        .css_classes(["rpmx-stat-value", "numeric"])
        .build();
    let rect = graphene::Rect::new(0.0, 0.0, 64.0, 64.0);
    let dark = gtk::gdk::RGBA::new(36.0 / 255.0, 36.0 / 255.0, 36.0 / 255.0, 1.0);
    let snapshot = gtk::Snapshot::new();
    snapshot.append_color(&dark, &rect);
    snapshot.append_layout(&lbl.layout(), &gtk::gdk::RGBA::WHITE);
    let Some(node) = snapshot.to_node() else {
        renderer.unrealize();
        panic!("stat value glyph snapshot returned None");
    };
    let tex = renderer.render_texture(&node, Some(&rect));
    renderer.unrealize();

    let mut dl = gtk::gdk::TextureDownloader::new(&tex);
    dl.set_format(gtk::gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = dl.download_bytes();
    let buf = bytes.as_ref();
    let mut row_widths = Vec::new();
    for y in 0..64usize {
        let row_start = y * stride;
        let width = (0..64usize)
            .filter(|&x| buf[row_start + x * 4].saturating_sub(36) > 60)
            .count();
        if width > 0 {
            row_widths.push(width);
        }
    }
    let font_name = gtk::Settings::default()
        .and_then(|s| s.gtk_font_name())
        .map_or_else(|| "<default>".to_owned(), |s| s.to_string());
    assert!(
        row_widths.len() >= 3 && row_widths[0] < row_widths[1].max(row_widths[2]),
        ".rpmx-stat-value digit '8' top arch clipped flat under font '{font_name}': scanline widths={row_widths:?}"
    );
}

#[allow(clippy::too_many_lines)]
fn verify_m3_a11y_stat_strip_contrast_and_layout(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m3-a11y");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));

    let mut model = GuiModel::new(
        RpmxConfig {
            flatpak_scope_setting: ScopeSetting::Ask,
            tarball_scope_setting: ScopeSetting::Ask,
            updates: UpdatesConfig {
                ignored: vec!["ignored-pkg".to_owned()],
                ..UpdatesConfig::default()
            },
            ..RpmxConfig::default()
        },
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let inst_tid = TaskId(701);
    let upd_tid = TaskId(702);
    let src_tid = TaskId(703);
    let hist_tid = TaskId(704);

    model.set_active_installed_task(Some(inst_tid));
    let inst_events: Vec<SchedulerEvent> = (0..1248)
        .map(|i| SchedulerEvent::Item {
            task_id: inst_tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: format!("pkg-{i:04}"),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
                verified: None,
                scope: None,
            })
            .expect("inst pkg"),
        })
        .collect();
    model.ingest_events(&inst_events);

    model.set_active_updates_task(Some(upd_tid));
    let upd_events: Vec<SchedulerEvent> = (0..9999)
        .map(|i| SchedulerEvent::Item {
            task_id: upd_tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: format!("upd-{i:04}"),
                version: Some("2.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: None,
                verified: None,
                scope: None,
            })
            .expect("upd pkg"),
        })
        .collect();
    model.ingest_events(&upd_events);

    model.set_active_sources_task(Some(src_tid));
    let src_events: Vec<SchedulerEvent> = (0..12)
        .map(|i| SchedulerEvent::Item {
            task_id: src_tid,
            kind: "source".to_owned(),
            data: serde_json::to_value(RepoSource {
                id: format!("src-{i}"),
                name: format!("Source {i}"),
                enabled: true,
                uri: None,
                source: Some("native".to_owned()),
            })
            .expect("src"),
        })
        .collect();
    model.ingest_events(&src_events);

    model.set_active_history_task(Some(hist_tid));
    let hist_events: Vec<SchedulerEvent> = (0..456)
        .map(|i| SchedulerEvent::Item {
            task_id: hist_tid,
            kind: "history-entry".to_owned(),
            data: serde_json::to_value(HistoryRecord {
                id: format!("h-{i}"),
                timestamp: Some("2026-12-04 12:00".to_owned()),
                command: format!("install pkg-{i}"),
                summary: None,
                source: Some("native".to_owned()),
                rollback_id: Some(format!("rb-{i}")),
            })
            .expect("hist"),
        })
        .collect();
    model.ingest_events(&hist_events);

    let search_tid = TaskId(705);
    model.set_active_browse_task(Some(search_tid));
    model.ingest_events(&[
        SchedulerEvent::Item {
            task_id: search_tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: "demo-browse".to_owned(),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
                installed: false,
                summary: Some("Demo browse package".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("browse pkg"),
        },
        SchedulerEvent::Finished {
            task_id: search_tid,
            state: TaskState::Succeeded,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ]);

    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m3-a11y-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);

    // 1. content_scroll must forbid horizontal scrolling
    let main_scroll = find_first_scrolled_window(controller.widgets().content_stack.upcast_ref())
        .expect("content_scroll");
    assert_eq!(
        main_scroll.hscrollbar_policy(),
        gtk::PolicyType::Never,
        "content_scroll must set hscrollbar_policy(Never)"
    );

    // 2. GPU glyph-atlas top-arch check (reproduces synthetic-bold fractional em clipping on Vulkan/GL)
    assert_stat_value_gpu_glyph_top_unclipped(&win);

    // 3. Stat-strip geometry & scaling checks across (1280,800), (740,700), (360,700) at 1.0x and 2.0x
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

    let shots_dir = env::var_os("RPMX_SHOTS_DIR").map(PathBuf::from);
    for (scale_dpi, scale_tag) in [(96 * 1024, "1.0x"), (96 * 1024 * 2, "2.0x")] {
        gtk_settings.set_gtk_xft_dpi(scale_dpi);
        flush_events(10);
        for (w, h, expect_2x2, expect_collapsed) in [
            (1280, 800, scale_dpi > 96 * 1024, scale_dpi > 96 * 1024),
            (740, 700, scale_dpi > 96 * 1024, scale_dpi > 96 * 1024),
            (360, 700, true, true),
            (740, 700, scale_dpi > 96 * 1024, scale_dpi > 96 * 1024),
        ] {
            win.set_default_size(w, h);
            let expected_layout = if expect_collapsed {
                rpmx_gui::model::LayoutMode::Compact
            } else {
                rpmx_gui::model::LayoutMode::Desktop
            };
            let _ = wait_for_condition(Duration::from_secs(6), || {
                let grid_ready = find_first_grid(controller.widgets().content_box.upcast_ref())
                    .is_some_and(|g| {
                        let target_cell = if expect_2x2 {
                            g.child_at(1, 1)
                        } else {
                            g.child_at(3, 0)
                        };
                        target_cell.is_some_and(|c| c.width() > 0 && c.height() > 0)
                    });
                win.width() == w
                    && controller.widgets().split_view.is_collapsed() == expect_collapsed
                    && controller.model().state().layout() == expected_layout
                    && grid_ready
            });
            assert_eq!(
                controller.widgets().split_view.is_collapsed(),
                expect_collapsed,
                "split_view collapsed state mismatch at {w}x{h} ({scale_tag})"
            );
            assert_eq!(
                controller.model().state().layout(),
                if expect_collapsed {
                    rpmx_gui::model::LayoutMode::Compact
                } else {
                    rpmx_gui::model::LayoutMode::Desktop
                },
                "model layout mismatch at {w}x{h} ({scale_tag})"
            );
            let (split_min_w, _, _, _) = controller
                .widgets()
                .split_view
                .measure(gtk::Orientation::Horizontal, -1);
            assert!(
                split_min_w <= w,
                "AdwNavigationSplitView min width {split_min_w} exceeds {w}x{h} ({scale_tag})"
            );
            if let Some(ref sd) = shots_dir {
                capture_png(
                    win.upcast_ref(),
                    &sd.join(format!("dashboard-stat-{w}x{h}-{scale_tag}.png")),
                    w,
                    h,
                );
            }
            let grid = find_first_grid(controller.widgets().content_box.upcast_ref())
                .unwrap_or_else(|| {
                    let mut children = Vec::new();
                    let mut ch = controller.widgets().content_box.first_child();
                    while let Some(c) = ch {
                        children.push(c.type_().name().to_owned());
                        ch = c.next_sibling();
                    }
                    panic!(
                        "Dashboard stat strip gtk::Grid missing at {w}x{h} ({scale_tag}); tab={:?}, children={children:?}",
                        controller.model().state().tab()
                    );
                });
            if expect_2x2 {
                assert!(
                    grid.child_at(1, 1).is_some(),
                    "stat strip must wrap to 2x2 at {w}x{h} ({scale_tag})"
                );
            }
            let content_page = &controller.widgets().content_page;
            let strip_bounds = grid
                .compute_bounds(content_page)
                .expect("strip bounds in content_page");
            #[allow(clippy::cast_precision_loss)]
            let page_w = content_page.width() as f32;
            assert!(
                strip_bounds.x() >= 0.0 && strip_bounds.x() + strip_bounds.width() <= page_w + 0.5,
                "stat strip overflow at {w}x{h} ({scale_tag}): strip_x={} strip_w={} page_w={page_w}",
                strip_bounds.x(),
                strip_bounds.width()
            );

            let stat_btns = find_all_matching(grid.upcast_ref(), |child| {
                child.has_css_class("rpmx-stat-cell")
            });
            assert_eq!(stat_btns.len(), 4);
            for btn_w in stat_btns {
                let btn = btn_w.downcast::<gtk::Button>().expect("stat btn");
                let vbox = btn.child().expect("stat cell vbox");
                assert_eq!(
                    vbox.valign(),
                    gtk::Align::Center,
                    "stat cell vbox must be vertically centered"
                );
                assert!(
                    vbox.margin_top() >= 6 && vbox.margin_bottom() >= 6,
                    "stat cell vbox must carry >=6px vertical margins so user button padding cannot squash digits"
                );
                let vb_bounds = vbox.compute_bounds(&btn).expect("vbox bounds in btn");
                #[allow(clippy::cast_precision_loss)]
                let (bw, bh) = (btn.width() as f32, btn.height() as f32);
                assert!(
                    vb_bounds.x() >= -0.5
                        && vb_bounds.y() >= -0.5
                        && vb_bounds.x() + vb_bounds.width() <= bw + 0.5
                        && vb_bounds.y() + vb_bounds.height() <= bh + 0.5,
                    "stat cell vbox overflow at {w}x{h} ({scale_tag}): vbox={vb_bounds:?} btn=({bw}, {bh})"
                );
                for lbl_w in find_all_matching(&vbox, glib::object::ObjectExt::is::<gtk::Label>) {
                    let lbl = lbl_w.downcast::<gtk::Label>().expect("stat label");
                    assert!(
                        !lbl.layout().is_ellipsized(),
                        "stat label '{}' ellipsized at {w}x{h} ({scale_tag})",
                        lbl.text()
                    );
                    let (min_w, _, _, _) = lbl.measure(gtk::Orientation::Horizontal, -1);
                    let (min_h, _, _, _) = lbl.measure(gtk::Orientation::Vertical, lbl.width());
                    assert!(
                        lbl.width() >= min_w && lbl.height() >= min_h,
                        "stat label '{}' clipped at {w}x{h} ({scale_tag}): alloc=({}x{}) min=({min_w}x{min_h})",
                        lbl.text(),
                        lbl.width(),
                        lbl.height()
                    );
                }
            }
        }
    }
    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(10);
    // Explicitly assert ViewportCollapsed(false) does not clobber StatStripCompact(true)
    controller.emit(AppMsg::StatStripCompact(true));
    controller.emit(AppMsg::ViewportCollapsed(true));
    controller.emit(AppMsg::ViewportCollapsed(false));
    flush_events(6);
    assert!(
        controller.model().state().is_stat_strip_compact(),
        "ViewportCollapsed(false) must not clobber StatStripCompact(true)"
    );
    let post_grid =
        find_first_grid(controller.widgets().content_box.upcast_ref()).expect("stat grid");
    assert!(
        post_grid.child_at(1, 1).is_some(),
        "stat strip must stay 2x2 after ViewportCollapsed(false) when StatStripCompact(true)"
    );
    win.set_default_size(1024, 720);
    flush_events(12);

    // 3. Sources AdwEntryRow must NOT set delegate placeholder_text (collides with floating title)
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    for entry_name in ["sources-name-entry", "sources-uri-entry"] {
        let row = find_widget_by_name(controller.widgets().content_box.upcast_ref(), entry_name)
            .and_then(|w| w.downcast::<adw::EntryRow>().ok())
            .expect("sources EntryRow");
        let text = find_entry_inner_text(&row).expect("inner GtkText");
        assert!(
            text.placeholder_text().is_none(),
            "{entry_name} must not set delegate placeholder_text (collides with AdwEntryRow title)"
        );
    }

    // 4. Review Transaction keeps summary visible at top on open (never scrolled under header bar)
    let cfg_snap = controller.model().state().config().clone();
    let draft = ConfirmationDraft::from_plan(
        TaskId(999),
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
        None,
        &cfg_snap,
    );
    dialogs::present_confirmation_dialog(&win, &draft, &scheduler, |_| {});
    flush_events(12);
    let confirm_dlg = win.visible_dialog().expect("Confirmation dialog");
    let summary_row = find_action_row_by_title(confirm_dlg.upcast_ref(), "Install demo & tool")
        .expect("Confirmation summary row");
    let sum_bounds = summary_row
        .compute_bounds(&confirm_dlg)
        .expect("summary bounds in dialog");
    assert!(
        sum_bounds.y() >= 40.0,
        "Review Transaction summary row clipped/scrolled under header bar: y={}",
        sum_bounds.y()
    );
    confirm_dlg.close();
    flush_events(6);

    // 5. Preferences page 3 tab title is "Updates", ignored validation error focuses EntryRow
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg_snap,
        None,
        Some(base_dir.join("m3-a11y-prefs.toml")),
        |_| {},
    );
    flush_events(10);
    prefs.set_visible_page_name("updates");
    flush_events(6);
    assert!(
        find_all_matching(prefs.upcast_ref(), |w| {
            w.clone()
                .downcast::<gtk::Label>()
                .is_ok_and(|l| l.text() == "Updates" && !l.layout().is_ellipsized())
        })
        .into_iter()
        .next()
        .is_some(),
        "Preferences page 3 tab title must be unellipsized 'Updates'"
    );
    let ign_entry = find_entry_row_by_title(prefs.upcast_ref(), "Add Package Name to Ignore")
        .expect("Ignored entry row");
    let ign_add = find_button_by_label(ign_entry.upcast_ref(), "Add").expect("Ignored Add btn");
    ign_add.emit_clicked();
    flush_events(4);
    let ign_text = find_entry_inner_text(&ign_entry).expect("ign_entry inner GtkText");
    assert!(
        ign_text.is_focus(),
        "empty Ignored Add submit must move focus onto the errored EntryRow"
    );
    prefs.close();
    flush_events(6);

    // 6. Feedback export_status hidden when empty
    dialogs::present_feedback_dialog(&win, &cfg_snap);
    flush_events(8);
    let fb_dlg = win.visible_dialog().expect("Feedback dialog");
    let empty_visible_labels = find_all_matching(fb_dlg.upcast_ref(), |w| {
        w.is_visible()
            && w.clone()
                .downcast::<gtk::Label>()
                .is_ok_and(|l| l.text().is_empty() && l.has_css_class("dim-label"))
    });
    assert!(
        empty_visible_labels.is_empty(),
        "Feedback empty export_status label must be hidden until populated"
    );
    fb_dlg.close();
    flush_events(6);

    // 7. Shortcuts rows set title_lines(2)
    dialogs::present_shortcuts_dialog(&win);
    flush_events(8);
    let sc_dlg = win.visible_dialog().expect("Shortcuts dialog");
    let sc_row =
        find_action_row_by_title(sc_dlg.upcast_ref(), "Search Packages or Filter Active List")
            .expect("Shortcuts row");
    assert_eq!(
        sc_row.title_lines(),
        2,
        "Shortcuts dialog rows must allow 2 title lines"
    );
    sc_dlg.close();
    flush_events(6);

    // 8. M3 A11y regression assertions: LabelledBy must not shadow contextual Property::Label
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(8);
    let mirror_row = find_action_row_by_title(
        controller.widgets().content_box.upcast_ref(),
        "Mirror Policy & Resolution Order",
    )
    .expect("Dashboard Mirror Policy row");
    let mirror_btn = find_button_by_label(mirror_row.upcast_ref(), "Manage Sources")
        .expect("Dashboard Manage Sources button");
    assert!(
        !gtk::test_accessible_has_relation(&mirror_btn, gtk::AccessibleRelation::LabelledBy),
        "mirror_row action button must clear LabelledBy"
    );
    assert!(
        gtk::test_accessible_has_property(&mirror_btn, gtk::AccessibleProperty::Label),
        "mirror_row action button must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&mirror_btn, gtk::AccessibleRelation::DescribedBy),
        "mirror_row action button must set DescribedBy"
    );
    assert!(
        gtk::test_accessible_has_property(
            &controller.widgets().pill_progress,
            gtk::AccessibleProperty::Label
        ),
        "pill_progress must expose AccessibleProperty::Label"
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(8);
    let install_btn =
        find_button_by_label(controller.widgets().content_box.upcast_ref(), "Install")
            .expect("Browse Install button");
    assert!(
        !gtk::test_accessible_has_relation(&install_btn, gtk::AccessibleRelation::LabelledBy),
        "Browse Install button must clear LabelledBy so contextual Label surfaces in AT-SPI"
    );
    assert!(
        gtk::test_accessible_has_property(&install_btn, gtk::AccessibleProperty::Label),
        "Browse Install button must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&install_btn, gtk::AccessibleRelation::DescribedBy),
        "Browse Install button must set DescribedBy"
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(8);
    let remove_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Remove")
        .expect("Installed Remove button");
    assert!(
        !gtk::test_accessible_has_relation(&remove_btn, gtk::AccessibleRelation::LabelledBy),
        "Installed Remove button must clear LabelledBy"
    );
    assert!(
        gtk::test_accessible_has_property(&remove_btn, gtk::AccessibleProperty::Label),
        "Installed Remove button must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&remove_btn, gtk::AccessibleRelation::DescribedBy),
        "Installed Remove button must set DescribedBy"
    );
    let page_prev = find_widget_by_name(controller.widgets().content_box.upcast_ref(), "page-prev")
        .and_then(|w| w.downcast::<gtk::Button>().ok())
        .expect("Installed page-prev button");
    assert!(
        !gtk::test_accessible_has_relation(&page_prev, gtk::AccessibleRelation::LabelledBy),
        "page-prev must clear LabelledBy"
    );
    assert!(
        gtk::test_accessible_has_property(&page_prev, gtk::AccessibleProperty::Label),
        "page-prev must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&page_prev, gtk::AccessibleRelation::DescribedBy),
        "page-prev must set DescribedBy"
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    let ignore_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Ignore")
        .expect("Updates Ignore button");
    let update_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Update")
        .expect("Updates Update button");
    for (name, btn) in [
        ("Updates Ignore", &ignore_btn),
        ("Updates Update", &update_btn),
    ] {
        assert!(
            !gtk::test_accessible_has_relation(btn, gtk::AccessibleRelation::LabelledBy),
            "{name} button must clear LabelledBy"
        );
        assert!(
            gtk::test_accessible_has_property(btn, gtk::AccessibleProperty::Label),
            "{name} button must set AccessibleProperty::Label"
        );
        assert!(
            gtk::test_accessible_has_relation(btn, gtk::AccessibleRelation::DescribedBy),
            "{name} button must set DescribedBy"
        );
    }

    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    let src_rm_btn = find_button_by_label(controller.widgets().content_box.upcast_ref(), "Remove")
        .expect("Sources Remove button");
    assert!(
        !gtk::test_accessible_has_relation(&src_rm_btn, gtk::AccessibleRelation::LabelledBy),
        "Sources Remove button must clear LabelledBy"
    );
    assert!(
        gtk::test_accessible_has_property(&src_rm_btn, gtk::AccessibleProperty::Label),
        "Sources Remove button must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&src_rm_btn, gtk::AccessibleRelation::DescribedBy),
        "Sources Remove button must set DescribedBy"
    );

    let tc_gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let tc_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&tc_gate))),
        SchedulerConfig::default(),
    ));
    let _ = tc_sched.submit(TaskRequest::direct(
        "Install demo-task".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["search".to_owned(), "demo".to_owned()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    flush_events(6);
    dialogs::present_task_centre_dialog(&win, &tc_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre dialog");
    let cancel_btn =
        find_button_by_label(tc_dlg.upcast_ref(), "Cancel").expect("Task Centre Cancel button");
    assert!(
        !gtk::test_accessible_has_relation(&cancel_btn, gtk::AccessibleRelation::LabelledBy),
        "Task Centre Cancel button must clear LabelledBy"
    );
    assert!(
        gtk::test_accessible_has_property(&cancel_btn, gtk::AccessibleProperty::Label),
        "Task Centre Cancel button must set AccessibleProperty::Label"
    );
    assert!(
        gtk::test_accessible_has_relation(&cancel_btn, gtk::AccessibleRelation::DescribedBy),
        "Task Centre Cancel button must set DescribedBy"
    );
    tc_dlg.close();
    {
        let mut st = tc_gate.pair.lock().expect("tc_gate lock");
        st.0 = true;
        tc_gate.cv.notify_all();
    }
    flush_events(6);

    win.close();
    controller.detach_runtime();
}

fn find_switch_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::SwitchRow> {
    if let Ok(row) = root.clone().downcast::<adw::SwitchRow>()
        && row.title() == title
    {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_switch_row_by_title(&c, title) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

struct RecordingTwoPhaseExecutor {
    calls: Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
    default_requires_elevation: bool,
}

impl CommandExecutor for RecordingTwoPhaseExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.calls
            .lock()
            .expect("recording two-phase calls lock")
            .push(invocation.clone());
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let cmd = invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && *a != "json")
            .cloned()
            .unwrap_or_default();
        let source = invocation
            .args
            .windows(2)
            .find(|w| w[0] == "--from")
            .map_or_else(|| "native".to_owned(), |w| w[1].clone());
        let pkg = invocation
            .args
            .last()
            .cloned()
            .unwrap_or_else(|| "demo".to_owned());
        let requires_elevation = if invocation.args.iter().any(|a| a == "--system") {
            true
        } else if invocation.args.iter().any(|a| a == "--user") {
            false
        } else {
            self.default_requires_elevation
        };
        let preview =
            !is_yes && matches!(cmd.as_str(), "install" | "remove" | "update" | "rollback");
        if preview {
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: cmd.clone(),
                source: source.clone(),
                requires_elevation,
                reboot_required: false,
                summary: format!("{cmd} {pkg}"),
                changes: vec![PlannedChange {
                    action: cmd,
                    name: pkg,
                    version: Some("1.0".to_owned()),
                    source,
                }],
            }));
        }
        let exit_code = if preview { 10 } else { 0 };
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code,
            staged: false,
            reboot_required: false,
            summary: Some("Done".to_owned()),
        }));
        Ok(Box::new(ScriptedDummyHandle(exit_code)))
    }
}

#[allow(clippy::too_many_lines)]
fn verify_r3_gui_uninstall_delete_data(base_dir: &Path) {
    const DELETE_SWITCH_TITLE: &str = "Also remove application data and cache";
    let icon_dir = base_dir.join("icons-r3-gui");
    let _ = fs::create_dir_all(&icon_dir);

    let wait_for_confirm_dialog = |win: &adw::ApplicationWindow| -> adw::Dialog {
        for _ in 0..40 {
            flush_events(3);
            if let Some(dlg) = win.visible_dialog()
                && dlg.is_mapped()
                && dlg.height() > 0
                && win.is_active()
            {
                return dlg;
            }
        }
        panic!(
            "timed out waiting for mapped/active Review Transaction dialog (visible={}, is_active={})",
            win.visible_dialog().is_some(),
            win.is_active()
        );
    };
    let wait_for_switch_mapped = |win: &adw::ApplicationWindow,
                                  sw: &adw::SwitchRow,
                                  label: &str| {
        for _ in 0..25 {
            flush_events(2);
            if sw.is_mapped() && sw.height() > 0 && win.is_active() {
                return;
            }
        }
        assert!(
            win.is_active(),
            "{label}: test window became inactive on display compositor before SwitchRow interaction"
        );
        assert!(
            sw.is_mapped() && sw.height() > 0,
            "{label}: delete-data SwitchRow did not map with non-zero height"
        );
    };
    let wait_for_apply_call = |label: &str,
                               calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>|
     -> CommandInvocation {
        for _ in 0..50 {
            flush_events(3);
            if let Some(found) = calls
                .lock()
                .expect("calls lock")
                .iter()
                .find(|c| c.args.iter().any(|a| a == "--yes"))
                .cloned()
            {
                return found;
            }
        }
        let recorded: Vec<Vec<String>> = calls
            .lock()
            .expect("calls lock")
            .iter()
            .map(|c| c.args.clone())
            .collect();
        panic!(
            "{label}: timed out waiting for --yes apply CommandInvocation; recorded={recorded:?}"
        );
    };
    let launch_with_cfg = |name: &str, cfg: RpmxConfig, default_elev: bool| {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sched = Arc::new(ExecutionScheduler::new(
            Arc::new(RecordingTwoPhaseExecutor {
                calls: Arc::clone(&calls),
                default_requires_elevation: default_elev,
            }),
            SchedulerConfig::default(),
        ));
        let model = GuiModel::new(
            cfg,
            CliBridge::Direct {
                program: "rpmx".to_owned(),
            },
        );
        let ctrl = AppModel::builder()
            .launch(AppInit {
                headless_smoke: false,
                model: Some(model),
                scheduler: Some(Arc::clone(&sched)),
                icon_cache_dirs: Some(vec![icon_dir.clone()]),
                skip_startup_queries: true,
                config_path: Some(base_dir.join(format!("{name}.toml"))),
                cache_dir: Some(base_dir.join("cache")),
                ..Default::default()
            })
            .detach();
        let win = ctrl.widgets().window.clone();
        present_and_settle(&win);
        (ctrl, win, sched, calls)
    };

    // Case 1: AppImage remove — default preserves data
    {
        let (mut ctrl, win, _sched, calls) =
            launch_with_cfg("r3-case1", RpmxConfig::default(), false);
        ctrl.emit(AppMsg::Remove {
            source: "appimage".to_owned(),
            pkg: "krita".to_owned(),
            scope: None,
        });
        let dlg = wait_for_confirm_dialog(&win);
        let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
            .expect("Case 1: AppImage remove must show delete-data SwitchRow");
        wait_for_switch_mapped(&win, &sw, "Case 1");
        assert!(!sw.is_active(), "Case 1: switch must default to unchecked");
        assert!(sw.is_sensitive(), "Case 1: switch must be sensitive");
        assert!(
            sw.is_focusable(),
            "Case 1: switch must remain keyboard-focusable"
        );
        assert!(
            !sw.uses_markup(),
            "Case 1: switch must disable Pango markup"
        );
        let sub = sw.subtitle().unwrap_or_default().to_string();
        assert!(
            sub.contains("portable") && sub.contains("Rollback cannot restore"),
            "Case 1: identify AppImage portable data and the consequence of deletion: {sub}"
        );
        assert!(
            !sub.contains("WARNING") && !sub.contains("DANGER"),
            "Case 1: subtitle must be non-alarmist: {sub}"
        );
        let rm_btn =
            find_button_by_label(dlg.upcast_ref(), "Remove").expect("Case 1: Remove button");
        rm_btn.emit_clicked();
        let apply = wait_for_apply_call("Case 1", &calls);
        assert!(
            !apply.args.iter().any(|a| a == "--delete-data"),
            "Case 1: default AppImage uninstall must omit --delete-data: {:?}",
            apply.args
        );
        flush_events(4);
        win.close();
        flush_events(4);
        ctrl.detach_runtime();
    }

    // Case 2: AppImage & GitHub Releases remove — opt-in passes --delete-data & keyboard reachable
    for source in ["appimage", "github-releases"] {
        let (mut ctrl, win, _sched, calls) =
            launch_with_cfg(&format!("r3-case2-{source}"), RpmxConfig::default(), false);
        ctrl.emit(AppMsg::Remove {
            source: source.to_owned(),
            pkg: "obsidian".to_owned(),
            scope: None,
        });
        let dlg = wait_for_confirm_dialog(&win);
        let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
            .unwrap_or_else(|| panic!("Case 2 ({source}): missing SwitchRow"));
        let rm_btn = find_button_by_label(dlg.upcast_ref(), "Remove")
            .unwrap_or_else(|| panic!("Case 2 ({source}): missing Remove button"));
        wait_for_switch_mapped(&win, &sw, &format!("Case 2 ({source})"));
        assert!(
            win.is_active(),
            "Case 2 ({source}): test window must be active before Tab focus walk"
        );
        let visited = walk_focus_forward(&win, dlg.upcast_ref(), 24);
        assert!(
            visited.iter().any(|w| w == sw.upcast_ref::<gtk::Widget>()),
            "Case 2 ({source}): Tab focus traversal must reach delete-data SwitchRow"
        );
        assert!(
            visited
                .iter()
                .any(|w| w == rm_btn.upcast_ref::<gtk::Widget>()),
            "Case 2 ({source}): Tab focus traversal must reach Remove button"
        );
        sw.set_active(true);
        flush_events(4);
        assert!(sw.is_active());
        rm_btn.emit_clicked();
        let apply = wait_for_apply_call(&format!("Case 2 ({source})"), &calls);
        assert!(
            apply.args.iter().any(|a| a == "--delete-data"),
            "Case 2 ({source}): opt-in uninstall must pass --delete-data: {:?}",
            apply.args
        );
        flush_events(4);
        win.close();
        flush_events(4);
        ctrl.detach_runtime();
    }

    // Case 3: Flatpak remove with ScopeSetting::Ask — reactive disable/uncheck/re-enable
    {
        let ask_cfg = RpmxConfig {
            flatpak_scope_setting: ScopeSetting::Ask,
            ..Default::default()
        };
        let (mut ctrl, win, _sched, calls) = launch_with_cfg("r3-case3a", ask_cfg.clone(), false);
        ctrl.emit(AppMsg::Remove {
            source: "flatpak".to_owned(),
            pkg: "org.gimp.GIMP".to_owned(),
            scope: None,
        });
        let dlg = wait_for_confirm_dialog(&win);
        let combo = find_combo_row_by_title(dlg.upcast_ref(), "Transaction Scope")
            .expect("Case 3a: Transaction Scope ComboRow");
        assert_eq!(combo.selected(), 0, "Case 3a: Ask scope defaults to User");
        let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
            .expect("Case 3a: Flatpak Ask SwitchRow");
        wait_for_switch_mapped(&win, &sw, "Case 3a");
        assert!(sw.is_sensitive());
        let sub = sw.subtitle().unwrap_or_default();
        assert!(sub.contains("~/.var/app/") && sub.contains("Rollback cannot restore"));
        assert!(!sw.is_active());
        sw.set_active(true);
        flush_events(3);
        assert!(sw.is_active());

        combo.set_selected(1); // System (Administrator)
        flush_events(4);
        assert!(
            !sw.is_sensitive(),
            "Case 3a: switching to System must disable delete-data SwitchRow"
        );
        assert!(
            !sw.is_active(),
            "Case 3a: switching to System must uncheck delete-data SwitchRow"
        );
        assert!(
            sw.has_css_class("rpmx-option-row"),
            "Case 3a: SwitchRow must carry .rpmx-option-row for >=4.5:1 disabled contrast"
        );
        let disabled_sub = sw.subtitle().unwrap_or_default().to_string();
        assert!(
            disabled_sub.to_ascii_lowercase().contains("user"),
            "Case 3a: disabled subtitle should explain User-scope restriction: {disabled_sub}"
        );
        let rm_btn =
            find_button_by_label(dlg.upcast_ref(), "Remove").expect("Case 3a: Remove button");
        rm_btn.emit_clicked();
        let apply = wait_for_apply_call("Case 3a", &calls);
        assert!(
            apply.args.iter().any(|a| a == "--system"),
            "Case 3a: System scope confirm must pass --system: {:?}",
            apply.args
        );
        assert!(
            !apply.args.iter().any(|a| a == "--delete-data"),
            "Case 3a: System scope confirm must omit --delete-data: {:?}",
            apply.args
        );
        flush_events(4);
        win.close();
        flush_events(4);
        ctrl.detach_runtime();

        // Case 3b: User -> System -> User keeps unchecked until explicit re-opt-in
        let (mut ctrl2, win2, _sched2, calls2) = launch_with_cfg("r3-case3b", ask_cfg, false);
        ctrl2.emit(AppMsg::Remove {
            source: "flatpak".to_owned(),
            pkg: "org.gimp.GIMP".to_owned(),
            scope: None,
        });
        let dlg2 = wait_for_confirm_dialog(&win2);
        let combo2 = find_combo_row_by_title(dlg2.upcast_ref(), "Transaction Scope")
            .expect("Case 3b: ComboRow");
        let sw2 = find_switch_row_by_title(dlg2.upcast_ref(), DELETE_SWITCH_TITLE)
            .expect("Case 3b: SwitchRow");
        wait_for_switch_mapped(&win2, &sw2, "Case 3b");
        sw2.set_active(true);
        flush_events(3);
        combo2.set_selected(1);
        flush_events(4);
        assert!(!sw2.is_sensitive() && !sw2.is_active());

        combo2.set_selected(0); // Back to User
        flush_events(4);
        assert!(
            sw2.is_sensitive(),
            "Case 3b: switching back to User must re-enable SwitchRow"
        );
        assert!(
            !sw2.is_active(),
            "Case 3b: switching back to User must leave SwitchRow unchecked until explicit opt-in"
        );
        sw2.set_active(true);
        flush_events(3);
        let rm_btn2 =
            find_button_by_label(dlg2.upcast_ref(), "Remove").expect("Case 3b: Remove button");
        rm_btn2.emit_clicked();
        let apply2 = wait_for_apply_call("Case 3b", &calls2);
        assert!(
            apply2.args.iter().any(|a| a == "--user")
                && apply2.args.iter().any(|a| a == "--delete-data"),
            "Case 3b: re-opted-in User uninstall must pass --user and --delete-data: {:?}",
            apply2.args
        );
        flush_events(4);
        win2.close();
        flush_events(4);
        ctrl2.detach_runtime();
    }

    // Case 4: Tarball remove — ScopeSetting::User vs ScopeSetting::System
    {
        let tb_user_cfg = RpmxConfig {
            tarball_scope_setting: ScopeSetting::User,
            ..Default::default()
        };
        let (mut ctrl, win, _sched, calls) = launch_with_cfg("r3-case4-user", tb_user_cfg, false);
        ctrl.emit(AppMsg::Remove {
            source: "tarball".to_owned(),
            pkg: "helix".to_owned(),
            scope: None,
        });
        let dlg = wait_for_confirm_dialog(&win);
        let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
            .expect("Case 4 (User): tarball remove must show SwitchRow");
        wait_for_switch_mapped(&win, &sw, "Case 4 (User)");
        assert!(!sw.is_active());
        sw.set_active(true);
        flush_events(3);
        find_button_by_label(dlg.upcast_ref(), "Remove")
            .expect("Case 4 (User): Remove button")
            .emit_clicked();
        let apply = wait_for_apply_call("Case 4 (User)", &calls);
        assert!(
            apply.args.iter().any(|a| a == "--delete-data"),
            "Case 4 (User): tarball opt-in must pass --delete-data: {:?}",
            apply.args
        );
        flush_events(4);
        win.close();
        flush_events(4);
        ctrl.detach_runtime();

        let tb_sys_cfg = RpmxConfig {
            tarball_scope_setting: ScopeSetting::System,
            ..Default::default()
        };
        let (mut ctrl_sys, win_sys, _sched_sys, calls_sys) =
            launch_with_cfg("r3-case4-sys", tb_sys_cfg, true);
        ctrl_sys.emit(AppMsg::Remove {
            source: "tarball".to_owned(),
            pkg: "helix".to_owned(),
            scope: None,
        });
        let dlg_sys = wait_for_confirm_dialog(&win_sys);
        assert!(
            find_switch_row_by_title(dlg_sys.upcast_ref(), DELETE_SWITCH_TITLE).is_none(),
            "Case 4 (System): tarball System remove must omit delete-data SwitchRow"
        );
        find_button_by_label(dlg_sys.upcast_ref(), "Remove")
            .expect("Case 4 (System): Remove button")
            .emit_clicked();
        let apply_sys = wait_for_apply_call("Case 4 (System)", &calls_sys);
        assert!(
            !apply_sys.args.iter().any(|a| a == "--delete-data"),
            "Case 4 (System): tarball System remove must omit --delete-data: {:?}",
            apply_sys.args
        );
        flush_events(4);
        win_sys.close();
        flush_events(4);
        ctrl_sys.detach_runtime();
    }

    // Case 5: Unsupported source/action omission & trimmed source/action dialog labels
    {
        let (mut ctrl, win, sched, _calls) =
            launch_with_cfg("r3-case5", RpmxConfig::default(), false);
        let native_draft = ConfirmationDraft::from_plan(
            TaskId(910),
            ConfirmPlan {
                action: "remove".to_owned(),
                source: "native".to_owned(),
                requires_elevation: true,
                reboot_required: false,
                summary: "Remove htop".to_owned(),
                changes: vec![PlannedChange {
                    action: "remove".to_owned(),
                    name: "htop".to_owned(),
                    version: Some("3.3".to_owned()),
                    source: "native".to_owned(),
                }],
            },
            None,
            &RpmxConfig::default(),
        );
        dialogs::present_confirmation_dialog(&win, &native_draft, &sched, |_| {});
        let dlg_native = wait_for_confirm_dialog(&win);
        assert!(
            find_switch_row_by_title(dlg_native.upcast_ref(), DELETE_SWITCH_TITLE).is_none(),
            "Case 5: native remove must omit delete-data SwitchRow"
        );
        dlg_native.close();
        flush_events(5);

        let appimage_install_draft = ConfirmationDraft::from_plan(
            TaskId(911),
            ConfirmPlan {
                action: "install".to_owned(),
                source: "appimage".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Install krita".to_owned(),
                changes: vec![PlannedChange {
                    action: "install".to_owned(),
                    name: "krita".to_owned(),
                    version: None,
                    source: "appimage".to_owned(),
                }],
            },
            None,
            &RpmxConfig::default(),
        );
        dialogs::present_confirmation_dialog(&win, &appimage_install_draft, &sched, |_| {});
        let dlg_inst = wait_for_confirm_dialog(&win);
        assert!(
            find_switch_row_by_title(dlg_inst.upcast_ref(), DELETE_SWITCH_TITLE).is_none(),
            "Case 5: appimage install must omit delete-data SwitchRow"
        );
        dlg_inst.close();
        flush_events(5);

        let padded_flatpak_draft = ConfirmationDraft::from_plan(
            TaskId(912),
            ConfirmPlan {
                action: "remove".to_owned(),
                source: " Flatpak ".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Remove org.gimp.GIMP".to_owned(),
                changes: vec![],
            },
            None,
            &RpmxConfig {
                flatpak_scope_setting: ScopeSetting::Ask,
                ..Default::default()
            },
        );
        dialogs::present_confirmation_dialog(&win, &padded_flatpak_draft, &sched, |_| {});
        let dlg_fp = wait_for_confirm_dialog(&win);
        let fp_combo = find_combo_row_by_title(dlg_fp.upcast_ref(), "Transaction Scope")
            .expect("Case 5: padded Flatpak Transaction Scope ComboRow");
        let fp_model = fp_combo
            .model()
            .and_then(|m| m.downcast::<gtk::StringList>().ok())
            .expect("Case 5: ComboRow StringList model");
        assert_eq!(fp_model.string(0).as_deref(), Some("User"));
        assert_eq!(
            fp_model.string(1).as_deref(),
            Some("System (Administrator)")
        );
        dlg_fp.close();
        flush_events(5);

        let padded_tarball_draft = ConfirmationDraft::from_plan(
            TaskId(913),
            ConfirmPlan {
                action: " Install ".to_owned(),
                source: " Tarball ".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Install helix".to_owned(),
                changes: vec![],
            },
            None,
            &RpmxConfig::default(),
        );
        dialogs::present_confirmation_dialog(&win, &padded_tarball_draft, &sched, |_| {});
        let dlg_tb = wait_for_confirm_dialog(&win);
        assert!(
            find_entry_row_by_title(dlg_tb.upcast_ref(), "Optional SHA256 Checksum").is_some(),
            "Case 5: padded Tarball Install must show SHA256 EntryRow"
        );
        dlg_tb.close();
        flush_events(5);

        win.close();
        flush_events(4);
        ctrl.detach_runtime();
    }
}

fn assert_no_hidden_preceding_siblings(widget: &gtk::Widget, label: &str) {
    let parent = widget
        .parent()
        .unwrap_or_else(|| panic!("{label}: widget has no parent"));
    let mut sib = parent.first_child();
    while let Some(s) = sib {
        if &s == widget {
            break;
        }
        assert!(
            s.is_visible() && s.is_mapped(),
            "{label}: hidden/unmapped preceding sibling {} ({:?}) before {}",
            s.type_().name(),
            s.widget_name(),
            widget.type_().name()
        );
        sib = s.next_sibling();
    }
}

#[allow(clippy::too_many_lines)]
fn verify_m5_s1_gui_a11y_and_layout_fixes(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m5-s1");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let model = seed_demo_model(&icon_dir);
    let mut controller = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m5-s1-config.toml")),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = controller.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);

    // 1. nav_list must use ListTabBehavior::Item so Tab does not step through all sidebar rows or switch tabs
    assert_eq!(
        controller.widgets().nav_list.tab_behavior(),
        gtk::ListTabBehavior::Item,
        "nav_list must use ListTabBehavior::Item to prevent Tab focus trap and accidental tab switches"
    );
    let sidebar_chain = walk_focus_forward(&win, controller.widgets().nav_list.upcast_ref(), 16);
    let nav_row_stops = sidebar_chain
        .iter()
        .filter(|w| w.is::<gtk::ListBoxRow>())
        .count();
    assert!(
        nav_row_stops <= 1,
        "nav_list Tab traversal must stop at most once on active row, visited {nav_row_stops} rows"
    );
    assert_eq!(
        controller.model().state().tab(),
        ViewTab::Dashboard,
        "Tabbing through nav_list must not switch active view away from Dashboard"
    );
    let browse_row = controller
        .widgets()
        .nav_list
        .row_at_index(1)
        .expect("Browse nav row");
    let dash_row = controller
        .widgets()
        .nav_list
        .row_at_index(0)
        .expect("Dashboard nav row");
    if controller.widgets().split_view.is_collapsed() {
        // Under narrow <720px displays (e.g., default 640x480 Xvfb), row_selected intentionally
        // ignores programmatic selection and row activation drives navigation.
        browse_row.activate();
        flush_events(6);
        assert_eq!(
            controller.model().state().tab(),
            ViewTab::Browse,
            "activating nav_list row 1 must switch tab to Browse when collapsed"
        );
        dash_row.activate();
        flush_events(6);
        assert_eq!(
            controller.model().state().tab(),
            ViewTab::Dashboard,
            "activating nav_list row 0 must switch tab back to Dashboard when collapsed"
        );
    } else {
        controller.widgets().nav_list.select_row(Some(&browse_row));
        flush_events(6);
        assert_eq!(
            controller.model().state().tab(),
            ViewTab::Browse,
            "selecting nav_list row 1 must still switch tab to Browse"
        );
        controller.widgets().nav_list.select_row(Some(&dash_row));
        flush_events(6);
        assert_eq!(
            controller.model().state().tab(),
            ViewTab::Dashboard,
            "selecting nav_list row 0 must still switch tab back to Dashboard"
        );
    }

    // 2a. PreferencesDialog must have zero hidden PreferencesGroup siblings preceding visible groups
    let cfg_snap = controller.model().state().config().clone();
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg_snap,
        None,
        Some(base_dir.join("m5-s1-prefs.toml")),
        |_| {},
    );
    flush_events(10);
    for page_name in ["sources", "appearance", "updates", "advanced"] {
        prefs.set_visible_page_name(page_name);
        flush_events(4);
        let groups = find_all_matching(
            prefs.upcast_ref(),
            glib::object::ObjectExt::is::<adw::PreferencesGroup>,
        );
        for grp in groups {
            if grp.is_visible() && grp.is_mapped() {
                let parent = grp.parent().expect("PreferencesGroup parent");
                let mut sib = parent.first_child();
                while let Some(s) = sib {
                    if s == grp {
                        break;
                    }
                    if s.is::<adw::PreferencesGroup>() {
                        assert!(
                            s.is_visible() && s.is_mapped(),
                            "Preferences page '{page_name}': hidden/unmapped preceding AdwPreferencesGroup before visible group"
                        );
                    }
                    sib = s.next_sibling();
                }
            }
        }
    }
    prefs.close();
    flush_events(6);

    // 2b. Installed & Updates list_filter_bar must have zero hidden preceding siblings in content_toolbar
    for tab in [ViewTab::Installed, ViewTab::Updates] {
        controller.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        assert!(
            controller.widgets().list_filter_bar.is_visible(),
            "{tab:?}: precondition list_filter_bar visible"
        );
        assert_no_hidden_preceding_siblings(
            controller.widgets().list_filter_bar.upcast_ref(),
            &format!("{tab:?} list_filter_bar"),
        );
    }

    // 2c. Browse empty/status state must have zero unmapped preceding siblings in content_stack
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(
        controller.widgets().status_box.is_mapped(),
        "Browse Day-1 status_box must be mapped"
    );
    assert_no_hidden_preceding_siblings(
        controller.widgets().status_box.upcast_ref(),
        "Browse status_box in content_stack",
    );

    // 2d. Sources focus traversal must step cleanly past Source Provider AdwComboRow to Add Source controls
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    let content = controller.widgets().content_box.clone();
    let find_add_source = || find_button_by_label(content.upcast_ref(), "Add Source");
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            win.is_active() && find_add_source().is_some_and(|b| b.is_mapped() && b.width() > 0)
        }),
        "Sources needs an active window and mapped Add Source button. For headless Wayland use scripts/e2e/test-wayland.sh"
    );
    let provider = find_combo_row_by_title(content.upcast_ref(), "Source Provider")
        .expect("Source Provider ComboRow");
    let src_add_btn = find_add_source().expect("Sources Add Source button");
    let src_chain = walk_focus_forward(&win, controller.widgets().content_stack.upcast_ref(), 40);
    let mut stops = src_chain.iter();
    assert!(
        stops.any(|w| w == provider.upcast_ref::<gtk::Widget>()),
        "Sources Tab traversal must reach Source Provider"
    );
    assert!(
        stops.any(|w| w == src_add_btn.upcast_ref::<gtk::Widget>()),
        "Sources Tab traversal must reach Add Source past Source Provider AdwComboRow"
    );

    win.close();
    controller.detach_runtime();
    flush_events(6);

    // 3. 360x700 at 2.0x DPI must keep AdwNavigationSplitView min width <= 360px across ALL 6 tabs
    //    Launch a fresh window sized before present() so WM-less Xvfb creates it at 360px width.
    let compact_icon_dir = base_dir.join("icons-m5-s1-compact");
    let _ = fs::create_dir_all(&compact_icon_dir);
    let compact_model = seed_demo_model(&compact_icon_dir);
    let mut compact_ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(compact_model),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![compact_icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m5-s1-compact-config.toml")),
            cache_dir: Some(base_dir.join("cache-compact")),
            ..Default::default()
        })
        .detach();
    let compact_win = compact_ctrl.widgets().window.clone();
    compact_win.set_default_size(360, 700);
    present_and_settle(&compact_win);
    if compact_win.width() > 0 && compact_win.width() < 360 {
        let frame_inset = 360 - compact_win.width();
        compact_win.set_default_size(360 + frame_inset, 700);
        flush_events(10);
    }

    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 2);
    flush_events(10);
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            compact_win.width() == 360
                && compact_ctrl.widgets().split_view.is_collapsed()
                && compact_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Compact
        }),
        "360x700 at 2.0x DPI must collapse split_view and reach LayoutMode::Compact (width={}, collapsed={}, layout={:?})",
        compact_win.width(),
        compact_ctrl.widgets().split_view.is_collapsed(),
        compact_ctrl.model().state().layout()
    );
    for tab in [
        ViewTab::Dashboard,
        ViewTab::Browse,
        ViewTab::Installed,
        ViewTab::Updates,
        ViewTab::Sources,
        ViewTab::Activity,
    ] {
        compact_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        let (split_min_w, _, _, _) = compact_ctrl
            .widgets()
            .split_view
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            split_min_w <= 360,
            "AdwNavigationSplitView min width on {tab:?} at 360x700 (2.0x DPI) must be <= 360px, got {split_min_w}px"
        );
    }
    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(6);

    verify_dialogs_fit_360px_at_1x_and_2x(&compact_win, &cfg_snap, &scheduler, base_dir);

    compact_win.close();
    compact_ctrl.detach_runtime();
    flush_events(6);

    verify_m5_remaining_pill_accent_and_scope_header(base_dir);
}

#[allow(clippy::too_many_lines)]
fn verify_dialogs_fit_360px_at_1x_and_2x(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    scheduler: &Arc<ExecutionScheduler>,
    base_dir: &Path,
) {
    struct LogHandlerGuard(Option<glib::LogHandlerId>);
    impl Drop for LogHandlerGuard {
        fn drop(&mut self) {
            if let Some(id) = self.0.take() {
                glib::log_remove_handler(Some("Adwaita"), id);
            }
        }
    }

    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

    if win.width() != 360 {
        win.set_default_size(360, 700);
        flush_events(10);
        if win.width() > 0 && win.width() < 360 {
            let frame_inset = 360 - win.width();
            win.set_default_size(360 + frame_inset, 700);
        }
    }
    assert!(
        wait_for_condition(Duration::from_secs(3), || win.width() == 360),
        "window must resize to 360px inner width for dialog checks (width={})",
        win.width()
    );

    let adw_warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let adw_warnings_cb = Arc::clone(&adw_warnings);
    let log_handler_id = glib::log_set_handler(
        Some("Adwaita"),
        glib::LogLevels::LEVEL_WARNING,
        false,
        false,
        move |domain, _level, msg| {
            let text = format!("{}: {msg}", domain.unwrap_or("Adwaita"));
            eprintln!("captured {text}");
            adw_warnings_cb.lock().expect("adw_warnings").push(text);
        },
    );
    let _log_guard = LogHandlerGuard(Some(log_handler_id));

    let wait_for_dialog = |label: &str| -> adw::Dialog {
        assert!(
            wait_for_condition(Duration::from_secs(3), || {
                win.visible_dialog()
                    .is_some_and(|d| d.width() > 0 && d.width() <= 360)
            }),
            "{label}: visible_dialog did not appear and allocate <= 360px (visible={}, width={:?})",
            win.visible_dialog().is_some(),
            win.visible_dialog().map(|d| d.width())
        );
        win.visible_dialog().expect(label)
    };

    let close_dialog = |dlg: &adw::Dialog, label: &str| {
        dlg.close();
        assert!(
            wait_for_condition(Duration::from_secs(2), || win.visible_dialog().is_none()),
            "{label}: dialog did not close cleanly"
        );
    };

    let assert_dialog_fits_360 = |dlg: &adw::Dialog, name: &str, scale_tag: &str| {
        assert!(
            wait_for_condition(Duration::from_secs(3), || {
                win.visible_dialog().as_ref() == Some(dlg) && dlg.width() > 0 && dlg.width() <= 360
            }),
            "{name} at 360x700 ({scale_tag}): dialog did not become visible and allocated <= 360px (visible={}, width={})",
            win.visible_dialog().is_some(),
            dlg.width()
        );
        flush_events(10);
        let (dlg_min_w, _, _, _) = dlg.measure(gtk::Orientation::Horizontal, -1);
        assert!(
            dlg_min_w <= 360,
            "{name} at 360x700 ({scale_tag}): dialog.measure(Horizontal, -1).0 = {dlg_min_w}px > 360px"
        );
        for tv in find_all_matching(
            dlg.upcast_ref(),
            glib::object::ObjectExt::is::<adw::ToolbarView>,
        ) {
            let (tv_min_w, _, _, _) = tv.measure(gtk::Orientation::Horizontal, -1);
            assert!(
                tv_min_w <= 360,
                "{name} at 360x700 ({scale_tag}): AdwToolbarView min width = {tv_min_w}px > 360px"
            );
        }
        let alloc_w = dlg.width();
        assert!(
            alloc_w > 0 && alloc_w <= 360,
            "{name} at 360x700 ({scale_tag}): allocated dialog width = {alloc_w}px (expected 1..=360)"
        );
        for btn in find_all_matching(dlg.upcast_ref(), |w| {
            w.is_visible() && w.is_mapped() && w.is::<gtk::Button>()
        }) {
            if let Some(b) = btn.compute_bounds(dlg) {
                assert!(
                    b.x() >= -0.5 && b.x() + b.width() <= 360.5,
                    "{name} at 360x700 ({scale_tag}): button {:?} clipped outside 360px: bounds={b:?}",
                    btn.clone()
                        .downcast::<gtk::Button>()
                        .ok()
                        .and_then(|bt| bt.label())
                );
            }
        }
    };

    let mut rich_cfg = cfg.clone();
    rich_cfg.ui.accent_color = Some("#1c71d8".to_owned());
    rich_cfg.appimage.dir = Some("/home/user/Applications".to_owned());
    rich_cfg.updates.ignored = vec!["firefox".to_owned()];

    for (scale_dpi, scale_tag) in [(96 * 1024, "1.0x"), (96 * 1024 * 2, "2.0x")] {
        gtk_settings.set_gtk_xft_dpi(scale_dpi);
        flush_events(10);

        // 1. Preferences (all 4 tabs)
        let prefs = dialogs::present_preferences_dialog_with_path(
            win,
            &rich_cfg,
            None,
            Some(base_dir.join(format!("m5-s1-prefs-{scale_tag}.toml"))),
            |_| {},
        );
        let _ = wait_for_dialog("Preferences (initial)");
        assert_dialog_fits_360(prefs.upcast_ref(), "Preferences (initial)", scale_tag);
        for page_name in ["sources", "appearance", "updates", "advanced"] {
            prefs.set_visible_page_name(page_name);
            flush_events(6);
            assert_dialog_fits_360(
                prefs.upcast_ref(),
                &format!("Preferences ({page_name})"),
                scale_tag,
            );
        }
        prefs.set_visible_page_name("updates");
        flush_events(6);
        if let Some(timer_row) =
            find_action_row_by_title(prefs.upcast_ref(), "Background Update Check Timer")
            && let (Some(ib), Some(db), Some(rb)) = (
                find_button_by_label(timer_row.upcast_ref(), "Enable Timer")
                    .or_else(|| find_button_by_label(timer_row.upcast_ref(), "Update Interval")),
                find_button_by_label(timer_row.upcast_ref(), "Disable"),
                find_button_by_label(timer_row.upcast_ref(), "Remove"),
            )
        {
            dialogs::apply_timer_ui_status(
                &timer_row,
                &ib,
                &db,
                &rb,
                &Ok(rpmx_gui::systemd::TimerStatus::Enabled),
                None,
            );
            flush_events(6);
            assert_dialog_fits_360(
                prefs.upcast_ref(),
                "Preferences (updates, timer enabled)",
                scale_tag,
            );
        }
        close_dialog(prefs.upcast_ref(), "Preferences");

        // 2. Task Centre (empty + populated active task)
        dialogs::present_task_centre_dialog(win, scheduler);
        let tc_dlg = wait_for_dialog("Task Centre (empty)");
        assert_dialog_fits_360(&tc_dlg, "Task Centre (empty)", scale_tag);
        close_dialog(&tc_dlg, "Task Centre (empty)");

        let gate = Arc::new(DelayedGate {
            pair: std::sync::Mutex::new((false, false)),
            cv: std::sync::Condvar::new(),
        });
        let active_sched = Arc::new(ExecutionScheduler::new(
            Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
            SchedulerConfig::default(),
        ));
        let _ = active_sched.submit(TaskRequest::direct(
            "Refresh repository metadata for Fedora and Flathub".to_owned(),
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec!["--output".into(), "json".into(), "update".into()],
                env: Vec::new(),
            },
            Vec::new(),
            false,
        ));
        flush_events(4);
        dialogs::present_task_centre_dialog(win, &active_sched);
        let tc_active_dlg = wait_for_dialog("Task Centre (active)");
        assert_dialog_fits_360(&tc_active_dlg, "Task Centre (active)", scale_tag);
        close_dialog(&tc_active_dlg, "Task Centre (active)");
        {
            let mut st = gate.pair.lock().expect("gate lock");
            st.0 = true;
            gate.cv.notify_all();
        }
        flush_events(6);

        // 3. Confirmation (Ask scope + delete-data switch + action buttons)
        let ask_cfg = RpmxConfig {
            flatpak_scope_setting: ScopeSetting::Ask,
            ..cfg.clone()
        };
        let confirm_draft = ConfirmationDraft::from_plan(
            TaskId(991),
            ConfirmPlan {
                action: "remove".to_owned(),
                source: "flatpak".to_owned(),
                requires_elevation: false,
                reboot_required: false,
                summary: "Remove org.gimp.GIMP".to_owned(),
                changes: vec![PlannedChange {
                    action: "remove".to_owned(),
                    name: "org.gimp.GIMP".to_owned(),
                    version: Some("2.10".to_owned()),
                    source: "flatpak".to_owned(),
                }],
            },
            None,
            &ask_cfg,
        );
        dialogs::present_confirmation_dialog(win, &confirm_draft, scheduler, |_| {});
        let conf_dlg = wait_for_dialog("Confirmation");
        assert_dialog_fits_360(&conf_dlg, "Confirmation", scale_tag);
        close_dialog(&conf_dlg, "Confirmation");

        // 4. Report Issue / Send Feedback
        dialogs::present_feedback_dialog(win, cfg);
        let fb_dlg = wait_for_dialog("Report Issue");
        assert_dialog_fits_360(&fb_dlg, "Report Issue", scale_tag);
        let fb_exp = find_all_matching(
            fb_dlg.upcast_ref(),
            glib::object::ObjectExt::is::<gtk::Expander>,
        )
        .into_iter()
        .next()
        .and_then(|w| w.downcast::<gtk::Expander>().ok())
        .expect("Report Issue dialog must include Preview Redacted Bundle gtk::Expander");
        fb_exp.set_expanded(true);
        flush_events(8);
        assert_dialog_fits_360(&fb_dlg, "Report Issue (expanded preview)", scale_tag);
        close_dialog(&fb_dlg, "Report Issue");

        // 5. Keyboard Shortcuts
        dialogs::present_shortcuts_dialog(win);
        let sc_dlg = wait_for_dialog("Shortcuts");
        assert_dialog_fits_360(&sc_dlg, "Shortcuts", scale_tag);
        close_dialog(&sc_dlg, "Shortcuts");

        // 6. About
        dialogs::present_about_dialog(win);
        let ab_dlg = wait_for_dialog("About");
        assert_dialog_fits_360(&ab_dlg, "About", scale_tag);
        close_dialog(&ab_dlg, "About");
    }

    let captured = adw_warnings.lock().expect("adw_warnings").clone();
    assert!(
        captured.is_empty(),
        "Zero Adwaita-WARNING width overflows expected, captured: {captured:?}"
    );
}

#[allow(clippy::too_many_lines)]
fn verify_m5_remaining_pill_accent_and_scope_header(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m5-rem");
    let _ = fs::create_dir_all(&icon_dir);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingTwoPhaseExecutor {
            calls: Arc::clone(&calls),
            default_requires_elevation: false,
        }),
        SchedulerConfig::default(),
    ));
    let cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        ..RpmxConfig::default()
    };
    let model = GuiModel::new(
        cfg.clone(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&sched)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("m5-rem.toml")),
            cache_dir: Some(base_dir.join("cache-rem")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    // A-05: Idle pill_revealer must be hidden (.visible == false) so offscreen child isn't flagged in AT-SPI
    assert!(
        !ctrl.widgets().pill_revealer.is_visible(),
        "A-05: idle pill_revealer must be invisible when no tasks are active"
    );

    // A-04: Two concurrent queued confirmations must display FIFO (appimage-one) in progress pill
    ctrl.emit(AppMsg::Remove {
        source: "appimage".to_owned(),
        pkg: "appimage-one".to_owned(),
        scope: None,
    });
    ctrl.emit(AppMsg::Remove {
        source: "appimage".to_owned(),
        pkg: "appimage-two".to_owned(),
        scope: None,
    });
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            ctrl.widgets().pill_revealer.is_visible()
                && ctrl.widgets().pill_revealer.reveals_child()
                && win.visible_dialog().is_some()
        }),
        "A-04/A-05: pill_revealer and first confirmation dialog must appear"
    );
    let pill_text = ctrl.widgets().pill_label.text().to_string();
    assert!(
        pill_text.contains("appimage-one"),
        "A-04: progress pill must show FIFO confirmation task (appimage-one), got: {pill_text}"
    );
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
    }
    for task in sched.snapshot().tasks {
        let _ = sched.cancel(task.id);
    }
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !ctrl.widgets().pill_revealer.is_visible() && win.visible_dialog().is_none()
        }),
        "A-05: pill_revealer must return to visible=false once all tasks finish/cancel"
    );

    // A-08: ColorDialogButton inner GtkButton must expose accessible label and tooltip
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg,
        None,
        Some(base_dir.join("m5-rem-prefs.toml")),
        |_| {},
    );
    flush_events(8);
    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let color_btn = find_all_matching(
        prefs.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::ColorDialogButton>,
    )
    .into_iter()
    .next()
    .expect("ColorDialogButton in Appearance");
    assert_eq!(
        color_btn.tooltip_text().as_deref(),
        Some("Pick custom accent color"),
        "A-08: ColorDialogButton must set tooltip_text"
    );
    let inner_color_btn = color_btn
        .first_child()
        .expect("ColorDialogButton inner button");
    assert_eq!(
        inner_color_btn.tooltip_text().as_deref(),
        Some("Pick custom accent color"),
        "A-08: ColorDialogButton inner button must set tooltip_text"
    );
    assert!(
        gtk::test_accessible_has_property(&inner_color_btn, gtk::AccessibleProperty::Label),
        "A-08: ColorDialogButton inner button must set AccessibleProperty::Label"
    );
    prefs.close();
    assert!(
        wait_for_condition(Duration::from_secs(2), || win.visible_dialog().is_none()),
        "Preferences dialog must close cleanly"
    );

    // P-09: Review Transaction header subtitle must update Elevation live on ask-scope ComboRow toggle
    let ask_draft = ConfirmationDraft::from_plan(
        TaskId(992),
        ConfirmPlan {
            action: "remove".to_owned(),
            source: "flatpak".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Remove org.gimp.GIMP".to_owned(),
            changes: vec![PlannedChange {
                action: "remove".to_owned(),
                name: "org.gimp.GIMP".to_owned(),
                version: Some("2.10".to_owned()),
                source: "flatpak".to_owned(),
            }],
        },
        None,
        &cfg,
    );
    dialogs::present_confirmation_dialog(&win, &ask_draft, &sched, |_| {});
    assert!(
        wait_for_condition(Duration::from_secs(2), || win.visible_dialog().is_some()),
        "Ask-scope confirmation dialog must appear"
    );
    let conf_dlg = win.visible_dialog().expect("confirm dialog");
    let hdr_row = find_action_row_by_title(conf_dlg.upcast_ref(), "Remove org.gimp.GIMP")
        .expect("Confirmation header ActionRow");
    assert!(
        hdr_row
            .subtitle()
            .unwrap_or_default()
            .contains("Elevation: Unprivileged"),
        "P-09: initial User scope subtitle must say Unprivileged: {:?}",
        hdr_row.subtitle()
    );
    let scope_combo = find_all_matching(
        conf_dlg.upcast_ref(),
        glib::object::ObjectExt::is::<adw::ComboRow>,
    )
    .into_iter()
    .find_map(|w| w.downcast::<adw::ComboRow>().ok())
    .expect("Transaction Scope ComboRow");
    scope_combo.set_selected(1);
    flush_events(4);
    assert!(
        hdr_row
            .subtitle()
            .unwrap_or_default()
            .contains("Elevation: Administrator (Polkit)"),
        "P-09: selecting System scope must update subtitle to Administrator (Polkit): {:?}",
        hdr_row.subtitle()
    );
    scope_combo.set_selected(0);
    flush_events(4);
    assert!(
        hdr_row
            .subtitle()
            .unwrap_or_default()
            .contains("Elevation: Unprivileged"),
        "P-09: switching back to User scope must restore Unprivileged subtitle: {:?}",
        hdr_row.subtitle()
    );
    conf_dlg.close();
    flush_events(6);

    win.close();
    ctrl.detach_runtime();
}

#[allow(clippy::too_many_lines)]
fn verify_m3_f14_verified_search_badge(base_dir: &Path) {
    struct LogHandlerGuard(Option<glib::LogHandlerId>);
    impl Drop for LogHandlerGuard {
        fn drop(&mut self) {
            if let Some(id) = self.0.take() {
                glib::log_remove_handler(Some("Adwaita"), id);
            }
        }
    }

    let icon_dir = base_dir.join("icons-m3-f14");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));

    let make_model = || {
        let mut model = GuiModel::new(
            RpmxConfig::default(),
            CliBridge::Direct {
                program: "rpmx".to_owned(),
            },
        );
        let browse_id = TaskId(711);
        let inst_id = TaskId(712);
        let upd_id = TaskId(713);
        model.begin_browse_search("f14", Some(browse_id));
        model.set_active_installed_task(Some(inst_id));
        model.set_active_updates_task(Some(upd_id));

        let browse_pkgs = [
            PackageSummary {
                name: "verified-installed-app".to_owned(),
                version: Some("1.0.0".to_owned()),
                source: "flatpak".to_owned(),
                installed: true,
                summary: Some("Verified and installed".to_owned()),
                verified: Some(true),
                scope: None,
            },
            PackageSummary {
                name: "verified-avail-pkg".to_owned(),
                version: Some("2.0.0".to_owned()),
                source: "native".to_owned(),
                installed: false,
                summary: Some("Official distro package".to_owned()),
                verified: Some(true),
                scope: None,
            },
            PackageSummary {
                name: "unverified-copr-pkg".to_owned(),
                version: Some("3.0.0".to_owned()),
                source: "copr".to_owned(),
                installed: false,
                summary: Some("Third-party COPR package".to_owned()),
                verified: Some(false),
                scope: None,
            },
            PackageSummary {
                name: "unknown-meta-pkg".to_owned(),
                version: Some("4.0.0".to_owned()),
                source: "native".to_owned(),
                installed: false,
                summary: Some("Offline unknown metadata".to_owned()),
                verified: None,
                scope: None,
            },
            PackageSummary {
                name: "verified-longver-pkg".to_owned(),
                version: Some("0.10.2+git20261205.abcdef123456-1.fc41.x86_64".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: Some("Long version verified package".to_owned()),
                verified: Some(true),
                scope: None,
            },
        ];
        let mut events = Vec::new();
        for pkg in &browse_pkgs {
            events.push(SchedulerEvent::Item {
                task_id: browse_id,
                kind: "package".to_owned(),
                data: serde_json::to_value(pkg).expect("serialize browse pkg"),
            });
            let mut inst_pkg = pkg.clone();
            inst_pkg.installed = true;
            events.push(SchedulerEvent::Item {
                task_id: inst_id,
                kind: "package".to_owned(),
                data: serde_json::to_value(&inst_pkg).expect("serialize inst pkg"),
            });
            events.push(SchedulerEvent::Item {
                task_id: upd_id,
                kind: "package".to_owned(),
                data: serde_json::to_value(&inst_pkg).expect("serialize upd pkg"),
            });
        }
        for task_id in [browse_id, inst_id, upd_id] {
            events.push(SchedulerEvent::Finished {
                task_id,
                state: TaskState::Succeeded,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Listed 4 item(s)".to_owned()),
            });
        }
        model.ingest_events(&events);
        model
    };

    let launch_with_size = |tag: &str, width: i32, height: i32| {
        let ctrl = AppModel::builder()
            .launch(AppInit {
                headless_smoke: false,
                model: Some(make_model()),
                scheduler: Some(Arc::clone(&scheduler)),
                icon_cache_dirs: Some(vec![icon_dir.clone()]),
                skip_startup_queries: true,
                config_path: Some(base_dir.join(format!("m3-f14-{tag}.toml"))),
                cache_dir: Some(base_dir.join(format!("cache-m3-f14-{tag}"))),
                ..Default::default()
            })
            .detach();
        let win = ctrl.widgets().window.clone();
        win.set_default_size(width, height);
        present_and_settle(&win);
        if width < 720 && win.width() > 0 && win.width() < width {
            let frame_inset = width - win.width();
            win.set_default_size(width + frame_inset, height);
            flush_events(10);
        }
        (ctrl, win)
    };

    let assert_row_verified_state = |root: &gtk::Widget,
                                     source: &str,
                                     name: &str,
                                     expected: Option<bool>,
                                     compact: bool| {
        let row_w = find_widget_by_name(root, &format!("pkg-row::{source}::{name}"))
            .unwrap_or_else(|| panic!("missing ExpanderRow pkg-row::{source}::{name}"));
        let row = row_w
            .clone()
            .downcast::<adw::ExpanderRow>()
            .expect("pkg-row widget must be adw::ExpanderRow");

        let mut row_labels = Vec::new();
        collect_all_labels(&row_w, &mut row_labels);
        let verified_pills = find_all_matching(&row_w, |w| w.has_css_class("rpmx-verified-pill"));
        assert!(
            verified_pills.is_empty(),
            "{name}: .rpmx-verified-pill must be replaced by .rpmx-verified-badge"
        );
        assert!(
            !row_labels.iter().any(|l| {
                let low = l.trim().to_ascii_lowercase();
                low == "verified" || low == "[verified]"
            }),
            "{name}: row must NOT contain 'Verified'/'[verified]' text label pill, got {row_labels:?}"
        );
        let verified_badges = find_all_matching(&row_w, |w| w.has_css_class("rpmx-verified-badge"));

        let verif_detail = find_action_row_by_title(&row_w, "Verification")
            .unwrap_or_else(|| panic!("{name}: missing Verification expanded ActionRow"));

        if expected == Some(true) {
            assert!(
                !verified_badges.is_empty(),
                "{name}: expected .rpmx-verified-badge on verified row"
            );
            for badge in &verified_badges {
                let img = badge
                    .clone()
                    .downcast::<gtk::Image>()
                    .expect("verified badge must be gtk::Image");
                assert_eq!(
                    img.icon_name().as_deref(),
                    Some("object-select-symbolic"),
                    "{name}: verified badge must use object-select-symbolic"
                );
                assert_eq!(
                    badge.tooltip_text().as_deref(),
                    Some("Verified publisher or official distribution repository"),
                    "{name}: verified badge must have descriptive tooltip"
                );
                assert_eq!(
                    badge.accessible_role(),
                    gtk::AccessibleRole::Img,
                    "{name}: verified badge must have AccessibleRole::Img"
                );
                assert!(
                    gtk::test_accessible_has_property(badge, gtk::AccessibleProperty::Label),
                    "{name}: verified badge must set AccessibleProperty::Label"
                );
                assert!(
                    gtk::test_accessible_has_property(badge, gtk::AccessibleProperty::Description),
                    "{name}: verified badge must set AccessibleProperty::Description"
                );
            }
            let title_lbl = find_all_matching(&row_w, |w| {
                w.has_css_class("title")
                    && w.clone()
                        .downcast::<gtk::Label>()
                        .is_ok_and(|l| l.text() == name)
            })
            .into_iter()
            .next()
            .expect("header title GtkLabel matching package name");
            let title_parent = title_lbl.parent().expect("title label parent");
            let header_badge = verified_badges
                .iter()
                .find(|b| b.parent().as_ref() == Some(&title_parent))
                .expect("header .rpmx-verified-badge placed directly beside title_lbl");
            let title_bounds = title_lbl
                .compute_bounds(&row_w)
                .expect("title label bounds");
            let badge_bounds = header_badge
                .compute_bounds(&row_w)
                .expect("header verified badge bounds");
            #[allow(clippy::cast_precision_loss)]
            let row_w_px = row_w.width() as f32;
            assert!(
                badge_bounds.x() >= title_bounds.x()
                    && badge_bounds.x() + badge_bounds.width() <= row_w_px + 0.5,
                "{name}: header badge bounds {badge_bounds:?} must sit right of title {title_bounds:?} within row width {row_w_px}"
            );
            assert_eq!(
                verif_detail.subtitle().as_deref(),
                Some("Verified publisher or official distribution repository"),
                "{name}: unexpected Verification detail subtitle"
            );
            assert!(
                !find_all_matching(verif_detail.upcast_ref(), |w| {
                    w.has_css_class("rpmx-verified-badge")
                })
                .is_empty(),
                "{name}: expanded Verification ActionRow must show .rpmx-verified-badge"
            );
            if compact {
                let sub = row.subtitle().to_string();
                assert!(
                    !sub.starts_with("Verified • ") && !sub.contains("Verified • "),
                    "{name}: compact subtitle must NOT prefix 'Verified • ', got: {sub}"
                );
            }
        } else {
            assert!(
                verified_badges.is_empty(),
                "{name}: unverified/unknown row must NOT render .rpmx-verified-badge"
            );
            let expected_sub = if expected == Some(false) {
                "Unverified or third-party source"
            } else {
                "Unavailable (offline or missing metadata)"
            };
            assert_eq!(
                verif_detail.subtitle().as_deref(),
                Some(expected_sub),
                "{name}: unexpected Verification detail subtitle"
            );
            if compact {
                let sub = row.subtitle().to_string();
                assert!(
                    !sub.starts_with("Verified • ") && !sub.contains("Verified • "),
                    "{name}: compact subtitle must NOT include Verified badge, got: {sub}"
                );
            }
        }
        (row, verified_badges)
    };

    // 1. Desktop (1280x800): Browse, Installed, Updates
    let (mut desk_ctrl, desk_win) = launch_with_size("desktop", 1280, 800);
    if !desk_ctrl.widgets().split_view.is_collapsed()
        && desk_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Desktop
    {
        for (tab, action_label) in [
            (ViewTab::Browse, Some("Install")),
            (ViewTab::Installed, Some("Remove")),
            (ViewTab::Updates, Some("Ignore")),
        ] {
            desk_ctrl.emit(AppMsg::SelectTab(tab));
            flush_events(10);
            let content_box = desk_ctrl.widgets().content_box.clone();
            let root = content_box.upcast_ref();

            if tab == ViewTab::Browse {
                let (inst_row, _) = assert_row_verified_state(
                    root,
                    "flatpak",
                    "verified-installed-app",
                    Some(true),
                    false,
                );
                let mut inst_labels = Vec::new();
                collect_all_labels(inst_row.upcast_ref(), &mut inst_labels);
                assert!(
                    inst_labels.iter().any(|l| l == "Installed"),
                    "Browse installed+verified row must still show Installed pill: {inst_labels:?}"
                );
            }

            let (avail_row, badges) =
                assert_row_verified_state(root, "native", "verified-avail-pkg", Some(true), false);
            if let Some(lbl) = action_label {
                let btn = find_button_by_label(avail_row.upcast_ref(), lbl)
                    .unwrap_or_else(|| panic!("{tab:?}: missing {lbl} button"));
                let header_badge = badges
                    .iter()
                    .find(|p| {
                        p.compute_bounds(&avail_row)
                            .is_some_and(|b| b.width() > 0.0)
                    })
                    .expect("visible header verified badge on desktop");
                let (_, badge_bounds) = header_badge
                    .compute_bounds(&avail_row)
                    .map(|b| (true, b))
                    .expect("verified badge bounds");
                let (_, btn_bounds) = btn
                    .compute_bounds(&avail_row)
                    .map(|b| (true, b))
                    .expect("action button bounds");
                assert!(
                    badge_bounds.x() < btn_bounds.x(),
                    "{tab:?}: desktop verified badge (x={}) must sit left of '{lbl}' button (x={})",
                    badge_bounds.x(),
                    btn_bounds.x()
                );
            }

            assert_row_verified_state(root, "copr", "unverified-copr-pkg", Some(false), false);
            assert_row_verified_state(root, "native", "unknown-meta-pkg", None, false);
        }
    }
    desk_win.close();
    desk_ctrl.detach_runtime();
    flush_events(6);

    // 2. Compact layout (360x700 at 2.0x DPI and 320x700 phone width): zero Adwaita warnings + bounds
    let adw_warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let adw_warnings_cb = Arc::clone(&adw_warnings);
    let log_handler_id = glib::log_set_handler(
        Some("Adwaita"),
        glib::LogLevels::LEVEL_WARNING,
        false,
        false,
        move |domain, _level, msg| {
            let text = format!("{}: {msg}", domain.unwrap_or("Adwaita"));
            eprintln!("captured {text}");
            adw_warnings_cb.lock().expect("adw_warnings").push(text);
        },
    );
    let _log_guard = LogHandlerGuard(Some(log_handler_id));

    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

    let (mut compact_ctrl, compact_win) = launch_with_size("compact-360", 360, 700);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 2);
    flush_events(10);
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            compact_ctrl.widgets().split_view.is_collapsed()
                && compact_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Compact
                && compact_win.width() <= 360
        }),
        "M3 compact check must enter LayoutMode::Compact <= 360px (width={}, layout={:?})",
        compact_win.width(),
        compact_ctrl.model().state().layout()
    );

    for tab in [ViewTab::Browse, ViewTab::Installed, ViewTab::Updates] {
        compact_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(10);
        let content_box = compact_ctrl.widgets().content_box.clone();
        let root = content_box.upcast_ref();
        assert_row_verified_state(root, "flatpak", "verified-installed-app", Some(true), true);
        assert_row_verified_state(root, "native", "verified-avail-pkg", Some(true), true);
        assert_row_verified_state(root, "copr", "unverified-copr-pkg", Some(false), true);
        assert_row_verified_state(root, "native", "unknown-meta-pkg", None, true);
        let (long_row, _) =
            assert_row_verified_state(root, "native", "verified-longver-pkg", Some(true), true);
        let long_title_lbl = find_all_matching(long_row.upcast_ref(), |w| {
            w.has_css_class("title")
                && w.clone()
                    .downcast::<gtk::Label>()
                    .is_ok_and(|l| l.text() == "verified-longver-pkg")
        })
        .into_iter()
        .next()
        .expect("compact 360 longver title gtk::Label");
        let long_badge = find_all_matching(long_row.upcast_ref(), |w| {
            w.has_css_class("rpmx-verified-badge")
        })
        .into_iter()
        .find(|b| b.parent() == long_title_lbl.parent())
        .expect("compact 360 header verified badge");
        #[allow(clippy::cast_precision_loss)]
        let long_row_w = long_row.width() as f32;
        assert!(
            long_badge
                .compute_bounds(&long_row)
                .is_some_and(|b| b.width() > 0.0 && b.x() + b.width() <= long_row_w + 0.5),
            "360x700 {tab:?}: header verified badge must fit cleanly within row bounds"
        );

        let (split_min_w, _, _, _) = compact_ctrl
            .widgets()
            .split_view
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            split_min_w <= 360,
            "M3 {tab:?} at 360x700 (2.0x DPI): split_view min width {split_min_w}px > 360px"
        );
    }
    compact_win.close();
    compact_ctrl.detach_runtime();
    flush_events(6);

    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(6);

    // 320x700 phone width floor check
    let (mut phone_ctrl, phone_win) = launch_with_size("compact-320", 320, 700);
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            phone_ctrl.widgets().split_view.is_collapsed()
                && phone_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Compact
                && phone_win.width() <= 360
        }),
        "320x700 check must reach Compact <= 360px"
    );
    for tab in [ViewTab::Browse, ViewTab::Installed, ViewTab::Updates] {
        phone_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(10);
        let content_box = phone_ctrl.widgets().content_box.clone();
        let root = content_box.upcast_ref();
        let (long_row, _) =
            assert_row_verified_state(root, "native", "verified-longver-pkg", Some(true), true);
        let long_title_lbl = find_all_matching(long_row.upcast_ref(), |w| {
            w.has_css_class("title")
                && w.clone()
                    .downcast::<gtk::Label>()
                    .is_ok_and(|l| l.text() == "verified-longver-pkg")
        })
        .into_iter()
        .next()
        .expect("compact 320 longver title gtk::Label");
        let long_badge = find_all_matching(long_row.upcast_ref(), |w| {
            w.has_css_class("rpmx-verified-badge")
        })
        .into_iter()
        .find(|b| b.parent() == long_title_lbl.parent())
        .expect("compact 320 header verified badge");
        #[allow(clippy::cast_precision_loss)]
        let long_row_w = long_row.width() as f32;
        assert!(
            long_badge
                .compute_bounds(&long_row)
                .is_some_and(|b| b.width() > 0.0 && b.x() + b.width() <= long_row_w + 0.5),
            "320x700 {tab:?}: header verified badge must fit cleanly within row bounds"
        );
        let (content_min_w, _, _, _) = phone_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(
            content_min_w <= 320,
            "M3 {tab:?} at 320x700: content_box min width {content_min_w}px > 320px"
        );
    }
    phone_win.close();
    phone_ctrl.detach_runtime();
    flush_events(6);

    let captured = adw_warnings.lock().expect("adw_warnings");
    assert!(
        captured.is_empty(),
        "Zero Adwaita-WARNING overflows expected across M3 compact checks, captured: {captured:?}"
    );
}

#[allow(clippy::too_many_lines)]
fn verify_f2_desktop_single_line_buttons(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-f2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_demo_model(&icon_dir)),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f2-config.toml")),
            cache_dir: Some(base_dir.join("f2-cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(12);

    let assert_single_line = |root: &gtk::Widget, label: &str| {
        let btn = find_button_by_label(root, label)
            .unwrap_or_else(|| panic!("F2: missing button '{label}'"));
        let lbl = btn
            .child()
            .and_downcast::<gtk::Label>()
            .unwrap_or_else(|| panic!("F2: button '{label}' has no GtkLabel child"));
        assert!(
            !lbl.wraps(),
            "F2: desktop button '{label}' must not wrap (wraps=true)"
        );
        assert_eq!(
            lbl.layout().line_count(),
            1,
            "F2: desktop button '{label}' must render on 1 line (lines={})",
            lbl.layout().line_count()
        );
    };

    let content = ctrl.widgets().content_box.clone();
    for label in [
        "System Upgrade",
        "Check Updates",
        "Browse Packages",
        "Manage Sources",
        "Install Local File…",
        "Task Centre",
        "Preferences",
    ] {
        assert_single_line(content.upcast_ref(), label);
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    for label in ["Update All", "Check Again"] {
        assert_single_line(content.upcast_ref(), label);
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    assert_single_line(content.upcast_ref(), "Add Source");

    ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    for label in ["Diagnostics & Feedback", "Refresh History"] {
        assert_single_line(content.upcast_ref(), label);
    }

    let cfg_snap = ctrl.model().state().config().clone();
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg_snap,
        None,
        Some(base_dir.join("f2-prefs.toml")),
        |_| {},
    );
    flush_events(10);
    for (page, labels) in [
        ("sources", vec!["Reset Sources to Defaults"]),
        ("appearance", vec!["Reset Appearance to Defaults"]),
        (
            "updates",
            vec![
                "Choose Folder…",
                "Enable Timer",
                "Reset Updates to Defaults",
            ],
        ),
        (
            "advanced",
            vec![
                "Clear Cache",
                "Export Config…",
                "Import Config…",
                "Reset Advanced to Defaults",
            ],
        ),
    ] {
        prefs.set_visible_page_name(page);
        flush_events(6);
        for label in labels {
            assert_single_line(prefs.upcast_ref(), label);
        }
    }
    prefs.close();
    flush_events(6);
    win.close();
    ctrl.detach_runtime();
}

#[allow(clippy::too_many_lines)]
fn verify_f2_narrow_row_suffix_buttons_no_midword_wrap(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-f2-narrow");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_demo_model(&icon_dir)),
            scheduler: Some(Arc::clone(&scheduler)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f2-narrow-config.toml")),
            cache_dir: Some(base_dir.join("f2-narrow-cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(340, 700);
    present_and_settle(&win);
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            ctrl.widgets().split_view.is_collapsed()
                && win.width() > 0
                && win.width() <= 360
                && ctrl.model().state().layout() == LayoutMode::Compact
        }),
        "F2 narrow test window failed to settle into Compact mode <=360px (width={})",
        win.width()
    );
    flush_events(10);

    let assert_short_suffix_single_line = |root: &gtk::Widget, label: &str| {
        let btn = find_button_by_label(root, label)
            .unwrap_or_else(|| panic!("F2 narrow: missing button '{label}'"));
        let lbl = btn
            .child()
            .and_downcast::<gtk::Label>()
            .unwrap_or_else(|| panic!("F2 narrow: button '{label}' has no GtkLabel child"));
        assert!(
            !lbl.wraps(),
            "F2 narrow: row-suffix button '{label}' must keep wrap=false"
        );
        assert_eq!(
            lbl.layout().line_count(),
            1,
            "F2 narrow: row-suffix button '{label}' must stay single-line (lines={})",
            lbl.layout().line_count()
        );
        assert!(
            btn.height() <= 44,
            "F2 narrow: row-suffix button '{label}' height {} > 44",
            btn.height()
        );
    };

    let content = ctrl.widgets().content_box.clone();
    assert_short_suffix_single_line(content.upcast_ref(), "Manage");

    for label in ["System Upgrade", "Check Updates", "Browse Packages"] {
        let btn = find_button_by_label(content.upcast_ref(), label)
            .unwrap_or_else(|| panic!("F2 narrow: missing CTA button '{label}'"));
        let lbl = btn
            .child()
            .and_downcast::<gtk::Label>()
            .unwrap_or_else(|| panic!("F2 narrow: CTA button '{label}' has no GtkLabel"));
        assert_eq!(
            lbl.wrap_mode(),
            gtk::pango::WrapMode::Word,
            "F2 narrow: compact CTA button '{label}' must use WrapMode::Word, never WordChar"
        );
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(10);
    assert_short_suffix_single_line(content.upcast_ref(), "Install");

    let cfg_snap = ctrl.model().state().config().clone();
    let draft = ConfirmationDraft::from_plan(
        TaskId(199),
        ConfirmPlan {
            action: "install".to_owned(),
            source: "native".to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: "Install ripgrep".to_owned(),
            changes: vec![PlannedChange {
                action: "install".to_owned(),
                name: "ripgrep".to_owned(),
                version: Some("14.1.0".to_owned()),
                source: "native".to_owned(),
            }],
        },
        None,
        &cfg_snap,
    );
    dialogs::present_confirmation_dialog(&win, &draft, &scheduler, |_| {});
    flush_events(10);
    if let Some(dlg) = win.visible_dialog() {
        for label in ["Cancel", "Install"] {
            let btn = find_button_by_label(dlg.upcast_ref(), label)
                .unwrap_or_else(|| panic!("F2 narrow dialog: missing '{label}'"));
            let lbl = btn
                .child()
                .and_downcast::<gtk::Label>()
                .unwrap_or_else(|| panic!("F2 narrow dialog: '{label}' has no GtkLabel"));
            assert_ne!(
                lbl.wrap_mode(),
                gtk::pango::WrapMode::WordChar,
                "F2 narrow dialog: '{label}' must not use WrapMode::WordChar"
            );
            assert_eq!(
                lbl.layout().line_count(),
                1,
                "F2 narrow dialog: '{label}' must render on 1 line"
            );
        }
        dlg.close();
        flush_events(6);
    }

    win.close();
    ctrl.detach_runtime();
}

#[allow(clippy::too_many_lines)]
fn verify_f3_system_theme_and_icon_adherence(base_dir: &Path) {
    struct IconThemeResetGuard(gtk::Settings, Option<String>);
    impl Drop for IconThemeResetGuard {
        fn drop(&mut self) {
            self.0.set_gtk_icon_theme_name(self.1.as_deref());
        }
    }

    struct HostCssGuard(gtk::gdk::Display, gtk::CssProvider);
    impl Drop for HostCssGuard {
        fn drop(&mut self) {
            gtk::style_context_remove_provider_for_display(&self.0, &self.1);
        }
    }

    struct F3SearchPathGuard(gtk::IconTheme, Vec<PathBuf>);
    impl Drop for F3SearchPathGuard {
        fn drop(&mut self) {
            let refs: Vec<&Path> = self.1.iter().map(PathBuf::as_path).collect();
            self.0.set_search_path(&refs);
        }
    }

    let icon_dir = base_dir.join("icons-f3");
    let _ = fs::create_dir_all(&icon_dir);
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_icon_theme = gtk_settings.gtk_icon_theme_name().map(|s| s.to_string());
    let _icon_guard = IconThemeResetGuard(gtk_settings.clone(), orig_icon_theme);
    gtk_settings.set_gtk_icon_theme_name(Some("RpmxCustomTestIcons"));

    let display = gtk::gdk::Display::default().expect("gdk display");
    let f3_theme = gtk::IconTheme::for_display(&display);
    let _f3_path_guard = F3SearchPathGuard(f3_theme.clone(), f3_theme.search_path());

    let host_provider = gtk::CssProvider::new();
    host_provider.load_from_string(
        "@define-color accent_color #12ab34;\n\
         @define-color accent_bg_color #12ab34;\n\
         @define-color accent_fg_color #ffffff;\n\
         .card { color: #22cc88; }\n\
         button.rpmx-stat-cell { color: #3399ff; }\n\
         .rpmx-stat-label { color: #ee7722; }\n",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &host_provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );
    let _css_guard = HostCssGuard(display, host_provider);

    let mut cfg = RpmxConfig::default();
    assert_eq!(cfg.ui.theme, rpmx_core::config::UiTheme::System);
    cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Vivid;

    let mut model = seed_demo_model(&icon_dir);
    model.apply_config(cfg);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let ctrl = AppModel::builder().launch(AppInit {
        headless_smoke: false,
        model: Some(model),
        scheduler: Some(scheduler),
        icon_cache_dirs: Some(vec![icon_dir]),
        skip_startup_queries: true,
        config_path: Some(base_dir.join("f3-config.toml")),
        cache_dir: Some(base_dir.join("f3-cache")),
        ..Default::default()
    });
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(12);

    assert_eq!(
        gtk_settings.gtk_icon_theme_name().as_deref(),
        Some("RpmxCustomTestIcons"),
        "F3: System mode / ThemeCssController::install must not overwrite host gtk-icon-theme-name"
    );
    assert!(
        !win.has_css_class("rpmx-custom-accent"),
        "F3: default UiTheme::System (even with Vivid surface) must not attach .rpmx-custom-accent"
    );

    let content = ctrl.widgets().content_box.clone();
    let hero = find_all_matching(content.upcast_ref(), |w| w.has_css_class("rpmx-hero-card"))
        .into_iter()
        .next()
        .expect("hero card");
    assert!(
        hero.has_css_class("card"),
        "F3: .rpmx-hero-card must carry Libadwaita .card class"
    );
    let hero_fg = hero.color();
    assert!(
        (hero_fg.green() - 0.8).abs() < 0.05 && hero_fg.red() < 0.25,
        "F3: System mode .rpmx-hero-card must adhere to host .card color (#22cc88), got {:?}",
        (hero_fg.red(), hero_fg.green(), hero_fg.blue())
    );

    let strip = find_all_matching(content.upcast_ref(), |w| w.has_css_class("rpmx-stat-strip"))
        .into_iter()
        .next()
        .expect("stat strip");
    assert!(
        strip.has_css_class("card"),
        "F3: .rpmx-stat-strip must carry Libadwaita .card class"
    );
    let stat_cell = find_all_matching(content.upcast_ref(), |w| w.has_css_class("rpmx-stat-cell"))
        .into_iter()
        .next()
        .expect("stat cell");
    assert!(
        stat_cell.has_css_class("flat"),
        "F3: button.rpmx-stat-cell must carry Libadwaita .flat class"
    );
    let cell_fg = stat_cell.color();
    assert!(
        cell_fg.blue() > 0.85 && cell_fg.red() < 0.3,
        "F3: System mode stat cell must adhere to host button color (#3399ff), got {:?}",
        (cell_fg.red(), cell_fg.green(), cell_fg.blue())
    );

    let accent_stat = find_all_matching(content.upcast_ref(), |w| {
        w.has_css_class("rpmx-stat-value-accent")
    })
    .into_iter()
    .next()
    .expect("accent stat value");
    let accent_fg = accent_stat.color();
    assert!(
        accent_fg.green() > 0.55 && accent_fg.red() < 0.2,
        "F3: System mode @rpmx_accent must follow host @accent_color (#12ab34), got {:?}",
        (accent_fg.red(), accent_fg.green(), accent_fg.blue())
    );
    let stat_lbl = find_all_matching(content.upcast_ref(), |w| w.has_css_class("rpmx-stat-label"))
        .into_iter()
        .next()
        .expect("stat label");
    let stat_lbl_fg = stat_lbl.color();
    assert!(
        stat_lbl_fg.red() > 0.85 && stat_lbl_fg.blue() < 0.25,
        "F3: PRIORITY_USER gtk.css must outrank app KIT_CSS (PRIORITY_APPLICATION) in System mode (#ee7722), got {:?}",
        (stat_lbl_fg.red(), stat_lbl_fg.green(), stat_lbl_fg.blue())
    );
    if Path::new("/usr/share/icons/Adwaita/symbolic/mimetypes").is_dir() {
        assert!(
            f3_theme.has_icon("application-x-addon-symbolic"),
            "F3: Adwaita symbolic fallback search path must supply missing icons without clobbering gtk-icon-theme-name"
        );
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    assert_eq!(
        gtk_settings.gtk_icon_theme_name().as_deref(),
        Some("RpmxCustomTestIcons"),
        "F3: rendering Flatpak source row under custom icon theme must not mutate gtk-icon-theme-name"
    );

    ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    let term_card = find_all_matching(content.upcast_ref(), |w| {
        w.has_css_class("rpmx-terminal-card")
    })
    .into_iter()
    .next()
    .expect("terminal card");
    assert!(
        term_card.has_css_class("card"),
        "F3: .rpmx-terminal-card must carry Libadwaita .card class"
    );

    // Switching to an explicit preset attaches .rpmx-custom-accent and overrides host accent
    let mut preset_cfg = ctrl.model().state().config().clone();
    preset_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(preset_cfg)));
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(10);
    assert!(win.has_css_class("rpmx-custom-accent"));
    let cat_stat = find_all_matching(content.upcast_ref(), |w| {
        w.has_css_class("rpmx-stat-value-accent")
    })
    .into_iter()
    .next()
    .expect("Catppuccin accent stat value");
    let cat_fg = cat_stat.color();
    assert!(
        cat_fg.blue() > cat_fg.green()
            && cat_fg.blue() > 0.45
            && (cat_fg.blue() - accent_fg.blue()).abs() > 0.2,
        "F3: explicit Catppuccin preset must override host accent (got {:?})",
        (cat_fg.red(), cat_fg.green(), cat_fg.blue())
    );

    win.close();
    drop(ctrl);
    flush_events(6);
}

#[allow(clippy::too_many_lines)]
fn verify_distro_calm_typography_and_startup_icon(base_dir: &Path) {
    struct SearchPathResetGuard(gtk::IconTheme, Vec<PathBuf>);
    impl Drop for SearchPathResetGuard {
        fn drop(&mut self) {
            let refs: Vec<&Path> = self.1.iter().map(PathBuf::as_path).collect();
            self.0.set_search_path(&refs);
        }
    }

    let icon_dir = base_dir.join("icons-distro-startup");
    let _ = fs::create_dir_all(&icon_dir);
    let cache_dir = base_dir.join("distro-startup-cache");
    let display = gtk::gdk::Display::default().expect("gdk display");
    let theme = gtk::IconTheme::for_display(&display);
    let orig_paths = theme.search_path();
    let _search_guard = SearchPathResetGuard(theme.clone(), orig_paths);

    let mut model = seed_demo_model(&icon_dir);
    let mut suse_cfg = model.config().clone();
    suse_cfg.ui.theme = rpmx_core::config::UiTheme::Distro;
    suse_cfg.ui.accent_color = None;
    model.apply_config(suse_cfg);
    let detect_id = TaskId(19);
    model.set_active_detect_task(Some(detect_id));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: detect_id,
        kind: "distro".to_owned(),
        data: serde_json::to_value(DistroInfo {
            id: "opensuse-tumbleweed".to_owned(),
            family: DistroFamily::OpenSuse,
            variant: None,
            version_id: Some("20261224".to_owned()),
            pretty_name: "openSUSE Tumbleweed".to_owned(),
            logo: None,
            is_immutable: false,
            package_manager: PackageManager::Zypper,
            upgrade_mode: UpgradeMode::Dup,
            supports_rollback: true,
        })
        .expect("suse distro"),
    }]);

    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let ctrl = AppModel::builder().launch(AppInit {
        headless_smoke: false,
        model: Some(model),
        scheduler: Some(scheduler),
        icon_cache_dirs: Some(vec![icon_dir]),
        skip_startup_queries: true,
        config_path: Some(base_dir.join("suse-config.toml")),
        cache_dir: Some(cache_dir),
        ..Default::default()
    });
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(12);

    assert!(
        win.has_css_class("rpmx-distro-theme"),
        "openSUSE Distro mode must attach .rpmx-distro-theme"
    );
    assert_eq!(
        win.icon_name().as_deref(),
        Some(rpmx_core::APP_ID),
        "window icon name must be registered at startup for taskbar/dock display"
    );
    assert!(
        theme.has_icon(rpmx_core::APP_ID),
        "bundled app icon must be registered in IconTheme at startup without opening About"
    );

    let accent_stat = find_all_matching(ctrl.widgets().content_box.upcast_ref(), |w| {
        w.has_css_class("rpmx-stat-value-accent")
    })
    .into_iter()
    .next()
    .expect("suse stat value accent");
    let fg = accent_stat.color();
    assert!(
        (fg.green() - fg.red()).abs() < 0.08 && (fg.green() - fg.blue()).abs() < 0.08,
        "Tumbleweed Distro mode .rpmx-stat-value-accent text must stay neutral instead of green, got {:?}",
        (fg.red(), fg.green(), fg.blue())
    );

    let mut explicit_cfg = ctrl.model().state().config().clone();
    explicit_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(explicit_cfg)));
    flush_events(10);
    assert!(
        !win.has_css_class("rpmx-distro-theme"),
        "explicit preset must remove .rpmx-distro-theme"
    );

    let mut sys_cfg = ctrl.model().state().config().clone();
    sys_cfg.ui.theme = rpmx_core::config::UiTheme::System;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(sys_cfg)));
    flush_events(6);

    win.close();
    drop(ctrl);
    flush_events(6);
}

fn verify_sidebar_brand_icon_and_stale_cache_refresh(base_dir: &Path) {
    struct SearchPathGuard(gtk::IconTheme, Vec<PathBuf>);
    impl Drop for SearchPathGuard {
        fn drop(&mut self) {
            let refs: Vec<&Path> = self.1.iter().map(PathBuf::as_path).collect();
            self.0.set_search_path(&refs);
        }
    }

    let display = gtk::gdk::Display::default().expect("gdk display");
    let theme = gtk::IconTheme::for_display(&display);
    let _guard = SearchPathGuard(theme.clone(), theme.search_path());

    let icon_dir = base_dir.join("icons-brand-refresh");
    let cache_dir = base_dir.join("cache-brand-refresh");
    let cached_svg = cache_dir.join(format!(
        "icons/hicolor/scalable/apps/{}.svg",
        rpmx_core::APP_ID
    ));
    let other_icons = base_dir.join("other-stale-icons");
    let other_svg = other_icons.join(format!("hicolor/scalable/apps/{}.svg", rpmx_core::APP_ID));
    for svg_file in [&cached_svg, &other_svg] {
        fs::create_dir_all(svg_file.parent().expect("svg parent")).expect("mkdir svg parent");
        fs::write(
            svg_file,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\" viewBox=\"0 0 16 16\"><rect width=\"16\" height=\"16\" fill=\"#3584e4\"/></svg>",
        )
        .expect("seed stale svg");
    }
    theme.add_search_path(&other_icons);
    assert!(theme.has_icon(rpmx_core::APP_ID));

    let ctrl = AppModel::builder().launch(AppInit {
        headless_smoke: false,
        model: Some(seed_demo_model(&icon_dir)),
        scheduler: Some(Arc::new(ExecutionScheduler::new(
            Arc::new(MockUiExecutor),
            SchedulerConfig::default(),
        ))),
        icon_cache_dirs: Some(vec![icon_dir]),
        skip_startup_queries: true,
        config_path: Some(base_dir.join("brand-refresh.toml")),
        cache_dir: Some(cache_dir),
        ..Default::default()
    });
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 680);
    present_and_settle(&win);
    flush_events(10);

    let expected_svg = include_str!("../../../../assets/app/icon.svg");
    assert_eq!(
        fs::read_to_string(&cached_svg).expect("read refreshed cached svg"),
        expected_svg,
        "startup icon registration must refresh stale cached APP_ID svg"
    );

    let badge = find_all_matching(win.upcast_ref(), |w| w.has_css_class("rpmx-brand-badge"))
        .into_iter()
        .next()
        .expect("sidebar .rpmx-brand-badge");
    let brand_img = badge
        .first_child()
        .and_then(|w| w.downcast::<gtk::Image>().ok())
        .expect("sidebar brand gtk::Image");
    assert_eq!(brand_img.storage_type(), gtk::ImageType::Paintable);
    assert!(brand_img.paintable().is_some());
    assert_ne!(
        brand_img.icon_name().as_deref(),
        Some("package-x-generic-symbolic")
    );
    assert!(brand_img.pixel_size() >= 20);
    assert_eq!(
        brand_img.accessible_role(),
        gtk::AccessibleRole::Presentation
    );

    dialogs::present_about_dialog(&win);
    flush_events(8);
    let about_dlg = win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AboutDialog>().ok())
        .expect("AboutDialog visible");
    assert_eq!(about_dlg.application_icon().as_str(), rpmx_core::APP_ID);
    about_dlg.close();
    flush_events(6);

    win.close();
    drop(ctrl);
    flush_events(6);
}

struct TestHostCssGuard(gtk::gdk::Display, gtk::CssProvider);

impl Drop for TestHostCssGuard {
    fn drop(&mut self) {
        gtk::style_context_remove_provider_for_display(&self.0, &self.1);
    }
}

fn install_green_host_css_guard() -> TestHostCssGuard {
    let display = gtk::gdk::Display::default().expect("gdk display");
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "@define-color accent_color #12ab34;\n\
         @define-color accent_bg_color #12ab34;\n\
         @define-color accent_fg_color #ffffff;\n\
         :root { --accent-color: #12ab34; --accent-bg-color: #12ab34; --accent-fg-color: #ffffff; }\n",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );
    TestHostCssGuard(display, provider)
}

fn assert_neutral_rgba(fg: &gtk::gdk::RGBA, context: &str) {
    let max_c = fg.red().max(fg.green()).max(fg.blue());
    let min_c = fg.red().min(fg.green()).min(fg.blue());
    assert!(
        max_c - min_c < 0.08,
        "{context} must use neutral monochrome foreground, got {:?}",
        (fg.red(), fg.green(), fg.blue(), fg.alpha())
    );
}

fn sample_test_distro(family: DistroFamily, is_immutable: bool) -> DistroInfo {
    match family {
        DistroFamily::OpenSuse => DistroInfo {
            id: if is_immutable {
                "opensuse-aeon".to_owned()
            } else {
                "opensuse-tumbleweed".to_owned()
            },
            family,
            variant: None,
            version_id: Some("20261224".to_owned()),
            pretty_name: if is_immutable {
                "openSUSE Aeon".to_owned()
            } else {
                "openSUSE Tumbleweed".to_owned()
            },
            logo: None,
            is_immutable,
            package_manager: if is_immutable {
                PackageManager::TransactionalUpdate
            } else {
                PackageManager::Zypper
            },
            upgrade_mode: UpgradeMode::Dup,
            supports_rollback: true,
        },
        DistroFamily::Fedora => DistroInfo {
            id: "fedora".to_owned(),
            family,
            variant: Some(if is_immutable {
                "silverblue".to_owned()
            } else {
                "workstation".to_owned()
            }),
            version_id: Some("45".to_owned()),
            pretty_name: "Fedora Linux 45".to_owned(),
            logo: None,
            is_immutable,
            package_manager: if is_immutable {
                PackageManager::RpmOstree
            } else {
                PackageManager::Dnf5
            },
            upgrade_mode: UpgradeMode::Upgrade,
            supports_rollback: true,
        },
    }
}

fn launch_themed_widget_controller(
    base_dir: &Path,
    tag: &str,
    theme: rpmx_core::config::UiTheme,
    distro: DistroInfo,
) -> relm4::Controller<AppModel> {
    let icon_dir = base_dir.join(format!("icons-{tag}"));
    let _ = fs::create_dir_all(&icon_dir);
    let mut model = seed_demo_model(&icon_dir);
    let mut cfg = model.config().clone();
    cfg.ui.theme = theme;
    cfg.ui.accent_color = None;
    model.apply_config(cfg);
    let detect_id = TaskId(29);
    model.set_active_detect_task(Some(detect_id));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: detect_id,
        kind: "distro".to_owned(),
        data: serde_json::to_value(distro).expect("test distro"),
    }]);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(scheduler),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join(format!("{tag}-cfg.toml"))),
            cache_dir: Some(base_dir.join(format!("{tag}-cache"))),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(10);
    ctrl
}

fn verify_immutable_root_status_muted(base_dir: &Path) {
    let _css_guard = install_green_host_css_guard();
    let mut ctrl = launch_themed_widget_controller(
        base_dir,
        "immutable-muted",
        rpmx_core::config::UiTheme::System,
        sample_test_distro(DistroFamily::OpenSuse, true),
    );
    let win = ctrl.widgets().window.clone();
    set_test_color_scheme(&win, false);
    let pill = find_all_matching(ctrl.widgets().content_box.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Label>()
            .is_ok_and(|l| l.text() == "Immutable Root")
    })
    .into_iter()
    .next()
    .expect("Immutable Root pill label");
    assert!(
        pill.has_css_class("rpmx-status-muted") && !pill.has_css_class("rpmx-status-ok"),
        "Immutable Root pill must use .rpmx-status-muted, got {:?}",
        pill.css_classes()
    );
    assert_neutral_rgba(&pill.color(), "Immutable Root pill");
    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

fn assert_about_version_neutral(win: &adw::ApplicationWindow, tag: &str) {
    dialogs::present_about_dialog(win);
    flush_events(10);
    let ver_btn = find_all_matching(win.upcast_ref(), |w| w.has_css_class("app-version"))
        .into_iter()
        .next()
        .expect("AboutDialog button.app-version");
    assert_neutral_rgba(&ver_btn.color(), &format!("{tag} About button.app-version"));
    if let Some(lbl) = ver_btn.first_child() {
        assert_neutral_rgba(&lbl.color(), &format!("{tag} About app-version label"));
    }
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
        flush_events(6);
    }
}

fn assert_prefs_expander_arrow_neutral(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    distro: &DistroInfo,
    tag: &str,
) {
    let prefs = dialogs::present_preferences_dialog(win, cfg, Some(distro), |_| {});
    flush_events(8);
    prefs.set_visible_page_name("advanced");
    flush_events(8);
    let exp = find_first_expander_row(prefs.upcast_ref()).expect("Preferences Advanced expander");
    exp.set_expanded(true);
    flush_events(8);
    let arrow = find_all_matching(exp.upcast_ref(), |w| w.has_css_class("expander-row-arrow"))
        .into_iter()
        .next()
        .expect("Preferences expander-row-arrow");
    assert_neutral_rgba(
        &arrow.color(),
        &format!("{tag} Preferences expander-row-arrow"),
    );
    prefs.close();
    flush_events(6);
}

fn verify_distro_green_host_about_and_expander_neutrality(base_dir: &Path) {
    let _css_guard = install_green_host_css_guard();
    for (family, label) in [
        (DistroFamily::OpenSuse, "tw"),
        (DistroFamily::Fedora, "fedora"),
    ] {
        let distro = sample_test_distro(family, false);
        let mut ctrl = launch_themed_widget_controller(
            base_dir,
            &format!("distro-neutral-{label}"),
            rpmx_core::config::UiTheme::Distro,
            distro.clone(),
        );
        let win = ctrl.widgets().window.clone();
        let cfg = ctrl.model().state().config().clone();
        for dark in [false, true] {
            set_test_color_scheme(&win, dark);
            let mode = if dark { "dark" } else { "light" };
            assert_about_version_neutral(&win, &format!("{label}-{mode}"));
            assert_prefs_expander_arrow_neutral(&win, &cfg, &distro, &format!("{label}-{mode}"));
        }
        ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
        flush_events(8);
        let row =
            find_first_expander_row(ctrl.widgets().content_box.upcast_ref()).expect("Browse row");
        row.set_expanded(true);
        flush_events(8);
        let arrow = find_all_matching(row.upcast_ref(), |w| w.has_css_class("expander-row-arrow"))
            .into_iter()
            .next()
            .expect("Browse expander-row-arrow");
        assert_neutral_rgba(
            &arrow.color(),
            &format!("{label} Browse expander-row-arrow"),
        );
        set_test_color_scheme(&win, false);
        win.close();
        ctrl.detach_runtime();
        flush_events(6);
    }
}

fn verify_system_selected_sidebar_badge_and_swatch_sync(base_dir: &Path) {
    let _css_guard = install_green_host_css_guard();
    let mut ctrl = launch_themed_widget_controller(
        base_dir,
        "system-badge-swatch",
        rpmx_core::config::UiTheme::System,
        sample_test_distro(DistroFamily::OpenSuse, false),
    );
    let win = ctrl.widgets().window.clone();
    set_test_color_scheme(&win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);

    let selected = ctrl
        .widgets()
        .nav_list
        .selected_row()
        .expect("Updates sidebar row selected");
    assert_eq!(
        find_all_matching(selected.upcast_ref(), |w| {
            w.has_css_class("rpmx-nav-badge-accent")
        })
        .len(),
        1,
        "selected row must contain the Updates accent badge"
    );
    let badge_fg = ctrl.widgets().nav_updates_badge.color();
    let win_fg = win.color();
    assert!(
        (badge_fg.red() - win_fg.red()).abs() < 0.05
            && (badge_fg.green() - win_fg.green()).abs() < 0.05
            && (badge_fg.blue() - win_fg.blue()).abs() < 0.05,
        "System selected sidebar .rpmx-nav-badge-accent must resolve to @window_fg_color ({win_fg:?}), got {badge_fg:?}"
    );

    let cfg = ctrl.model().state().config().clone();
    let distro = ctrl.model().state().distro().cloned();
    let prefs = dialogs::present_preferences_dialog(&win, &cfg, distro.as_ref(), |_| {});
    flush_events(8);
    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let swatch = find_all_matching(
        prefs.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::ColorDialogButton>,
    )
    .into_iter()
    .find_map(|w| w.downcast::<gtk::ColorDialogButton>().ok())
    .expect("Appearance ColorDialogButton");
    let mgr = adw::StyleManager::default();
    let expected = if mgr.is_system_supports_accent_colors()
        || !matches!(mgr.accent_color(), adw::AccentColor::Blue)
    {
        mgr.accent_color_rgba()
    } else {
        gtk::gdk::RGBA::new(28.0 / 255.0, 113.0 / 255.0, 216.0 / 255.0, 1.0)
    };
    let got = swatch.rgba();
    assert!(
        (got.red() - expected.red()).abs() < 0.02
            && (got.green() - expected.green()).abs() < 0.02
            && (got.blue() - expected.blue()).abs() < 0.02,
        "System swatch must match StyleManager accent/fallback ({expected:?}), got {got:?}"
    );
    prefs.close();
    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

#[allow(clippy::too_many_lines)]
fn verify_f4_dashboard_os_logo(base_dir: &Path) {
    struct DistroMockExecutor(DistroInfo);
    impl CommandExecutor for DistroMockExecutor {
        fn spawn(
            &self,
            _invocation: &CommandInvocation,
            mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
        ) -> Result<Box<dyn RunningCommand>, String> {
            on_event(EventEnvelope::now(Event::Start {
                command: "detect".to_owned(),
                dry_run: false,
                elevated: false,
            }));
            on_event(EventEnvelope::now(Event::Item {
                kind: "distro".to_owned(),
                data: serde_json::to_value(&self.0).expect("distro json"),
            }));
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Detected".to_owned()),
            }));
            Ok(Box::new(ScriptedDummyHandle(0)))
        }
    }

    let f4_dir = base_dir.join("f4-logo-theme");
    let apps_dir = f4_dir.join("hicolor/scalable/apps");
    fs::create_dir_all(&apps_dir).expect("mkdir hicolor scalable/apps");
    fs::write(
        f4_dir.join("hicolor/index.theme"),
        "[Icon Theme]\nName=Hicolor\nDirectories=scalable/apps\n\n[scalable/apps]\nSize=64\nType=Scalable\nMinSize=16\nMaxSize=256\n",
    )
    .expect("write index.theme");
    let simple_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><circle cx=\"16\" cy=\"16\" r=\"14\" fill=\"#3584e4\"/></svg>";
    fs::write(apps_dir.join("custom-distro.svg"), simple_svg).expect("write custom-distro.svg");
    fs::write(apps_dir.join("fedora-logo-icon-symbolic.svg"), simple_svg)
        .expect("write fedora-logo-icon-symbolic.svg");

    let custom_theme = gtk::IconTheme::new();
    custom_theme.set_search_path(&[f4_dir.as_path()]);
    custom_theme.set_theme_name(Some("hicolor"));

    let fedora_with_custom_logo = DistroInfo {
        id: "fedora".to_owned(),
        family: DistroFamily::Fedora,
        variant: Some("workstation".to_owned()),
        version_id: Some("42".to_owned()),
        pretty_name: "Fedora Linux 42".to_owned(),
        logo: Some("custom-distro".to_owned()),
        is_immutable: false,
        package_manager: PackageManager::Dnf5,
        upgrade_mode: UpgradeMode::Upgrade,
        supports_rollback: true,
    };
    let img_theme = rpmx_gui::ui::pages::distro_logo_image_with_theme(
        Some(&fedora_with_custom_logo),
        Some(&custom_theme),
    );
    assert_eq!(img_theme.pixel_size(), 32);
    assert_eq!(img_theme.icon_name().as_deref(), Some("custom-distro"));

    let fedora_sym_only = DistroInfo {
        logo: None,
        ..fedora_with_custom_logo.clone()
    };
    let img_fedora_bundled = rpmx_gui::ui::pages::distro_logo_image_with_theme(
        Some(&fedora_sym_only),
        Some(&custom_theme),
    );
    assert_eq!(img_fedora_bundled.pixel_size(), 32);
    assert_eq!(
        img_fedora_bundled.storage_type(),
        gtk::ImageType::Paintable,
        "F4: symbolic-only theme icon must fall back to bundled Fedora SVG paintable"
    );
    assert!(img_fedora_bundled.paintable().is_some());

    let empty_theme = gtk::IconTheme::new();
    let empty_dir = base_dir.join("f4-empty-theme");
    fs::create_dir_all(&empty_dir).expect("mkdir empty theme");
    empty_theme.set_search_path(&[empty_dir.as_path()]);

    let opensuse = DistroInfo {
        id: "opensuse-tumbleweed".to_owned(),
        family: DistroFamily::OpenSuse,
        variant: None,
        version_id: None,
        pretty_name: "openSUSE Tumbleweed".to_owned(),
        logo: None,
        is_immutable: false,
        package_manager: PackageManager::Zypper,
        upgrade_mode: UpgradeMode::Dup,
        supports_rollback: true,
    };
    let img_suse_bundled =
        rpmx_gui::ui::pages::distro_logo_image_with_theme(Some(&opensuse), Some(&empty_theme));
    assert_eq!(img_suse_bundled.pixel_size(), 32);
    assert_eq!(
        img_suse_bundled.storage_type(),
        gtk::ImageType::Paintable,
        "F4: openSUSE without theme logo must fall back to bundled SVG paintable"
    );
    assert!(img_suse_bundled.paintable().is_some());

    let img_none = rpmx_gui::ui::pages::distro_logo_image_with_theme(None, Some(&empty_theme));
    assert_eq!(img_none.pixel_size(), 32);
    assert_eq!(
        img_none.icon_name().as_deref(),
        Some("computer-symbolic"),
        "F4: an empty theme must use the generic pending distro icon"
    );

    // Live AppModel Dashboard hero check across pending -> Fedora -> openSUSE
    let fedora_live_distro = DistroInfo {
        id: "fedora".to_owned(),
        family: DistroFamily::Fedora,
        variant: Some("silverblue".to_owned()),
        version_id: Some("42".to_owned()),
        pretty_name: "Fedora Linux 42 (Silverblue)".to_owned(),
        logo: None,
        is_immutable: true,
        package_manager: PackageManager::RpmOstree,
        upgrade_mode: UpgradeMode::Upgrade,
        supports_rollback: true,
    };
    let icon_dir = base_dir.join("icons-f4-live");
    fs::create_dir_all(&icon_dir).expect("mkdir icons-f4-live");
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DistroMockExecutor(fedora_live_distro.clone())),
        SchedulerConfig::default(),
    ));
    let model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(sched.clone()),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f4-live.toml")),
            cache_dir: Some(base_dir.join("f4-cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);
    flush_events(8);

    let find_hero_img = |root: &gtk::Widget| -> gtk::Image {
        let emblem = find_all_matching(root, |w| w.has_css_class("rpmx-hero-emblem"))
            .into_iter()
            .next()
            .expect("F4: .rpmx-hero-emblem");
        emblem
            .first_child()
            .and_downcast::<gtk::Image>()
            .expect("F4: gtk::Image inside .rpmx-hero-emblem")
    };

    let content = ctrl.widgets().content_box.clone();
    let pending_img = find_hero_img(content.upcast_ref());
    assert_eq!(pending_img.pixel_size(), 32);
    // The display theme can supply a full-color logo even before detection.
    let theme = gtk::IconTheme::for_display(&pending_img.display());
    let pending_icon =
        if rpmx_gui::ui::pages::theme_has_full_color_icon(&theme, "distributor-logo", 32) {
            "distributor-logo"
        } else if !theme.has_icon("computer-symbolic")
            && theme.has_icon("application-x-appliance-symbolic")
        {
            "application-x-appliance-symbolic"
        } else {
            "computer-symbolic"
        };
    assert_eq!(
        pending_img.icon_name().as_deref(),
        Some(pending_icon),
        "F4: pending distro hero must use the display theme or its fallback"
    );

    // Emit live detect distro events via scheduler so Dashboard hero updates dynamically.
    let _detect_tid = sched.submit(TaskRequest::direct(
        "Detect host".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["--output".into(), "json".into(), "detect".into()],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !find_all_matching(content.upcast_ref(), |w| {
                w.clone()
                    .downcast::<gtk::Label>()
                    .is_ok_and(|l| l.text() == "Fedora Linux 42 (Silverblue)")
            })
            .is_empty()
        }),
        "F4: live SchedulerEvent distro item must update Dashboard hero title dynamically"
    );
    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(4);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(6);
    let live_img = find_hero_img(content.upcast_ref());
    assert_eq!(live_img.pixel_size(), 32);
    assert!(
        matches!(
            live_img.icon_name().as_deref(),
            Some("fedora-logo-icon" | "distributor-logo-fedora" | "org.fedoraproject.Fedora")
        ) || live_img.paintable().is_some(),
        "F4: live Fedora distro event must replace the pending icon with a Fedora logo"
    );

    let fedora_hero =
        rpmx_gui::ui::pages::distro_logo_image_with_theme(Some(&fedora_live_distro), None);
    assert_eq!(fedora_hero.pixel_size(), 32);
    assert_eq!(fedora_hero.storage_type(), gtk::ImageType::Paintable);
    assert!(fedora_hero.paintable().is_some());

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

#[allow(clippy::too_many_lines)]
fn verify_f5_full_color_search_icons(base_dir: &Path) {
    struct SearchPathGuard(gtk::IconTheme, Vec<PathBuf>);
    impl Drop for SearchPathGuard {
        fn drop(&mut self) {
            let refs: Vec<&Path> = self.1.iter().map(PathBuf::as_path).collect();
            self.0.set_search_path(&refs);
        }
    }

    let icon_dir = base_dir.join("icons-f5-live");
    let apps_dir = base_dir.join("f5-apps");
    let theme_root = base_dir.join("f5-hicolor-root");
    let theme_apps = theme_root.join("hicolor/scalable/apps");
    fs::create_dir_all(&icon_dir).expect("mkdir icon_dir");
    fs::create_dir_all(&apps_dir).expect("mkdir apps_dir");
    fs::create_dir_all(&theme_apps).expect("mkdir theme_apps");
    fs::write(
        theme_root.join("hicolor/index.theme"),
        "[Icon Theme]\nName=Hicolor\nDirectories=scalable/apps\n\n[scalable/apps]\nSize=64\nType=Scalable\nMinSize=16\nMaxSize=256\n",
    )
    .expect("write hicolor index.theme");

    let valid_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"6\" fill=\"#2ec27e\"/></svg>";
    // Valid 1x1 RGBA PNG
    let valid_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fs::write(icon_dir.join("corrupt.png"), b"NOT_A_PNG").expect("write corrupt.png");
    fs::write(icon_dir.join("valid-app.svg"), valid_svg).expect("write valid-app.svg");
    fs::write(icon_dir.join("valid-raster.png"), valid_png).expect("write valid-raster.png");
    fs::write(
        icon_dir.join("flathub-org.example.flathubapp.png"),
        valid_png,
    )
    .expect("write flathub cached png");
    fs::write(theme_apps.join("corrupt-app.svg"), valid_svg).expect("write corrupt-app.svg");
    fs::write(theme_apps.join("desktop-mapped-icon.svg"), valid_svg)
        .expect("write desktop-mapped-icon.svg");
    fs::write(theme_apps.join("ext-icon.svg"), valid_svg).expect("write ext-icon.svg");
    fs::write(theme_apps.join("sym-only-app-symbolic.svg"), valid_svg)
        .expect("write sym-only-app-symbolic.svg");
    fs::write(
        apps_dir.join("desktop-pkg.desktop"),
        "[Desktop Entry]\nType=Application\nName=Desktop App\nIcon=desktop-mapped-icon\n",
    )
    .expect("write desktop-pkg.desktop");
    fs::write(
        apps_dir.join("ext-icon-app.desktop"),
        "[Desktop Entry]\nType=Application\nName=Ext Icon App\nIcon=ext-icon.png\n",
    )
    .expect("write ext-icon-app.desktop");

    let user_cache = rpmx_gui::catalog::user_icon_cache_dir();
    fs::create_dir_all(&user_cache).expect("mkdir user icon cache");
    let corrupt_flathub_cache = user_cache.join("flathub-org.example.corruptcached.png");
    let corrupt_remote_url = "https://127.0.0.1:9/corrupt-remote.png";
    let corrupt_https_cache =
        user_cache.join(rpmx_gui::catalog::cached_icon_filename(corrupt_remote_url));
    // Valid 8-byte PNG header with truncated body so looks_like_valid_cached_image alone passes,
    // while gdk::Texture::from_file (can_load_icon_file) rejects it.
    let truncated_png = b"\x89PNG\r\n\x1a\nTRUNCATED_BODY";
    fs::write(&corrupt_flathub_cache, truncated_png).expect("write truncated flathub png");
    fs::write(&corrupt_https_cache, truncated_png).expect("write truncated https png");

    let display = gtk::gdk::Display::default().expect("gdk display");
    let display_theme = gtk::IconTheme::for_display(&display);
    let orig_paths = display_theme.search_path();
    let _path_guard = SearchPathGuard(display_theme.clone(), orig_paths);
    display_theme.add_search_path(&theme_root);

    let mut model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut catalog = AppStreamCatalog::default();
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&apps_dir));
    catalog.insert_components(vec![
        AppStreamComponent {
            id: "org.example.Corrupt".to_owned(),
            pkgname: Some("corrupt-app".to_owned()),
            name: "Corrupt Cached App".to_owned(),
            cached_icon: Some("corrupt.png".to_owned()),
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.example.ValidSvg".to_owned(),
            pkgname: Some("valid-svg-app".to_owned()),
            name: "Valid SVG App".to_owned(),
            cached_icon: Some("valid-app.svg".to_owned()),
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.example.ValidPng".to_owned(),
            pkgname: Some("valid-png-app".to_owned()),
            name: "Valid PNG App".to_owned(),
            cached_icon: Some("valid-raster.png".to_owned()),
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.example.SymOnly".to_owned(),
            pkgname: Some("sym-only-app".to_owned()),
            name: "Sym Only App".to_owned(),
            stock_icon: Some("sym-only-app-symbolic".to_owned()),
            ..Default::default()
        },
        AppStreamComponent {
            id: "org.example.CorruptRemote".to_owned(),
            pkgname: Some("corrupt-remote-app".to_owned()),
            name: "Corrupt Remote App".to_owned(),
            remote_icon: Some(corrupt_remote_url.to_owned()),
            ..Default::default()
        },
    ]);
    model.set_catalog(catalog);

    let browse_id = TaskId(77);
    model.begin_browse_search("app", Some(browse_id));
    let mut items: Vec<SchedulerEvent> = [
        ("corrupt-app", "native"),
        ("valid-svg-app", "native"),
        ("valid-png-app", "native"),
        ("desktop-pkg", "native"),
        ("ext-icon-app", "native"),
        ("org.example.FlathubApp", "flatpak"),
        ("org.example.CorruptCached", "flatpak"),
        ("corrupt-remote-app", "native"),
        ("sym-only-app", "native"),
        ("ripgrep-cli-only", "native"),
    ]
    .into_iter()
    .map(|(name, source)| SchedulerEvent::Item {
        task_id: browse_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(PackageSummary {
            name: name.to_owned(),
            version: Some("1.0".to_owned()),
            source: source.to_owned(),
            installed: false,
            summary: Some("F5 test".to_owned()),
            verified: None,
            scope: None,
        })
        .expect("pkg"),
    })
    .collect();
    items.push(SchedulerEvent::Finished {
        task_id: browse_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 5 result(s)".to_owned()),
    });
    model.ingest_events(&items);
    model.set_tab(ViewTab::Browse);

    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(sched),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("f5-live.toml")),
            cache_dir: Some(base_dir.join("f5-cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);
    flush_events(8);

    assert!(
        ctrl.widgets().pill_btn.has_css_class("card")
            && ctrl.widgets().pill_btn.has_css_class("rpmx-pill"),
        "pill_btn must carry both .rpmx-pill and .card CSS classes"
    );

    let find_row_icon_with_source = |source: &str, pkg_name: &str| -> gtk::Image {
        let row_name = format!("pkg-row::{source}::{pkg_name}");
        let row = find_widget_by_name(ctrl.widgets().content_box.upcast_ref(), &row_name)
            .unwrap_or_else(|| panic!("missing row {row_name}"));
        let frame = find_all_matching(&row, |w| w.has_css_class("rpmx-icon-frame"))
            .into_iter()
            .next()
            .expect("rpmx-icon-frame");
        frame
            .first_child()
            .and_downcast::<gtk::Image>()
            .expect("gtk::Image inside rpmx-icon-frame")
    };

    let corrupt_img = find_row_icon_with_source("native", "corrupt-app");
    assert_eq!(
        corrupt_img.icon_name().as_deref(),
        Some("corrupt-app"),
        "F5: corrupt cached_icon must fall through to full-color IconTheme probe"
    );

    let desktop_img = find_row_icon_with_source("native", "desktop-pkg");
    assert_eq!(
        desktop_img.icon_name().as_deref(),
        Some("desktop-mapped-icon"),
        "F5: .desktop Icon= must resolve full-color theme icon without AppStream XML"
    );

    let ext_icon_img = find_row_icon_with_source("native", "ext-icon-app");
    assert_eq!(
        ext_icon_img.icon_name().as_deref(),
        Some("ext-icon"),
        "F5: .desktop Icon=ext-icon.png must strip legacy extension for IconTheme lookup"
    );

    // Trigger maybe_fetch_remote_icons so unreadable cached PNGs in user_icon_cache_dir are unlinked.
    ctrl.emit(AppMsg::BrowsePage(0));
    flush_events(4);
    assert!(
        !corrupt_flathub_cache.exists(),
        "F5: corrupt cached flathub PNG failing can_load_icon_file must be removed before download"
    );
    assert!(
        !corrupt_https_cache.exists(),
        "F5: corrupt cached HTTPS PNG failing can_load_icon_file must be removed before download"
    );

    let flathub_img = find_row_icon_with_source("flatpak", "org.example.FlathubApp");
    assert_eq!(
        flathub_img.storage_type(),
        gtk::ImageType::Paintable,
        "F5: pre-cached Flathub API v2 icon must render as full-color Paintable"
    );
    assert!(flathub_img.paintable().is_some());

    let svg_raw = find_row_icon_with_source("native", "valid-svg-app");
    let svg_img = find_row_img_checked(&svg_raw);
    assert_eq!(svg_img.pixel_size(), 32);

    let png_img = find_row_icon_with_source("native", "valid-png-app");
    assert_eq!(
        png_img.storage_type(),
        gtk::ImageType::Paintable,
        "F5: valid raster cached icon must load via gdk::Texture paintable"
    );
    assert!(png_img.paintable().is_some());

    let sym_img = find_row_icon_with_source("native", "sym-only-app");
    assert_ne!(
        sym_img.icon_name().as_deref(),
        Some("sym-only-app-symbolic"),
        "F5: symbolic-only theme icon must not be used as searched app icon"
    );

    let cli_img = find_row_icon_with_source("native", "ripgrep-cli-only");
    assert!(
        cli_img.icon_name().is_some_and(
            |n| n == "package-x-generic-symbolic" || n == "system-software-install-symbolic"
        ),
        "F5: headless CLI package must fall back to generic source symbolic icon, got {:?}",
        cli_img.icon_name()
    );

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

#[allow(clippy::too_many_lines)]
fn verify_r2_r3_feedback_and_about_dialog(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-r2-r3");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_demo_model(&icon_dir)),
            scheduler: Some(sched),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("r2-r3.toml")),
            cache_dir: Some(base_dir.join("r2-r3-cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);
    flush_events(8);

    let cfg = ctrl.model().state().config().clone();
    let user_home = env::var("HOME").unwrap_or_else(|_| "/home/tester".to_owned());
    let user_name = env::var("USER").unwrap_or_else(|_| "tester".to_owned());
    let fake_tok = ["ghp", "1234567890abcdef0123"].join("_");
    let activity_logs = vec![
        format!(
            "[task 1] fetch https://{user_name}:super_secret_pw@example.com/repo from {user_home}/Downloads/app.rpm"
        ),
        format!("[task 2] failed token={fake_tok}"),
    ];

    let launched_urls: Rc<std::cell::RefCell<Vec<String>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));
    let launched_urls_cb = Rc::clone(&launched_urls);
    dialogs::present_feedback_dialog_with_launcher(
        &win,
        &cfg,
        &CliBridge::MissingHostCli,
        ctrl.model().state().distro(),
        &activity_logs,
        move |_dlg, url, done| {
            launched_urls_cb.borrow_mut().push(url.to_owned());
            done(Err("No browser handler configured".to_owned()));
        },
    );
    flush_events(8);

    let fb_dlg = win.visible_dialog().expect("Feedback dialog visible");
    assert!(
        find_button_by_label(fb_dlg.upcast_ref(), "Export Redacted Logs").is_none(),
        "R2: legacy 'Export Redacted Logs' button must be replaced"
    );
    let copy_btn = find_button_by_label(fb_dlg.upcast_ref(), "Copy Redacted Bundle")
        .expect("Copy Redacted Bundle button");
    let save_btn = find_button_by_label(fb_dlg.upcast_ref(), "Save Redacted Bundle…")
        .expect("Save Redacted Bundle… button");
    let open_btn =
        find_button_by_label(fb_dlg.upcast_ref(), "Open on GitHub").expect("Open on GitHub button");
    let copy_url_btn = find_button_by_label(fb_dlg.upcast_ref(), "Copy Issue URL")
        .expect("Copy Issue URL fallback button");
    assert!(
        !copy_url_btn.is_visible(),
        "Copy Issue URL fallback must stay hidden until UriLauncher fails"
    );

    let expander = find_all_matching(
        fb_dlg.upcast_ref(),
        glib::object::ObjectExt::is::<gtk::Expander>,
    )
    .into_iter()
    .next()
    .and_then(|w| w.downcast::<gtk::Expander>().ok())
    .expect("Preview Redacted Bundle gtk::Expander");
    assert!(
        !expander.is_expanded(),
        "Preview Redacted Bundle expander must start collapsed"
    );
    let exp_child = expander
        .child()
        .expect("Preview Redacted Bundle expander must have child");
    let preview_sw = find_first_scrolled_window(&exp_child)
        .expect("Preview TextView wrapped in gtk::ScrolledWindow");
    let preview_tv =
        find_text_view(preview_sw.upcast_ref()).expect("Preview read-only monospace gtk::TextView");
    assert!(
        !preview_tv.is_editable(),
        "Preview TextView must be read-only"
    );
    assert!(
        preview_tv.is_monospace(),
        "Preview TextView must be monospace"
    );
    assert!(
        !preview_tv.accepts_tab(),
        "Preview TextView must set accepts_tab(false) so Tab does not trap"
    );

    let buf = preview_tv.buffer();
    let preview_text = buf
        .text(&buf.start_iter(), &buf.end_iter(), false)
        .to_string();
    assert!(
        preview_text.starts_with("# YAPA Diagnostics Report"),
        "Preview must contain redacted Markdown bundle"
    );
    assert!(
        preview_text.contains("~/Downloads/app.rpm") && preview_text.contains("token=<REDACTED>"),
        "Preview must include scrubbed activity_logs: {preview_text}"
    );
    assert!(
        !preview_text.contains("super_secret_pw")
            && !preview_text.contains(&fake_tok)
            && !preview_text.contains(&user_home),
        "Preview must not leak raw credentials or $HOME: {preview_text}"
    );

    let read_clipboard_text = |widget: &gtk::Widget| -> Option<String> {
        let slot: Rc<std::cell::RefCell<Option<Option<String>>>> =
            Rc::new(std::cell::RefCell::new(None));
        let slot_cb = Rc::clone(&slot);
        gtk::prelude::WidgetExt::clipboard(widget).read_text_async(
            gio::Cancellable::NONE,
            move |res| {
                *slot_cb.borrow_mut() = Some(res.ok().flatten().map(|s| s.to_string()));
            },
        );
        assert!(
            wait_for_condition(Duration::from_secs(2), || slot.borrow().is_some()),
            "clipboard read_text_async timed out"
        );
        slot.borrow_mut().take().flatten()
    };

    // One-click clipboard copy + inline status confirmation
    copy_btn.emit_clicked();
    flush_events(6);
    assert_eq!(
        read_clipboard_text(fb_dlg.upcast_ref()).as_deref(),
        Some(preview_text.as_str()),
        "Copy Redacted Bundle must write preview Markdown to clipboard"
    );
    let mut labels = Vec::new();
    collect_all_labels(fb_dlg.upcast_ref(), &mut labels);
    assert!(
        labels.iter().any(|l| l.contains("Copied")),
        "Copy Redacted Bundle must display inline confirmation: {labels:?}"
    );

    // Feature Request / General Feedback disable attach_sw while keeping Copy & Save active
    let tmpl_combo =
        find_combo_row_by_title(fb_dlg.upcast_ref(), "Category").expect("Category ComboRow");
    let attach_sw =
        find_switch_row_by_title(fb_dlg.upcast_ref(), "Attach Redacted System Info and Logs")
            .expect("Attach Redacted System Info and Logs SwitchRow");
    assert!(attach_sw.is_sensitive() && attach_sw.is_active());

    for idx in [1_u32, 2_u32] {
        tmpl_combo.set_selected(idx);
        flush_events(4);
        assert!(
            !attach_sw.is_sensitive() && !attach_sw.is_active(),
            "template idx {idx} must disable and uncheck attach_sw"
        );
        assert!(
            copy_btn.is_sensitive() && save_btn.is_sensitive(),
            "Copy/Save must stay enabled on template idx {idx}"
        );
    }
    tmpl_combo.set_selected(0);
    flush_events(4);
    assert!(attach_sw.is_sensitive() && attach_sw.is_active());

    // UriLauncher failure keeps dialog open, shows error, reveals Copy Issue URL, and copies <=4KB URL
    open_btn.emit_clicked();
    flush_events(6);
    assert_eq!(
        win.visible_dialog().as_ref(),
        Some(&fb_dlg),
        "Dialog must stay open when UriLauncher fails"
    );
    assert!(
        copy_url_btn.is_visible(),
        "Copy Issue URL fallback must appear when UriLauncher fails"
    );
    let mut err_labels = Vec::new();
    collect_all_labels(fb_dlg.upcast_ref(), &mut err_labels);
    assert!(
        err_labels
            .iter()
            .any(|l| l.contains("No browser handler configured")),
        "Visible error message expected on UriLauncher failure: {err_labels:?}"
    );
    copy_url_btn.emit_clicked();
    flush_events(6);
    let copied_url = read_clipboard_text(fb_dlg.upcast_ref()).expect("copied issue URL");
    assert!(
        copied_url.starts_with("https://github.com/aka-0x4C3DD/rpmx/issues/new?")
            && copied_url.len() <= MAX_GITHUB_URL_LEN,
        "Copied fallback URL invalid or too long: {copied_url}"
    );
    assert_eq!(launched_urls.borrow().as_slice(), &[copied_url]);

    fb_dlg.close();
    flush_events(6);

    // Direct save_redacted_report_to_file verification
    let save_target = base_dir.join("saved-diagnostics/rpmx-diagnostics.md");
    let sample_report = DiagnosticReport {
        app_version: "0.1.0".to_owned(),
        distro: "Fedora Linux 42".to_owned(),
        package_manager: "dnf5".to_owned(),
        upgrade_mode: "upgrade".to_owned(),
        is_immutable: false,
        enabled_sources: vec!["native".to_owned()],
        priority: vec!["native".to_owned()],
        parallel_downloads: 4,
        download_accelerator: "auto".to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: "~/.local/state/rpmx/logs".to_owned(),
        log_files: vec!["rpmx.log".to_owned()],
        recent_logs: vec!["[INFO] saved cleanly".to_owned()],
        redacted_config: "enabled = [\"native\"]".to_owned(),
    };
    let gio_target = gio::File::for_path(&save_target);
    dialogs::save_redacted_report_to_file(&gio_target, &sample_report)
        .expect("save_redacted_report_to_file");
    let saved_body = fs::read_to_string(&save_target).expect("read saved diagnostics");
    assert!(saved_body.contains("# YAPA Diagnostics Report"));
    assert!(saved_body.contains("[INFO] saved cleanly"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&save_target)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // parse_diagnostics_ndjson_output + early-close safety
    let ndjson_line = serde_json::to_string(&EventEnvelope::now(Event::Item {
        kind: "diagnostics".to_owned(),
        data: serde_json::json!({
            "issue_url": "https://github.com/aka-0x4C3DD/rpmx/issues/new",
            "report": sample_report,
        }),
    }))
    .expect("ndjson item");
    assert!(
        parse_diagnostics_ndjson_output(&ndjson_line).is_err(),
        "A diagnostics item alone must not be treated as a completed report"
    );
    dialogs::present_feedback_dialog_with_context(
        &win,
        &cfg,
        &CliBridge::MissingHostCli,
        None,
        &activity_logs,
    );
    if let Some(early_dlg) = win.visible_dialog() {
        early_dlg.close();
    }
    flush_events(6);

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

#[allow(clippy::too_many_lines)]
fn verify_dual_scope_installed_and_reboot_warning(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-dual-scope");
    let _ = fs::create_dir_all(&icon_dir);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingTwoPhaseExecutor {
            calls: Arc::clone(&calls),
            default_requires_elevation: false,
        }),
        SchedulerConfig::default(),
    ));
    let mut model = GuiModel::new(
        RpmxConfig {
            flatpak_scope_setting: ScopeSetting::Ask,
            tarball_scope_setting: ScopeSetting::Ask,
            ..Default::default()
        },
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let inst_id = TaskId(901);
    model.set_active_installed_task(Some(inst_id));
    let mut events = Vec::new();
    for pkg in [
        PackageSummary {
            name: "org.example.SharedApp".to_owned(),
            version: Some("1.0".to_owned()),
            source: "flatpak".to_owned(),
            installed: true,
            summary: Some("User Flatpak install".to_owned()),
            verified: None,
            scope: Some("user".to_owned()),
        },
        PackageSummary {
            name: "org.example.SharedApp".to_owned(),
            version: Some("1.0".to_owned()),
            source: "flatpak".to_owned(),
            installed: true,
            summary: Some("System Flatpak install".to_owned()),
            verified: None,
            scope: Some("system".to_owned()),
        },
        PackageSummary {
            name: "demo-tar".to_owned(),
            version: Some("2.0".to_owned()),
            source: "tarball".to_owned(),
            installed: true,
            summary: Some("User tarball install".to_owned()),
            verified: Some(false),
            scope: Some("user".to_owned()),
        },
    ] {
        events.push(SchedulerEvent::Item {
            task_id: inst_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(pkg).expect("serialize installed pkg"),
        });
    }
    events.push(SchedulerEvent::Finished {
        task_id: inst_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 3 items".to_owned()),
    });
    model.ingest_events(&events);

    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&sched)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("dual-scope.toml")),
            cache_dir: Some(base_dir.join("cache-dual-scope")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(12);

    let user_row = find_widget_by_name(win.upcast_ref(), "pkg-row::flatpak::org.example.SharedApp")
        .expect("first flatpak row keeps canonical pkg-row widget name");
    let sys_row = find_widget_by_name(
        win.upcast_ref(),
        "pkg-row::flatpak::org.example.SharedApp::system",
    )
    .expect("duplicate second flatpak row uses ::system suffix");
    let tb_row = find_widget_by_name(win.upcast_ref(), "pkg-row::tarball::demo-tar")
        .expect("tarball installed row");
    assert!(find_widget_by_name(&user_row, "scope-pill:user").is_some());
    assert!(find_widget_by_name(&sys_row, "scope-pill:system").is_some());
    assert!(find_widget_by_name(&tb_row, "scope-pill:user").is_some());

    // Click Remove on the System row -> must expose system-scoped a11y label & pass --system into Phase 1 plan args
    let sys_rm_btn = find_button_by_label(&sys_row, "Remove").expect("sys row Remove button");
    assert!(
        gtk::test_accessible_has_property(&sys_rm_btn, gtk::AccessibleProperty::Label),
        "sys row Remove button must set AccessibleProperty::Label"
    );
    assert_eq!(
        sys_rm_btn.tooltip_text().as_deref(),
        Some("Remove org.example.SharedApp (system)")
    );
    sys_rm_btn.emit_clicked();
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !calls.lock().expect("calls lock").is_empty() && win.visible_dialog().is_some()
        }),
        "timed out waiting for system scoped Remove plan dialog"
    );
    {
        let recorded = calls.lock().expect("calls lock");
        assert!(
            recorded[0].args.iter().any(|a| a == "--system"),
            "expected --system in scoped remove plan args: {:?}",
            recorded[0].args
        );
    }
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
        flush_events(6);
    }
    calls.lock().expect("calls lock").clear();

    // Click Remove on the User row -> must expose user-scoped a11y label & pass --user into Phase 1 plan args
    let user_rm_btn = find_button_by_label(&user_row, "Remove").expect("user row Remove button");
    assert!(
        gtk::test_accessible_has_property(&user_rm_btn, gtk::AccessibleProperty::Label),
        "user row Remove button must set AccessibleProperty::Label"
    );
    assert_eq!(
        user_rm_btn.tooltip_text().as_deref(),
        Some("Remove org.example.SharedApp (user)")
    );
    assert_ne!(sys_rm_btn.tooltip_text(), user_rm_btn.tooltip_text());
    user_rm_btn.emit_clicked();
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !calls.lock().expect("calls lock").is_empty() && win.visible_dialog().is_some()
        }),
        "timed out waiting for user scoped Remove plan dialog"
    );
    {
        let recorded = calls.lock().expect("calls lock");
        assert!(
            recorded[0].args.iter().any(|a| a == "--user"),
            "expected --user in scoped remove plan args: {:?}",
            recorded[0].args
        );
    }
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
        flush_events(6);
    }

    // Stacked immutable-reboot warning row in confirmation dialog
    let warn_draft = ConfirmationDraft::from_plan(
        TaskId(990),
        ConfirmPlan {
            action: "install".to_owned(),
            source: "native".to_owned(),
            requires_elevation: true,
            reboot_required: true,
            summary: "Stage another layered package".to_owned(),
            changes: vec![],
        },
        None,
        &RpmxConfig::default(),
    )
    .with_pending_reboot_warning(Some(
        "A system reboot is already pending from a previous immutable transaction.".to_owned(),
    ));
    dialogs::present_confirmation_dialog(&win, &warn_draft, &sched, |_| {});
    flush_events(10);
    let warn_dlg = win.visible_dialog().expect("stacked reboot confirm dialog");
    assert!(
        find_widget_by_name(warn_dlg.upcast_ref(), "confirm-pending-reboot-warning").is_some(),
        "expected confirm-pending-reboot-warning row when pending_reboot_warning is set"
    );
    warn_dlg.close();
    flush_events(6);

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

fn verify_real_gtk_drop_target(base_dir: &Path) {
    let drop_dir = base_dir.join("real-drop-files");
    fs::create_dir_all(&drop_dir).expect("mkdir drop_dir");
    let icon_dir = base_dir.join("icons-real-drop");
    fs::create_dir_all(&icon_dir).expect("mkdir icon_dir");

    let hostile_appimage = drop_dir.join("My App 's' \"d\" e\u{0301} $(id)-1.0.AppImage");
    let hostile_tarball = drop_dir.join("my tar 'tool' e\u{0301} $(id)-1.0.tar.gz");
    fs::write(&hostile_appimage, b"#!/bin/sh\necho ai\n").expect("write hostile AppImage");
    fs::write(&hostile_tarball, b"dummy-tarball-bytes").expect("write hostile tarball");

    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingTwoPhaseExecutor {
            calls: Arc::clone(&calls),
            default_requires_elevation: false,
        }),
        SchedulerConfig::default(),
    ));
    let model = GuiModel::new(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let mut ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(Arc::clone(&sched)),
            icon_cache_dirs: Some(vec![icon_dir]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("drop-target.toml")),
            cache_dir: Some(base_dir.join("cache-drop-target")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1024, 720);
    present_and_settle(&win);

    let controllers = win.observe_controllers();
    let drop_target = (0..controllers.n_items())
        .filter_map(|idx| controllers.item(idx))
        .find_map(|obj| obj.downcast::<gtk::DropTarget>().ok())
        .expect("window must attach a gtk::DropTarget controller");

    for dropped_path in [&hostile_appimage, &hostile_tarball] {
        calls.lock().expect("calls lock").clear();
        let file = gio::File::for_path(dropped_path);
        let payload = glib::BoxedValue(glib::Value::from(&file));
        let accepted = drop_target.emit_by_name::<bool>("drop", &[&payload, &16.0_f64, &16.0_f64]);
        assert!(accepted, "gtk::DropTarget must accept local gio::File drop");

        assert!(
            wait_for_condition(Duration::from_secs(3), || {
                !calls.lock().expect("calls lock").is_empty()
            }),
            "timed out waiting for queued install after real DropTarget delivery for {}",
            dropped_path.display()
        );
        let expected_path = dropped_path.to_string_lossy().into_owned();
        {
            let recorded = calls.lock().expect("calls lock");
            assert!(
                recorded[0].args.iter().any(|a| a == &expected_path),
                "DropTarget delivery altered literal path bytes: expected {expected_path:?}, got {:?}",
                recorded[0].args
            );
        }
        if let Some(dlg) = win.visible_dialog() {
            dlg.close();
            flush_events(6);
        }
    }

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

/// Builds a sample [`DistroInfo`] fixture for `Sources` logo widget checks.
fn sample_source_distro(id: &str, family: DistroFamily) -> DistroInfo {
    let is_suse = matches!(family, DistroFamily::OpenSuse);
    DistroInfo {
        id: id.to_owned(),
        family,
        variant: None,
        version_id: None,
        pretty_name: id.to_owned(),
        logo: None,
        is_immutable: false,
        package_manager: if is_suse {
            PackageManager::Zypper
        } else {
            PackageManager::Dnf5
        },
        upgrade_mode: if is_suse {
            UpgradeMode::Dup
        } else {
            UpgradeMode::Upgrade
        },
        supports_rollback: true,
    }
}

/// Asserts that an `.rpmx-icon-frame` holds a decorative, non-blank `gtk::Image` logo.
fn assert_source_icon_frame(
    frame: &gtk::Widget,
    expected_px: i32,
    require_paintable: bool,
) -> gtk::Image {
    let img = frame
        .first_child()
        .and_downcast::<gtk::Image>()
        .expect("gtk::Image inside .rpmx-icon-frame");
    assert_eq!(img.accessible_role(), gtk::AccessibleRole::Presentation);
    assert_eq!(img.pixel_size(), expected_px);
    assert_ne!(img.storage_type(), gtk::ImageType::Empty);
    if require_paintable {
        assert_eq!(img.storage_type(), gtk::ImageType::Paintable);
        assert!(img.paintable().is_some());
    } else {
        let has_color_icon = img.icon_name().is_some_and(|n| !n.ends_with("-symbolic"));
        assert!(img.paintable().is_some() || has_color_icon);
    }
    img
}

/// Verifies all 12 bundled symbolic `SVG` badges decode cleanly across light and dark foregrounds.
fn verify_bundled_source_svg_decoding() {
    for variant in source_logos::BundledSourceSvg::ALL {
        for dark in [false, true] {
            let tex = source_logos::decode_bundled_source_texture_for_scheme(variant, dark)
                .unwrap_or_else(|| panic!("decode {variant:?} (dark={dark}) texture"));
            assert_eq!((tex.width(), tex.height()), (64, 64));
        }
    }
}

/// Asserts `native` and `flatpak` resolve to monochrome bundled `SVG`s while `COPR` and `OBS` remain distinct.
fn assert_distinct_copr_obs_and_distro_resolution(fedora: &DistroInfo, suse: &DistroInfo) {
    assert_eq!(
        source_logos::resolve_source_logo("native", Some(suse)),
        source_logos::BundledSourceSvg::OpenSuse
    );
    assert_eq!(
        source_logos::resolve_source_logo("native", Some(fedora)),
        source_logos::BundledSourceSvg::Fedora
    );
    assert_eq!(
        source_logos::resolve_source_logo("flatpak", Some(fedora)),
        source_logos::BundledSourceSvg::Flatpak
    );
    assert_eq!(
        source_logos::resolve_source_logo("homebrew", Some(suse)),
        source_logos::BundledSourceSvg::Homebrew
    );
    assert_eq!(
        source_logos::resolve_source_logo("copr", Some(fedora)),
        source_logos::BundledSourceSvg::Copr
    );
    assert_eq!(
        source_logos::resolve_source_logo("obs", Some(suse)),
        source_logos::BundledSourceSvg::Obs
    );
    let copr_svg =
        std::str::from_utf8(source_logos::BundledSourceSvg::Copr.svg_bytes()).expect("copr utf8");
    let obs_svg =
        std::str::from_utf8(source_logos::BundledSourceSvg::Obs.svg_bytes()).expect("obs utf8");
    assert_ne!(copr_svg, obs_svg);
}

/// Verifies bundled `SVG` decoding, compact/regular sizing, and distro branding variants.
fn verify_bundled_source_svgs_and_distro_variants() {
    verify_bundled_source_svg_decoding();
    let suse = sample_source_distro("opensuse-tumbleweed", DistroFamily::OpenSuse);
    let fedora = sample_source_distro("fedora", DistroFamily::Fedora);

    for src in [
        "native",
        "flatpak",
        "homebrew",
        "copr",
        "obs",
        "cargo-binstall",
        "github-releases",
        "appimage",
        "tarball",
        "custom-mirror",
    ] {
        let img = source_logos::source_logo_image_sized(src, Some(&suse), 24);
        assert_eq!(img.pixel_size(), 24);
        assert_eq!(img.storage_type(), gtk::ImageType::Paintable);
        assert!(img.paintable().is_some());
        let compact_img = source_logos::source_logo_image(src, Some(&fedora), true);
        assert_eq!(compact_img.pixel_size(), 20);
        assert_eq!(compact_img.storage_type(), gtk::ImageType::Paintable);
    }
    assert_distinct_copr_obs_and_distro_resolution(&fedora, &suse);
}

/// Builds seeded `RepoSource` scheduler events for all providers plus a custom fallback.
fn sample_repo_sources_events(src_id: TaskId) -> Vec<SchedulerEvent> {
    let providers = [
        ("native", "Fedora 42"),
        ("flatpak", "Flathub"),
        ("homebrew", "homebrew/core"),
        ("copr", "COPR Repo"),
        ("obs", "OBS Repo"),
        ("cargo-binstall", "Cargo Binstall"),
        ("github-releases", "GitHub Releases"),
        ("appimage", "AppImage Dir"),
        ("tarball", "Tarball Archive"),
        ("custom-mirror", "Custom Mirror"),
    ];
    let mut evs: Vec<SchedulerEvent> = providers
        .into_iter()
        .map(|(prov, name)| SchedulerEvent::Item {
            task_id: src_id,
            kind: "source".to_owned(),
            data: serde_json::to_value(RepoSource {
                id: format!("{prov}-id"),
                name: name.to_owned(),
                enabled: true,
                uri: Some(format!("https://example.invalid/{prov}")),
                source: Some(prov.to_owned()),
            })
            .expect("source json"),
        })
        .collect();
    evs.push(SchedulerEvent::Finished {
        task_id: src_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 10 sources".to_owned()),
    });
    evs
}

/// Builds a [`GuiModel`] seeded with all providers and a custom fallback repository.
fn seed_sources_logo_model(distro: DistroInfo, priority: Vec<String>) -> GuiModel {
    let cfg = RpmxConfig {
        priority,
        ..RpmxConfig::default()
    };
    let mut model = GuiModel::new(
        cfg,
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    );
    let detect_id = TaskId(810);
    model.set_active_detect_task(Some(detect_id));
    model.ingest_events(&[SchedulerEvent::Item {
        task_id: detect_id,
        kind: "distro".to_owned(),
        data: serde_json::to_value(distro).expect("distro json"),
    }]);
    let src_id = TaskId(811);
    model.set_active_sources_task(Some(src_id));
    model.ingest_events(&sample_repo_sources_events(src_id));
    model.set_tab(ViewTab::Sources);
    model
}

/// Launches an isolated [`AppModel`] window opened directly on `ViewTab::Sources`.
fn launch_sources_logo_app(base_dir: &Path) -> relm4::Controller<AppModel> {
    let priority: Vec<String> = [
        "native",
        "flatpak",
        "homebrew",
        "copr",
        "obs",
        "cargo-binstall",
        "github-releases",
        "appimage",
        "tarball",
        "custom-mirror",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let fedora = sample_source_distro("fedora", DistroFamily::Fedora);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(seed_sources_logo_model(fedora, priority)),
            scheduler: Some(sched),
            icon_cache_dirs: Some(vec![base_dir.join("icons-src-logos")]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join("src-logos.toml")),
            cache_dir: Some(base_dir.join("cache-src-logos")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    win.set_default_size(1280, 800);
    present_and_settle(&win);
    flush_events(10);
    ctrl
}

/// Asserts `priority_slot` renders source logos cleanly without rank pills.
fn assert_priority_slot_logos_and_reorder(prio_root: &gtk::Widget) {
    assert_eq!(
        find_all_matching(prio_root, |w| w.has_css_class("rpmx-rank-pill")),
        [] as [gtk::Widget; 0]
    );
    let dup_pills = find_all_matching(prio_root, |w| {
        w.css_classes()
            .iter()
            .any(|c| c.as_str().starts_with("rpmx-src-"))
    });
    assert_eq!(dup_pills, [] as [gtk::Widget; 0]);
    let mut labels = Vec::new();
    collect_all_labels(prio_root, &mut labels);
    assert!(!labels.iter().any(|l| matches!(
        l.as_str(),
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10"
    )));
    let frames = find_all_matching(prio_root, |w| w.has_css_class("rpmx-icon-frame"));
    assert_eq!(frames.len(), 10);
    for frame in &frames {
        let img = assert_source_icon_frame(frame, 24, true);
        assert!(img.widget_name().starts_with("prio-logo:"));
    }
    let custom_logo = find_widget_by_name(prio_root, "prio-logo:custom-mirror")
        .and_downcast::<gtk::Image>()
        .expect("custom-mirror fallback logo");
    assert_eq!(custom_logo.storage_type(), gtk::ImageType::Paintable);
    assert_priority_reorder_keeps_logos(prio_root);
}

/// Clicks `prio-dn:0` inside `prio_root` and checks logos, tooltips, and focus after reorder.
fn assert_priority_reorder_keeps_logos(prio_root: &gtk::Widget) {
    let dn0 = find_widget_by_name(prio_root, "prio-dn:0").expect("prio-dn:0");
    let _ = dn0.grab_focus();
    dn0.downcast::<gtk::Button>()
        .expect("prio-dn:0 button")
        .emit_clicked();
    flush_events(10);
    let reordered: Vec<String> =
        find_all_matching(prio_root, |w| w.has_css_class("rpmx-icon-frame"))
            .into_iter()
            .map(|f| f.first_child().expect("logo").widget_name().to_string())
            .collect();
    assert_eq!(&reordered[..2], &["prio-logo:flatpak", "prio-logo:native"]);
    assert_eq!(
        find_widget_by_name(prio_root, "prio-dn:0")
            .and_then(|w| w.tooltip_text())
            .as_deref(),
        Some("Move Flatpak down")
    );
    assert!(
        find_widget_by_name(prio_root, "prio-dn:1").is_some_and(|w| w.is_focus()),
        "focus must track moved row to prio-dn:1"
    );
}

/// Verifies configured provider rows (filtered by `.rpmx-icon-frame`) expose expected provider a11y metadata.
fn assert_configured_provider_rows_a11y(cfg_root: &gtk::Widget) {
    let provider_rows: Vec<gtk::Widget> = find_all_matching(cfg_root, |w| {
        w.is::<adw::ActionRow>()
            && !find_all_matching(w, |c| c.has_css_class("rpmx-icon-frame")).is_empty()
    });
    assert_eq!(
        provider_rows.len(),
        10,
        "expected 10 configured provider rows in Configured Repositories"
    );
    let expected = [
        ("native", "Native"),
        ("flatpak", "Flatpak"),
        ("homebrew", "Homebrew"),
        ("copr", "COPR"),
        ("obs", "OBS"),
        ("cargo-binstall", "Cargo"),
        ("github-releases", "GitHub"),
        ("appimage", "AppImage"),
        ("tarball", "Tarball"),
        ("custom-mirror", "Source"),
    ];
    for (row, (provider, label)) in provider_rows.iter().zip(expected) {
        assert!(
            gtk::test_accessible_has_property(row, gtk::AccessibleProperty::Description),
            "Configured Repositories provider row must expose accessible provider description"
        );
        let frame = find_all_matching(row, |c| c.has_css_class("rpmx-icon-frame"))
            .into_iter()
            .next()
            .expect("provider row icon frame");
        assert_eq!(
            frame
                .first_child()
                .and_then(|w| w.tooltip_text())
                .as_deref(),
            Some(label),
            "provider row logo tooltip must match expected provider label"
        );
        assert_eq!(
            rpmx_gui::ui::pages::configured_source_a11y_description(provider),
            format!("Provider: {label}")
        );
    }
}

/// Verifies priority and configured repository logos on `ViewTab::Sources` across reorders.
fn verify_sources_tab_logos_and_reorder(base_dir: &Path) {
    let mut ctrl = launch_sources_logo_app(base_dir);
    let win = ctrl.widgets().window.clone();
    let prio_root: gtk::Widget = ctrl
        .widgets()
        .sources_widgets
        .priority_slot
        .clone()
        .upcast();
    assert_priority_slot_logos_and_reorder(&prio_root);

    let cfg_root: gtk::Widget = ctrl
        .widgets()
        .sources_widgets
        .configured_slot
        .clone()
        .upcast();
    let cfg_frames = find_all_matching(&cfg_root, |w| w.has_css_class("rpmx-icon-frame"));
    assert_eq!(cfg_frames.len(), 10);
    for frame in &cfg_frames {
        let _ = assert_source_icon_frame(frame, 24, true);
    }
    let cfg_src_pills = find_all_matching(&cfg_root, |w| {
        w.css_classes()
            .iter()
            .any(|c| c.as_str().starts_with("rpmx-src-"))
    });
    assert_eq!(cfg_src_pills, [] as [gtk::Widget; 0]);
    assert_configured_provider_rows_a11y(&cfg_root);

    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

/// Finds an [`adw::PreferencesGroup`] descendant whose title matches `title`.
fn find_preferences_group_by_title(
    root: &gtk::Widget,
    title: &str,
) -> Option<adw::PreferencesGroup> {
    find_all_matching(root, glib::object::ObjectExt::is::<adw::PreferencesGroup>)
        .into_iter()
        .find_map(|w| {
            w.downcast::<adw::PreferencesGroup>()
                .ok()
                .filter(|g| g.title() == title)
        })
}

/// Asserts `Preferences` `Enabled Sources` and `Source Priority Order` groups render source logos.
fn assert_preferences_sources_groups(prefs: &adw::PreferencesDialog) {
    let prov_grp = find_preferences_group_by_title(prefs.upcast_ref(), "Enabled Sources")
        .expect("Enabled Sources group");
    let switch_frames = find_all_matching(prov_grp.upcast_ref(), |w| {
        w.has_css_class("rpmx-icon-frame")
    });
    assert_eq!(switch_frames.len(), 9);
    for frame in &switch_frames {
        let _ = assert_source_icon_frame(frame, 24, true);
    }

    let prio_grp = find_preferences_group_by_title(prefs.upcast_ref(), "Source Priority Order")
        .expect("Source Priority Order group");
    assert_eq!(
        find_all_matching(prio_grp.upcast_ref(), |w| w.has_css_class("rpmx-rank-pill")),
        [] as [gtk::Widget; 0]
    );
    let prio_frames = find_all_matching(prio_grp.upcast_ref(), |w| {
        w.has_css_class("rpmx-icon-frame")
    });
    assert_eq!(prio_frames.len(), 10);
    for frame in &prio_frames {
        let _ = assert_source_icon_frame(frame, 24, true);
    }
    let dn0 = find_widget_by_name(prio_grp.upcast_ref(), "prio-dn:0")
        .and_downcast::<gtk::Button>()
        .expect("prefs prio-dn:0");
    dn0.emit_clicked();
    flush_events(8);
    let first_logo = find_all_matching(prio_grp.upcast_ref(), |w| {
        w.has_css_class("rpmx-icon-frame")
    })
    .into_iter()
    .next()
    .and_then(|f| f.first_child())
    .expect("first moved pref logo");
    assert_eq!(first_logo.widget_name(), "prio-logo:flatpak");
}

/// Verifies `Preferences` `Sources` rows render provider logos and keep them on reorder.
fn verify_preferences_sources_logos(base_dir: &Path) {
    let win = adw::ApplicationWindow::builder()
        .title("Prefs Logo Test")
        .default_width(1024)
        .default_height(720)
        .build();
    present_and_settle(&win);
    let mut cfg = RpmxConfig::default();
    cfg.priority.push("custom-mirror".to_owned());
    let opensuse = sample_source_distro("opensuse-tumbleweed", DistroFamily::OpenSuse);
    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg,
        Some(&opensuse),
        Some(base_dir.join("prefs-logos.toml")),
        |_| {},
    );
    prefs.set_visible_page_name("sources");
    flush_events(12);
    assert_preferences_sources_groups(&prefs);
    prefs.close();
    win.close();
    flush_events(6);
}

/// Runs the `Sources` screen and `Preferences` provider logo widget verification suite.
fn verify_sources_provider_logos(base_dir: &Path) {
    verify_bundled_source_svgs_and_distro_variants();
    verify_sources_tab_logos_and_reorder(base_dir);
    verify_preferences_sources_logos(base_dir);
}

fn seed_ignored_updates_model(
    cfg: &RpmxConfig,
    direct_cli: CliBridge,
    ignored_names: &[String],
) -> GuiModel {
    let mut model = GuiModel::new(cfg.clone(), direct_cli);
    model.set_tab(ViewTab::Updates);
    let upd_id = TaskId(91);
    model.set_active_updates_task(Some(upd_id));
    let mut upd_events: Vec<SchedulerEvent> = ignored_names
        .iter()
        .map(|name| SchedulerEvent::Item {
            task_id: upd_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: name.clone(),
                version: Some("2.0.0".to_owned()),
                source: "native".to_owned(),
                installed: true,
                summary: Some("Ignored update".to_owned()),
                verified: None,
                scope: None,
            })
            .expect("upd"),
        })
        .collect();
    upd_events.push(SchedulerEvent::Finished {
        task_id: upd_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Checked".to_owned()),
    });
    model.ingest_events(&upd_events);
    model
}

fn verify_app_model_dispatch_and_source_logos(base_dir: &Path) {
    assert!(source_logos::decode_bundled_source_texture(BundledSourceSvg::Copr).is_some());
    assert!(source_logos::decode_bundled_source_texture(BundledSourceSvg::Homebrew).is_some());
    let tex_win = adw::ApplicationWindow::builder()
        .default_width(320)
        .default_height(200)
        .build();
    let logo_img = source_logos::source_logo_image_sized("copr", None, 24);
    tex_win.set_content(Some(&logo_img));
    present_and_settle(&tex_win);
    assert!(logo_img.paintable().is_some());
    set_test_color_scheme(&tex_win, true);
    flush_events(4);
    set_test_color_scheme(&tex_win, false);
    flush_events(4);
    tex_win.close();
    flush_events(4);

    let mock_cli = base_dir.join("dispatch-mock-rpmx");
    fs::write(&mock_cli, "#!/bin/sh\nexit 0\n").expect("write mock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&mock_cli, fs::Permissions::from_mode(0o755)).expect("chmod mock");
    }
    let icon_dir = base_dir.join("dispatch-icons");
    fs::create_dir_all(&icon_dir).expect("mkdir icon");
    let direct_cli = CliBridge::Direct {
        program: mock_cli.to_string_lossy().into_owned(),
    };

    for ignored_names in [
        vec!["pkg1".to_owned()],
        vec!["pkg1".to_owned(), "pkg2".to_owned()],
    ] {
        let mut cfg = RpmxConfig::default();
        cfg.updates.ignored.clone_from(&ignored_names);
        let scheduler = Arc::new(ExecutionScheduler::new(
            Arc::new(MockUiExecutor),
            SchedulerConfig::default(),
        ));
        let model = seed_ignored_updates_model(&cfg, direct_cli.clone(), &ignored_names);

        let mut ctrl = AppModel::builder()
            .launch(AppInit {
                headless_smoke: false,
                model: Some(model),
                scheduler: Some(scheduler),
                icon_cache_dirs: Some(vec![icon_dir.clone()]),
                skip_startup_queries: true,
                config_path: Some(base_dir.join("dispatch-cfg.toml")),
                cache_dir: Some(base_dir.join("dispatch-cache")),
                ..Default::default()
            })
            .detach();
        let win = ctrl.widgets().window.clone();
        win.set_default_size(1024, 720);
        present_and_settle(&win);
        assert!(find_button_by_label(win.upcast_ref(), "Manage Ignored").is_some());

        if ignored_names.len() == 2 {
            for msg in [
                AppMsg::ViewportCollapsed(true),
                AppMsg::StatStripCompact(true),
                AppMsg::SelectTab(ViewTab::Installed),
                AppMsg::ListFilterInput("ripgrep".to_owned()),
                AppMsg::ListSortInput(PackageSortOrder::SourceThenName),
                AppMsg::FocusSearch,
                AppMsg::Search {
                    query: "ripgrep".to_owned(),
                    provides: false,
                    source: Some("homebrew".to_owned()),
                },
                AppMsg::ClearSearchIfSearched,
                AppMsg::CheckUpdates,
                AppMsg::RefreshInstalled,
                AppMsg::RefreshSources,
                AppMsg::RefreshHistory,
                AppMsg::MoveSourcePriority { index: 0, delta: 1 },
                AppMsg::ThemeAppearanceChanged,
            ] {
                ctrl.emit(msg);
                flush_events(3);
            }
        }

        let mut reset = cfg;
        reset.ui.theme = rpmx_core::config::UiTheme::System;
        ctrl.emit(AppMsg::ApplySavedConfig(Box::new(reset)));
        flush_events(4);
        set_test_color_scheme(&win, false);
        win.close();
        ctrl.detach_runtime();
        flush_events(6);
    }
}

fn find_row_img_checked(img: &gtk::Image) -> &gtk::Image {
    assert!(
        img.storage_type() != gtk::ImageType::Empty
            && (img.file().is_some() || img.paintable().is_some()),
        "F5: valid SVG cached icon must load cleanly"
    );
    img
}

fn acquire_display_test_lock() -> Option<fs::File> {
    let lock_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(env::temp_dir);
    let _ = fs::create_dir_all(&lock_dir);
    let lock_path = lock_dir.join("rpmx-gtk-widgets.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

fn main() {
    if env::args().any(|a| a == "--list") {
        if !env::args().any(|a| a == "--ignored") {
            println!("run_widget_checks: test");
        }
        return;
    }
    if env::var_os("RPMX_GTK_TEST_ISOLATED").is_none() {
        let _display_lock = acquire_display_test_lock();
        let iso_dir = env::temp_dir().join(format!("rpmx-gtk-iso-{}", std::process::id()));
        let _ = fs::remove_dir_all(&iso_dir);
        let cache_dir = iso_dir.join("cache");
        let config_dir = iso_dir.join("config");
        let gtk4_dir = config_dir.join("gtk-4.0");
        let data_dir = iso_dir.join("data");
        let state_dir = iso_dir.join("state");
        for d in [&cache_dir, &gtk4_dir, &data_dir, &state_dir] {
            let _ = fs::create_dir_all(d);
        }
        let _ = fs::write(
            gtk4_dir.join("settings.ini"),
            "[Settings]\ngtk-enable-animations=0\n",
        );
        let exe = env::current_exe().expect("current_exe for gtk_widgets isolation");
        let status = std::process::Command::new(exe)
            .args(env::args_os().skip(1))
            .env("RPMX_GTK_TEST_ISOLATED", "1")
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("XDG_DATA_HOME", &data_dir)
            .env("XDG_STATE_HOME", &state_dir)
            .status()
            .expect("spawn isolated gtk_widgets");
        let _ = fs::remove_dir_all(&iso_dir);
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        return;
    }

    if adw::init().is_err() {
        assert!(
            env::var_os("RPMX_REQUIRE_DISPLAY").is_none(),
            "RPMX_REQUIRE_DISPLAY is set, but libadwaita failed to initialize a display"
        );
        eprintln!("skipping gtk_widgets live display checks (no Wayland/X11 socket reachable)");
        return;
    }
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_enable_animations(false);
    }
    run_widget_checks();
}
