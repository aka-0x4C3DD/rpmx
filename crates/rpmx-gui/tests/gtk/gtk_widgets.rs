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
use rpmx_core::adapter::{HistoryRecord, OstreeOverridesSummary, PackageSummary, RepoSource};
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
    ConfirmationDraft, GuiModel, InstalledFilterChip, LayoutMode, PackageSortOrder, UiBanner,
    ViewTab, parse_diagnostics_ndjson_output,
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

struct RendererUnrealizeGuard(gsk::Renderer);
impl Drop for RendererUnrealizeGuard {
    fn drop(&mut self) {
        self.0.unrealize();
    }
}

fn capture_png(widget: &gtk::Widget, path: &Path, width: i32, height: i32) {
    flush_events(12);
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
    let Some(node) = snapshot.to_node() else {
        assert!(
            env::var_os("RPMX_VISUAL_STRICT").is_none(),
            "capture_png: empty snapshot node for {}",
            path.display()
        );
        return;
    };
    let requested_renderer = env::var("GSK_RENDERER").ok();
    let prefer_cairo = requested_renderer.as_deref() == Some("cairo");
    let gpu_renderer = if prefer_cairo {
        None
    } else {
        widget
            .native()
            .and_then(|n| n.surface())
            .and_then(|s| gsk::Renderer::for_surface(&s))
    };
    if let Some(ref req) = requested_renderer
        && matches!(req.as_str(), "gl" | "ngl" | "vulkan")
        && gpu_renderer.is_none()
    {
        panic!("GSK_RENDERER={req} requested, but gsk::Renderer::for_surface returned None");
    }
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
            assert!(
                env::var_os("RPMX_VISUAL_STRICT").is_none(),
                "capture_png: CairoRenderer realize failed for {}",
                path.display()
            );
            return;
        }
        cairo.upcast()
    };
    let renderer = RendererUnrealizeGuard(renderer);
    #[allow(clippy::cast_precision_loss)]
    let rect = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let tex = renderer.0.render_texture(&node, Some(&rect));
    assert!(
        tex.width() > 0 && tex.height() > 0,
        "capture_png: 0-sized render for {}",
        path.display()
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create screenshot directory");
    }
    tex.save_to_png(path)
        .unwrap_or_else(|e| panic!("save_to_png {} failed: {e}", path.display()));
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

fn find_first_typed<W: IsA<gtk::Widget>>(root: &gtk::Widget) -> Option<W> {
    if let Ok(found) = root.clone().downcast::<W>() {
        return Some(found);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_first_typed::<W>(&c) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_row_by_title<R: IsA<adw::PreferencesRow> + IsA<gtk::Widget>>(
    root: &gtk::Widget,
    title: &str,
) -> Option<R> {
    if let Ok(row) = root.clone().downcast::<R>()
        && row.upcast_ref::<adw::PreferencesRow>().title() == title
    {
        return Some(row);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_row_by_title::<R>(&c, title) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn direct_gui_model(cfg: RpmxConfig) -> GuiModel {
    GuiModel::new(
        cfg,
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
    )
}

fn launch_detached_app(
    base_dir: &Path,
    tag: &str,
    model: GuiModel,
    scheduler: Arc<ExecutionScheduler>,
    icon_dir: Option<PathBuf>,
) -> (relm4::Controller<AppModel>, adw::ApplicationWindow) {
    let initial_tab = model.tab();
    let ctrl = AppModel::builder()
        .launch(AppInit {
            headless_smoke: false,
            model: Some(model),
            scheduler: Some(scheduler),
            initial_tab: Some(initial_tab),
            icon_cache_dirs: icon_dir.map(|d| vec![d]),
            skip_startup_queries: true,
            config_path: Some(base_dir.join(format!("{tag}.toml"))),
            cache_dir: Some(base_dir.join("cache")),
            ..Default::default()
        })
        .detach();
    let win = ctrl.widgets().window.clone();
    (ctrl, win)
}

fn launch_app_with_size(
    base_dir: &Path,
    tag: &str,
    model: GuiModel,
    scheduler: Arc<ExecutionScheduler>,
    icon_dir: Option<PathBuf>,
    width: i32,
    height: i32,
) -> (relm4::Controller<AppModel>, adw::ApplicationWindow) {
    let (ctrl, win) = launch_detached_app(base_dir, tag, model, scheduler, icon_dir);
    win.set_default_size(width, height);
    present_and_settle(&win);
    if width < 720 && win.width() > 0 && win.width() < width {
        let frame_inset = width - win.width();
        win.set_default_size(width + frame_inset, height);
        flush_events(10);
    }
    (ctrl, win)
}

fn close_controller(mut ctrl: relm4::Controller<AppModel>, win: &adw::ApplicationWindow) {
    win.close();
    ctrl.detach_runtime();
    flush_events(6);
}

fn wait_for_dialog_closed(win: &adw::ApplicationWindow) {
    let _ = wait_for_condition(Duration::from_secs(3), || win.visible_dialog().is_none());
}

fn close_visible_dialog(win: &adw::ApplicationWindow) {
    if let Some(dlg) = win.visible_dialog() {
        dlg.close();
        wait_for_dialog_closed(win);
    }
}

fn maybe_capture_shot(
    shots_dir: Option<&Path>,
    win: &adw::ApplicationWindow,
    name: &str,
    width: i32,
    height: i32,
) {
    if let Some(sd) = shots_dir {
        capture_png(win.upcast_ref(), &sd.join(name), width, height);
    }
}

fn make_delayed_gate_scheduler() -> (Arc<DelayedGate>, Arc<ExecutionScheduler>) {
    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DelayedSearchExecutor(Arc::clone(&gate))),
        SchedulerConfig::default(),
    ));
    (gate, sched)
}

fn release_delayed_gate(gate: &DelayedGate) {
    let mut st = gate.pair.lock().expect("gate lock");
    st.0 = true;
    gate.cv.notify_all();
}

fn submit_mock_two_phase(
    scheduler: &ExecutionScheduler,
    label: &str,
    cmd: &str,
    target: &str,
    locks: Vec<ResourceLock>,
) -> TaskId {
    scheduler.submit(TaskRequest::two_phase(
        label.to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["--output".into(), "json".into(), cmd.into(), target.into()],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".into(),
                "json".into(),
                "--yes".into(),
                cmd.into(),
                target.into(),
            ],
            env: Vec::new(),
        },
        locks,
        false,
    ))
}

fn submit_mock_direct(
    scheduler: &ExecutionScheduler,
    label: &str,
    args: &[&str],
    locks: Vec<ResourceLock>,
) -> TaskId {
    scheduler.submit(TaskRequest::direct(
        label.to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: Vec::new(),
        },
        locks,
        false,
    ))
}

fn wait_for_task_state(scheduler: &ExecutionScheduler, tid: TaskId, state: TaskState) {
    let _ = wait_for_condition(Duration::from_secs(3), || {
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == tid && t.state == state)
    });
}

fn simple_confirm_draft(
    task_id: TaskId,
    action: &str,
    source: &str,
    pkg: &str,
    version: Option<&str>,
    summary: &str,
    cfg: &RpmxConfig,
) -> ConfirmationDraft {
    ConfirmationDraft::from_plan(
        task_id,
        ConfirmPlan {
            action: action.to_owned(),
            source: source.to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: summary.to_owned(),
            changes: vec![PlannedChange {
                action: action.to_owned(),
                name: pkg.to_owned(),
                version: version.map(str::to_owned),
                source: source.to_owned(),
            }],
        },
        None,
        cfg,
    )
}

fn make_mock_plan_ready(
    task_id: TaskId,
    action: &str,
    source: &str,
    pkg: &str,
    version: &str,
    summary: &str,
) -> SchedulerEvent {
    SchedulerEvent::PlanReady {
        task_id,
        plan: ConfirmPlan {
            action: action.to_owned(),
            source: source.to_owned(),
            requires_elevation: false,
            reboot_required: false,
            summary: summary.to_owned(),
            changes: vec![PlannedChange {
                action: action.to_owned(),
                name: pkg.to_owned(),
                version: Some(version.to_owned()),
                source: source.to_owned(),
            }],
        },
        delta: None,
    }
}

fn assert_a11y_button_contract(btn: &gtk::Button, name: &str) {
    assert!(
        !gtk::test_accessible_has_relation(btn, gtk::AccessibleRelation::LabelledBy),
        "{name} button must clear LabelledBy so contextual Label surfaces in AT-SPI"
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

fn collect_window_shortcut_triggers(win: &adw::ApplicationWindow) -> Vec<String> {
    let controllers = win.observe_controllers();
    let mut triggers = Vec::new();
    for i in 0..controllers.n_items() {
        let Some(sc) = controllers
            .item(i)
            .and_then(|o| o.downcast::<gtk::ShortcutController>().ok())
        else {
            continue;
        };
        for j in 0..sc.n_items() {
            if let Some(trig) = sc
                .item(j)
                .and_then(|o| o.downcast::<gtk::Shortcut>().ok())
                .and_then(|s| s.trigger())
            {
                triggers.push(trig.to_string());
            }
        }
    }
    triggers
}

fn test_opensuse_distro() -> DistroInfo {
    DistroInfo {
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
    }
}

struct AdwLogGuard(Option<glib::LogHandlerId>);
impl Drop for AdwLogGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            glib::log_remove_handler(Some("Adwaita"), id);
        }
    }
}

fn install_adwaita_warning_collector() -> (Arc<std::sync::Mutex<Vec<String>>>, AdwLogGuard) {
    let warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let cb = Arc::clone(&warnings);
    let id = glib::log_set_handler(
        Some("Adwaita"),
        glib::LogLevels::LEVEL_WARNING,
        false,
        false,
        move |domain, _level, msg| {
            let text = format!("{}: {msg}", domain.unwrap_or("Adwaita"));
            eprintln!("captured {text}");
            cb.lock().expect("adw_warnings").push(text);
        },
    );
    (warnings, AdwLogGuard(Some(id)))
}

fn run_widget_checks() {
    let dir = env::temp_dir().join(format!("rpmx-gtk-test-{}", std::process::id()));
    let icon_dir = dir.join("icons");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&icon_dir).expect("mkdir icon_dir");

    let shots_dir = env::var_os("RPMX_SHOTS_DIR").map(PathBuf::from);
    if env::var_os("RPMX_VISUAL_ONLY").is_some_and(|v| v == "1") {
        let tier = env::var("RPMX_VISUAL_TIER").unwrap_or_else(|_| "pr".to_owned());
        run_visual_matrix_suite(&dir, shots_dir.as_deref(), &tier);
        let _ = fs::remove_dir_all(&dir);
        return;
    }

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
    let (mut controller, win) = launch_app_with_size(
        &dir,
        "main-config",
        seed_demo_model(&icon_dir),
        Arc::clone(&scheduler),
        Some(icon_dir),
        1280,
        800,
    );
    set_test_color_scheme(&win, false);

    assert_desktop_tab_flows(&mut controller, &win, &scheduler, shots_dir.as_deref());
    assert_mobile_collapse_and_shots(
        &mut controller,
        &win,
        &dir,
        &scheduler,
        shots_dir.as_deref(),
    );
    assert_dialog_smoke_and_vivid_theme(&mut controller, &win, &scheduler, shots_dir.as_deref());

    close_controller(controller, &win);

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
    verify_dialog_and_pagination_edge_paths(&dir);
    verify_part3_package_row_alignment_and_responsive(&dir, shots_dir.as_deref());
    verify_part1_installed_lifecycle_ui(&dir, shots_dir.as_deref());
    verify_extended_matrix_behaviors(&dir);
    if shots_dir.is_some() {
        let tier = env::var("RPMX_VISUAL_TIER").unwrap_or_else(|_| "pr".to_owned());
        run_visual_matrix_suite(&dir, shots_dir.as_deref(), &tier);
    }

    let _ = fs::remove_dir_all(&dir);
}

struct TaskProgressGateExecutor {
    gate: Arc<DelayedGate>,
    cancellable: Option<bool>,
}

impl CommandExecutor for TaskProgressGateExecutor {
    fn spawn(
        &self,
        _invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        on_event(EventEnvelope::now(Event::Start {
            command: "apply".to_owned(),
            dry_run: false,
            elevated: false,
        }));
        on_event(EventEnvelope::now(Event::Progress {
            stage: "commit".to_owned(),
            message: "Applying transaction".to_owned(),
            percent: Some(42.0),
            cancellable: self.cancellable,
        }));
        let mut st = self.gate.pair.lock().expect("gate lock");
        while !st.0 && !st.1 {
            st = self.gate.cv.wait(st).expect("gate wait");
        }
        let cancelled = st.1;
        drop(st);
        on_event(EventEnvelope::now(Event::Done {
            ok: !cancelled,
            exit_code: if cancelled { 130 } else { 0 },
            staged: false,
            reboot_required: false,
            summary: Some(if cancelled { "Cancelled" } else { "Done" }.to_owned()),
        }));
        Ok(Box::new(ScriptedDummyHandle(if cancelled {
            130
        } else {
            0
        })))
    }
}

fn seed_pagination_and_edge_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig::default());
    let (inst_id, upd_id, src_id) = (TaskId(811), TaskId(812), TaskId(813));
    model.set_active_installed_task(Some(inst_id));
    let mut inst_events = Vec::new();
    push_mock_pkg_items(&mut inst_events, inst_id, 120, "paged", "1.0", true);
    inst_events.push(SchedulerEvent::Finished {
        task_id: inst_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: None,
    });
    model.ingest_events(&inst_events);

    model.set_active_updates_task(Some(upd_id));
    let mut upd_events = Vec::new();
    push_mock_pkg_items(&mut upd_events, upd_id, 2, "upd-edge", "2.0", true);
    upd_events.push(SchedulerEvent::Error {
        task_id: upd_id,
        code: "network_error".to_owned(),
        message: "Temporary mirror timeout".to_owned(),
        hint: None,
    });
    upd_events.push(SchedulerEvent::Finished {
        task_id: upd_id,
        state: TaskState::Failed,
        exit_code: 1,
        staged: false,
        reboot_required: false,
        summary: Some("Temporary mirror timeout".to_owned()),
    });
    model.ingest_events(&upd_events);

    model.set_active_sources_task(Some(src_id));
    let src_events = vec![
        SchedulerEvent::Item {
            task_id: src_id,
            kind: "source".to_owned(),
            data: serde_json::to_value(RepoSource {
                id: "repo-enabled".to_owned(),
                name: "Enabled Repo".to_owned(),
                enabled: true,
                uri: None,
                source: Some("native".to_owned()),
            })
            .expect("enabled src"),
        },
        SchedulerEvent::Item {
            task_id: src_id,
            kind: "source".to_owned(),
            data: serde_json::to_value(RepoSource {
                id: "repo-disabled".to_owned(),
                name: "Disabled Repo".to_owned(),
                enabled: false,
                uri: None,
                source: Some("native".to_owned()),
            })
            .expect("disabled src"),
        },
        SchedulerEvent::Finished {
            task_id: src_id,
            state: TaskState::Succeeded,
            exit_code: 0,
            staged: false,
            reboot_required: false,
            summary: None,
        },
    ];
    model.ingest_events(&src_events);
    model
}

fn verify_task_centre_progress_and_confirm_cancel(win: &adw::ApplicationWindow, cfg: &RpmxConfig) {
    let gate = Arc::new(DelayedGate {
        pair: std::sync::Mutex::new((false, false)),
        cv: std::sync::Condvar::new(),
    });
    let ni_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(TaskProgressGateExecutor {
            gate: Arc::clone(&gate),
            cancellable: Some(false),
        }),
        SchedulerConfig::default(),
    ));
    let _ni_id = submit_mock_direct(
        &ni_sched,
        "Non-interruptible task",
        &["install", "vim"],
        Vec::new(),
    );
    let _queued_id = submit_mock_direct(
        &ni_sched,
        "Queued cancellable task",
        &["search", "vim"],
        Vec::new(),
    );
    assert!(wait_for_condition(Duration::from_secs(3), || {
        ni_sched.snapshot().tasks.iter().any(|t| {
            t.state == TaskState::RunningNonInterruptible && t.progress_percent == Some(42.0)
        })
    }));
    dialogs::present_task_centre_dialog(win, &ni_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre dialog");
    let mut labels = Vec::new();
    collect_all_labels(tc_dlg.upcast_ref(), &mut labels);
    assert!(
        labels.iter().any(|l| l == "42%"),
        "Task Centre must show progress percent label: {labels:?}"
    );
    let cancel_btns = find_all_matching(tc_dlg.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Button>()
            .is_ok_and(|b| b.label().as_deref() == Some("Cancel"))
    });
    assert!(cancel_btns.iter().any(|b| !b.is_sensitive()));
    if let Some(enabled_cancel) = cancel_btns.into_iter().find(WidgetExt::is_sensitive)
        && let Ok(btn) = enabled_cancel.downcast::<gtk::Button>()
    {
        btn.emit_clicked();
        flush_events(12);
    }
    close_visible_dialog(win);
    release_delayed_gate(&gate);
    flush_events(6);

    let draft = simple_confirm_draft(
        TaskId(998),
        "install",
        "native",
        "htop",
        Some("3.3"),
        "Install htop",
        cfg,
    );
    let cancelled = Rc::new(Cell::new(None));
    let cancelled_cb = Rc::clone(&cancelled);
    dialogs::present_confirmation_dialog(win, &draft, &ni_sched, move |accepted| {
        cancelled_cb.set(Some(accepted));
    });
    flush_events(8);
    let conf_dlg = win.visible_dialog().expect("confirm dialog");
    find_button_by_label(conf_dlg.upcast_ref(), "Cancel")
        .expect("Cancel button")
        .emit_clicked();
    wait_for_dialog_closed(win);
    assert_eq!(cancelled.get(), Some(false));
}

fn verify_dialog_and_pagination_edge_paths(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-edge");
    let _ = fs::create_dir_all(&icon_dir);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingTwoPhaseExecutor {
            calls: Arc::clone(&calls),
            default_requires_elevation: false,
        }),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "edge-paths",
        seed_pagination_and_edge_model(),
        sched,
        Some(icon_dir),
        1280,
        800,
    );

    let content_w = ctrl.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    let upd_stat = find_button_by_label(content, "Updates").expect("Dashboard Updates stat");
    assert!(
        upd_stat
            .tooltip_text()
            .as_deref()
            .is_some_and(|t| t.contains("Last check failed"))
    );

    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(8);
    let next_btn = find_widget_by_name(content, "page-next")
        .and_downcast::<gtk::Button>()
        .expect("page-next");
    let _ = next_btn.grab_focus();
    next_btn.emit_clicked();
    flush_events(8);
    assert_eq!(ctrl.model().state().installed_page(), 1);
    let prev_btn = find_widget_by_name(content, "page-prev")
        .and_downcast::<gtk::Button>()
        .expect("page-prev");
    let _ = prev_btn.grab_focus();
    prev_btn.emit_clicked();
    flush_events(8);
    assert_eq!(ctrl.model().state().installed_page(), 0);

    ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    if let Some(ign_btn) =
        find_widget_by_name(content, "ignore-btn:1").and_downcast::<gtk::Button>()
    {
        let _ = ign_btn.grab_focus();
        ign_btn.emit_clicked();
        flush_events(6);
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    for btn_label in ["Enable", "Disable", "Remove"] {
        find_button_by_label(content, btn_label)
            .unwrap_or_else(|| panic!("Sources {btn_label} button"))
            .emit_clicked();
        flush_events(6);
        close_visible_dialog(&win);
    }

    let cfg = ctrl.model().state().config().clone();
    verify_task_centre_progress_and_confirm_cancel(&win, &cfg);

    let prefs = dialogs::present_preferences_dialog_with_path(
        &win,
        &cfg,
        None,
        Some(base_dir.join("edge-prefs.toml")),
        |_| {},
    );
    flush_events(8);
    prefs.set_visible_page_name("updates");
    flush_events(6);
    if let Some(spin) = find_first_typed::<adw::SpinRow>(prefs.upcast_ref()) {
        spin.set_value(0.0);
    }
    find_button_by_label(prefs.upcast_ref(), "Enable Timer")
        .expect("Enable Timer")
        .emit_clicked();
    flush_events(4);
    let timer_row = find_action_row_by_title(prefs.upcast_ref(), "Background Update Check Timer")
        .expect("Timer row");
    assert!(
        timer_row
            .subtitle()
            .unwrap_or_default()
            .contains("Check Interval is 0")
    );
    prefs.set_visible_page_name("advanced");
    flush_events(6);
    find_button_by_label(prefs.upcast_ref(), "Clear Cache")
        .expect("Clear Cache")
        .emit_clicked();
    flush_events(6);
    close_visible_dialog(&win);

    close_controller(ctrl, &win);
}

fn assert_desktop_tab_flows(
    controller: &mut relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &ExecutionScheduler,
    shots_dir: Option<&Path>,
) {
    assert!(controller.widgets().nav_updates_badge.is_visible());
    assert_eq!(controller.widgets().nav_updates_badge.text().as_str(), "3");
    maybe_capture_shot(shots_dir, win, "dashboard-light-1280.png", 1280, 800);

    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    find_button_by_label(content, "Installed")
        .expect("clickable Installed stat strip cell")
        .emit_clicked();
    flush_events(10);
    assert_eq!(controller.model().state().tab(), ViewTab::Installed);
    maybe_capture_shot(shots_dir, win, "installed-light-1280.png", 1280, 800);

    assert_desktop_browse_and_updates(controller, win, shots_dir);
    assert_desktop_sources_and_activity(controller, win, scheduler, shots_dir);
}

fn assert_desktop_browse_and_updates(
    controller: &mut relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    shots_dir: Option<&Path>,
) {
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(12);
    assert_eq!(controller.model().state().browse_page(), 0);
    let mut labels = Vec::new();
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    collect_all_labels(content, &mut labels);
    assert!(labels.iter().any(|l| l == "Demo & Tools <GTK>"));
    assert!(labels.iter().any(|l| l == "MIT"));
    assert!(labels.iter().any(|l| l == "Development, Utility"));
    assert!(find_button_by_label(content, "Website").is_some());
    maybe_capture_shot(shots_dir, win, "browse-light-1280.png", 1280, 800);

    find_button_by_label(content, "Next")
        .expect("Next")
        .emit_clicked();
    flush_events(8);
    assert_eq!(controller.model().state().browse_page(), 1);
    find_button_by_label(content, "Previous")
        .expect("Prev")
        .emit_clicked();
    flush_events(8);
    assert_eq!(controller.model().state().browse_page(), 0);

    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);
    assert!(find_button_by_label(content, "Update All").is_some());
    assert!(find_button_by_label(content, "Ignore").is_some());
    let mut upd_labels = Vec::new();
    collect_all_labels(content, &mut upd_labels);
    assert!(
        upd_labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("1 ignored update hidden"))
    );
    maybe_capture_shot(shots_dir, win, "updates-light-1280.png", 1280, 800);
}

fn assert_desktop_sources_and_activity(
    controller: &mut relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &ExecutionScheduler,
    shots_dir: Option<&Path>,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    assert!(find_button_by_label(content, "Remove").is_some());
    assert!(find_button_by_label(content, "Enable").is_some());
    find_button_by_label(content, "Add Source")
        .expect("Add Source")
        .emit_clicked();
    flush_events(6);
    let mut src_labels = Vec::new();
    collect_all_labels(content, &mut src_labels);
    assert!(src_labels.iter().any(|l| l.contains("Enter a repository")));
    maybe_capture_shot(shots_dir, win, "sources-light-1280.png", 1280, 800);

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(
        find_button_by_label(
            controller.widgets().content_stack.upcast_ref(),
            "Development"
        )
        .is_some()
    );
    maybe_capture_shot(shots_dir, win, "browse-empty-light-1280.png", 1280, 800);

    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    maybe_capture_shot(shots_dir, win, "activity-light-1280.png", 1280, 800);
    let mut act_labels = Vec::new();
    collect_all_labels(content, &mut act_labels);
    assert!(
        !act_labels
            .iter()
            .any(|l| l.contains("AwaitingAuthorization"))
    );
    find_button_by_label(content, "Roll Back")
        .expect("Roll Back")
        .emit_clicked();
    flush_events(12);
    assert!(
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.label.contains("Rollback"))
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::Search {
        query: "nonexistent-rpmx-pkg".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(15);
    assert!(find_status_title(
        controller.widgets().content_stack.upcast_ref(),
        "No Packages Matched"
    ));
}

fn assert_mobile_collapse_and_shots(
    controller: &mut relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    dir: &Path,
    scheduler: &Arc<ExecutionScheduler>,
    shots_dir: Option<&Path>,
) {
    set_test_color_scheme(win, true);
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(12);
    maybe_capture_shot(shots_dir, win, "dashboard-dark-1280.png", 1280, 800);

    win.set_default_size(320, 700);
    let collapsed = wait_for_condition(Duration::from_secs(3), || {
        controller.widgets().split_view.is_collapsed()
            && controller.widgets().split_view.shows_content()
            && win.width() <= 360
    });
    let mobile_fallback = (!collapsed).then(|| {
        let m_icon_dir = dir.join("icons-mobile");
        let _ = fs::create_dir_all(&m_icon_dir);
        let (mc, mw) = launch_app_with_size(
            dir,
            "mobile-config",
            seed_demo_model(&m_icon_dir),
            Arc::clone(scheduler),
            Some(m_icon_dir),
            320,
            700,
        );
        let _ = wait_for_condition(Duration::from_secs(5), || {
            mc.widgets().split_view.is_collapsed()
                && mc.widgets().split_view.shows_content()
                && mw.width() <= 360
        });
        mc
    });
    let m_ctrl = mobile_fallback.as_ref().unwrap_or(controller);
    let m_win = m_ctrl.widgets().window.clone();
    assert!(m_ctrl.widgets().split_view.is_collapsed());
    assert!(m_ctrl.widgets().split_view.shows_content());
    let (dash_min_w, _, _, _) = m_ctrl
        .widgets()
        .content_box
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(dash_min_w <= 300);
    assert!(m_win.width() <= 360);
    if shots_dir.is_some() {
        maybe_capture_shot(shots_dir, &m_win, "dashboard-dark-320.png", 360, 700);
        set_test_color_scheme(&m_win, false);
        flush_events(10);
        maybe_capture_shot(shots_dir, &m_win, "dashboard-light-320.png", 360, 700);
        m_ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
        flush_events(10);
        let (upd_min_w, _, _, _) = m_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(upd_min_w <= 320);
        maybe_capture_shot(shots_dir, &m_win, "updates-light-320.png", 360, 700);
        m_ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
        flush_events(12);
        let (search_min_w, _, _, _) = m_ctrl
            .widgets()
            .search_bar
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(search_min_w <= 320);
        assert!(m_win.width() <= 360);
        maybe_capture_shot(shots_dir, &m_win, "browse-light-320.png", 360, 700);
    }
    if let Some(mc) = mobile_fallback {
        let mw = mc.widgets().window.clone();
        close_controller(mc, &mw);
    }
}

fn assert_dialog_smoke_and_vivid_theme(
    controller: &mut relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
    shots_dir: Option<&Path>,
) {
    let cfg_snap = controller.model().state().config().clone();
    let mut draft = simple_confirm_draft(
        TaskId(99),
        "install",
        "tarball",
        "demo.tar.zst",
        Some("1.0"),
        "Install demo & tool",
        &cfg_snap,
    );
    draft.delta = Some(PlanDelta {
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
    });
    win.set_default_size(1024, 720);
    set_test_color_scheme(win, true);
    dialogs::present_confirmation_dialog(win, &draft, scheduler, |_| {});
    flush_events(12);
    maybe_capture_shot(shots_dir, win, "confirm-dark-1024.png", 1024, 720);
    close_visible_dialog(win);

    let prefs = dialogs::present_preferences_dialog(win, &cfg_snap, None, |_| {});
    flush_events(12);
    for expected in [
        "Choose Folder…",
        "Un-ignore",
        "Export Config…",
        "Import Config…",
    ] {
        assert!(find_button_by_label(prefs.upcast_ref(), expected).is_some());
    }
    assert!(find_button_by_label(prefs.upcast_ref(), "Save Configuration").is_none());
    assert!(find_switch_row_by_title(prefs.upcast_ref(), "Automatic Snapshots").is_none());
    let mut pref_labels = Vec::new();
    collect_all_labels(prefs.upcast_ref(), &mut pref_labels);
    assert!(
        pref_labels
            .iter()
            .any(|l| l.contains("Deleted app data is excluded"))
    );
    maybe_capture_shot(shots_dir, win, "prefs-dark-1024.png", 1024, 720);
    prefs.set_visible_page_name("updates");
    flush_events(10);
    maybe_capture_shot(shots_dir, win, "prefs-appearance-dark-1024.png", 1024, 720);
    prefs.close();

    let mut themed_cfg = cfg_snap.clone();
    themed_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    themed_cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Vivid;
    themed_cfg.ui.color_scheme = rpmx_core::config::UiColorScheme::Dark;
    controller.emit(AppMsg::ApplySavedConfig(Box::new(themed_cfg)));
    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(12);
    win.set_default_size(1280, 800);
    set_test_color_scheme(win, true);
    flush_events(14);
    assert!(
        adw::StyleManager::default().is_dark(),
        "catppuccin vivid dark style manager must be dark"
    );
    assert!(win.has_css_class("rpmx-vivid"));
    maybe_capture_shot(
        shots_dir,
        win,
        "dashboard-catppuccin-vivid-dark-1280.png",
        1280,
        800,
    );

    dialogs::present_task_centre_dialog(win, scheduler);
    flush_events(8);
    close_visible_dialog(win);
    dialogs::present_feedback_dialog(win, &cfg_snap);
    flush_events(8);
    close_visible_dialog(win);
    dialogs::present_shortcuts_dialog(win);
    flush_events(8);
    close_visible_dialog(win);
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
    find_first_typed(root)
}

fn find_entry_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::EntryRow> {
    find_row_by_title(root, title)
}

fn find_entry_inner_text(entry: &adw::EntryRow) -> Option<gtk::Text> {
    find_first_typed(entry.upcast_ref())
}

fn activate_entry_row(entry: &adw::EntryRow) {
    if let Some(txt) = find_entry_inner_text(entry) {
        txt.emit_activate();
    } else {
        entry.emit_by_name::<()>("entry-activated", &[]);
    }
}

fn find_first_expander_row(root: &gtk::Widget) -> Option<adw::ExpanderRow> {
    find_first_typed(root)
}

fn find_text_view(root: &gtk::Widget) -> Option<gtk::TextView> {
    find_first_typed(root)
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

    verify_f1_f10_confirmation_close_and_rollback(&win, &scheduler);
    verify_f10_tarball_sha_enter_validation(&win, &scheduler);
    verify_f6_queued_confirmation_dialogs(base_dir, &scheduler);
    verify_f9_task_centre_cancel_in_place(&win);
    win.close();
}

fn verify_f1_f10_confirmation_close_and_rollback(
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    let tid = submit_mock_two_phase(
        scheduler,
        "Remove demo",
        "remove",
        "demo",
        vec![ResourceLock::NativeSystem],
    );
    wait_for_task_state(scheduler, tid, TaskState::AwaitingConfirmation);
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
    dialogs::present_confirmation_dialog(win, &draft, scheduler, move |confirmed| {
        done_ref.set(Some(confirmed));
    });
    flush_events(10);

    let dlg = win.visible_dialog().expect("confirmation dialog visible");
    let rm_btn = find_button_by_label(dlg.upcast_ref(), "Remove").expect("Remove verb");
    assert!(rm_btn.has_css_class("destructive-action"));
    let mut dlg_labels = Vec::new();
    collect_all_labels(dlg.upcast_ref(), &mut dlg_labels);
    assert!(dlg_labels.iter().any(|l| l == "and 3 more changes"));
    let tv = find_toolbar_view(dlg.upcast_ref()).expect("ToolbarView in confirmation dialog");
    assert_eq!(tv.top_bar_style(), adw::ToolbarStyle::Raised);
    assert_eq!(tv.bottom_bar_style(), adw::ToolbarStyle::Raised);

    close_visible_dialog(win);
    let snap = scheduler.snapshot();
    assert!(snap.held_locks.is_empty());
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == tid && t.state == TaskState::Cancelled)
    );
    assert_eq!(done_flag.get(), Some(false));

    let rb_tid = submit_mock_two_phase(
        scheduler,
        "Rollback #7",
        "rollback",
        "7",
        vec![ResourceLock::NativeSystem],
    );
    wait_for_task_state(scheduler, rb_tid, TaskState::AwaitingConfirmation);
    let rb_draft = simple_confirm_draft(
        rb_tid,
        "rollback",
        "native",
        "txn-7",
        None,
        "Rollback #7",
        &RpmxConfig::default(),
    );
    dialogs::present_confirmation_dialog(win, &rb_draft, scheduler, |_| {});
    flush_events(10);
    let rb_dlg = win.visible_dialog().expect("rollback confirmation visible");
    let rollback_btn =
        find_button_by_label(rb_dlg.upcast_ref(), "Roll Back").expect("Roll Back verb");
    assert!(rollback_btn.has_css_class("destructive-action"));
    close_visible_dialog(win);
}

fn verify_f10_tarball_sha_enter_validation(
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    let sha_tid = submit_mock_two_phase(
        scheduler,
        "Install tarball",
        "install",
        "tool.tar.zst",
        vec![ResourceLock::TarballTarget("tool.tar.zst".to_owned())],
    );
    wait_for_task_state(scheduler, sha_tid, TaskState::AwaitingConfirmation);
    let mut sec_cfg = RpmxConfig::default();
    sec_cfg.security.require_sha256 = true;
    let sha_draft = simple_confirm_draft(
        sha_tid,
        "install",
        "tarball",
        "tool.tar.zst",
        Some("1.0"),
        "Install tool.tar.zst",
        &sec_cfg,
    );
    let sha_done = Rc::new(Cell::new(None));
    let sha_done_ref = Rc::clone(&sha_done);
    dialogs::present_confirmation_dialog(win, &sha_draft, scheduler, move |c| {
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
    wait_for_dialog_closed(win);
    assert_eq!(sha_done.get(), Some(true));
    assert!(win.visible_dialog().is_none());
}

fn verify_f6_queued_confirmation_dialogs(base_dir: &Path, scheduler: &Arc<ExecutionScheduler>) {
    let mut q_model = direct_gui_model(RpmxConfig::default());
    let t1 = submit_mock_two_phase(
        scheduler,
        "Update git",
        "update",
        "git",
        vec![ResourceLock::NativeSystem],
    );
    let t2 = submit_mock_two_phase(
        scheduler,
        "Update krita",
        "update",
        "krita",
        vec![ResourceLock::AppImageTarget("krita".to_owned())],
    );
    wait_for_task_state(scheduler, t1, TaskState::AwaitingConfirmation);
    wait_for_task_state(scheduler, t2, TaskState::AwaitingConfirmation);
    q_model.ingest_events(&[
        make_mock_plan_ready(t1, "update", "native", "git", "2.49", "Update git"),
        make_mock_plan_ready(t2, "update", "appimage", "krita", "5.2", "Update krita"),
    ]);
    let (app_ctrl, app_win) = launch_detached_app(
        base_dir,
        "f6-queue-config",
        q_model,
        Arc::clone(scheduler),
        None,
    );
    present_and_settle(&app_win);
    app_ctrl.emit(AppMsg::RefreshAfterConfirm);
    flush_events(10);
    close_visible_dialog(&app_win);
    assert!(wait_for_condition(Duration::from_secs(3), || {
        app_win.visible_dialog().is_some()
    }));
    close_visible_dialog(&app_win);
    close_controller(app_ctrl, &app_win);
}

fn verify_f9_task_centre_cancel_in_place(win: &adw::ApplicationWindow) {
    let (_gate, delayed_sched) = make_delayed_gate_scheduler();
    let _slow_tid = submit_mock_direct(
        &delayed_sched,
        "Slow search",
        &["--output", "json", "search", "rg"],
        Vec::new(),
    );
    flush_events(8);
    dialogs::present_task_centre_dialog(win, &delayed_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre visible");
    find_button_by_label(tc_dlg.upcast_ref(), "Cancel")
        .expect("Task Centre Cancel button")
        .emit_clicked();
    flush_events(14);
    assert!(win.visible_dialog().is_some());
    let mut tc_labels = Vec::new();
    collect_all_labels(tc_dlg.upcast_ref(), &mut tc_labels);
    assert!(tc_labels.iter().any(|l| l.contains("Cancelled")));
    close_visible_dialog(win);
}

fn verify_f2_per_view_errors_and_dismissible_banner(base_dir: &Path) {
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(FailingQueryExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = direct_gui_model(RpmxConfig::default());
    model.set_tab(ViewTab::Updates);
    let (controller, win) = launch_app_with_size(
        base_dir,
        "f2-errors-config",
        model,
        scheduler,
        None,
        1024,
        720,
    );

    controller.emit(AppMsg::CheckUpdates);
    flush_events(15);
    let stack_w = controller.widgets().content_stack.clone();
    let stack = stack_w.upcast_ref();
    assert!(!find_status_title(stack, "System Is Up to Date"));
    assert!(find_status_title(stack, "Could Not Check for Updates"));
    assert!(find_button_by_label(stack, "Try Again").is_some());
    assert!(controller.widgets().banner.is_revealed());
    assert_eq!(
        controller.widgets().banner.button_label().as_deref(),
        Some("Dismiss")
    );
    controller.emit(AppMsg::BannerAction);
    flush_events(6);
    assert!(!controller.widgets().banner.is_revealed());

    for (tab, msg, title) in [
        (
            ViewTab::Installed,
            AppMsg::RefreshInstalled,
            "Could Not Load Installed Packages",
        ),
        (
            ViewTab::Browse,
            AppMsg::Search {
                query: "ripgrep".to_owned(),
                provides: false,
                source: None,
            },
            "Search Failed",
        ),
        (
            ViewTab::Sources,
            AppMsg::RefreshSources,
            "Could Not Load Sources",
        ),
        (
            ViewTab::Activity,
            AppMsg::RefreshHistory,
            "Could Not Load Activity History",
        ),
    ] {
        controller.emit(AppMsg::SelectTab(tab));
        controller.emit(msg);
        flush_events(15);
        assert!(find_status_title(stack, title));
        assert!(find_button_by_label(stack, "Try Again").is_some());
    }
    close_controller(controller, &win);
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

fn assert_sources_entry_focus_stays(
    controller: &relm4::Controller<AppModel>,
    widget_name: &str,
    sample_text: &str,
    delta: isize,
    priority_idx: usize,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    let entry = find_widget_by_name(content, widget_name)
        .and_then(|w| w.downcast::<adw::EntryRow>().ok())
        .expect("Sources EntryRow");
    let text = find_entry_inner_text(&entry).expect("EntryRow inner GtkText");
    text.grab_focus();
    entry.set_text(sample_text);
    flush_events(6);
    assert!(text.is_focus());

    controller.emit(AppMsg::RefreshSources);
    flush_events(12);
    assert!(text.is_focus());

    controller.emit(AppMsg::MoveSourcePriority {
        index: priority_idx,
        delta,
    });
    flush_events(10);
    assert!(text.is_focus());
}

fn verify_f3_sources_entry_focus_preserved_across_rebuild(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-sources-focus");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut model = seed_demo_model(&icon_dir);
    model.set_tab(ViewTab::Sources);
    let (controller, win) = launch_app_with_size(
        base_dir,
        "sources-focus-config",
        model,
        scheduler,
        Some(icon_dir),
        1024,
        720,
    );

    assert_sources_entry_focus_stays(&controller, "sources-name-entry", "atim/lazygit", 1, 0);
    assert_sources_entry_focus_stays(
        &controller,
        "sources-uri-entry",
        "https://example.com",
        -1,
        1,
    );

    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    for (btn_name, expected_next) in [("prio-dn:0", "prio-dn:1"), ("prio-up:1", "prio-dn:0")] {
        let btn = find_widget_by_name(content, btn_name).expect(btn_name);
        btn.grab_focus();
        flush_events(4);
        btn.downcast::<gtk::Button>().expect("btn").emit_clicked();
        flush_events(10);
        let moved = gtk::prelude::RootExt::focus(&win)
            .map(|w| w.widget_name().to_string())
            .unwrap_or_default();
        assert_eq!(moved, expected_next);
    }

    close_controller(controller, &win);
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

fn verify_f3_f5_f7_f8_f9_f10_shell_flows(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-shell");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));

    verify_shell_offline_and_fresh_dashboard(base_dir, &scheduler);
    let (controller, win) = launch_seeded_shell_with_45_history(base_dir, &icon_dir, &scheduler);
    verify_shell_browse_updates_and_loading(base_dir, &controller, &win, &scheduler);
    verify_shell_sources_activity_and_timer(&controller, &scheduler);
    verify_shell_mobile_sidebar_persistence(base_dir, controller, &win, &scheduler);
}

fn verify_shell_offline_and_fresh_dashboard(base_dir: &Path, scheduler: &Arc<ExecutionScheduler>) {
    let fresh_model = GuiModel::new_with_startup(
        RpmxConfig::default(),
        CliBridge::Direct {
            program: "rpmx".to_owned(),
        },
        None,
        true,
    );
    let (fresh_ctrl, fresh_win) = launch_app_with_size(
        base_dir,
        "fresh-offline-config",
        fresh_model,
        Arc::clone(scheduler),
        None,
        1024,
        720,
    );
    let mut fresh_labels = Vec::new();
    collect_all_labels(
        fresh_ctrl.widgets().content_box.upcast_ref(),
        &mut fresh_labels,
    );
    assert!(!fresh_labels.iter().any(|l| l == "Up to Date"));
    assert!(fresh_labels.iter().any(|l| l == "—"));
    assert_eq!(
        fresh_ctrl.widgets().banner.button_label().as_deref(),
        Some("Go Online")
    );
    fresh_ctrl.emit(AppMsg::BannerAction);
    flush_events(6);
    assert!(!fresh_ctrl.widgets().banner.is_revealed());
    close_controller(fresh_ctrl, &fresh_win);
}

fn launch_seeded_shell_with_45_history(
    base_dir: &Path,
    icon_dir: &Path,
    scheduler: &Arc<ExecutionScheduler>,
) -> (relm4::Controller<AppModel>, adw::ApplicationWindow) {
    let mut model = seed_demo_model(icon_dir);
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
    launch_app_with_size(
        base_dir,
        "shell-flows-config",
        model,
        Arc::clone(scheduler),
        Some(icon_dir.to_path_buf()),
        1024,
        720,
    )
}

fn verify_shell_browse_updates_and_loading(
    base_dir: &Path,
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &ExecutionScheduler,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(8);
    assert!(find_button_by_label(content, "Refresh").is_some());

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(8);
    assert!(find_button_by_label(content, "Clear").is_some());
    controller.widgets().search_entry.set_text("pkg");
    flush_events(4);
    controller.widgets().search_entry.set_text("");
    flush_events(8);
    assert!(!controller.model().state().browse_has_searched());

    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(8);
    let exp = find_first_expander_row(content).expect("ExpanderRow on Updates");
    exp.set_expanded(true);
    flush_events(4);
    let _ = submit_mock_direct(
        scheduler,
        "Background detect",
        &["--output", "json", "detect"],
        Vec::new(),
    );
    flush_events(12);
    assert!(
        find_first_expander_row(content)
            .expect("ExpanderRow")
            .is_expanded()
    );

    let ign0 = find_widget_by_name(content, "ignore-btn:0").expect("ignore-btn:0");
    ign0.grab_focus();
    flush_events(4);
    ign0.downcast::<gtk::Button>().expect("btn").emit_clicked();
    flush_events(10);
    let focused_ign = gtk::prelude::RootExt::focus(win)
        .map(|w| w.widget_name().to_string())
        .unwrap_or_default();
    assert_eq!(focused_ign, "ignore-btn:0");

    let (gate, slow_upd_sched) = make_delayed_gate_scheduler();
    let mut loading_model = direct_gui_model(RpmxConfig::default());
    loading_model.set_tab(ViewTab::Dashboard);
    let (loading_ctrl, loading_win) = launch_detached_app(
        base_dir,
        "loading-dash-config",
        loading_model,
        slow_upd_sched,
        None,
    );
    present_and_settle(&loading_win);
    loading_ctrl.emit(AppMsg::CheckUpdates);
    flush_events(6);
    let chk_btn = find_button_by_label(
        loading_ctrl.widgets().content_box.upcast_ref(),
        "Check Updates",
    )
    .expect("Check Updates btn");
    assert!(!chk_btn.is_sensitive());
    release_delayed_gate(&gate);
    flush_events(10);
    close_controller(loading_ctrl, &loading_win);
}

fn verify_shell_sources_activity_and_timer(
    controller: &relm4::Controller<AppModel>,
    scheduler: &ExecutionScheduler,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    let src_name = find_widget_by_name(content, "sources-name-entry")
        .and_then(|w| w.downcast::<adw::EntryRow>().ok())
        .expect("Sources name_entry");
    src_name.set_text("atim/lazygit");
    let _ = submit_mock_direct(
        scheduler,
        "Background detect sources",
        &["--output", "json", "detect"],
        Vec::new(),
    );
    flush_events(12);
    assert_eq!(src_name.text().as_str(), "atim/lazygit");
    assert!(find_widget_by_name(content, "prio-dn:0").is_some());
    activate_entry_row(&src_name);
    flush_events(12);
    assert!(
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.label.contains("Add source"))
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    let diag_btn =
        find_button_by_label(content, "Diagnostics & Feedback").expect("Diagnostics & Feedback");
    let diag_lbl = diag_btn.child().and_downcast::<gtk::Label>().expect("lbl");
    assert!(!diag_lbl.wraps() && diag_lbl.layout().line_count() == 1);
    let mut act_trunc_labels = Vec::new();
    collect_all_labels(content, &mut act_trunc_labels);
    assert!(
        act_trunc_labels
            .iter()
            .any(|l| l.contains("Showing most recent 40 of 45"))
    );
    let act_tv = find_text_view(content).expect("Activity TextView");
    let buf = act_tv.buffer();
    assert_ne!(
        buf.text(&buf.start_iter(), &buf.end_iter(), false).trim(),
        ""
    );

    let zero_interval = adw::SpinRow::with_range(0.0, 1440.0, 15.0);
    zero_interval.set_value(0.0);
    let timer_row = dialogs::build_timer_row(&zero_interval);
    flush_events(8);
    let enable_btn = find_button_by_label(timer_row.upcast_ref(), "Enable Timer").expect("btn");
    enable_btn.set_sensitive(true);
    enable_btn.emit_clicked();
    flush_events(4);
    assert!(
        timer_row
            .subtitle()
            .unwrap_or_default()
            .contains("Check Interval is 0")
    );
}

fn verify_shell_mobile_sidebar_persistence(
    base_dir: &Path,
    controller: relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    win.set_default_size(360, 700);
    let collapsed = wait_for_condition(Duration::from_secs(2), || {
        controller.widgets().split_view.is_collapsed()
    });
    let (active_ctrl, active_win) = if collapsed {
        (controller, win.clone())
    } else {
        close_controller(controller, win);
        let f5_icons = base_dir.join("icons-f5");
        let (c, w) = launch_app_with_size(
            base_dir,
            "m1-f5-config",
            seed_demo_model(&f5_icons),
            Arc::clone(scheduler),
            Some(f5_icons),
            360,
            700,
        );
        assert!(wait_for_condition(Duration::from_secs(5), || {
            c.widgets().split_view.is_collapsed()
        }));
        (c, w)
    };
    active_ctrl.widgets().split_view.set_show_content(false);
    flush_events(6);
    assert!(!active_ctrl.widgets().split_view.shows_content());
    let _ = submit_mock_direct(
        scheduler,
        "Background check mobile",
        &["--output", "json", "detect"],
        Vec::new(),
    );
    flush_events(12);
    assert!(!active_ctrl.widgets().split_view.shows_content());
    active_ctrl
        .widgets()
        .nav_list
        .selected_row()
        .expect("row")
        .emit_activate();
    flush_events(8);
    assert!(active_ctrl.widgets().split_view.shows_content());
    close_controller(active_ctrl, &active_win);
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
        &dialogs::TimerUiWidgets {
            row: &row,
            install_btn: &install_btn,
            disable_btn: &disable_btn,
            remove_btn: &remove_btn,
        },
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
        &dialogs::TimerUiWidgets {
            row: &row,
            install_btn: &install_btn,
            disable_btn: &disable_btn,
            remove_btn: &remove_btn,
        },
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
    find_row_by_title(root, title)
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
    find_first_typed(root)
}

fn find_first_scrolled_window(root: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
    find_first_typed(root)
}

fn find_first_grid(root: &gtk::Widget) -> Option<gtk::Grid> {
    find_first_typed(root)
}

fn verify_m2_polish_regressions(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (controller, win) = launch_app_with_size(
        base_dir,
        "m2-config",
        seed_demo_model(&icon_dir),
        Arc::clone(&scheduler),
        Some(icon_dir),
        1024,
        720,
    );

    verify_m2_dashboard_and_installed(&controller, &win);
    verify_m2_sources_and_browse(&controller, &win);
    verify_m2_updates_and_compact_strip(base_dir, &controller, &win, &scheduler);
    verify_m2_prefs_dialogs_and_shortcuts(base_dir, &controller, &win);

    close_controller(controller, &win);
}

fn verify_m2_dashboard_and_installed(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    assert!(!has_flowbox_descendant(win.upcast_ref()));
    assert!(has_clamp_ancestor(content, 860));
    let mirror_row = find_action_row_by_title(content, "Mirror Policy & Resolution Order")
        .expect("Mirror Policy row");
    assert!(mirror_row.activatable_widget().is_some());
    let mirror_lb = find_ancestor_listbox(mirror_row.upcast_ref()).expect("Mirror Policy ListBox");
    let dash_src_pill =
        find_all_matching(mirror_lb.upcast_ref(), |w| w.has_css_class("rpmx-pill-tag"))
            .into_iter()
            .next()
            .expect("Dashboard pill");
    assert!(dash_src_pill.is_visible());
    let install_local_btn =
        find_button_by_label(content, "Install Local File…").expect("Install Local btn");
    let mirror_lb_x = mirror_lb
        .compute_bounds(&controller.widgets().content_box)
        .expect("b1")
        .x();
    let install_local_x = install_local_btn
        .compute_bounds(&controller.widgets().content_box)
        .expect("b2")
        .x();
    assert!((install_local_x - mirror_lb_x).abs() <= 1.0);
    let pill_btn = controller
        .widgets()
        .pill_label
        .parent()
        .and_then(|p| p.parent())
        .expect("pill_btn");
    assert_eq!(pill_btn.margin_start(), 12);

    controller.emit(AppMsg::ViewportCollapsed(false));
    flush_events(10);
    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(10);
    assert!(
        controller
            .widgets()
            .list_filter_bar
            .upcast_ref::<gtk::Widget>()
            .is::<gtk::SearchBar>()
    );
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(controller.model().state().tab(), ViewTab::Installed);

    let bash_row = find_widget_by_name(content, "pkg-row::native::bash").expect("bash row");
    let protected_btn =
        find_button_by_label(bash_row.upcast_ref(), "Protected").expect("Protected button on bash");
    assert!(!protected_btn.is_sensitive());
    let bash_sub =
        find_widget_by_name(bash_row.upcast_ref(), "pkg-row-subtext").expect("bash subtext");
    assert!(bash_sub.has_css_class("rpmx-row-subtext"));
    assert!(
        bash_sub.compute_bounds(&bash_row).expect("b").x()
            < protected_btn.compute_bounds(&bash_row).expect("b").x()
    );

    let curl_row = find_widget_by_name(content, "pkg-row::native::curl").expect("curl row");
    let rm_btn =
        find_button_by_label(curl_row.upcast_ref(), "Remove").expect("Remove button on curl");
    assert!(!rm_btn.has_css_class("destructive-action"));
    let curl_sub =
        find_widget_by_name(curl_row.upcast_ref(), "pkg-row-subtext").expect("curl subtext");
    assert!(curl_sub.has_css_class("rpmx-row-subtext"));
    assert!(
        curl_sub.compute_bounds(&curl_row).expect("b").x()
            < rm_btn.compute_bounds(&curl_row).expect("b").x()
    );
}

fn verify_m2_sources_and_browse(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    for idx in 0..7 {
        let dn = find_widget_by_name(content, &format!("prio-dn:{idx}")).expect("prio-dn");
        assert!(dn.tooltip_text().expect("tip").starts_with("Move "));
    }
    let up1 = find_widget_by_name(content, "prio-up:1").expect("prio-up:1");
    assert!(
        up1.tooltip_text()
            .is_some_and(|t| t.starts_with("Move ") && t.ends_with(" up"))
    );
    let icon_frames = find_all_matching(content, |w| w.has_css_class("rpmx-icon-frame"));
    assert_ne!(icon_frames, [] as [gtk::Widget; 0]);
    for frame in icon_frames {
        assert_eq!(
            frame.first_child().expect("icon").accessible_role(),
            gtk::AccessibleRole::Presentation
        );
    }

    let src_combo = find_first_typed::<adw::ComboRow>(content).expect("Source Provider ComboRow");
    src_combo.set_selected(2);
    flush_events(4);
    let src_name_row = find_widget_by_name(content, "sources-name-entry")
        .and_then(|w| w.downcast::<adw::EntryRow>().ok())
        .expect("sources-name-entry");
    assert_eq!(src_name_row.title(), "Flatpak Remote Name");
    find_button_by_label(content, "Add Source")
        .expect("Add Source")
        .emit_clicked();
    flush_events(4);
    assert!(src_name_row.has_css_class("error"));
    src_name_row.set_text("flathub");
    flush_events(4);
    assert!(!src_name_row.has_css_class("error"));

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(!has_flowbox_descendant(win.upcast_ref()));
    let stack_w = controller.widgets().content_stack.clone();
    let stack = stack_w.upcast_ref();
    let sp = find_first_status_page(stack).expect("Day-1 Browse StatusPage");
    assert!(!has_scrolled_ancestor(sp.upcast_ref()));
    let dev_chip = find_button_by_label(stack, "Development").expect("Dev chip");
    let cat_icon = find_first_typed::<gtk::Image>(dev_chip.upcast_ref()).expect("cat icon");
    assert_eq!(
        cat_icon.accessible_role(),
        gtk::AccessibleRole::Presentation
    );
}

fn verify_m2_updates_and_compact_strip(
    base_dir: &Path,
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Updates));
    flush_events(10);
    assert!(
        controller.widgets().list_filter_bar.is_visible()
            && controller.widgets().list_filter_bar.is_search_mode()
    );
    let upd_exp = find_first_expander_row(content).expect("Updates ExpanderRow");
    let upd_sub = find_widget_by_name(upd_exp.upcast_ref(), "pkg-row-subtext")
        .expect("Updates pkg-row-subtext");
    assert!(upd_sub.has_css_class("rpmx-row-subtext"));
    let ign_btn = find_button_by_label(upd_exp.upcast_ref(), "Ignore").expect("Ignore");
    assert!(
        upd_sub.compute_bounds(&upd_exp).expect("b1").x()
            < ign_btn.compute_bounds(&upd_exp).expect("b2").x()
    );
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(controller.model().state().tab(), ViewTab::Updates);
    let lf_text = find_first_typed::<gtk::Text>(controller.widgets().list_filter_bar.upcast_ref())
        .expect("list_filter_entry");
    assert!(lf_text.is_focus());

    controller.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(8);
    controller.emit(AppMsg::FocusSearch);
    flush_events(8);
    assert_eq!(controller.model().state().tab(), ViewTab::Browse);
    let se_text = find_first_typed::<gtk::Text>(controller.widgets().search_bar.upcast_ref())
        .expect("search_entry");
    assert!(se_text.is_focus());

    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    assert!(!has_flowbox_descendant(win.upcast_ref()));

    let f16_icon_dir = base_dir.join("icons-m2-f16");
    let _ = fs::create_dir_all(&f16_icon_dir);
    let (f16_ctrl, f16_win) = launch_app_with_size(
        base_dir,
        "m2-f16-config",
        seed_demo_model(&f16_icon_dir),
        Arc::clone(scheduler),
        Some(f16_icon_dir),
        320,
        700,
    );
    assert!(wait_for_condition(Duration::from_secs(5), || {
        f16_ctrl.widgets().split_view.is_collapsed()
            && f16_ctrl.model().state().is_stat_strip_compact()
            && f16_ctrl.model().state().layout() == rpmx_gui::model::LayoutMode::Compact
    }));
    let grid = find_first_grid(f16_ctrl.widgets().content_box.upcast_ref()).expect("stat grid");
    assert!(grid.child_at(1, 1).is_some());
    assert!(f16_ctrl.widgets().pill_progress.width_request() < 110);
    f16_ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let (src_min_w, _, _, _) = f16_ctrl
        .widgets()
        .content_box
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(src_min_w <= 320);
    close_controller(f16_ctrl, &f16_win);
}

fn verify_m2_prefs_dialogs_and_shortcuts(
    base_dir: &Path,
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    win.set_default_size(1024, 720);
    flush_events(10);
    let mut cfg_snap = controller.model().state().config().clone();
    cfg_snap.ui.theme = rpmx_core::config::UiTheme::Distro;
    cfg_snap.ui.accent_color = None;
    cfg_snap.appimage.dir = None;
    let opensuse = test_opensuse_distro();
    let prefs = dialogs::present_preferences_dialog(win, &cfg_snap, Some(&opensuse), |_| {});
    flush_events(12);
    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let default_btns = find_all_matching(prefs.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Button>()
            .is_ok_and(|b| b.label().as_deref() == Some("Default"))
    });
    assert_eq!(default_btns.len(), 2);
    assert!(default_btns.iter().all(|b| !b.is_sensitive()));
    let accent_swatch =
        find_first_typed::<gtk::ColorDialogButton>(prefs.upcast_ref()).expect("ColorDialogButton");
    let rgba = accent_swatch.rgba();
    assert!(rgba.green() > rgba.blue());
    assert!(
        find_widget_by_name(prefs.upcast_ref(), "prio-dn:0")
            .expect("prio-dn:0")
            .tooltip_text()
            .is_some()
    );
    let ign_entry =
        find_entry_row_by_title(prefs.upcast_ref(), "Add Package Name to Ignore").expect("ign");
    find_button_by_label(ign_entry.upcast_ref(), "Add")
        .expect("Add")
        .emit_clicked();
    flush_events(4);
    assert!(ign_entry.has_css_class("error"));
    ign_entry.set_text("vim");
    flush_events(4);
    assert!(!ign_entry.has_css_class("error"));
    prefs.close();
    flush_events(6);

    dialogs::present_feedback_dialog(win, &cfg_snap);
    flush_events(8);
    let fb_dlg = win.visible_dialog().expect("Feedback dialog");
    assert!(find_first_scrolled_window(fb_dlg.upcast_ref()).is_some());
    assert_eq!(
        find_toolbar_view(fb_dlg.upcast_ref())
            .expect("tv")
            .bottom_bar_style(),
        adw::ToolbarStyle::Raised
    );
    close_visible_dialog(win);

    dialogs::present_shortcuts_dialog(win);
    flush_events(8);
    let sc_dlg = win.visible_dialog().expect("Shortcuts");
    let mut sc_labels = Vec::new();
    collect_all_labels(sc_dlg.upcast_ref(), &mut sc_labels);
    assert!(sc_labels.iter().any(|l| l.contains("Alt+1")));
    close_visible_dialog(win);

    let empty_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    dialogs::present_task_centre_dialog(win, &empty_sched);
    flush_events(6);
    let tc_empty_dlg = win.visible_dialog().expect("empty Task Centre");
    let tc_sp = find_first_status_page(tc_empty_dlg.upcast_ref()).expect("StatusPage");
    assert!(!has_scrolled_ancestor(tc_sp.upcast_ref()));
    close_visible_dialog(win);

    let triggers = collect_window_shortcut_triggers(win);
    for expected in ["<Alt>1", "<Alt>6", "<Shift><Control>slash"] {
        assert!(
            triggers.iter().any(|t| t == expected),
            "missing {expected} in {triggers:?}"
        );
    }

    let mut empty_model = direct_gui_model(RpmxConfig::default());
    empty_model.set_tab(ViewTab::Installed);
    let (empty_ctrl, empty_win) = launch_detached_app(
        base_dir,
        "empty-installed-config",
        empty_model,
        empty_sched,
        None,
    );
    present_and_settle(&empty_win);
    assert!(!empty_ctrl.widgets().list_filter_bar.is_visible());
    let inst_sp =
        find_first_status_page(empty_ctrl.widgets().content_stack.upcast_ref()).expect("sp");
    assert!(!has_scrolled_ancestor(inst_sp.upcast_ref()));
    close_controller(empty_ctrl, &empty_win);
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
    find_row_by_title(root, title)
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

fn verify_m2_r2_regressions(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m2-r2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (controller, win) = launch_app_with_size(
        base_dir,
        "m2-r2-config",
        seed_demo_model(&icon_dir),
        Arc::clone(&scheduler),
        Some(icon_dir.clone()),
        1024,
        720,
    );

    verify_m2_r2_tab_focus_chains(base_dir, &controller, &win);
    close_controller(controller, &win);

    verify_m2_r2_mobile_pill_and_loading_filter(base_dir, &icon_dir);
    verify_m2_r2_prefs_scheme_and_task_centre(base_dir, &icon_dir);
}

fn verify_m2_r2_tab_focus_chains(
    base_dir: &Path,
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    let stack_w = controller.widgets().content_stack.clone();
    let stack = stack_w.upcast_ref();

    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    assert!(
        !find_text_view(content)
            .expect("Activity TextView")
            .accepts_tab()
    );
    let rb_btn = find_button_by_label(content, "Roll Back").expect("Roll Back");
    assert!(
        walk_focus_forward(win, stack, 48)
            .iter()
            .any(|w| w == rb_btn.upcast_ref::<gtk::Widget>())
    );
    let hist_lb = find_ancestor_listbox(rb_btn.upcast_ref()).expect("History ListBox");
    assert!(
        walk_focus_forward(win, hist_lb.upcast_ref(), 32)
            .iter()
            .any(|w| w == rb_btn.upcast_ref::<gtk::Widget>())
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let enable_copr_btn = find_button_by_label(content, "Enable").expect("Enable btn");
    let cfg_lb = find_ancestor_listbox(enable_copr_btn.upcast_ref()).expect("Config ListBox");
    assert!(
        walk_focus_forward(win, cfg_lb.upcast_ref(), 32)
            .iter()
            .any(|w| w == enable_copr_btn.upcast_ref::<gtk::Widget>())
    );

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(10);
    let demo_exp = find_widget_by_name(content, "pkg-row::native::pkg-000")
        .and_then(|w| w.downcast::<adw::ExpanderRow>().ok())
        .expect("Demo ExpanderRow");
    demo_exp.set_expanded(true);
    let website_btn = find_button_by_label(demo_exp.upcast_ref(), "Website").expect("Website");
    let _ = wait_for_condition(Duration::from_secs(2), || {
        website_btn.is_mapped() && website_btn.height() > 0 && win.is_active()
    });
    assert!(win.is_active());
    assert!(
        walk_focus_forward(win, stack, 48)
            .iter()
            .any(|w| w == website_btn.upcast_ref::<gtk::Widget>())
    );

    let mut cfg_prefs = controller.model().state().config().clone();
    cfg_prefs.ui.accent_color = Some("#123456".to_owned());
    let opensuse = test_opensuse_distro();
    let prefs = dialogs::present_preferences_dialog_with_path(
        win,
        &cfg_prefs,
        Some(&opensuse),
        Some(base_dir.join("prefs-r2-ign.toml")),
        |_| {},
    );
    flush_events(10);
    prefs.set_visible_page_name("updates");
    flush_events(6);
    let ign_entry =
        find_entry_row_by_title(prefs.upcast_ref(), "Add Package Name to Ignore").expect("ign");
    find_button_by_label(ign_entry.upcast_ref(), "Add")
        .expect("Add")
        .emit_clicked();
    flush_events(4);
    let unignore_btn = find_button_by_label(prefs.upcast_ref(), "Un-ignore").expect("Un-ignore");
    let ign_lb = find_ancestor_listbox(unignore_btn.upcast_ref()).expect("Ignored ListBox");
    assert!(
        walk_focus_forward(win, ign_lb.upcast_ref(), 16)
            .iter()
            .any(|w| w == unignore_btn.upcast_ref::<gtk::Widget>())
    );
    prefs.close();
    flush_events(6);
}

fn verify_m2_r2_mobile_pill_and_loading_filter(base_dir: &Path, icon_dir: &Path) {
    let upg_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(TwoPhaseUpgradeMockExecutor),
        SchedulerConfig::default(),
    ));
    let (upg_ctrl, upg_win) = launch_app_with_size(
        base_dir,
        "m2-r2-upg",
        seed_demo_model(icon_dir),
        upg_sched,
        None,
        360,
        700,
    );
    flush_events(16);
    assert!(upg_ctrl.widgets().split_view.is_collapsed());
    upg_ctrl.emit(AppMsg::SystemUpgrade);
    assert!(wait_for_condition(Duration::from_secs(3), || {
        upg_ctrl.widgets().pill_revealer.reveals_child()
    }));
    let (pp_min_w, _, _, _) = upg_ctrl
        .widgets()
        .pill_progress
        .measure(gtk::Orientation::Horizontal, -1);
    assert!(pp_min_w <= 72);
    assert!(!upg_ctrl.widgets().pill_label.layout().is_ellipsized());
    close_visible_dialog(&upg_win);
    close_controller(upg_ctrl, &upg_win);

    let (gate, delayed_sched) = make_delayed_gate_scheduler();
    let mut upd_empty_model = direct_gui_model(RpmxConfig::default());
    upd_empty_model.set_tab(ViewTab::Updates);
    let (filter_ctrl, filter_win) = launch_detached_app(
        base_dir,
        "m2-r2-filter",
        upd_empty_model,
        delayed_sched,
        None,
    );
    present_and_settle(&filter_win);
    flush_events(8);
    filter_ctrl.emit(AppMsg::UpdatesFilter("ripgrep".to_owned()));
    flush_events(6);
    assert!(filter_ctrl.widgets().list_filter_bar.is_visible());
    filter_ctrl.emit(AppMsg::CheckUpdates);
    flush_events(6);
    assert!(filter_ctrl.model().state().is_updates_loading());
    assert!(!filter_ctrl.widgets().list_filter_bar.is_visible());
    release_delayed_gate(&gate);
    flush_events(8);
    close_controller(filter_ctrl, &filter_win);
}

fn verify_m2_r2_prefs_scheme_and_task_centre(base_dir: &Path, icon_dir: &Path) {
    let mut re_model = seed_demo_model(icon_dir);
    let mut re_cfg = re_model.config().clone();
    re_cfg.ui.accent_color = Some("#123456".to_owned());
    re_model.apply_config(re_cfg);
    re_model.ingest_events(&[SchedulerEvent::Item {
        task_id: TaskId(10),
        kind: "distro".to_owned(),
        data: serde_json::to_value(test_opensuse_distro()).expect("opensuse"),
    }]);
    let re_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (re_ctrl, re_win) =
        launch_app_with_size(base_dir, "m2-r2-prefs", re_model, re_sched, None, 1024, 720);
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
    let cs_combo = find_combo_row_by_title(app_prefs.upcast_ref(), "Color Scheme").expect("cs");
    let theme_combo = find_combo_row_by_title(app_prefs.upcast_ref(), "Theme").expect("theme");
    let accent_swatch =
        find_first_typed::<gtk::ColorDialogButton>(app_prefs.upcast_ref()).expect("swatch");
    let accent_reset_btn = find_all_matching(app_prefs.upcast_ref(), |w| {
        w.tooltip_text().as_deref() == Some("Reset custom accent color to theme default")
    })
    .into_iter()
    .find_map(|w| w.downcast::<gtk::Button>().ok())
    .expect("Accent Default");

    cs_combo.set_selected(1);
    flush_events(6);
    cs_combo.set_selected(2);
    flush_events(6);
    theme_combo.set_selected(5);
    flush_events(6);
    accent_reset_btn.emit_clicked();
    flush_events(8);
    assert!(!accent_reset_btn.is_sensitive());
    let cat_rgba = accent_swatch.rgba();
    assert!(cat_rgba.red() > 0.7 && cat_rgba.blue() > 0.9);

    theme_combo.set_selected(1);
    flush_events(6);
    cs_combo.set_selected(if system_is_dark { 1 } else { 2 });
    flush_events(8);
    cs_combo.set_selected(0);
    flush_events(12);
    assert_eq!(adw::StyleManager::default().is_dark(), system_is_dark);
    let sys_rgba = accent_swatch.rgba();
    assert!(if system_is_dark {
        sys_rgba.green() > 0.8
    } else {
        sys_rgba.green() < 0.6
    });
    app_prefs.close();
    flush_events(6);

    let (tc_gate, _) = make_delayed_gate_scheduler();
    let tc_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MixedTaskCentreExecutor(Arc::clone(&tc_gate))),
        SchedulerConfig::default(),
    ));
    let _ = submit_mock_direct(&tc_sched, "Active hold task", &["hold"], Vec::new());
    let _ = submit_mock_direct(&tc_sched, "Finished fast task", &["done-fast"], Vec::new());
    assert!(wait_for_condition(Duration::from_secs(3), || {
        let snap = tc_sched.snapshot();
        snap.tasks
            .iter()
            .any(|t| t.label == "Active hold task" && t.state == TaskState::Running)
            && snap
                .tasks
                .iter()
                .any(|t| t.label == "Finished fast task" && t.state.is_terminal())
    }));
    dialogs::present_task_centre_dialog(&re_win, &tc_sched);
    flush_events(8);
    let tc_dlg = re_win.visible_dialog().expect("Task Centre");
    let cancel_btn = find_button_by_label(tc_dlg.upcast_ref(), "Cancel").expect("Cancel");
    let tc_lb = find_ancestor_listbox(cancel_btn.upcast_ref()).expect("Task Centre ListBox");
    assert!(
        walk_focus_forward(&re_win, tc_lb.upcast_ref(), 16)
            .iter()
            .any(|w| w == cancel_btn.upcast_ref::<gtk::Widget>())
    );
    close_visible_dialog(&re_win);
    release_delayed_gate(&tc_gate);
    flush_events(6);
    close_controller(re_ctrl, &re_win);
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
fn verify_m3_r1_remediations(base_dir: &Path) {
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

    let (controller, win) = launch_app_with_size(
        base_dir,
        "m3-r1-config",
        model,
        scheduler,
        Some(icon_dir),
        1280,
        800,
    );
    flush_events(14);

    verify_m3_r1_badge_contrast(&controller, &win, &sys_light_cfg);
    verify_m3_r1_clear_and_row_order(&controller);
    verify_m3_r1_prefs_and_terminal_task_centre(base_dir, &controller, &win);
    close_controller(controller, &win);

    verify_m3_r1_unqueried_updates_and_retry_row(base_dir);
}

fn verify_m3_r1_badge_contrast(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    sys_light_cfg: &RpmxConfig,
) {
    assert!(!win.has_css_class("rpmx-custom-accent"));
    let badge_fg = controller.widgets().nav_updates_badge.color();
    let win_fg = win.color();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let badge_rgb = (
        chan(badge_fg.red()),
        chan(badge_fg.green()),
        chan(badge_fg.blue()),
    );
    let sel_bg = if win_fg.red() > 0.5 && win_fg.green() > 0.5 && win_fg.blue() > 0.5 {
        (58, 58, 62)
    } else {
        (235, 235, 237)
    };
    let cr = rgba_contrast_ratio(badge_rgb, sel_bg);
    assert!(!(badge_fg.red() > 0.9 && badge_fg.green() > 0.9 && badge_fg.blue() > 0.9));
    assert!(cr >= 4.5);

    let mut cobalt_cfg = sys_light_cfg.clone();
    cobalt_cfg.ui.theme = rpmx_core::config::UiTheme::Cobalt;
    controller.emit(AppMsg::ApplySavedConfig(Box::new(cobalt_cfg)));
    flush_events(10);
    assert!(win.has_css_class("rpmx-custom-accent"));
    let cfg = controller.widgets().nav_updates_badge.color();
    let sfg = controller
        .widgets()
        .nav_list
        .selected_row()
        .expect("selected")
        .color();
    assert!(
        (cfg.red() - sfg.red()).abs() < 0.05
            && (cfg.green() - sfg.green()).abs() < 0.05
            && (cfg.blue() - sfg.blue()).abs() < 0.05
    );
}

fn verify_m3_r1_clear_and_row_order(controller: &relm4::Controller<AppModel>) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    let stack_w = controller.widgets().content_stack.clone();
    let stack = stack_w.upcast_ref();
    let ign_notice_row =
        find_action_row_by_title(content, "1 Ignored Update Hidden").expect("ignored notice");
    assert!(!ign_notice_row.is_focusable() && ign_notice_row.activatable_widget().is_some());

    controller.emit(AppMsg::UpdatesFilter("no-match-xyz".to_owned()));
    flush_events(8);
    assert_eq!(
        find_button_by_label(stack, "Clear Filter")
            .expect("clr")
            .halign(),
        gtk::Align::Center
    );
    controller.emit(AppMsg::UpdatesFilter(String::new()));
    flush_events(6);

    controller.emit(AppMsg::SelectTab(ViewTab::Installed));
    controller.emit(AppMsg::InstalledFilter("no-match-xyz".to_owned()));
    flush_events(8);
    assert_eq!(
        find_button_by_label(stack, "Clear Filter")
            .expect("clr")
            .halign(),
        gtk::Align::Center
    );
    controller.emit(AppMsg::InstalledFilter(String::new()));
    flush_events(6);

    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    controller.emit(AppMsg::Search {
        query: "no-match-xyz".to_owned(),
        provides: false,
        source: None,
    });
    flush_events(12);
    assert_eq!(
        find_button_by_label(stack, "Clear Search")
            .expect("clr")
            .halign(),
        gtk::Align::Center
    );

    controller.emit(AppMsg::ViewportCollapsed(false));
    controller.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(10);
    let submit_row =
        find_action_row_by_title(content, "Verify and Add Repository").expect("submit");
    assert!(!submit_row.is_focusable() && submit_row.activatable_widget().is_some());
    assert_configured_copr_row_without_provider_pill(
        &find_action_row_by_title(content, "Disabled COPR Repo").expect("copr"),
    );

    controller.emit(AppMsg::ViewportCollapsed(false));
    controller.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(10);
    let act_row = find_action_row_by_title(content, "update org.example.App").expect("act");
    let act_src_pill = find_all_matching(act_row.upcast_ref(), |w| {
        w.has_css_class("rpmx-src-flatpak")
    })
    .into_iter()
    .next()
    .expect("pill");
    let act_status_pill =
        find_all_matching(act_row.upcast_ref(), |w| w.has_css_class("rpmx-status-ok"))
            .into_iter()
            .next()
            .expect("st");
    let act_rb_btn = find_button_by_label(act_row.upcast_ref(), "Roll Back").expect("rb");
    let _ = wait_for_condition(Duration::from_secs(2), || {
        act_src_pill.width() > 0 && act_rb_btn.width() > 0
    });
    let ax_src = act_src_pill.compute_bounds(&act_row).expect("b1").x();
    let ax_st = act_status_pill.compute_bounds(&act_row).expect("b2").x();
    let ax_rb = act_rb_btn.compute_bounds(&act_row).expect("b3").x();
    assert!(ax_src < ax_st && ax_st < ax_rb);
}

fn verify_m3_r1_terminal_task_centre_and_about(win: &adw::ApplicationWindow) {
    let term_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let _ = submit_mock_direct(
        &term_sched,
        "Search ripgrep",
        &["--output", "json", "search", "rg"],
        Vec::new(),
    );
    assert!(wait_for_condition(Duration::from_secs(2), || {
        term_sched
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.state.is_terminal())
    }));
    dialogs::present_task_centre_dialog(win, &term_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre");
    let any_selected = find_all_matching(tc_dlg.upcast_ref(), |w| {
        w.clone()
            .downcast::<gtk::Label>()
            .is_ok_and(|lbl| lbl.selection_bounds().is_some())
    });
    assert_eq!(any_selected, Vec::<gtk::Widget>::new());
    close_visible_dialog(win);

    dialogs::present_about_dialog(win);
    flush_events(8);
    let about_dlg = win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AboutDialog>().ok())
        .expect("AboutDialog");
    assert_ne!(about_dlg.application_icon().as_str(), "");
    assert_eq!(about_dlg.license_type(), gtk::License::Custom);
    let about_license = about_dlg.license();
    assert!(
        about_license.contains("MIT OR Apache-2.0")
            && about_license.contains("LICENSE-MIT")
            && about_license.contains("LICENSE-APACHE")
    );
    close_visible_dialog(win);
}

fn verify_m3_r1_prefs_and_terminal_task_centre(
    base_dir: &Path,
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    let prefs_cfg = controller.model().state().config().clone();
    let blocker = base_dir.join("prefs-unwritable-file");
    fs::write(&blocker, b"not-a-dir").expect("write blocker");
    let prefs = dialogs::present_preferences_dialog_with_path(
        win,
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
        let btn = find_button_by_label(prefs.upcast_ref(), reset_label).expect(reset_label);
        assert_eq!(btn.valign(), gtk::Align::Center);
        let row = find_action_row_by_title(prefs.upcast_ref(), row_title).expect(row_title);
        assert!(!row.is_focusable() && row.activatable_widget().is_some());
    }
    assert!(
        !find_action_row_by_title(prefs.upcast_ref(), "Local Metadata & Icon Cache")
            .expect("c")
            .is_focusable()
    );
    assert!(
        !find_action_row_by_title(prefs.upcast_ref(), "firefox-ignored")
            .expect("i")
            .is_focusable()
    );

    prefs.set_visible_page_name("updates");
    flush_events(6);
    let unignore_btn = find_button_by_label(prefs.upcast_ref(), "Un-ignore").expect("Un-ignore");
    let ign_lb = find_ancestor_listbox(unignore_btn.upcast_ref()).expect("Ignored ListBox");
    let ign_chain = walk_focus_forward(win, ign_lb.upcast_ref(), 16);
    assert!(
        !ign_chain
            .iter()
            .any(glib::object::ObjectExt::is::<adw::ActionRow>)
    );
    assert!(
        ign_chain
            .iter()
            .any(|w| w == unignore_btn.upcast_ref::<gtk::Widget>())
    );

    prefs.set_visible_page_name("appearance");
    flush_events(6);
    let accent_row =
        find_action_row_by_title(prefs.upcast_ref(), "Custom Accent Color").expect("ar");
    let swatch = find_first_typed::<gtk::ColorDialogButton>(prefs.upcast_ref()).expect("sw");
    swatch.set_rgba(&relm4::gtk::gdk::RGBA::new(0.9, 0.1, 0.2, 1.0));
    flush_events(6);
    assert!(
        !accent_row
            .subtitle()
            .unwrap_or_default()
            .contains("Custom override:")
    );
    prefs.close();
    flush_events(6);

    verify_m3_r1_terminal_task_centre_and_about(win);
}

fn verify_m3_r1_unqueried_updates_and_retry_row(base_dir: &Path) {
    let unq_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let mut unq_model = direct_gui_model(RpmxConfig::default());
    unq_model.set_tab(ViewTab::Updates);
    let (unq_ctrl, unq_win) = launch_app_with_size(
        base_dir,
        "m3-unqueried-updates",
        unq_model,
        unq_sched,
        None,
        1024,
        720,
    );
    let unq_stack_w = unq_ctrl.widgets().content_stack.clone();
    let unq_stack = unq_stack_w.upcast_ref();
    assert!(find_status_title(unq_stack, "Updates Not Checked"));
    assert!(!find_status_title(unq_stack, "System Is Up to Date"));
    let check_updates_btn =
        find_button_by_label(unq_stack, "Check Updates").expect("Check Updates");
    assert_eq!(check_updates_btn.halign(), gtk::Align::Center);
    check_updates_btn.emit_clicked();
    flush_events(14);
    assert!(unq_ctrl.model().state().has_queried_updates());
    assert!(find_status_title(unq_stack, "System Is Up to Date"));
    close_controller(unq_ctrl, &unq_win);

    let err_sched = Arc::new(ExecutionScheduler::new(
        Arc::new(FailingQueryExecutor),
        SchedulerConfig::default(),
    ));
    let mut err_model = direct_gui_model(RpmxConfig::default());
    err_model.set_tab(ViewTab::Sources);
    let (err_ctrl, err_win) =
        launch_detached_app(base_dir, "m3-sources-err", err_model, err_sched, None);
    present_and_settle(&err_win);
    err_ctrl.emit(AppMsg::RefreshSources);
    flush_events(14);
    let retry_row =
        find_action_row_by_title(err_ctrl.widgets().content_box.upcast_ref(), "Retry Request")
            .expect("retry");
    assert!(!retry_row.is_focusable() && retry_row.activatable_widget().is_some());
    close_controller(err_ctrl, &err_win);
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

    let (controller, win) = launch_app_with_size(
        base_dir,
        "m4-config",
        model,
        Arc::clone(&scheduler),
        Some(icon_dir.clone()),
        1280,
        800,
    );
    flush_events(12);

    verify_m4_tabs_browse_and_updates(&controller, &win, &calls);
    verify_m4_sources_rollback_and_shortcuts(&controller, &win, &scheduler, &calls);
    close_controller(controller, &win);

    verify_m4_empty_states_and_banner_locks(base_dir);
    verify_m4_rollback_lock_and_polkit_banner(base_dir, &icon_dir);
}

fn verify_m4_updates_filter_and_ignored(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    content: &gtk::Widget,
) {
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
            && controller.widgets().list_filter_bar.is_search_mode()
    );
    find_button_by_label(content, "Manage Ignored")
        .expect("Manage Ignored")
        .emit_clicked();
    flush_events(10);
    let prefs_dlg = win
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::PreferencesDialog>().ok())
        .expect("prefs");
    assert_eq!(prefs_dlg.visible_page_name().as_deref(), Some("updates"));
    close_visible_dialog(win);
}

fn verify_m4_tabs_browse_and_updates(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
) {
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
        assert!(lbls.iter().all(|l| !l.contains("(s)")));
    }

    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    controller.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(8);
    assert!(find_button_by_label(content, "Enable Repo").is_some());
    let copr_exp = find_first_expander_row(content).expect("Browse ExpanderRow");
    assert_eq!(copr_exp.subtitle_lines(), 2);
    assert!(
        find_action_row_by_title(copr_exp.upcast_ref(), "Description")
            .expect("desc")
            .is_subtitle_selectable()
    );
    assert!(
        controller
            .widgets()
            .source_dropdown
            .has_css_class("rpmx-btn")
    );
    assert!(
        controller
            .widgets()
            .list_sort_dropdown
            .has_css_class("rpmx-btn")
    );
    let pill_btn = controller
        .widgets()
        .pill_label
        .parent()
        .and_then(|p| p.parent())
        .expect("pill_btn");
    assert_eq!(pill_btn.tooltip_text().as_deref(), Some("Open Task Centre"));
    assert_eq!((pill_btn.margin_top(), pill_btn.margin_bottom()), (6, 10));

    calls.lock().expect("calls lock").clear();
    controller.widgets().search_entry.set_text("ripgrep");
    flush_events(4);
    controller.widgets().provides_toggle.set_active(true);
    flush_events(10);
    assert!(calls.lock().expect("calls").iter().any(
        |c| c.args.contains(&"--provides".to_owned()) && c.args.contains(&"ripgrep".to_owned())
    ));
    controller
        .widgets()
        .search_entry
        .emit_by_name::<()>("stop-search", &[]);
    flush_events(8);
    assert_eq!(controller.widgets().search_entry.text().as_str(), "");
    assert!(
        controller.widgets().search_bar.is_visible()
            && controller.widgets().search_bar.is_search_mode()
    );

    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::SelectBrowseCategory("Development".to_owned()));
    flush_events(8);
    controller.emit(AppMsg::RefreshActiveTab);
    flush_events(10);
    assert!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .all(|c| !c.args.iter().any(|a| a.starts_with("Category:")))
    );
    assert_eq!(controller.model().state().browse_total_items(), 1);
    verify_m4_updates_filter_and_ignored(controller, win, content);
}

fn verify_m4_sources_rollback_and_shortcuts(
    controller: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &ExecutionScheduler,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
) {
    let content_w = controller.widgets().content_box.clone();
    let content = content_w.upcast_ref();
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
    assert_eq!(dup_src_pills, Vec::<gtk::Widget>::new());
    let src_combo = find_combo_row_by_title(content, "Source Provider").expect("Source Provider");
    let combo_items = src_combo
        .model()
        .and_then(|m| m.downcast::<gtk::StringList>().ok())
        .expect("StringList");
    assert_eq!(combo_items.string(0).as_deref(), Some("Fedora COPR"));
    assert_eq!(combo_items.string(1).as_deref(), Some("openSUSE OBS"));

    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::SourceAdd {
        from: "flatpak".to_owned(),
        name: "flathub".to_owned(),
        uri: Some("https://dl.flathub.org/repo/flathub.flatpakrepo".to_owned()),
    });
    flush_events(12);
    close_visible_dialog(win);
    let add_calls = calls.lock().expect("calls").clone();
    let src_add_inv = add_calls
        .iter()
        .find(|c| c.args.windows(2).any(|w| w == ["sources", "add"]))
        .expect("add");
    assert!(!src_add_inv.args.iter().any(|a| a == "--uri"));
    assert_eq!(
        src_add_inv.args.last().map(String::as_str),
        Some("https://dl.flathub.org/repo/flathub.flatpakrepo")
    );
    let src_add_task = scheduler
        .snapshot()
        .tasks
        .into_iter()
        .find(|t| t.label == "Add source flathub")
        .expect("task");
    assert_eq!(src_add_task.locks, vec![ResourceLock::FlatpakUser]);

    calls.lock().expect("calls lock").clear();
    controller.emit(AppMsg::Rollback {
        source: "tarball".to_owned(),
        tx_id: "9".to_owned(),
    });
    flush_events(12);
    close_visible_dialog(win);
    let rb_calls = calls.lock().expect("calls").clone();
    let rb_inv = rb_calls
        .iter()
        .find(|c| c.args.iter().any(|a| a == "rollback"))
        .expect("rollback");
    assert!(!rb_inv.args.iter().any(|a| a == "--user" || a == "--system"));

    for idx in 0..6 {
        assert_eq!(
            controller
                .widgets()
                .nav_list
                .row_at_index(idx)
                .expect("row")
                .accessible_role(),
            gtk::AccessibleRole::ListItem
        );
    }
    let triggers = collect_window_shortcut_triggers(win);
    assert!(triggers.iter().any(|t| t == "<Control>r"));
}

fn verify_m4_empty_states_and_banner_locks(base_dir: &Path) {
    let (gate, lock_sched) = make_delayed_gate_scheduler();
    let _held_fp = submit_mock_direct(
        &lock_sched,
        "Active Flatpak op",
        &["--output", "json", "search", "x"],
        vec![ResourceLock::FlatpakUser],
    );
    let mut empty_model = direct_gui_model(RpmxConfig::default());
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
    let (empty_ctrl, empty_win) = launch_app_with_size(
        base_dir,
        "m4-empty-sources",
        empty_model,
        lock_sched,
        None,
        1024,
        720,
    );

    let err_banner_title = empty_ctrl.widgets().banner.title().to_string();
    assert!(
        err_banner_title.contains("Mirror unreachable")
            && err_banner_title.contains("Check network connectivity.")
    );
    let content_w = empty_ctrl.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    assert!(find_button_by_label(content, "Refresh").is_some());
    assert!(empty_ctrl.widgets().sources_widgets.add_btn.is_sensitive());
    empty_ctrl
        .widgets()
        .sources_widgets
        .src_combo
        .set_selected(2);
    flush_events(4);
    assert!(!empty_ctrl.widgets().sources_widgets.add_btn.is_sensitive());

    empty_ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    assert!(find_status_title(content, "Transaction History"));
    assert!(find_button_by_label(content, "Load History").is_some());

    release_delayed_gate(&gate);
    flush_events(8);
    close_controller(empty_ctrl, &empty_win);
}

fn verify_m4_rollback_lock_and_polkit_banner(base_dir: &Path, icon_dir: &Path) {
    let (rb_gate, rb_sched) = make_delayed_gate_scheduler();
    let _held_fp2 = submit_mock_direct(
        &rb_sched,
        "Busy Flatpak task",
        &["--output", "json", "search", "x"],
        vec![ResourceLock::FlatpakUser],
    );
    let mut rb_model = seed_demo_model(icon_dir);
    rb_model.ingest_events(&[SchedulerEvent::Finished {
        task_id: TaskId(990),
        state: TaskState::ElevationDenied,
        exit_code: 12,
        staged: false,
        reboot_required: false,
        summary: Some("Polkit authorization was cancelled.".to_owned()),
    }]);
    rb_model.set_tab(ViewTab::Activity);
    let (rb_ctrl, rb_win) = launch_detached_app(base_dir, "m4-rb-lock", rb_model, rb_sched, None);
    present_and_settle(&rb_win);
    assert_eq!(
        rb_ctrl
            .widgets()
            .banner
            .title()
            .to_ascii_lowercase()
            .matches("cancelled")
            .count(),
        1
    );
    assert!(
        !find_button_by_label(rb_ctrl.widgets().content_box.upcast_ref(), "Roll Back")
            .expect("rb")
            .is_sensitive()
    );
    release_delayed_gate(&rb_gate);
    flush_events(8);
    close_controller(rb_ctrl, &rb_win);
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

struct SearchPathResetGuard(gtk::IconTheme, Vec<PathBuf>);
impl Drop for SearchPathResetGuard {
    fn drop(&mut self) {
        let refs: Vec<&Path> = self.1.iter().map(PathBuf::as_path).collect();
        self.0.set_search_path(&refs);
    }
}

fn push_mock_pkg_items(
    events: &mut Vec<SchedulerEvent>,
    task_id: TaskId,
    count: usize,
    prefix: &str,
    version: &str,
    installed: bool,
) {
    for i in 0..count {
        events.push(SchedulerEvent::Item {
            task_id,
            kind: "package".to_owned(),
            data: serde_json::to_value(PackageSummary {
                name: format!("{prefix}-{i:04}"),
                version: Some(version.to_owned()),
                source: "native".to_owned(),
                installed,
                summary: None,
                verified: None,
                scope: None,
            })
            .expect("mock pkg"),
        });
    }
}

fn seed_m3_a11y_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        tarball_scope_setting: ScopeSetting::Ask,
        updates: UpdatesConfig {
            ignored: vec!["ignored-pkg".to_owned()],
            ..UpdatesConfig::default()
        },
        ..RpmxConfig::default()
    });
    let (inst_tid, upd_tid, src_tid, hist_tid, search_tid) = (
        TaskId(701),
        TaskId(702),
        TaskId(703),
        TaskId(704),
        TaskId(705),
    );

    model.set_active_installed_task(Some(inst_tid));
    let mut inst_events = Vec::with_capacity(1248);
    push_mock_pkg_items(&mut inst_events, inst_tid, 1248, "pkg", "1.0", true);
    model.ingest_events(&inst_events);

    model.set_active_updates_task(Some(upd_tid));
    let mut upd_events = Vec::with_capacity(9999);
    push_mock_pkg_items(&mut upd_events, upd_tid, 9999, "upd", "2.0", true);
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
    model
}

fn assert_stat_strip_cells_unclipped(grid: &gtk::Grid, w: i32, h: i32, scale_tag: &str) {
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

fn verify_m3_stat_strip_dpi_matrix(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    shots_dir: Option<&Path>,
) {
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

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
                LayoutMode::Compact
            } else {
                LayoutMode::Desktop
            };
            let _ = wait_for_condition(Duration::from_secs(6), || {
                let grid_ready = find_first_grid(ctrl.widgets().content_box.upcast_ref())
                    .is_some_and(|g| {
                        let cell = if expect_2x2 {
                            g.child_at(1, 1)
                        } else {
                            g.child_at(3, 0)
                        };
                        cell.is_some_and(|c| c.width() > 0 && c.height() > 0)
                    });
                win.width() == w
                    && ctrl.widgets().split_view.is_collapsed() == expect_collapsed
                    && ctrl.model().state().layout() == expected_layout
                    && grid_ready
            });
            assert_eq!(
                ctrl.widgets().split_view.is_collapsed(),
                expect_collapsed,
                "split_view collapsed state mismatch at {w}x{h} ({scale_tag})"
            );
            assert_eq!(
                ctrl.model().state().layout(),
                expected_layout,
                "model layout mismatch at {w}x{h} ({scale_tag})"
            );
            let (split_min_w, _, _, _) = ctrl
                .widgets()
                .split_view
                .measure(gtk::Orientation::Horizontal, -1);
            assert!(
                split_min_w <= w,
                "AdwNavigationSplitView min width {split_min_w} exceeds {w}x{h} ({scale_tag})"
            );
            maybe_capture_shot(
                shots_dir,
                win,
                &format!("dashboard-stat-{w}x{h}-{scale_tag}.png"),
                w,
                h,
            );
            let grid =
                find_first_grid(ctrl.widgets().content_box.upcast_ref()).unwrap_or_else(|| {
                    panic!(
                        "Dashboard stat strip gtk::Grid missing at {w}x{h} ({scale_tag}); tab={:?}",
                        ctrl.model().state().tab()
                    )
                });
            if expect_2x2 {
                assert!(
                    grid.child_at(1, 1).is_some(),
                    "stat strip must wrap to 2x2 at {w}x{h} ({scale_tag})"
                );
            }
            let content_page = &ctrl.widgets().content_page;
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
            assert_stat_strip_cells_unclipped(&grid, w, h, scale_tag);
        }
    }
    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(10);
}

fn verify_m3_dialogs_smoke(
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
    cfg_snap: &RpmxConfig,
    base_dir: &Path,
) {
    let draft = simple_confirm_draft(
        TaskId(999),
        "install",
        "tarball",
        "demo.tar.zst",
        Some("1.0"),
        "Install demo & tool",
        cfg_snap,
    );
    dialogs::present_confirmation_dialog(win, &draft, scheduler, |_| {});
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
    close_visible_dialog(win);

    let prefs = dialogs::present_preferences_dialog_with_path(
        win,
        cfg_snap,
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
    find_button_by_label(ign_entry.upcast_ref(), "Add")
        .expect("Ignored Add btn")
        .emit_clicked();
    flush_events(4);
    assert!(
        find_entry_inner_text(&ign_entry)
            .expect("ign_entry inner GtkText")
            .is_focus(),
        "empty Ignored Add submit must move focus onto the errored EntryRow"
    );
    prefs.close();
    flush_events(6);

    dialogs::present_feedback_dialog(win, cfg_snap);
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
    close_visible_dialog(win);

    dialogs::present_shortcuts_dialog(win);
    flush_events(8);
    let sc_dlg = win.visible_dialog().expect("Shortcuts dialog");
    let sc_row =
        find_action_row_by_title(sc_dlg.upcast_ref(), "Search Packages or Filter Active List")
            .expect("Shortcuts row");
    assert_eq!(sc_row.title_lines(), 2);
    close_visible_dialog(win);
}

fn verify_m3_dialogs_and_sources_focus(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
    base_dir: &Path,
) {
    ctrl.emit(AppMsg::StatStripCompact(true));
    ctrl.emit(AppMsg::ViewportCollapsed(true));
    ctrl.emit(AppMsg::ViewportCollapsed(false));
    flush_events(6);
    assert!(ctrl.model().state().is_stat_strip_compact());
    let post_grid = find_first_grid(ctrl.widgets().content_box.upcast_ref()).expect("stat grid");
    assert!(post_grid.child_at(1, 1).is_some());
    win.set_default_size(1024, 720);
    flush_events(12);

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    for entry_name in ["sources-name-entry", "sources-uri-entry"] {
        let row = find_widget_by_name(ctrl.widgets().content_box.upcast_ref(), entry_name)
            .and_then(|w| w.downcast::<adw::EntryRow>().ok())
            .expect("sources EntryRow");
        let text = find_entry_inner_text(&row).expect("inner GtkText");
        assert!(
            text.placeholder_text().is_none(),
            "{entry_name} must not set delegate placeholder_text"
        );
    }

    let cfg_snap = ctrl.model().state().config().clone();
    verify_m3_dialogs_smoke(win, scheduler, &cfg_snap, base_dir);
}

fn verify_m3_a11y_button_relations(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
) {
    let content_w = ctrl.widgets().content_box.clone();
    let content = content_w.upcast_ref();
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    flush_events(8);
    let mirror_row = find_action_row_by_title(content, "Mirror Policy & Resolution Order")
        .expect("Dashboard Mirror Policy row");
    let mirror_btn = find_button_by_label(mirror_row.upcast_ref(), "Manage Sources")
        .expect("Dashboard Manage Sources button");
    assert_a11y_button_contract(&mirror_btn, "mirror_row action");
    assert!(
        gtk::test_accessible_has_property(
            &ctrl.widgets().pill_progress,
            gtk::AccessibleProperty::Label
        ),
        "pill_progress must expose AccessibleProperty::Label"
    );

    for (tab, label, contract_name) in [
        (ViewTab::Browse, "Install", "Browse Install"),
        (ViewTab::Installed, "Remove", "Installed Remove"),
        (ViewTab::Updates, "Ignore", "Updates Ignore"),
        (ViewTab::Updates, "Update", "Updates Update"),
        (ViewTab::Sources, "Remove", "Sources Remove"),
    ] {
        ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        let btn = find_button_by_label(content, label)
            .unwrap_or_else(|| panic!("{contract_name} button"));
        assert_a11y_button_contract(&btn, contract_name);
        if tab == ViewTab::Installed {
            let page_prev = find_widget_by_name(content, "page-prev")
                .and_then(|w| w.downcast::<gtk::Button>().ok())
                .expect("Installed page-prev button");
            assert_a11y_button_contract(&page_prev, "page-prev");
        }
    }

    let (tc_gate, tc_sched) = make_delayed_gate_scheduler();
    let _ = submit_mock_direct(
        &tc_sched,
        "Install demo-task",
        &["search", "demo"],
        Vec::new(),
    );
    flush_events(6);
    dialogs::present_task_centre_dialog(win, &tc_sched);
    flush_events(8);
    let tc_dlg = win.visible_dialog().expect("Task Centre dialog");
    let cancel_btn =
        find_button_by_label(tc_dlg.upcast_ref(), "Cancel").expect("Task Centre Cancel button");
    assert_a11y_button_contract(&cancel_btn, "Task Centre Cancel");
    close_visible_dialog(win);
    release_delayed_gate(&tc_gate);
    flush_events(6);
}

fn verify_m3_a11y_stat_strip_contrast_and_layout(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m3-a11y");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "m3-a11y-config",
        seed_m3_a11y_model(),
        Arc::clone(&scheduler),
        Some(icon_dir),
        1280,
        800,
    );
    let main_scroll = find_first_scrolled_window(ctrl.widgets().content_stack.upcast_ref())
        .expect("content_scroll");
    assert_eq!(
        main_scroll.hscrollbar_policy(),
        gtk::PolicyType::Never,
        "content_scroll must set hscrollbar_policy(Never)"
    );
    assert_stat_value_gpu_glyph_top_unclipped(&win);

    let shots_dir = env::var_os("RPMX_SHOTS_DIR").map(PathBuf::from);
    verify_m3_stat_strip_dpi_matrix(&ctrl, &win, shots_dir.as_deref());
    verify_m3_dialogs_and_sources_focus(&ctrl, &win, &scheduler, base_dir);
    verify_m3_a11y_button_relations(&ctrl, &win);
    close_controller(ctrl, &win);
}

fn find_switch_row_by_title(root: &gtk::Widget, title: &str) -> Option<adw::SwitchRow> {
    find_row_by_title(root, title)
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

const DELETE_SWITCH_TITLE: &str = "Also remove application data and cache";

fn wait_for_mapped_confirm_dialog(win: &adw::ApplicationWindow) -> adw::Dialog {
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
}

fn wait_for_switch_mapped(win: &adw::ApplicationWindow, sw: &adw::SwitchRow, label: &str) {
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
}

fn wait_for_apply_call(
    label: &str,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
) -> CommandInvocation {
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
    panic!("{label}: timed out waiting for --yes apply CommandInvocation; recorded={recorded:?}");
}

struct R3TestHarness {
    ctrl: relm4::Controller<AppModel>,
    win: adw::ApplicationWindow,
    sched: Arc<ExecutionScheduler>,
    calls: Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
}

fn launch_r3_uninstall_app(
    base_dir: &Path,
    icon_dir: &Path,
    name: &str,
    cfg: RpmxConfig,
    default_elev: bool,
) -> R3TestHarness {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(RecordingTwoPhaseExecutor {
            calls: Arc::clone(&calls),
            default_requires_elevation: default_elev,
        }),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_detached_app(
        base_dir,
        name,
        direct_gui_model(cfg),
        Arc::clone(&sched),
        Some(icon_dir.to_path_buf()),
    );
    present_and_settle(&win);
    R3TestHarness {
        ctrl,
        win,
        sched,
        calls,
    }
}

fn verify_r3_case1_case2_appimage_github(base_dir: &Path, icon_dir: &Path) {
    let h1 = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case1", RpmxConfig::default(), false);
    h1.ctrl.emit(AppMsg::Remove {
        source: "appimage".to_owned(),
        pkg: "krita".to_owned(),
        scope: None,
    });
    let dlg = wait_for_mapped_confirm_dialog(&h1.win);
    let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
        .expect("Case 1: AppImage remove must show delete-data SwitchRow");
    wait_for_switch_mapped(&h1.win, &sw, "Case 1");
    assert!(!sw.is_active(), "Case 1: switch must default to unchecked");
    assert!(sw.is_sensitive(), "Case 1: switch must be sensitive");
    assert!(sw.is_focusable(), "Case 1: switch must remain focusable");
    assert!(
        !sw.uses_markup(),
        "Case 1: switch must disable Pango markup"
    );
    let sub = sw.subtitle().unwrap_or_default().to_string();
    assert!(
        sub.contains("portable") && sub.contains("Rollback cannot restore"),
        "Case 1: identify AppImage portable data and deletion consequence: {sub}"
    );
    assert!(
        !sub.contains("WARNING") && !sub.contains("DANGER"),
        "Case 1: subtitle must be non-alarmist: {sub}"
    );
    find_button_by_label(dlg.upcast_ref(), "Remove")
        .expect("Case 1: Remove button")
        .emit_clicked();
    let apply = wait_for_apply_call("Case 1", &h1.calls);
    assert!(
        !apply.args.iter().any(|a| a == "--delete-data"),
        "Case 1: default AppImage uninstall must omit --delete-data: {:?}",
        apply.args
    );
    close_controller(h1.ctrl, &h1.win);

    for source in ["appimage", "github-releases"] {
        let tag = format!("r3-case2-{source}");
        let h2 = launch_r3_uninstall_app(base_dir, icon_dir, &tag, RpmxConfig::default(), false);
        h2.ctrl.emit(AppMsg::Remove {
            source: source.to_owned(),
            pkg: "obsidian".to_owned(),
            scope: None,
        });
        let dlg2 = wait_for_mapped_confirm_dialog(&h2.win);
        let sw2 = find_switch_row_by_title(dlg2.upcast_ref(), DELETE_SWITCH_TITLE)
            .unwrap_or_else(|| panic!("Case 2 ({source}): missing SwitchRow"));
        let rm_btn = find_button_by_label(dlg2.upcast_ref(), "Remove")
            .unwrap_or_else(|| panic!("Case 2 ({source}): missing Remove button"));
        wait_for_switch_mapped(&h2.win, &sw2, &format!("Case 2 ({source})"));
        assert!(
            h2.win.is_active(),
            "Case 2 ({source}): window must be active"
        );
        let visited = walk_focus_forward(&h2.win, dlg2.upcast_ref(), 24);
        assert!(
            visited.iter().any(|w| w == sw2.upcast_ref::<gtk::Widget>())
                && visited
                    .iter()
                    .any(|w| w == rm_btn.upcast_ref::<gtk::Widget>()),
            "Case 2 ({source}): Tab focus traversal must reach delete-data SwitchRow and Remove"
        );
        sw2.set_active(true);
        flush_events(4);
        assert!(sw2.is_active());
        rm_btn.emit_clicked();
        let apply2 = wait_for_apply_call(&format!("Case 2 ({source})"), &h2.calls);
        assert!(
            apply2.args.iter().any(|a| a == "--delete-data"),
            "Case 2 ({source}): opt-in uninstall must pass --delete-data: {:?}",
            apply2.args
        );
        close_controller(h2.ctrl, &h2.win);
    }
}

fn verify_r3_case3_flatpak_ask_scope(base_dir: &Path, icon_dir: &Path) {
    let ask_cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let ha = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case3a", ask_cfg.clone(), false);
    ha.ctrl.emit(AppMsg::Remove {
        source: "flatpak".to_owned(),
        pkg: "org.gimp.GIMP".to_owned(),
        scope: None,
    });
    let dlg = wait_for_mapped_confirm_dialog(&ha.win);
    let combo = find_combo_row_by_title(dlg.upcast_ref(), "Transaction Scope")
        .expect("Case 3a: Transaction Scope ComboRow");
    assert_eq!(combo.selected(), 0, "Case 3a: Ask scope defaults to User");
    let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
        .expect("Case 3a: Flatpak Ask SwitchRow");
    wait_for_switch_mapped(&ha.win, &sw, "Case 3a");
    assert!(sw.is_sensitive() && !sw.is_active());
    let sub = sw.subtitle().unwrap_or_default();
    assert!(sub.contains("~/.var/app/") && sub.contains("Rollback cannot restore"));
    sw.set_active(true);
    flush_events(3);
    assert!(sw.is_active());

    combo.set_selected(1);
    flush_events(4);
    assert!(
        !sw.is_sensitive() && !sw.is_active(),
        "Case 3a: switching to System must disable and uncheck delete-data SwitchRow"
    );
    assert!(
        sw.has_css_class("rpmx-option-row"),
        "Case 3a: SwitchRow must carry .rpmx-option-row"
    );
    let disabled_sub = sw.subtitle().unwrap_or_default().to_string();
    assert!(
        disabled_sub.to_ascii_lowercase().contains("user"),
        "Case 3a: disabled subtitle should explain User-scope restriction: {disabled_sub}"
    );
    find_button_by_label(dlg.upcast_ref(), "Remove")
        .expect("Case 3a: Remove button")
        .emit_clicked();
    let apply = wait_for_apply_call("Case 3a", &ha.calls);
    assert!(
        apply.args.iter().any(|a| a == "--system")
            && !apply.args.iter().any(|a| a == "--delete-data"),
        "Case 3a: System scope confirm must pass --system and omit --delete-data: {:?}",
        apply.args
    );
    close_controller(ha.ctrl, &ha.win);

    let hb = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case3b", ask_cfg, false);
    hb.ctrl.emit(AppMsg::Remove {
        source: "flatpak".to_owned(),
        pkg: "org.gimp.GIMP".to_owned(),
        scope: None,
    });
    let dlg2 = wait_for_mapped_confirm_dialog(&hb.win);
    let combo2 =
        find_combo_row_by_title(dlg2.upcast_ref(), "Transaction Scope").expect("Case 3b: ComboRow");
    let sw2 = find_switch_row_by_title(dlg2.upcast_ref(), DELETE_SWITCH_TITLE)
        .expect("Case 3b: SwitchRow");
    wait_for_switch_mapped(&hb.win, &sw2, "Case 3b");
    sw2.set_active(true);
    flush_events(3);
    combo2.set_selected(1);
    flush_events(4);
    assert!(!sw2.is_sensitive() && !sw2.is_active());

    combo2.set_selected(0);
    flush_events(4);
    assert!(
        sw2.is_sensitive() && !sw2.is_active(),
        "Case 3b: switching back to User must re-enable and leave SwitchRow unchecked"
    );
    sw2.set_active(true);
    flush_events(3);
    find_button_by_label(dlg2.upcast_ref(), "Remove")
        .expect("Case 3b: Remove button")
        .emit_clicked();
    let apply2 = wait_for_apply_call("Case 3b", &hb.calls);
    assert!(
        apply2.args.iter().any(|a| a == "--user")
            && apply2.args.iter().any(|a| a == "--delete-data"),
        "Case 3b: re-opted-in User uninstall must pass --user and --delete-data: {:?}",
        apply2.args
    );
    close_controller(hb.ctrl, &hb.win);
}

fn verify_r3_case4_tarball_scope(base_dir: &Path, icon_dir: &Path) {
    let tb_user_cfg = RpmxConfig {
        tarball_scope_setting: ScopeSetting::User,
        ..Default::default()
    };
    let h_user = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case4-user", tb_user_cfg, false);
    h_user.ctrl.emit(AppMsg::Remove {
        source: "tarball".to_owned(),
        pkg: "helix".to_owned(),
        scope: None,
    });
    let dlg = wait_for_mapped_confirm_dialog(&h_user.win);
    let sw = find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE)
        .expect("Case 4 (User): tarball remove must show SwitchRow");
    wait_for_switch_mapped(&h_user.win, &sw, "Case 4 (User)");
    assert!(!sw.is_active());
    sw.set_active(true);
    flush_events(3);
    find_button_by_label(dlg.upcast_ref(), "Remove")
        .expect("Case 4 (User): Remove button")
        .emit_clicked();
    let apply = wait_for_apply_call("Case 4 (User)", &h_user.calls);
    assert!(
        apply.args.iter().any(|a| a == "--delete-data"),
        "Case 4 (User): tarball opt-in must pass --delete-data: {:?}",
        apply.args
    );
    close_controller(h_user.ctrl, &h_user.win);

    let tb_sys_cfg = RpmxConfig {
        tarball_scope_setting: ScopeSetting::System,
        ..Default::default()
    };
    let h_sys = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case4-sys", tb_sys_cfg, true);
    h_sys.ctrl.emit(AppMsg::Remove {
        source: "tarball".to_owned(),
        pkg: "helix".to_owned(),
        scope: None,
    });
    let dlg_sys = wait_for_mapped_confirm_dialog(&h_sys.win);
    assert!(
        find_switch_row_by_title(dlg_sys.upcast_ref(), DELETE_SWITCH_TITLE).is_none(),
        "Case 4 (System): tarball System remove must omit delete-data SwitchRow"
    );
    find_button_by_label(dlg_sys.upcast_ref(), "Remove")
        .expect("Case 4 (System): Remove button")
        .emit_clicked();
    let apply_sys = wait_for_apply_call("Case 4 (System)", &h_sys.calls);
    assert!(
        !apply_sys.args.iter().any(|a| a == "--delete-data"),
        "Case 4 (System): tarball System remove must omit --delete-data: {:?}",
        apply_sys.args
    );
    close_controller(h_sys.ctrl, &h_sys.win);
}

fn verify_r3_case5_omissions_and_trimmed_labels(base_dir: &Path, icon_dir: &Path) {
    let h = launch_r3_uninstall_app(base_dir, icon_dir, "r3-case5", RpmxConfig::default(), false);
    for (tid, action, source, pkg, summary, ctx) in [
        (
            TaskId(910),
            "remove",
            "native",
            "htop",
            "Remove htop",
            "native remove",
        ),
        (
            TaskId(911),
            "install",
            "appimage",
            "krita",
            "Install krita",
            "appimage install",
        ),
    ] {
        let draft = simple_confirm_draft(
            tid,
            action,
            source,
            pkg,
            None,
            summary,
            &RpmxConfig::default(),
        );
        dialogs::present_confirmation_dialog(&h.win, &draft, &h.sched, |_| {});
        let dlg = wait_for_mapped_confirm_dialog(&h.win);
        assert!(
            find_switch_row_by_title(dlg.upcast_ref(), DELETE_SWITCH_TITLE).is_none(),
            "Case 5: {ctx} must omit delete-data SwitchRow"
        );
        close_visible_dialog(&h.win);
    }

    let ask_cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    };
    let padded_flatpak_draft = simple_confirm_draft(
        TaskId(912),
        "remove",
        " Flatpak ",
        "org.gimp.GIMP",
        None,
        "Remove org.gimp.GIMP",
        &ask_cfg,
    );
    dialogs::present_confirmation_dialog(&h.win, &padded_flatpak_draft, &h.sched, |_| {});
    let dlg_fp = wait_for_mapped_confirm_dialog(&h.win);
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
    close_visible_dialog(&h.win);

    let padded_tarball_draft = simple_confirm_draft(
        TaskId(913),
        " Install ",
        " Tarball ",
        "helix",
        None,
        "Install helix",
        &RpmxConfig::default(),
    );
    dialogs::present_confirmation_dialog(&h.win, &padded_tarball_draft, &h.sched, |_| {});
    let dlg_tb = wait_for_mapped_confirm_dialog(&h.win);
    assert!(
        find_entry_row_by_title(dlg_tb.upcast_ref(), "Optional SHA256 Checksum").is_some(),
        "Case 5: padded Tarball Install must show SHA256 EntryRow"
    );
    close_visible_dialog(&h.win);
    close_controller(h.ctrl, &h.win);
}

fn verify_r3_gui_uninstall_delete_data(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-r3-gui");
    let _ = fs::create_dir_all(&icon_dir);
    verify_r3_case1_case2_appimage_github(base_dir, &icon_dir);
    verify_r3_case3_flatpak_ask_scope(base_dir, &icon_dir);
    verify_r3_case4_tarball_scope(base_dir, &icon_dir);
    verify_r3_case5_omissions_and_trimmed_labels(base_dir, &icon_dir);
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

fn assert_prefs_groups_no_hidden_preceding(prefs: &adw::PreferencesDialog, page_name: &str) {
    let groups = find_all_matching(
        prefs.upcast_ref(),
        glib::object::ObjectExt::is::<adw::PreferencesGroup>,
    );
    for grp in groups {
        if !grp.is_visible() || !grp.is_mapped() {
            continue;
        }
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

fn verify_m5_s1_desktop_nav_and_siblings(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    base_dir: &Path,
) {
    assert_eq!(
        ctrl.widgets().nav_list.tab_behavior(),
        gtk::ListTabBehavior::Item,
        "nav_list must use ListTabBehavior::Item to prevent Tab focus trap and accidental tab switches"
    );
    let sidebar_chain = walk_focus_forward(win, ctrl.widgets().nav_list.upcast_ref(), 16);
    let nav_row_stops = sidebar_chain
        .iter()
        .filter(|w| w.is::<gtk::ListBoxRow>())
        .count();
    assert!(
        nav_row_stops <= 1,
        "nav_list Tab traversal must stop at most once on active row, visited {nav_row_stops} rows"
    );
    assert_eq!(ctrl.model().state().tab(), ViewTab::Dashboard);

    let browse_row = ctrl.widgets().nav_list.row_at_index(1).expect("Browse row");
    let dash_row = ctrl
        .widgets()
        .nav_list
        .row_at_index(0)
        .expect("Dashboard row");
    let switch_row = |row: &gtk::ListBoxRow, tab: ViewTab| {
        if ctrl.widgets().split_view.is_collapsed() {
            row.activate();
        } else {
            ctrl.widgets().nav_list.select_row(Some(row));
        }
        flush_events(6);
        assert_eq!(ctrl.model().state().tab(), tab);
    };
    switch_row(&browse_row, ViewTab::Browse);
    switch_row(&dash_row, ViewTab::Dashboard);

    let cfg_snap = ctrl.model().state().config().clone();
    let prefs = dialogs::present_preferences_dialog_with_path(
        win,
        &cfg_snap,
        None,
        Some(base_dir.join("m5-s1-prefs.toml")),
        |_| {},
    );
    flush_events(10);
    for page_name in ["sources", "appearance", "updates", "advanced"] {
        prefs.set_visible_page_name(page_name);
        flush_events(4);
        assert_prefs_groups_no_hidden_preceding(&prefs, page_name);
    }
    prefs.close();
    flush_events(6);

    for tab in [ViewTab::Installed, ViewTab::Updates] {
        ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        assert!(ctrl.widgets().list_filter_bar.is_visible());
        assert_no_hidden_preceding_siblings(
            ctrl.widgets().list_filter_bar.upcast_ref(),
            &format!("{tab:?} list_filter_bar"),
        );
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    ctrl.emit(AppMsg::ClearSearch);
    flush_events(10);
    assert!(ctrl.widgets().status_box.is_mapped());
    assert_no_hidden_preceding_siblings(
        ctrl.widgets().status_box.upcast_ref(),
        "Browse status_box in content_stack",
    );

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    let content = ctrl.widgets().content_box.clone();
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            win.is_active()
                && find_button_by_label(content.upcast_ref(), "Add Source")
                    .is_some_and(|b| b.is_mapped() && b.width() > 0)
        }),
        "Sources needs active window and mapped Add Source button"
    );
    let provider = find_combo_row_by_title(content.upcast_ref(), "Source Provider")
        .expect("Source Provider ComboRow");
    let src_add_btn =
        find_button_by_label(content.upcast_ref(), "Add Source").expect("Add Source button");
    let src_chain = walk_focus_forward(win, ctrl.widgets().content_stack.upcast_ref(), 40);
    let mut stops = src_chain.iter();
    assert!(stops.any(|w| w == provider.upcast_ref::<gtk::Widget>()));
    assert!(stops.any(|w| w == src_add_btn.upcast_ref::<gtk::Widget>()));
}

fn verify_m5_s1_gui_a11y_and_layout_fixes(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m5-s1");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "m5-s1-config",
        seed_demo_model(&icon_dir),
        Arc::clone(&scheduler),
        Some(icon_dir),
        1280,
        800,
    );
    let cfg_snap = ctrl.model().state().config().clone();
    verify_m5_s1_desktop_nav_and_siblings(&ctrl, &win, base_dir);
    close_controller(ctrl, &win);

    let compact_icon_dir = base_dir.join("icons-m5-s1-compact");
    let _ = fs::create_dir_all(&compact_icon_dir);
    let (compact_ctrl, compact_win) = launch_app_with_size(
        base_dir,
        "m5-s1-compact-config",
        seed_demo_model(&compact_icon_dir),
        Arc::clone(&scheduler),
        Some(compact_icon_dir),
        360,
        700,
    );

    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 2);
    flush_events(10);
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            compact_win.width() == 360
                && compact_ctrl.widgets().split_view.is_collapsed()
                && compact_ctrl.model().state().layout() == LayoutMode::Compact
        }),
        "360x700 at 2.0x DPI must collapse split_view and reach Compact"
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
            "AdwNavigationSplitView min width on {tab:?} at 360x700 (2.0x) = {split_min_w}px > 360px"
        );
    }
    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(6);

    verify_dialogs_fit_360px_at_1x_and_2x(&compact_win, &cfg_snap, &scheduler, base_dir);
    close_controller(compact_ctrl, &compact_win);
    verify_m5_remaining_pill_accent_and_scope_header(base_dir);
}

fn wait_for_360_dialog(win: &adw::ApplicationWindow, label: &str) -> adw::Dialog {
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
}

fn assert_dialog_fits_360(
    win: &adw::ApplicationWindow,
    dlg: &adw::Dialog,
    name: &str,
    scale_tag: &str,
) {
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            win.visible_dialog().as_ref() == Some(dlg) && dlg.width() > 0 && dlg.width() <= 360
        }),
        "{name} at 360x700 ({scale_tag}): dialog did not become visible <= 360px"
    );
    flush_events(10);
    let (dlg_min_w, _, _, _) = dlg.measure(gtk::Orientation::Horizontal, -1);
    assert!(
        dlg_min_w <= 360,
        "{name} at 360x700 ({scale_tag}): dialog min width = {dlg_min_w}px > 360px"
    );
    for tv in find_all_matching(
        dlg.upcast_ref(),
        glib::object::ObjectExt::is::<adw::ToolbarView>,
    ) {
        let (tv_min_w, _, _, _) = tv.measure(gtk::Orientation::Horizontal, -1);
        assert!(
            tv_min_w <= 360,
            "{name} at 360x700 ({scale_tag}): ToolbarView min width = {tv_min_w}px > 360px"
        );
    }
    let alloc_w = dlg.width();
    assert!(
        alloc_w > 0 && alloc_w <= 360,
        "{name} at 360x700 ({scale_tag}): allocated width = {alloc_w}px"
    );
    for btn in find_all_matching(dlg.upcast_ref(), |w| {
        w.is_visible() && w.is_mapped() && w.is::<gtk::Button>()
    }) {
        if let Some(b) = btn.compute_bounds(dlg) {
            assert!(
                b.x() >= -0.5 && b.x() + b.width() <= 360.5,
                "{name} at 360x700 ({scale_tag}): button clipped outside 360px: bounds={b:?}"
            );
        }
    }
}

fn assert_updates_timer_enabled_fits_360(
    win: &adw::ApplicationWindow,
    prefs: &adw::PreferencesDialog,
    scale_tag: &str,
) {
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
        let widgets = dialogs::TimerUiWidgets {
            row: &timer_row,
            install_btn: &ib,
            disable_btn: &db,
            remove_btn: &rb,
        };
        dialogs::apply_timer_ui_status(
            &widgets,
            &Ok(rpmx_gui::systemd::TimerStatus::Enabled),
            None,
        );
        flush_events(6);
        assert_dialog_fits_360(
            win,
            prefs.upcast_ref(),
            "Preferences (updates, timer enabled)",
            scale_tag,
        );
    }
}

fn verify_dialogs_fit_360_for_scale(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    rich_cfg: &RpmxConfig,
    scheduler: &Arc<ExecutionScheduler>,
    base_dir: &Path,
    scale_tag: &str,
) {
    let prefs = dialogs::present_preferences_dialog_with_path(
        win,
        rich_cfg,
        None,
        Some(base_dir.join(format!("m5-s1-prefs-{scale_tag}.toml"))),
        |_| {},
    );
    let _ = wait_for_360_dialog(win, "Preferences (initial)");
    assert_dialog_fits_360(win, prefs.upcast_ref(), "Preferences (initial)", scale_tag);
    for page_name in ["sources", "appearance", "updates", "advanced"] {
        prefs.set_visible_page_name(page_name);
        flush_events(6);
        assert_dialog_fits_360(
            win,
            prefs.upcast_ref(),
            &format!("Preferences ({page_name})"),
            scale_tag,
        );
    }
    assert_updates_timer_enabled_fits_360(win, &prefs, scale_tag);
    close_visible_dialog(win);

    dialogs::present_task_centre_dialog(win, scheduler);
    let tc_dlg = wait_for_360_dialog(win, "Task Centre (empty)");
    assert_dialog_fits_360(win, &tc_dlg, "Task Centre (empty)", scale_tag);
    close_visible_dialog(win);

    let (gate, active_sched) = make_delayed_gate_scheduler();
    let _ = submit_mock_direct(
        &active_sched,
        "Refresh repository metadata for Fedora and Flathub",
        &["--output", "json", "update"],
        Vec::new(),
    );
    flush_events(4);
    dialogs::present_task_centre_dialog(win, &active_sched);
    let tc_active_dlg = wait_for_360_dialog(win, "Task Centre (active)");
    assert_dialog_fits_360(win, &tc_active_dlg, "Task Centre (active)", scale_tag);
    close_visible_dialog(win);
    release_delayed_gate(&gate);
    flush_events(6);

    let ask_cfg = RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        ..cfg.clone()
    };
    let confirm_draft = simple_confirm_draft(
        TaskId(991),
        "remove",
        "flatpak",
        "org.gimp.GIMP",
        Some("2.10"),
        "Remove org.gimp.GIMP",
        &ask_cfg,
    );
    dialogs::present_confirmation_dialog(win, &confirm_draft, scheduler, |_| {});
    let conf_dlg = wait_for_360_dialog(win, "Confirmation");
    assert_dialog_fits_360(win, &conf_dlg, "Confirmation", scale_tag);
    close_visible_dialog(win);

    dialogs::present_feedback_dialog(win, cfg);
    let fb_dlg = wait_for_360_dialog(win, "Report Issue");
    assert_dialog_fits_360(win, &fb_dlg, "Report Issue", scale_tag);
    let fb_exp = find_first_typed::<gtk::Expander>(fb_dlg.upcast_ref())
        .expect("Report Issue dialog must include Preview Redacted Bundle gtk::Expander");
    fb_exp.set_expanded(true);
    flush_events(8);
    assert_dialog_fits_360(win, &fb_dlg, "Report Issue (expanded preview)", scale_tag);
    close_visible_dialog(win);

    dialogs::present_shortcuts_dialog(win);
    let sc_dlg = wait_for_360_dialog(win, "Shortcuts");
    assert_dialog_fits_360(win, &sc_dlg, "Shortcuts", scale_tag);
    close_visible_dialog(win);

    dialogs::present_about_dialog(win);
    let ab_dlg = wait_for_360_dialog(win, "About");
    assert_dialog_fits_360(win, &ab_dlg, "About", scale_tag);
    close_visible_dialog(win);
}

fn verify_dialogs_fit_360px_at_1x_and_2x(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    scheduler: &Arc<ExecutionScheduler>,
    base_dir: &Path,
) {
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

    let (adw_warnings, _log_guard) = install_adwaita_warning_collector();
    let mut rich_cfg = cfg.clone();
    rich_cfg.ui.accent_color = Some("#1c71d8".to_owned());
    rich_cfg.appimage.dir = Some("/home/user/Applications".to_owned());
    rich_cfg.updates.ignored = vec!["firefox".to_owned()];

    for (scale_dpi, scale_tag) in [(96 * 1024, "1.0x"), (96 * 1024 * 2, "2.0x")] {
        gtk_settings.set_gtk_xft_dpi(scale_dpi);
        flush_events(10);
        verify_dialogs_fit_360_for_scale(win, cfg, &rich_cfg, scheduler, base_dir, scale_tag);
    }

    let captured = adw_warnings.lock().expect("adw_warnings").clone();
    assert!(
        captured.is_empty(),
        "Zero Adwaita-WARNING width overflows expected, captured: {captured:?}"
    );
}

fn verify_m5_ask_scope_header_live(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    sched: &Arc<ExecutionScheduler>,
) {
    let ask_draft = simple_confirm_draft(
        TaskId(992),
        "remove",
        "flatpak",
        "org.gimp.GIMP",
        Some("2.10"),
        "Remove org.gimp.GIMP",
        cfg,
    );
    dialogs::present_confirmation_dialog(win, &ask_draft, sched, |_| {});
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
    let scope_combo = find_first_typed::<adw::ComboRow>(conf_dlg.upcast_ref())
        .expect("Transaction Scope ComboRow");
    scope_combo.set_selected(1);
    flush_events(4);
    assert!(
        hdr_row
            .subtitle()
            .unwrap_or_default()
            .contains("Elevation: Administrator (Polkit)"),
        "P-09: System scope must update subtitle to Administrator (Polkit): {:?}",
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
    close_visible_dialog(win);
}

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
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "m5-rem",
        direct_gui_model(cfg.clone()),
        Arc::clone(&sched),
        Some(icon_dir),
        1024,
        720,
    );

    assert!(
        !ctrl.widgets().pill_revealer.is_visible(),
        "A-05: idle pill_revealer must be invisible when no tasks are active"
    );
    for pkg in ["appimage-one", "appimage-two"] {
        ctrl.emit(AppMsg::Remove {
            source: "appimage".to_owned(),
            pkg: pkg.to_owned(),
            scope: None,
        });
    }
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
        "A-04: progress pill must show FIFO task (appimage-one), got: {pill_text}"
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
        "A-05: pill_revealer must return to visible=false once all tasks cancel"
    );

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
    let color_btn = find_first_typed::<gtk::ColorDialogButton>(prefs.upcast_ref())
        .expect("ColorDialogButton in Appearance");
    assert_eq!(
        color_btn.tooltip_text().as_deref(),
        Some("Pick custom accent color")
    );
    let inner_color_btn = color_btn
        .first_child()
        .expect("ColorDialogButton inner button");
    assert_eq!(
        inner_color_btn.tooltip_text().as_deref(),
        Some("Pick custom accent color")
    );
    assert!(gtk::test_accessible_has_property(
        &inner_color_btn,
        gtk::AccessibleProperty::Label
    ));
    prefs.close();
    wait_for_dialog_closed(&win);

    verify_m5_ask_scope_header_live(&win, &cfg, &sched);
    close_controller(ctrl, &win);
}

fn make_m3_f14_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig::default());
    let (browse_id, inst_id, upd_id) = (TaskId(711), TaskId(712), TaskId(713));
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
        for tid in [inst_id, upd_id] {
            events.push(SchedulerEvent::Item {
                task_id: tid,
                kind: "package".to_owned(),
                data: serde_json::to_value(&inst_pkg).expect("serialize inst/upd pkg"),
            });
        }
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
}

fn assert_verified_badge_a11y(badge: &gtk::Widget, name: &str) {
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
        gtk::test_accessible_has_property(badge, gtk::AccessibleProperty::Label)
            && gtk::test_accessible_has_property(badge, gtk::AccessibleProperty::Description),
        "{name}: verified badge must set AccessibleProperty::Label and Description"
    );
}

fn assert_row_verified_state(
    root: &gtk::Widget,
    source: &str,
    name: &str,
    expected: Option<bool>,
    compact: bool,
) -> (adw::ExpanderRow, Vec<gtk::Widget>) {
    let row_w = find_widget_by_name(root, &format!("pkg-row::{source}::{name}"))
        .unwrap_or_else(|| panic!("missing ExpanderRow pkg-row::{source}::{name}"));
    let row = row_w
        .clone()
        .downcast::<adw::ExpanderRow>()
        .expect("pkg-row widget must be adw::ExpanderRow");

    let mut row_labels = Vec::new();
    collect_all_labels(&row_w, &mut row_labels);
    assert!(
        find_all_matching(&row_w, |w| w.has_css_class("rpmx-verified-pill")).is_empty(),
        "{name}: .rpmx-verified-pill must be replaced by .rpmx-verified-badge"
    );
    assert!(
        !row_labels.iter().any(|l| {
            let low = l.trim().to_ascii_lowercase();
            low == "verified" || low == "[verified]"
        }),
        "{name}: row must NOT contain text Verified pill, got {row_labels:?}"
    );
    let verified_badges = find_all_matching(&row_w, |w| w.has_css_class("rpmx-verified-badge"));
    let verif_detail = find_action_row_by_title(&row_w, "Verification")
        .unwrap_or_else(|| panic!("{name}: missing Verification expanded ActionRow"));

    if expected == Some(true) {
        assert!(!verified_badges.is_empty(), "{name}: expected badge");
        for badge in &verified_badges {
            assert_verified_badge_a11y(badge, name);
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
        let title_bounds = title_lbl.compute_bounds(&row_w).expect("title bounds");
        let badge_bounds = header_badge.compute_bounds(&row_w).expect("badge bounds");
        #[allow(clippy::cast_precision_loss)]
        let row_w_px = row_w.width() as f32;
        assert!(
            badge_bounds.x() >= title_bounds.x()
                && badge_bounds.x() + badge_bounds.width() <= row_w_px + 0.5,
            "{name}: header badge {badge_bounds:?} out of bounds for row width {row_w_px}"
        );
        assert_eq!(
            verif_detail.subtitle().as_deref(),
            Some("Verified publisher or official distribution repository")
        );
        assert_ne!(
            find_all_matching(verif_detail.upcast_ref(), |w| {
                w.has_css_class("rpmx-verified-badge")
            }),
            Vec::<gtk::Widget>::new()
        );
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
        assert_eq!(verif_detail.subtitle().as_deref(), Some(expected_sub));
    }
    if compact {
        let sub = row.subtitle().to_string();
        assert!(
            !sub.contains("Verified • "),
            "{name}: compact subtitle must NOT prefix 'Verified • ', got: {sub}"
        );
    }
    (row, verified_badges)
}

fn assert_compact_longver_badge_fits(root: &gtk::Widget, width_tag: &str, tab: ViewTab) {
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
    .unwrap_or_else(|| panic!("{width_tag} longver title gtk::Label"));
    let long_badge = find_all_matching(long_row.upcast_ref(), |w| {
        w.has_css_class("rpmx-verified-badge")
    })
    .into_iter()
    .find(|b| b.parent() == long_title_lbl.parent())
    .unwrap_or_else(|| panic!("{width_tag} header verified badge"));
    #[allow(clippy::cast_precision_loss)]
    let long_row_w = long_row.width() as f32;
    assert!(
        long_badge
            .compute_bounds(&long_row)
            .is_some_and(|b| b.width() > 0.0 && b.x() + b.width() <= long_row_w + 0.5),
        "{width_tag} {tab:?}: header verified badge must fit cleanly within row bounds"
    );
}

fn verify_m3_f14_desktop(base_dir: &Path, icon_dir: &Path, scheduler: &Arc<ExecutionScheduler>) {
    let (desk_ctrl, desk_win) = launch_app_with_size(
        base_dir,
        "m3-f14-desktop",
        make_m3_f14_model(),
        Arc::clone(scheduler),
        Some(icon_dir.to_path_buf()),
        1280,
        800,
    );
    if !desk_ctrl.widgets().split_view.is_collapsed()
        && desk_ctrl.model().state().layout() == LayoutMode::Desktop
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
                assert!(inst_labels.iter().any(|l| l == "Installed"));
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
                let badge_bounds = header_badge
                    .compute_bounds(&avail_row)
                    .expect("badge bounds");
                let btn_bounds = btn.compute_bounds(&avail_row).expect("btn bounds");
                assert!(
                    badge_bounds.x() < btn_bounds.x(),
                    "{tab:?}: verified badge must sit left of '{lbl}'"
                );
            }
            assert_row_verified_state(root, "copr", "unverified-copr-pkg", Some(false), false);
            assert_row_verified_state(root, "native", "unknown-meta-pkg", None, false);
        }
    }
    close_controller(desk_ctrl, &desk_win);
}

fn verify_m3_f14_verified_search_badge(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-m3-f14");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    verify_m3_f14_desktop(base_dir, &icon_dir, &scheduler);

    let (adw_warnings, _log_guard) = install_adwaita_warning_collector();
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

    let (compact_ctrl, compact_win) = launch_app_with_size(
        base_dir,
        "m3-f14-compact-360",
        make_m3_f14_model(),
        Arc::clone(&scheduler),
        Some(icon_dir.clone()),
        360,
        700,
    );
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 2);
    flush_events(10);
    assert!(wait_for_condition(Duration::from_secs(3), || {
        compact_ctrl.widgets().split_view.is_collapsed()
            && compact_ctrl.model().state().layout() == LayoutMode::Compact
            && compact_win.width() <= 360
    }));
    for tab in [ViewTab::Browse, ViewTab::Installed, ViewTab::Updates] {
        compact_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(10);
        let content_box = compact_ctrl.widgets().content_box.clone();
        let root = content_box.upcast_ref();
        assert_row_verified_state(root, "flatpak", "verified-installed-app", Some(true), true);
        assert_row_verified_state(root, "native", "verified-avail-pkg", Some(true), true);
        assert_row_verified_state(root, "copr", "unverified-copr-pkg", Some(false), true);
        assert_row_verified_state(root, "native", "unknown-meta-pkg", None, true);
        assert_compact_longver_badge_fits(root, "360x700", tab);
        let (split_min_w, _, _, _) = compact_ctrl
            .widgets()
            .split_view
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(split_min_w <= 360);
    }
    close_controller(compact_ctrl, &compact_win);
    gtk_settings.set_gtk_xft_dpi(orig_dpi);
    flush_events(6);

    let (phone_ctrl, phone_win) = launch_app_with_size(
        base_dir,
        "m3-f14-compact-320",
        make_m3_f14_model(),
        scheduler,
        Some(icon_dir),
        320,
        700,
    );
    assert!(wait_for_condition(Duration::from_secs(3), || {
        phone_ctrl.widgets().split_view.is_collapsed()
            && phone_ctrl.model().state().layout() == LayoutMode::Compact
            && phone_win.width() <= 360
    }));
    for tab in [ViewTab::Browse, ViewTab::Installed, ViewTab::Updates] {
        phone_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(10);
        assert_compact_longver_badge_fits(
            phone_ctrl.widgets().content_box.upcast_ref(),
            "320x700",
            tab,
        );
        let (content_min_w, _, _, _) = phone_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(content_min_w <= 320);
    }
    close_controller(phone_ctrl, &phone_win);

    let captured = adw_warnings.lock().expect("adw_warnings");
    assert!(
        captured.is_empty(),
        "Zero Adwaita-WARNING overflows expected across M3 compact checks, captured: {captured:?}"
    );
}

fn assert_button_single_line(root: &gtk::Widget, label: &str, ctx: &str) -> gtk::Button {
    let btn = find_button_by_label(root, label)
        .unwrap_or_else(|| panic!("{ctx}: missing button '{label}'"));
    let lbl = btn
        .child()
        .and_downcast::<gtk::Label>()
        .unwrap_or_else(|| panic!("{ctx}: button '{label}' has no GtkLabel child"));
    assert!(!lbl.wraps(), "{ctx}: button '{label}' must not wrap");
    assert_eq!(
        lbl.layout().line_count(),
        1,
        "{ctx}: button '{label}' must render on 1 line (lines={})",
        lbl.layout().line_count()
    );
    btn
}

fn verify_f2_desktop_single_line_buttons(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-f2");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "f2-config",
        seed_demo_model(&icon_dir),
        scheduler,
        Some(icon_dir),
        1280,
        800,
    );
    flush_events(4);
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
        assert_button_single_line(content.upcast_ref(), label, "F2");
    }
    for (tab, labels) in [
        (ViewTab::Updates, &["Update All", "Check Again"][..]),
        (ViewTab::Sources, &["Add Source"][..]),
        (
            ViewTab::Activity,
            &["Diagnostics & Feedback", "Refresh History"][..],
        ),
    ] {
        ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(8);
        for label in labels {
            assert_button_single_line(content.upcast_ref(), label, "F2");
        }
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
        ("sources", &["Reset Sources to Defaults"][..]),
        ("appearance", &["Reset Appearance to Defaults"][..]),
        (
            "updates",
            &[
                "Choose Folder…",
                "Enable Timer",
                "Reset Updates to Defaults",
            ][..],
        ),
        (
            "advanced",
            &[
                "Clear Cache",
                "Export Config…",
                "Import Config…",
                "Reset Advanced to Defaults",
            ][..],
        ),
    ] {
        prefs.set_visible_page_name(page);
        flush_events(6);
        for label in labels {
            assert_button_single_line(prefs.upcast_ref(), label, "F2");
        }
    }
    close_visible_dialog(&win);
    close_controller(ctrl, &win);
}

fn verify_f2_narrow_row_suffix_buttons_no_midword_wrap(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-f2-narrow");
    let _ = fs::create_dir_all(&icon_dir);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "f2-narrow-config",
        seed_demo_model(&icon_dir),
        Arc::clone(&scheduler),
        Some(icon_dir),
        340,
        700,
    );
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            ctrl.widgets().split_view.is_collapsed()
                && win.width() > 0
                && win.width() <= 360
                && ctrl.model().state().layout() == LayoutMode::Compact
        }),
        "F2 narrow window failed Compact mode <=360px (width={})",
        win.width()
    );
    flush_events(10);

    let content = ctrl.widgets().content_box.clone();
    let manage_btn = assert_button_single_line(content.upcast_ref(), "Manage", "F2 narrow");
    assert!(manage_btn.height() <= 44);

    for label in ["System Upgrade", "Check Updates", "Browse Packages"] {
        let btn = find_button_by_label(content.upcast_ref(), label)
            .unwrap_or_else(|| panic!("F2 narrow: missing CTA button '{label}'"));
        let lbl = btn
            .child()
            .and_downcast::<gtk::Label>()
            .unwrap_or_else(|| panic!("F2 narrow: CTA button '{label}' has no GtkLabel"));
        assert_eq!(lbl.wrap_mode(), gtk::pango::WrapMode::Word);
    }

    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    flush_events(10);
    let inst_btn = assert_button_single_line(content.upcast_ref(), "Install", "F2 narrow");
    assert!(inst_btn.height() <= 44);

    let cfg_snap = ctrl.model().state().config().clone();
    let draft = simple_confirm_draft(
        TaskId(199),
        "install",
        "native",
        "ripgrep",
        Some("14.1.0"),
        "Install ripgrep",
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
            assert_ne!(lbl.wrap_mode(), gtk::pango::WrapMode::WordChar);
            assert_eq!(lbl.layout().line_count(), 1);
        }
        close_visible_dialog(&win);
    }
    close_controller(ctrl, &win);
}

fn assert_f3_system_widgets_and_colors(content: &gtk::Widget, f3_theme: &gtk::IconTheme) -> f32 {
    let hero = find_all_matching(content, |w| w.has_css_class("rpmx-hero-card"))
        .into_iter()
        .next()
        .expect("hero card");
    assert!(hero.has_css_class("card"));
    let hero_fg = hero.color();
    assert!((hero_fg.green() - 0.8).abs() < 0.05 && hero_fg.red() < 0.25);

    let strip = find_all_matching(content, |w| w.has_css_class("rpmx-stat-strip"))
        .into_iter()
        .next()
        .expect("stat strip");
    assert!(strip.has_css_class("card"));

    let stat_cell = find_all_matching(content, |w| w.has_css_class("rpmx-stat-cell"))
        .into_iter()
        .next()
        .expect("stat cell");
    assert!(stat_cell.has_css_class("flat"));
    let cell_fg = stat_cell.color();
    assert!(cell_fg.blue() > 0.85 && cell_fg.red() < 0.3);

    let accent_stat = find_all_matching(content, |w| w.has_css_class("rpmx-stat-value-accent"))
        .into_iter()
        .next()
        .expect("accent stat value");
    let accent_fg = accent_stat.color();
    assert!(accent_fg.green() > 0.55 && accent_fg.red() < 0.2);

    let stat_lbl = find_all_matching(content, |w| w.has_css_class("rpmx-stat-label"))
        .into_iter()
        .next()
        .expect("stat label");
    let stat_lbl_fg = stat_lbl.color();
    assert!(stat_lbl_fg.red() > 0.85 && stat_lbl_fg.blue() < 0.25);

    if Path::new("/usr/share/icons/Adwaita/symbolic/mimetypes").is_dir() {
        assert!(f3_theme.has_icon("application-x-addon-symbolic"));
    }
    accent_fg.blue()
}

fn verify_f3_system_theme_and_icon_adherence(base_dir: &Path) {
    struct IconThemeResetGuard(gtk::Settings, Option<String>);
    impl Drop for IconThemeResetGuard {
        fn drop(&mut self) {
            self.0.set_gtk_icon_theme_name(self.1.as_deref());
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
    let _f3_path_guard = SearchPathResetGuard(f3_theme.clone(), f3_theme.search_path());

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
    let _css_guard = TestHostCssGuard(display, host_provider);

    let mut cfg = RpmxConfig::default();
    assert_eq!(cfg.ui.theme, rpmx_core::config::UiTheme::System);
    cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Vivid;

    let mut model = seed_demo_model(&icon_dir);
    model.apply_config(cfg);
    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "f3-config",
        model,
        scheduler,
        Some(icon_dir),
        1280,
        800,
    );
    flush_events(4);

    assert_eq!(
        gtk_settings.gtk_icon_theme_name().as_deref(),
        Some("RpmxCustomTestIcons")
    );
    assert!(!win.has_css_class("rpmx-custom-accent"));

    let content = ctrl.widgets().content_box.clone();
    let accent_blue = assert_f3_system_widgets_and_colors(content.upcast_ref(), &f3_theme);

    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    flush_events(8);
    assert_eq!(
        gtk_settings.gtk_icon_theme_name().as_deref(),
        Some("RpmxCustomTestIcons")
    );

    ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    flush_events(8);
    let term_card = find_all_matching(content.upcast_ref(), |w| {
        w.has_css_class("rpmx-terminal-card")
    })
    .into_iter()
    .next()
    .expect("terminal card");
    assert!(term_card.has_css_class("card"));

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
            && (cat_fg.blue() - accent_blue).abs() > 0.2
    );
    close_controller(ctrl, &win);
}

fn verify_distro_calm_typography_and_startup_icon(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-distro-startup");
    let _ = fs::create_dir_all(&icon_dir);
    let display = gtk::gdk::Display::default().expect("gdk display");
    let theme = gtk::IconTheme::for_display(&display);
    let _search_guard = SearchPathResetGuard(theme.clone(), theme.search_path());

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
        data: serde_json::to_value(sample_test_distro(DistroFamily::OpenSuse, false))
            .expect("suse distro"),
    }]);

    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "suse-config",
        model,
        scheduler,
        Some(icon_dir),
        1280,
        800,
    );
    flush_events(4);

    assert!(win.has_css_class("rpmx-distro-theme"));
    assert_eq!(win.icon_name().as_deref(), Some(rpmx_core::APP_ID));
    assert!(theme.has_icon(rpmx_core::APP_ID));

    let accent_stat = find_all_matching(ctrl.widgets().content_box.upcast_ref(), |w| {
        w.has_css_class("rpmx-stat-value-accent")
    })
    .into_iter()
    .next()
    .expect("suse stat value accent");
    assert_neutral_rgba(
        &accent_stat.color(),
        "Tumbleweed Distro .rpmx-stat-value-accent",
    );

    let mut explicit_cfg = ctrl.model().state().config().clone();
    explicit_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(explicit_cfg)));
    flush_events(10);
    assert!(!win.has_css_class("rpmx-distro-theme"));

    let mut sys_cfg = ctrl.model().state().config().clone();
    sys_cfg.ui.theme = rpmx_core::config::UiTheme::System;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(sys_cfg)));
    flush_events(6);
    close_controller(ctrl, &win);
}

fn verify_sidebar_brand_icon_and_stale_cache_refresh(base_dir: &Path) {
    let display = gtk::gdk::Display::default().expect("gdk display");
    let theme = gtk::IconTheme::for_display(&display);
    let _guard = SearchPathResetGuard(theme.clone(), theme.search_path());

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

fn verify_f4_theme_unit_fallbacks(base_dir: &Path) -> DistroInfo {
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

    let mut fedora = sample_test_distro(DistroFamily::Fedora, false);
    fedora.version_id = Some("42".to_owned());
    "Fedora Linux 42".clone_into(&mut fedora.pretty_name);
    fedora.logo = Some("custom-distro".to_owned());
    let img_theme =
        rpmx_gui::ui::pages::distro_logo_image_with_theme(Some(&fedora), Some(&custom_theme));
    assert_eq!(img_theme.pixel_size(), 32);
    assert_eq!(img_theme.icon_name().as_deref(), Some("custom-distro"));

    let fedora_sym_only = DistroInfo {
        logo: None,
        ..fedora.clone()
    };
    let img_fedora_bundled = rpmx_gui::ui::pages::distro_logo_image_with_theme(
        Some(&fedora_sym_only),
        Some(&custom_theme),
    );
    assert_eq!(img_fedora_bundled.pixel_size(), 32);
    assert_eq!(img_fedora_bundled.storage_type(), gtk::ImageType::Paintable);
    assert!(img_fedora_bundled.paintable().is_some());

    let empty_theme = gtk::IconTheme::new();
    let empty_dir = base_dir.join("f4-empty-theme");
    fs::create_dir_all(&empty_dir).expect("mkdir empty theme");
    empty_theme.set_search_path(&[empty_dir.as_path()]);

    let opensuse = test_opensuse_distro();
    let img_suse =
        rpmx_gui::ui::pages::distro_logo_image_with_theme(Some(&opensuse), Some(&empty_theme));
    assert_eq!(img_suse.pixel_size(), 32);
    assert_eq!(img_suse.storage_type(), gtk::ImageType::Paintable);
    assert!(img_suse.paintable().is_some());

    let img_none = rpmx_gui::ui::pages::distro_logo_image_with_theme(None, Some(&empty_theme));
    assert_eq!(img_none.pixel_size(), 32);
    assert_eq!(img_none.icon_name().as_deref(), Some("computer-symbolic"));

    let mut silverblue = sample_test_distro(DistroFamily::Fedora, true);
    silverblue.version_id = Some("42".to_owned());
    "Fedora Linux 42 (Silverblue)".clone_into(&mut silverblue.pretty_name);
    silverblue
}

fn find_hero_emblem_image(root: &gtk::Widget) -> gtk::Image {
    let emblem = find_all_matching(root, |w| w.has_css_class("rpmx-hero-emblem"))
        .into_iter()
        .next()
        .expect("F4: .rpmx-hero-emblem");
    emblem
        .first_child()
        .and_downcast::<gtk::Image>()
        .expect("F4: gtk::Image inside .rpmx-hero-emblem")
}

fn verify_f4_dashboard_os_logo(base_dir: &Path) {
    let fedora_live_distro = verify_f4_theme_unit_fallbacks(base_dir);
    let icon_dir = base_dir.join("icons-f4-live");
    fs::create_dir_all(&icon_dir).expect("mkdir icons-f4-live");
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(DistroMockExecutor(fedora_live_distro.clone())),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "f4-live",
        direct_gui_model(RpmxConfig::default()),
        Arc::clone(&sched),
        Some(icon_dir),
        1024,
        720,
    );

    let content = ctrl.widgets().content_box.clone();
    let pending_img = find_hero_emblem_image(content.upcast_ref());
    assert_eq!(pending_img.pixel_size(), 32);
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
    assert_eq!(pending_img.icon_name().as_deref(), Some(pending_icon));

    let _ = submit_mock_direct(
        &sched,
        "Detect host",
        &["--output", "json", "detect"],
        Vec::new(),
    );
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
    let live_img = find_hero_emblem_image(content.upcast_ref());
    assert_eq!(live_img.pixel_size(), 32);
    assert!(
        matches!(
            live_img.icon_name().as_deref(),
            Some("fedora-logo-icon" | "distributor-logo-fedora" | "org.fedoraproject.Fedora")
        ) || live_img.paintable().is_some()
    );

    let fedora_hero =
        rpmx_gui::ui::pages::distro_logo_image_with_theme(Some(&fedora_live_distro), None);
    assert_eq!(fedora_hero.pixel_size(), 32);
    assert_eq!(fedora_hero.storage_type(), gtk::ImageType::Paintable);
    assert!(fedora_hero.paintable().is_some());
    close_controller(ctrl, &win);
}

struct F5IconFixture {
    icon_dir: PathBuf,
    apps_dir: PathBuf,
    theme_root: PathBuf,
    corrupt_flathub_cache: PathBuf,
    corrupt_https_cache: PathBuf,
    corrupt_remote_url: String,
}

fn setup_f5_icon_fixture(base_dir: &Path) -> F5IconFixture {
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
    for svg_name in [
        "corrupt-app.svg",
        "desktop-mapped-icon.svg",
        "ext-icon.svg",
        "sym-only-app-symbolic.svg",
    ] {
        fs::write(theme_apps.join(svg_name), valid_svg).expect("write theme svg");
    }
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
    let corrupt_remote_url = "https://127.0.0.1:9/corrupt-remote.png".to_owned();
    let corrupt_https_cache =
        user_cache.join(rpmx_gui::catalog::cached_icon_filename(&corrupt_remote_url));
    let truncated_png = b"\x89PNG\r\n\x1a\nTRUNCATED_BODY";
    fs::write(&corrupt_flathub_cache, truncated_png).expect("write truncated flathub png");
    fs::write(&corrupt_https_cache, truncated_png).expect("write truncated https png");

    F5IconFixture {
        icon_dir,
        apps_dir,
        theme_root,
        corrupt_flathub_cache,
        corrupt_https_cache,
        corrupt_remote_url,
    }
}

fn build_f5_browse_model(fixture: &F5IconFixture) -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig::default());
    let mut catalog = AppStreamCatalog::default();
    catalog.load_desktop_icons_from_dirs(std::slice::from_ref(&fixture.apps_dir));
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
            remote_icon: Some(fixture.corrupt_remote_url.clone()),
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
    model
}

fn verify_f5_full_color_search_icons(base_dir: &Path) {
    let fixture = setup_f5_icon_fixture(base_dir);
    let display = gtk::gdk::Display::default().expect("gdk display");
    let display_theme = gtk::IconTheme::for_display(&display);
    let _path_guard = SearchPathResetGuard(display_theme.clone(), display_theme.search_path());
    display_theme.add_search_path(&fixture.theme_root);

    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "f5-live",
        build_f5_browse_model(&fixture),
        sched,
        Some(fixture.icon_dir.clone()),
        1024,
        720,
    );
    assert!(
        ctrl.widgets().pill_btn.has_css_class("card")
            && ctrl.widgets().pill_btn.has_css_class("rpmx-pill")
    );

    let find_row_icon = |source: &str, pkg_name: &str| -> gtk::Image {
        let row_name = format!("pkg-row::{source}::{pkg_name}");
        let row = find_widget_by_name(ctrl.widgets().content_box.upcast_ref(), &row_name)
            .unwrap_or_else(|| panic!("missing row {row_name}"));
        find_all_matching(&row, |w| w.has_css_class("rpmx-icon-frame"))
            .into_iter()
            .next()
            .expect("rpmx-icon-frame")
            .first_child()
            .and_downcast::<gtk::Image>()
            .expect("gtk::Image inside rpmx-icon-frame")
    };

    assert_eq!(
        find_row_icon("native", "corrupt-app")
            .icon_name()
            .as_deref(),
        Some("corrupt-app")
    );
    assert_eq!(
        find_row_icon("native", "desktop-pkg")
            .icon_name()
            .as_deref(),
        Some("desktop-mapped-icon")
    );
    assert_eq!(
        find_row_icon("native", "ext-icon-app")
            .icon_name()
            .as_deref(),
        Some("ext-icon")
    );

    ctrl.emit(AppMsg::BrowsePage(0));
    flush_events(4);
    assert!(!fixture.corrupt_flathub_cache.exists());
    assert!(!fixture.corrupt_https_cache.exists());

    let flathub_img = find_row_icon("flatpak", "org.example.FlathubApp");
    assert_eq!(flathub_img.storage_type(), gtk::ImageType::Paintable);
    assert!(flathub_img.paintable().is_some());

    let svg_raw = find_row_icon("native", "valid-svg-app");
    assert_eq!(find_row_img_checked(&svg_raw).pixel_size(), 32);

    let png_img = find_row_icon("native", "valid-png-app");
    assert_eq!(png_img.storage_type(), gtk::ImageType::Paintable);
    assert!(png_img.paintable().is_some());

    let sym_img = find_row_icon("native", "sym-only-app");
    assert_ne!(
        sym_img.icon_name().as_deref(),
        Some("sym-only-app-symbolic")
    );

    let cli_img = find_row_icon("native", "ripgrep-cli-only");
    assert!(cli_img.icon_name().is_some_and(
        |n| n == "package-x-generic-symbolic" || n == "system-software-install-symbolic"
    ));
    close_controller(ctrl, &win);
}

fn read_clipboard_text_sync(widget: &gtk::Widget) -> Option<String> {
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
}

fn verify_r2_feedback_dialog_interactions(
    win: &adw::ApplicationWindow,
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    activity_logs: &[String],
    user_home: &str,
    fake_tok: &str,
) {
    let launched_urls: Rc<std::cell::RefCell<Vec<String>>> =
        Rc::new(std::cell::RefCell::new(Vec::new()));
    let launched_urls_cb = Rc::clone(&launched_urls);
    let fb_ctx = dialogs::FeedbackDialogContext {
        config: cfg,
        bridge: &CliBridge::MissingHostCli,
        distro,
        activity_logs,
    };
    dialogs::present_feedback_dialog_with_launcher(win, &fb_ctx, move |_dlg, url, done| {
        launched_urls_cb.borrow_mut().push(url.to_owned());
        done(Err("No browser handler configured".to_owned()));
    });
    flush_events(8);

    let fb_dlg = win.visible_dialog().expect("Feedback dialog visible");
    assert!(find_button_by_label(fb_dlg.upcast_ref(), "Export Redacted Logs").is_none());
    let copy_btn = find_button_by_label(fb_dlg.upcast_ref(), "Copy Redacted Bundle")
        .expect("Copy Redacted Bundle");
    let save_btn = find_button_by_label(fb_dlg.upcast_ref(), "Save Redacted Bundle…")
        .expect("Save Redacted Bundle…");
    let open_btn =
        find_button_by_label(fb_dlg.upcast_ref(), "Open on GitHub").expect("Open on GitHub");
    let copy_url_btn =
        find_button_by_label(fb_dlg.upcast_ref(), "Copy Issue URL").expect("Copy Issue URL");
    assert!(!copy_url_btn.is_visible());

    let expander =
        find_first_typed::<gtk::Expander>(fb_dlg.upcast_ref()).expect("Preview Expander");
    assert!(!expander.is_expanded());
    let preview_sw = find_first_scrolled_window(&expander.child().expect("expander child"))
        .expect("Preview ScrolledWindow");
    let preview_tv = find_text_view(preview_sw.upcast_ref()).expect("Preview TextView");
    assert!(!preview_tv.is_editable() && preview_tv.is_monospace() && !preview_tv.accepts_tab());

    let buf = preview_tv.buffer();
    let preview_text = buf
        .text(&buf.start_iter(), &buf.end_iter(), false)
        .to_string();
    assert!(preview_text.starts_with("# YAPA Diagnostics Report"));
    assert!(
        preview_text.contains("~/Downloads/app.rpm") && preview_text.contains("token=<REDACTED>")
    );
    assert!(
        !preview_text.contains("super_secret_pw")
            && !preview_text.contains(fake_tok)
            && !preview_text.contains(user_home)
    );

    copy_btn.emit_clicked();
    flush_events(6);
    assert_eq!(
        read_clipboard_text_sync(fb_dlg.upcast_ref()).as_deref(),
        Some(preview_text.as_str())
    );
    let mut labels = Vec::new();
    collect_all_labels(fb_dlg.upcast_ref(), &mut labels);
    assert!(labels.iter().any(|l| l.contains("Copied")));

    let tmpl_combo = find_combo_row_by_title(fb_dlg.upcast_ref(), "Category").expect("Category");
    let attach_sw =
        find_switch_row_by_title(fb_dlg.upcast_ref(), "Attach Redacted System Info and Logs")
            .expect("attach_sw");
    assert!(attach_sw.is_sensitive() && attach_sw.is_active());
    for idx in [1_u32, 2_u32] {
        tmpl_combo.set_selected(idx);
        flush_events(4);
        assert!(!attach_sw.is_sensitive() && !attach_sw.is_active());
        assert!(copy_btn.is_sensitive() && save_btn.is_sensitive());
    }
    tmpl_combo.set_selected(0);
    flush_events(4);
    assert!(attach_sw.is_sensitive() && attach_sw.is_active());

    open_btn.emit_clicked();
    flush_events(6);
    assert_eq!(win.visible_dialog().as_ref(), Some(&fb_dlg));
    assert!(copy_url_btn.is_visible());
    let mut err_labels = Vec::new();
    collect_all_labels(fb_dlg.upcast_ref(), &mut err_labels);
    assert!(
        err_labels
            .iter()
            .any(|l| l.contains("No browser handler configured"))
    );
    copy_url_btn.emit_clicked();
    flush_events(6);
    let copied_url = read_clipboard_text_sync(fb_dlg.upcast_ref()).expect("copied issue URL");
    assert!(
        copied_url.starts_with("https://github.com/aka-0x4C3DD/rpmx/issues/new?")
            && copied_url.len() <= MAX_GITHUB_URL_LEN
    );
    assert_eq!(launched_urls.borrow().as_slice(), &[copied_url]);
    close_visible_dialog(win);
}

fn verify_r2_r3_feedback_and_about_dialog(base_dir: &Path) {
    let icon_dir = base_dir.join("icons-r2-r3");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "r2-r3",
        seed_demo_model(&icon_dir),
        sched,
        Some(icon_dir),
        1024,
        720,
    );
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

    let distro = ctrl.model().state().distro().cloned();
    verify_r2_feedback_dialog_interactions(
        &win,
        &cfg,
        distro.as_ref(),
        &activity_logs,
        &user_home,
        &fake_tok,
    );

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
    assert!(
        saved_body.contains("# YAPA Diagnostics Report")
            && saved_body.contains("[INFO] saved cleanly")
    );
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

    let ndjson_line = serde_json::to_string(&EventEnvelope::now(Event::Item {
        kind: "diagnostics".to_owned(),
        data: serde_json::json!({
            "issue_url": "https://github.com/aka-0x4C3DD/rpmx/issues/new",
            "report": sample_report,
        }),
    }))
    .expect("ndjson item");
    assert!(parse_diagnostics_ndjson_output(&ndjson_line).is_err());
    dialogs::present_feedback_dialog_with_context(
        &win,
        &cfg,
        &CliBridge::MissingHostCli,
        None,
        &activity_logs,
    );
    close_visible_dialog(&win);
    close_controller(ctrl, &win);
}

fn assert_scoped_remove_plan_call(
    row: &gtk::Widget,
    win: &adw::ApplicationWindow,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
    pkg_name: &str,
    expected_scope: &str,
) -> String {
    let btn = find_button_by_label(row, "Remove").expect("row Remove button");
    assert!(gtk::test_accessible_has_property(
        &btn,
        gtk::AccessibleProperty::Label
    ));
    let expected_tip = format!("Remove {pkg_name} ({expected_scope})");
    assert_eq!(btn.tooltip_text().as_deref(), Some(expected_tip.as_str()));
    btn.emit_clicked();
    assert!(wait_for_condition(Duration::from_secs(3), || {
        !calls.lock().expect("calls lock").is_empty() && win.visible_dialog().is_some()
    }));
    let scope_flag = format!("--{expected_scope}");
    {
        let recorded = calls.lock().expect("calls lock");
        assert!(recorded[0].args.iter().any(|a| a == &scope_flag));
    }
    close_visible_dialog(win);
    calls.lock().expect("calls lock").clear();
    expected_tip
}

fn seed_dual_scope_installed_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig {
        flatpak_scope_setting: ScopeSetting::Ask,
        tarball_scope_setting: ScopeSetting::Ask,
        ..Default::default()
    });
    let inst_id = TaskId(901);
    model.set_active_installed_task(Some(inst_id));
    let mut events: Vec<SchedulerEvent> = [
        ("org.example.SharedApp", "1.0", "flatpak", "user"),
        ("org.example.SharedApp", "1.0", "flatpak", "system"),
        ("demo-tar", "2.0", "tarball", "user"),
    ]
    .into_iter()
    .map(|(name, ver, src, scope)| SchedulerEvent::Item {
        task_id: inst_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(PackageSummary {
            name: name.to_owned(),
            version: Some(ver.to_owned()),
            source: src.to_owned(),
            installed: true,
            summary: Some(format!("{scope} {src} install")),
            verified: (src == "tarball").then_some(false),
            scope: Some(scope.to_owned()),
        })
        .expect("serialize installed pkg"),
    })
    .collect();
    events.push(SchedulerEvent::Finished {
        task_id: inst_id,
        state: TaskState::Succeeded,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 3 items".to_owned()),
    });
    model.ingest_events(&events);
    model
}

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
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "dual-scope",
        seed_dual_scope_installed_model(),
        Arc::clone(&sched),
        Some(icon_dir),
        1280,
        800,
    );
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(12);

    let user_row = find_widget_by_name(win.upcast_ref(), "pkg-row::flatpak::org.example.SharedApp")
        .expect("first flatpak row");
    let sys_row = find_widget_by_name(
        win.upcast_ref(),
        "pkg-row::flatpak::org.example.SharedApp::system",
    )
    .expect("duplicate second flatpak row");
    let tb_row = find_widget_by_name(win.upcast_ref(), "pkg-row::tarball::demo-tar")
        .expect("tarball installed row");
    let row_subtext = |row: &gtk::Widget| -> String {
        find_widget_by_name(row, "pkg-row-subtext")
            .and_downcast::<gtk::Label>()
            .expect("pkg-row-subtext label")
            .text()
            .to_string()
    };
    assert!(row_subtext(&user_row).contains("Flatpak · User"));
    assert!(row_subtext(&sys_row).contains("Flatpak · System"));
    assert!(row_subtext(&tb_row).contains("Tarball · User"));

    let sys_tip =
        assert_scoped_remove_plan_call(&sys_row, &win, &calls, "org.example.SharedApp", "system");
    let user_tip =
        assert_scoped_remove_plan_call(&user_row, &win, &calls, "org.example.SharedApp", "user");
    assert_ne!(sys_tip, user_tip);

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
    assert!(find_widget_by_name(warn_dlg.upcast_ref(), "confirm-pending-reboot-warning").is_some());
    close_visible_dialog(&win);
    close_controller(ctrl, &win);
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

const HOST_DISPLAY_ENV_KEYS: [&str; 6] = [
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "WAYLAND_SOCKET",
    "AT_SPI_BUS_ADDRESS",
    "GDK_BACKEND",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayIsolationBackend {
    WaylandMutter,
    Xvfb { with_dbus: bool },
    HeadlessNoDisplay,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create_private(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create isolated gtk_widgets temp dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn should_isolate_display(
    isolated_display: Option<&str>,
    allow_host_display: Option<&str>,
) -> bool {
    isolated_display != Some("1") && allow_host_display != Some("1")
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn binary_in_path(name: &str, path_env: Option<&std::ffi::OsStr>) -> bool {
    path_env
        .is_some_and(|paths| env::split_paths(paths).any(|dir| is_executable_file(&dir.join(name))))
}

fn resolve_display_isolation_backend(
    test_wayland_script: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> DisplayIsolationBackend {
    let has_dbus = binary_in_path("dbus-run-session", path_env);
    if test_wayland_script.is_some_and(Path::is_file)
        && binary_in_path("mutter", path_env)
        && has_dbus
    {
        DisplayIsolationBackend::WaylandMutter
    } else if binary_in_path("xvfb-run", path_env) {
        DisplayIsolationBackend::Xvfb {
            with_dbus: has_dbus,
        }
    } else {
        DisplayIsolationBackend::HeadlessNoDisplay
    }
}

fn strip_host_display_env(cmd: &mut std::process::Command) {
    for key in HOST_DISPLAY_ENV_KEYS {
        cmd.env_remove(key);
    }
}

fn build_isolated_display_command(
    backend: DisplayIsolationBackend,
    test_wayland_script: &Path,
    exe: &Path,
    args: &[std::ffi::OsString],
    runtime_dir: Option<&Path>,
) -> std::process::Command {
    let mut cmd = match backend {
        DisplayIsolationBackend::WaylandMutter => {
            let mut c = std::process::Command::new("sh");
            c.arg(test_wayland_script).arg(exe).args(args);
            c
        }
        DisplayIsolationBackend::Xvfb { with_dbus } => {
            let mut c = if with_dbus {
                let mut inner = std::process::Command::new("dbus-run-session");
                inner.arg("--").arg("xvfb-run");
                inner
            } else {
                std::process::Command::new("xvfb-run")
            };
            c.args(["-a", "-s", "-screen 0 1440x900x24"])
                .arg(exe)
                .args(args);
            c.env("RPMX_ISOLATED_DISPLAY", "1")
                .env("GSK_RENDERER", "cairo");
            if let Some(dir) = runtime_dir {
                c.env("XDG_RUNTIME_DIR", dir);
            }
            c
        }
        DisplayIsolationBackend::HeadlessNoDisplay => {
            let mut c = std::process::Command::new(exe);
            c.args(args);
            c.env("RPMX_ISOLATED_DISPLAY", "1");
            if let Some(dir) = runtime_dir {
                c.env("XDG_RUNTIME_DIR", dir);
            }
            c
        }
    };
    strip_host_display_env(&mut cmd);
    cmd
}

fn run_in_isolated_display() {
    let exe = env::current_exe().expect("current_exe for gtk_widgets display isolation");
    let args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    let test_wayland =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/e2e/test-wayland.sh");
    let path_env = env::var_os("PATH");
    let backend = resolve_display_isolation_backend(Some(&test_wayland), path_env.as_deref());
    let runtime_guard = if matches!(backend, DisplayIsolationBackend::WaylandMutter) {
        None
    } else {
        Some(TempDirGuard::create_private("rpmx-gtk-runtime"))
    };
    let mut cmd = build_isolated_display_command(
        backend,
        &test_wayland,
        &exe,
        &args,
        runtime_guard.as_ref().map(TempDirGuard::path),
    );
    let status = cmd
        .status()
        .expect("spawn gtk_widgets inside isolated display");
    drop(runtime_guard);
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn part1_pkg(
    name: &str,
    version: Option<&str>,
    source: &str,
    installed: bool,
    scope: Option<&str>,
    summary: Option<&str>,
) -> PackageSummary {
    PackageSummary {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        source: source.to_owned(),
        installed,
        summary: summary.map(str::to_owned),
        verified: Some(true),
        scope: scope.map(str::to_owned),
    }
}

fn assert_trailing_track_alignment(group_widget: &gtk::Widget, ctx: &str) {
    let tracks = find_all_matching(group_widget, |w| w.has_css_class("rpmx-row-trailing-track"));
    assert!(
        tracks.len() >= 2,
        "{ctx}: expected >= 2 trailing tracks, got {}",
        tracks.len()
    );
    let track_bounds: Vec<_> = tracks
        .iter()
        .map(|t| {
            t.compute_bounds(group_widget)
                .unwrap_or_else(|| panic!("{ctx}: missing track bounds"))
        })
        .collect();
    let min_x = track_bounds
        .iter()
        .map(graphene::Rect::x)
        .fold(f32::INFINITY, f32::min);
    let max_x = track_bounds
        .iter()
        .map(graphene::Rect::x)
        .fold(f32::NEG_INFINITY, f32::max);
    let min_w = track_bounds
        .iter()
        .map(graphene::Rect::width)
        .fold(f32::INFINITY, f32::min);
    let max_w = track_bounds
        .iter()
        .map(graphene::Rect::width)
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (max_x - min_x) <= 1.0 && (max_w - min_w) <= 1.0,
        "{ctx}: trailing track misaligned x=({min_x}..{max_x}), w=({min_w}..{max_w})"
    );

    let centers = find_all_matching(group_widget, |w| w.has_css_class("rpmx-row-center-col"));
    assert_eq!(
        centers.len(),
        tracks.len(),
        "{ctx}: every trailing track must own one center column"
    );
    let center_bounds: Vec<_> = centers
        .iter()
        .map(|c| {
            c.compute_bounds(group_widget)
                .unwrap_or_else(|| panic!("{ctx}: missing center bounds"))
        })
        .collect();
    let track_right = max_x + max_w;
    assert_center_column_and_subtext_alignment(group_widget, &center_bounds, track_right, ctx);
}

fn assert_center_column_and_subtext_alignment(
    group_widget: &gtk::Widget,
    center_bounds: &[graphene::Rect],
    track_right: f32,
    ctx: &str,
) {
    let c_min_x = center_bounds
        .iter()
        .map(graphene::Rect::x)
        .fold(f32::INFINITY, f32::min);
    let c_max_x = center_bounds
        .iter()
        .map(graphene::Rect::x)
        .fold(f32::NEG_INFINITY, f32::max);
    let c_min_w = center_bounds
        .iter()
        .map(graphene::Rect::width)
        .fold(f32::INFINITY, f32::min);
    let c_max_w = center_bounds
        .iter()
        .map(graphene::Rect::width)
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (c_max_x - c_min_x) <= 1.0 && (c_max_w - c_min_w) <= 1.0,
        "{ctx}: center subtext column misaligned x=({c_min_x}..{c_max_x}), w=({c_min_w}..{c_max_w})"
    );
    let sub_centers: Vec<f32> =
        find_all_matching(group_widget, |w| w.has_css_class("rpmx-row-subtext"))
            .into_iter()
            .map(|lbl| {
                let b = lbl
                    .compute_bounds(group_widget)
                    .unwrap_or_else(|| panic!("{ctx}: missing subtext bounds"));
                b.x() + (b.width() * 0.5)
            })
            .collect();
    let s_min = sub_centers.iter().copied().fold(f32::INFINITY, f32::min);
    let s_max = sub_centers
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (s_max - s_min) <= 1.0,
        "{ctx}: subtext label center-X misaligned ({s_min}..{s_max})"
    );
    let action_rights: Vec<f32> =
        find_all_matching(group_widget, |w| w.has_css_class("rpmx-row-action-col"))
            .into_iter()
            .map(|act| {
                let target = act.first_child().unwrap_or(act);
                let b = target
                    .compute_bounds(group_widget)
                    .unwrap_or_else(|| panic!("{ctx}: missing action suffix bounds"));
                b.x() + b.width()
            })
            .collect();
    let a_min = action_rights.iter().copied().fold(f32::INFINITY, f32::min);
    let a_max = action_rights
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (a_max - a_min) <= 1.0 && (track_right - a_min).abs() <= 2.0,
        "{ctx}: action column not flush with trailing track right edge (track_right={track_right}, action_rights={a_min}..{a_max})"
    );
}

fn seed_part3_alignment_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig::default());
    let mut cat = AppStreamCatalog::default();
    cat.insert_components(vec![AppStreamComponent {
        id: "org.example.Mixed".to_owned(),
        pkgname: Some("firefox".to_owned()),
        name: "Firefox Browser".to_owned(),
        summary: Some("Browse the web cleanly across sessions".to_owned()),
        ..Default::default()
    }]);
    model.set_catalog(cat);

    let search_id = TaskId(810);
    model.begin_browse_search("app", Some(search_id));
    let mut search_events: Vec<SchedulerEvent> = [
        part1_pkg(
            "org.gnome.Done",
            Some("46.0"),
            "flatpak",
            true,
            Some("user"),
            Some("Already installed app"),
        ),
        part1_pkg(
            "ripgrep",
            Some("14.1.0"),
            "native",
            false,
            None,
            Some("Fast recursive line-oriented search tool"),
        ),
        part1_pkg("tiny", None, "copr", false, None, None),
    ]
    .into_iter()
    .map(|p| SchedulerEvent::Item {
        task_id: search_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(p).expect("browse pkg"),
    })
    .collect();
    search_events.push(SchedulerEvent::Finished {
        task_id: search_id,
        state: TaskState::Succeeded,
        staged: false,
        reboot_required: false,
        exit_code: 0,
        summary: None,
    });
    model.ingest_events(&search_events);
    seed_part3_installed_and_updates(&mut model);
    model
}

fn seed_part3_installed_and_updates(model: &mut GuiModel) {
    let inst_id = TaskId(811);
    model.set_active_installed_task(Some(inst_id));
    let mut inst_events: Vec<SchedulerEvent> = [
        part1_pkg(
            "org.example.App",
            Some("1.2"),
            "flatpak",
            true,
            Some("user"),
            Some("User Flatpak app"),
        ),
        part1_pkg(
            "org.example.Sys",
            Some("3.4"),
            "flatpak",
            true,
            Some("system"),
            Some("System Flatpak app"),
        ),
        part1_pkg(
            "Kdenlive",
            None,
            "appimage",
            true,
            Some("external"),
            Some("External AppImage (/tmp/Kdenlive.AppImage)"),
        ),
        part1_pkg("firefox", Some("128.0"), "native", true, None, None),
    ]
    .into_iter()
    .map(|p| SchedulerEvent::Item {
        task_id: inst_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(p).expect("inst pkg"),
    })
    .collect();
    inst_events.push(SchedulerEvent::Finished {
        task_id: inst_id,
        state: TaskState::Succeeded,
        staged: false,
        reboot_required: false,
        exit_code: 0,
        summary: None,
    });
    model.ingest_events(&inst_events);

    let upd_id = TaskId(812);
    model.set_active_updates_task(Some(upd_id));
    let mut upd_events: Vec<SchedulerEvent> = [
        part1_pkg(
            "firefox",
            Some("129.0"),
            "native",
            true,
            None,
            Some("Security update"),
        ),
        part1_pkg(
            "org.example.App",
            Some("1.3"),
            "flatpak",
            true,
            Some("user"),
            None,
        ),
    ]
    .into_iter()
    .map(|p| SchedulerEvent::Item {
        task_id: upd_id,
        kind: "package".to_owned(),
        data: serde_json::to_value(p).expect("upd pkg"),
    })
    .collect();
    upd_events.push(SchedulerEvent::Finished {
        task_id: upd_id,
        state: TaskState::Succeeded,
        staged: false,
        reboot_required: false,
        exit_code: 0,
        summary: None,
    });
    model.ingest_events(&upd_events);
}

fn assert_part3_installed_subtexts_and_select(
    group_widget: &gtk::Widget,
    content: &gtk::Widget,
    scale_name: &str,
) {
    let mut subtexts = Vec::new();
    for w in find_all_matching(group_widget, |w| w.has_css_class("rpmx-row-subtext")) {
        if let Ok(lbl) = w.downcast::<gtk::Label>() {
            subtexts.push(lbl.text().to_string());
        }
    }
    for expected in [
        "Flatpak · User",
        "Flatpak · System",
        "AppImage · External",
        "Native",
    ] {
        assert!(
            subtexts.iter().any(|s| s == expected),
            "{scale_name}: missing subtext '{expected}' in {subtexts:?}"
        );
    }
    let select_btn = find_widget_by_name(content, "installed-select-toggle")
        .and_downcast::<gtk::ToggleButton>()
        .expect("Select toggle");
    select_btn.set_active(true);
    flush_events(10);
    let sel_group = find_first_typed::<adw::PreferencesGroup>(content)
        .expect("Installed PreferencesGroup in select mode");
    assert_trailing_track_alignment(
        sel_group.upcast_ref(),
        &format!("{scale_name} Installed+Select"),
    );
}

fn assert_part3_desktop_scales(
    base_dir: &Path,
    icon_dir: &Path,
    sched: &Arc<ExecutionScheduler>,
    gtk_settings: &gtk::Settings,
    shots_dir: Option<&Path>,
) {
    for (scale_name, dpi, win_w, win_h) in [
        ("1x", 96 * 1024, 1280, 800),
        ("1.5x", 96 * 1024 * 3 / 2, 1280, 800),
        ("2x", 96 * 1024 * 2, 1800, 900),
    ] {
        gtk_settings.set_gtk_xft_dpi(dpi);
        let (ctrl, win) = launch_app_with_size(
            base_dir,
            &format!("part3-{scale_name}"),
            seed_part3_alignment_model(),
            Arc::clone(sched),
            Some(icon_dir.to_path_buf()),
            win_w,
            win_h,
        );
        flush_events(8);
        if scale_name == "2x" && ctrl.model().state().is_package_row_compact() {
            close_controller(ctrl, &win);
            continue;
        }
        for (tab, shot_name) in [
            (ViewTab::Browse, Some("part3-browse-align-1280.png")),
            (ViewTab::Installed, None),
            (ViewTab::Updates, Some("part3-updates-align-1280.png")),
        ] {
            ctrl.emit(AppMsg::SelectTab(tab));
            flush_events(12);
            let content_w = ctrl.widgets().content_box.clone();
            let content = content_w.upcast_ref::<gtk::Widget>();
            let group = find_first_typed::<adw::PreferencesGroup>(content)
                .unwrap_or_else(|| panic!("{scale_name} {tab:?}: missing PreferencesGroup"));
            assert_trailing_track_alignment(group.upcast_ref(), &format!("{scale_name} {tab:?}"));
            if scale_name == "1x"
                && let Some(file) = shot_name
            {
                maybe_capture_shot(shots_dir, &win, file, 1280, 800);
            }
            if tab == ViewTab::Installed {
                assert_part3_installed_subtexts_and_select(group.upcast_ref(), content, scale_name);
            }
        }
        close_controller(ctrl, &win);
    }
}

fn verify_part3_package_row_alignment_and_responsive(base_dir: &Path, shots_dir: Option<&Path>) {
    let icon_dir = base_dir.join("icons-part3");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let orig_dpi = gtk_settings.gtk_xft_dpi();
    let _dpi_guard = DpiResetGuard(gtk_settings.clone(), orig_dpi);

    assert_part3_desktop_scales(base_dir, &icon_dir, &sched, &gtk_settings, shots_dir);

    gtk_settings.set_gtk_xft_dpi(96 * 1024);
    let (med_ctrl, med_win) = launch_app_with_size(
        base_dir,
        "part3-medium",
        seed_part3_alignment_model(),
        Arc::clone(&sched),
        Some(icon_dir.clone()),
        920,
        800,
    );
    med_ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    assert!(
        wait_for_condition(Duration::from_secs(3), || {
            !find_all_matching(med_win.upcast_ref(), |w| w.has_css_class("rpmx-row-medium"))
                .is_empty()
        }),
        "920x800 (<760sp content pane) must apply .rpmx-row-medium"
    );
    assert!(!med_ctrl.model().state().is_package_row_compact());
    let med_group =
        find_first_typed::<adw::PreferencesGroup>(med_ctrl.widgets().content_box.upcast_ref())
            .expect("medium PreferencesGroup");
    assert_trailing_track_alignment(med_group.upcast_ref(), "920x800 medium desktop");
    close_controller(med_ctrl, &med_win);

    let (cmp_ctrl, cmp_win) = launch_app_with_size(
        base_dir,
        "part3-compact-320",
        seed_part3_alignment_model(),
        sched,
        Some(icon_dir),
        320,
        700,
    );
    assert!(wait_for_condition(Duration::from_secs(3), || {
        cmp_ctrl.model().state().is_package_row_compact()
    }));
    for tab in [ViewTab::Browse, ViewTab::Installed, ViewTab::Updates] {
        cmp_ctrl.emit(AppMsg::SelectTab(tab));
        flush_events(12);
        let content_w = cmp_ctrl.widgets().content_box.clone();
        let content = content_w.upcast_ref::<gtk::Widget>();
        assert!(
            find_all_matching(content, |w| w.has_css_class("rpmx-row-trailing-track")).is_empty(),
            "{tab:?} compact mode must collapse 3-column tracks"
        );
        for row in find_all_matching(content, |w| w.downcast_ref::<adw::ExpanderRow>().is_some()) {
            let exp = row.downcast::<adw::ExpanderRow>().expect("ExpanderRow");
            let sub = exp.subtitle().to_string();
            assert!(
                !sub.contains("latest"),
                "{tab:?}: placeholder 'latest' leaked in '{sub}'"
            );
            assert!(
                !sub.contains("No summary available"),
                "{tab:?}: placeholder summary leaked in '{sub}'"
            );
        }
        let (min_w, _, _, _) = cmp_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(min_w <= 320, "{tab:?}: compact min_w {min_w} exceeds 320");
        if tab == ViewTab::Browse {
            maybe_capture_shot(shots_dir, &cmp_win, "part3-browse-320.png", 360, 700);
        }
    }
    close_controller(cmp_ctrl, &cmp_win);
}

fn part1_seed_packages() -> Vec<PackageSummary> {
    vec![
        part1_pkg(
            "firefox",
            Some("128.0"),
            "native",
            true,
            None,
            Some("Web Browser"),
        ),
        part1_pkg(
            "ripgrep",
            Some("14.1"),
            "native",
            true,
            None,
            Some("Fast search CLI"),
        ),
        part1_pkg(
            "libwayland-cursor",
            Some("1.23"),
            "native",
            true,
            None,
            Some("Auto dependency"),
        ),
        part1_pkg(
            "bash",
            Some("5.2"),
            "native",
            true,
            None,
            Some("System shell"),
        ),
        part1_pkg(
            "toolbox",
            Some("0.0.99"),
            "native",
            true,
            Some("base"),
            Some("Base OS tool"),
        ),
        part1_pkg(
            "org.gnome.Calculator",
            Some("46.0"),
            "flatpak",
            true,
            Some("user"),
            Some("Calculator"),
        ),
        part1_pkg(
            "Kdenlive",
            None,
            "appimage",
            true,
            Some("external"),
            Some("External AppImage (/tmp/mock-kdenlive.AppImage)"),
        ),
        part1_pkg(
            "Obsidian",
            Some("1.6"),
            "appimage",
            true,
            Some("user"),
            Some("Adopted AppImage"),
        ),
    ]
}

fn part1_installed_meta_json() -> serde_json::Value {
    serde_json::json!({
        "user_installed_known": true,
        "user_installed_native": ["firefox", "ripgrep"],
        "protected_native": ["systemd"],
        "external_appimages": [{
            "id": "Kdenlive",
            "binary_path": "/tmp/mock-kdenlive.AppImage",
            "desktop_paths": ["/tmp/mock-kdenlive.desktop"]
        }],
        "ostree_overrides": OstreeOverridesSummary {
            layered_packages: vec!["htop".to_owned()],
            base_removals: vec!["toolbox".to_owned()],
            base_local_replacements: vec!["mesa".to_owned()],
            base_remote_replacements: Vec::new(),
            staged_pending: true,
            staged_summary: Some("Deployment staged for reboot".to_owned()),
            rollback_available: true,
        }
    })
}

fn emit_part1_installed_list(args: &[String], on_event: &mut Box<dyn FnMut(EventEnvelope) + Send>) {
    assert!(
        args.iter().any(|a| a == "--include-meta"),
        "Installed refresh must pass --include-meta: {args:?}"
    );
    on_event(EventEnvelope::now(Event::Start {
        command: "list".to_owned(),
        dry_run: false,
        elevated: false,
    }));
    for pkg in part1_seed_packages() {
        on_event(EventEnvelope::now(Event::Item {
            kind: "package".to_owned(),
            data: serde_json::to_value(pkg).expect("list pkg"),
        }));
    }
    on_event(EventEnvelope::now(Event::Item {
        kind: "installed-meta".to_owned(),
        data: part1_installed_meta_json(),
    }));
    on_event(EventEnvelope::now(Event::Done {
        ok: true,
        exit_code: 0,
        staged: false,
        reboot_required: false,
        summary: Some("Listed 8 package(s)".to_owned()),
    }));
}

fn build_part1_remove_confirm_plan(
    args: &[String],
) -> (String, String, bool, bool, Vec<PlannedChange>) {
    let spec_targets: Vec<PlannedChange> = args
        .windows(2)
        .filter(|w| w[0] == "--target-spec")
        .filter_map(|w| {
            let (lhs, pkg) = w[1].split_once('=')?;
            let src = lhs.split_once(':').map_or(lhs, |(s, _)| s);
            Some(PlannedChange {
                action: "remove".to_owned(),
                name: pkg.to_owned(),
                version: Some("1.0".to_owned()),
                source: src.to_owned(),
            })
        })
        .collect();
    if !spec_targets.is_empty() {
        let single_source = spec_targets
            .first()
            .map(|first| first.source.as_str())
            .filter(|first| spec_targets.iter().all(|c| c.source == *first))
            .map_or_else(|| "mixed".to_owned(), ToOwned::to_owned);
        return (
            "remove".to_owned(),
            single_source,
            false,
            false,
            spec_targets,
        );
    }
    let src = args
        .windows(2)
        .find(|w| w[0] == "--from")
        .map_or_else(|| "mixed".to_owned(), |w| w[1].clone());
    let targets: Vec<PlannedChange> = args
        .iter()
        .skip_while(|a| *a != "remove")
        .skip(1)
        .filter(|a| !a.starts_with('-') && **a != src)
        .map(|n| PlannedChange {
            action: "remove".to_owned(),
            name: n.clone(),
            version: Some("1.0".to_owned()),
            source: src.clone(),
        })
        .collect();
    ("remove".to_owned(), src, false, false, targets)
}

fn build_part1_confirm_plan(
    cmd: &str,
    args: &[String],
) -> (String, String, bool, bool, Vec<PlannedChange>) {
    match cmd {
        "adopt" => (
            "adopt".to_owned(),
            "appimage".to_owned(),
            false,
            false,
            vec![
                PlannedChange {
                    action: "adopt".to_owned(),
                    name: "/tmp/mock-kdenlive.AppImage".to_owned(),
                    version: None,
                    source: "appimage".to_owned(),
                },
                PlannedChange {
                    action: "adopt".to_owned(),
                    name: "/tmp/mock-kdenlive.desktop".to_owned(),
                    version: None,
                    source: "appimage".to_owned(),
                },
            ],
        ),
        "cleanup" => (
            "cleanup".to_owned(),
            "mixed".to_owned(),
            true,
            false,
            vec![PlannedChange {
                action: "remove".to_owned(),
                name: "libunused-dep".to_owned(),
                version: Some("1.0".to_owned()),
                source: "native".to_owned(),
            }],
        ),
        "ostree-override" => {
            let sub = args
                .iter()
                .skip_while(|a| *a != "ostree-override")
                .nth(1)
                .map_or("remove", String::as_str);
            let act = format!("ostree-override-{sub}");
            let target = args.last().cloned().unwrap_or_default();
            (
                act.clone(),
                "native".to_owned(),
                true,
                true,
                vec![PlannedChange {
                    action: act,
                    name: target,
                    version: None,
                    source: "native".to_owned(),
                }],
            )
        }
        _ => build_part1_remove_confirm_plan(args),
    }
}

struct Part1LifecycleExecutor {
    calls: Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
}

impl CommandExecutor for Part1LifecycleExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.calls
            .lock()
            .expect("part1 calls lock")
            .push(invocation.clone());
        let is_yes = invocation.args.iter().any(|a| a == "--yes");
        let cmd = invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && *a != "json")
            .cloned()
            .unwrap_or_default();
        if cmd == "list" && invocation.args.iter().any(|a| a == "--installed") {
            emit_part1_installed_list(&invocation.args, &mut on_event);
            return Ok(Box::new(ScriptedDummyHandle(0)));
        }
        if !is_yes
            && matches!(
                cmd.as_str(),
                "remove" | "adopt" | "cleanup" | "ostree-override"
            )
        {
            let (action, source, elevation, reboot, changes) =
                build_part1_confirm_plan(&cmd, &invocation.args);
            let summary = match action.as_str() {
                "adopt" => "Adopt external AppImage Kdenlive".to_owned(),
                "cleanup" => "Clean Unused Packages and Runtimes".to_owned(),
                _ => format!("Planned {action}"),
            };
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action,
                source,
                requires_elevation: elevation,
                reboot_required: reboot,
                summary,
                changes,
            }));
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 10,
                staged: false,
                reboot_required: false,
                summary: Some("Confirmation required".to_owned()),
            }));
            return Ok(Box::new(ScriptedDummyHandle(10)));
        }
        on_event(EventEnvelope::now(Event::Done {
            ok: true,
            exit_code: 0,
            staged: cmd == "ostree-override",
            reboot_required: cmd == "ostree-override",
            summary: Some("Done".to_owned()),
        }));
        Ok(Box::new(ScriptedDummyHandle(0)))
    }
}

fn seed_part1_lifecycle_model() -> GuiModel {
    let mut model = direct_gui_model(RpmxConfig {
        flatpak_scope_setting: ScopeSetting::User,
        tarball_scope_setting: ScopeSetting::User,
        ..Default::default()
    });
    let mut cat = AppStreamCatalog::default();
    cat.insert_components(vec![AppStreamComponent {
        id: "org.mozilla.firefox".to_owned(),
        pkgname: Some("firefox".to_owned()),
        name: "Firefox".to_owned(),
        summary: Some("Web Browser".to_owned()),
        ..Default::default()
    }]);
    model.set_catalog(cat);

    let tid = TaskId(920);
    model.set_active_installed_task(Some(tid));
    let mut events: Vec<SchedulerEvent> = part1_seed_packages()
        .into_iter()
        .map(|p| SchedulerEvent::Item {
            task_id: tid,
            kind: "package".to_owned(),
            data: serde_json::to_value(p).expect("part1 pkg"),
        })
        .collect();
    events.push(SchedulerEvent::Item {
        task_id: tid,
        kind: "installed-meta".to_owned(),
        data: part1_installed_meta_json(),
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

fn assert_part1_chips_adopt_and_trash(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    content: &gtk::Widget,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
    shots_dir: Option<&Path>,
) {
    assert_eq!(
        ctrl.model().state().installed_chip(),
        InstalledFilterChip::UserInstalled
    );
    assert!(find_widget_by_name(content, "pkg-row::native::libwayland-cursor").is_none());
    assert!(find_widget_by_name(content, "pkg-row::native::toolbox").is_none());
    assert!(find_widget_by_name(content, "pkg-row::native::ripgrep").is_some());
    maybe_capture_shot(shots_dir, win, "part1-installed-user-1280.png", 1280, 800);

    find_widget_by_name(content, "installed-chip-apps")
        .and_downcast::<gtk::ToggleButton>()
        .expect("Apps chip")
        .set_active(true);
    flush_events(10);
    assert!(find_widget_by_name(content, "pkg-row::native::ripgrep").is_none());
    assert!(find_widget_by_name(content, "pkg-row::native::firefox").is_some());

    let ext_row =
        find_widget_by_name(content, "pkg-row::appimage::Kdenlive").expect("External Kdenlive row");
    assert!(find_button_by_label(&ext_row, "Remove").is_none());
    find_button_by_label(&ext_row, "Manage with YAPA")
        .expect("Manage with YAPA")
        .emit_clicked();
    let adopt_dlg = wait_for_mapped_confirm_dialog(win);
    let dlg_root = adopt_dlg.child().expect("adopt dialog child");
    assert!(find_widget_by_name(&dlg_root, "confirm-adopt-notice").is_some());
    let adopt_confirm = find_button_by_label(&dlg_root, "Adopt").expect("Adopt button");
    maybe_capture_shot(shots_dir, win, "part1-adopt-confirm-1024.png", 1280, 800);
    adopt_confirm.emit_clicked();
    assert!(wait_for_condition(Duration::from_secs(3), || {
        calls
            .lock()
            .expect("calls")
            .iter()
            .any(|c| c.args.iter().any(|a| a == "--yes") && c.args.iter().any(|a| a == "adopt"))
    }));
    close_visible_dialog(win);
    calls.lock().expect("calls").clear();
    assert!(wait_for_condition(Duration::from_secs(3), || {
        !ctrl.model().state().is_installed_loading()
            && find_widget_by_name(content, "pkg-row::appimage::Obsidian").is_some()
    }));

    let obsidian_row =
        find_widget_by_name(content, "pkg-row::appimage::Obsidian").expect("Obsidian row");
    find_button_by_label(&obsidian_row, "Remove")
        .expect("Remove Obsidian")
        .emit_clicked();
    let obs_dlg = wait_for_mapped_confirm_dialog(win);
    let obs_root = obs_dlg.child().expect("obs dlg child");
    assert!(find_widget_by_name(&obs_root, "confirm-trash-default-notice").is_some());
    let del_sw = find_widget_by_name(&obs_root, "confirm-delete-data-switch")
        .and_downcast::<adw::SwitchRow>()
        .expect("delete-data switch");
    assert!(!del_sw.is_active());
    close_visible_dialog(win);
    calls.lock().expect("calls").clear();
}

fn assert_part1_select_batch_and_cleanup(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    content: &gtk::Widget,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
    shots_dir: Option<&Path>,
) {
    find_widget_by_name(content, "installed-chip-all")
        .and_downcast::<gtk::ToggleButton>()
        .expect("All Packages chip")
        .set_active(true);
    flush_events(10);
    let base_row = find_widget_by_name(content, "pkg-row::native::toolbox").expect("base toolbox");
    assert!(
        !find_button_by_label(&base_row, "Base Image")
            .expect("Base Image btn")
            .is_sensitive()
    );
    let prot_row = find_widget_by_name(content, "pkg-row::native::bash").expect("protected bash");
    assert!(
        !find_button_by_label(&prot_row, "Protected")
            .expect("Protected btn")
            .is_sensitive()
    );
    let all_group = find_first_typed::<adw::PreferencesGroup>(content).expect("All Packages group");
    assert_trailing_track_alignment(
        all_group.upcast_ref(),
        "Part 1 All Packages mixed-button rows",
    );
    maybe_capture_shot(
        shots_dir,
        win,
        "part1-installed-all-ostree-1280.png",
        1280,
        800,
    );

    assert!(find_widget_by_name(content, "installed-batch-bar").is_none());
    let sel_toggle = find_widget_by_name(content, "installed-select-toggle")
        .and_downcast::<gtk::ToggleButton>()
        .expect("Select toggle");
    assert!(!sel_toggle.is_active());
    sel_toggle.set_active(true);
    flush_events(10);
    assert!(find_widget_by_name(content, "installed-batch-bar").is_some());
    assert!(
        !find_widget_by_name(content, "installed-remove-selected-btn")
            .expect("Remove Selected")
            .is_sensitive()
    );
    for ineligible in [
        "installed-select::native::bash::default",
        "installed-select::native::toolbox::base",
        "installed-select::appimage::Kdenlive::external",
    ] {
        assert!(
            !find_widget_by_name(content, ineligible)
                .expect(ineligible)
                .is_sensitive()
        );
    }
    find_widget_by_name(content, "installed-select::native::firefox::default")
        .and_downcast::<gtk::CheckButton>()
        .expect("firefox check")
        .set_active(true);
    find_widget_by_name(
        content,
        "installed-select::flatpak::org.gnome.Calculator::user",
    )
    .and_downcast::<gtk::CheckButton>()
    .expect("Calc check")
    .set_active(true);
    flush_events(8);
    maybe_capture_shot(shots_dir, win, "part1-installed-select-1280.png", 1280, 800);
    let ready_batch_btn = find_widget_by_name(content, "installed-remove-selected-btn")
        .and_downcast::<gtk::Button>()
        .expect("updated Remove Selected button");
    assert!(ready_batch_btn.is_sensitive());
    ready_batch_btn.emit_clicked();
    let batch_dlg = wait_for_mapped_confirm_dialog(win);
    let batch_root = batch_dlg.child().expect("batch dlg child");
    find_button_by_label(&batch_root, "Remove")
        .expect("confirm Remove")
        .emit_clicked();
    assert!(wait_for_condition(Duration::from_secs(3), || {
        calls.lock().expect("calls").iter().any(|c| {
            c.args.iter().any(|a| a == "--yes")
                && c.args
                    .windows(2)
                    .any(|w| w[0] == "--target-spec" && w[1] == "native=firefox")
                && c.args
                    .windows(2)
                    .any(|w| w[0] == "--target-spec" && w[1] == "flatpak:user=org.gnome.Calculator")
        })
    }));
    close_visible_dialog(win);
    assert!(wait_for_condition(Duration::from_secs(3), || {
        !ctrl.model().state().is_installed_select_mode()
    }));
    calls.lock().expect("calls").clear();
    assert_part1_clean_unused(ctrl, win, content, calls);
}

fn assert_part1_clean_unused(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    content: &gtk::Widget,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
) {
    find_button_by_label(content, "Clean Unused")
        .expect("Clean Unused")
        .emit_clicked();
    let clean_dlg = wait_for_mapped_confirm_dialog(win);
    let clean_root = clean_dlg.child().expect("clean dlg");
    find_button_by_label(&clean_root, "Clean Unused")
        .expect("confirm Clean Unused")
        .emit_clicked();
    assert!(wait_for_condition(Duration::from_secs(3), || {
        calls
            .lock()
            .expect("calls")
            .iter()
            .any(|c| c.args.iter().any(|a| a == "--yes") && c.args.iter().any(|a| a == "cleanup"))
    }));
    close_visible_dialog(win);
    assert!(wait_for_condition(Duration::from_secs(3), || {
        !ctrl.model().state().is_installed_loading()
    }));
    calls.lock().expect("calls").clear();
}

fn assert_part1_ostree_overrides(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    content: &gtk::Widget,
    calls: &Arc<std::sync::Mutex<Vec<CommandInvocation>>>,
) {
    for (entry_name, val, btn_label, expected_subcmd) in [
        (
            "ostree-override-remove-entry",
            "firefox",
            "Override Remove",
            "remove",
        ),
        (
            "ostree-override-replace-entry",
            "/tmp/custom.rpm",
            "Override Replace",
            "replace",
        ),
        (
            "ostree-override-reset-entry",
            "toolbox",
            "Reset Override",
            "reset",
        ),
    ] {
        assert!(wait_for_condition(Duration::from_secs(3), || {
            !ctrl.model().state().is_installed_loading()
                && find_widget_by_name(content, "ostree-base-overrides-expander").is_some()
        }));
        let exp = find_widget_by_name(content, "ostree-base-overrides-expander")
            .and_downcast::<adw::ExpanderRow>()
            .expect("ostree expander");
        assert!(find_widget_by_name(exp.upcast_ref(), "ostree-staged-warning-row").is_some());
        exp.set_expanded(true);
        flush_events(6);
        let entry = find_widget_by_name(exp.upcast_ref(), entry_name)
            .and_downcast::<adw::EntryRow>()
            .unwrap_or_else(|| panic!("missing {entry_name}"));
        entry.set_text(val);
        find_button_by_label(exp.upcast_ref(), btn_label)
            .unwrap_or_else(|| panic!("missing {btn_label}"))
            .emit_clicked();
        let ovr_dlg = wait_for_mapped_confirm_dialog(win);
        let ovr_root = ovr_dlg.child().expect("ovr dlg");
        find_button_by_label(&ovr_root, btn_label)
            .unwrap_or_else(|| panic!("confirm {btn_label}"))
            .emit_clicked();
        assert!(wait_for_condition(Duration::from_secs(3), || {
            calls.lock().expect("calls").iter().any(|c| {
                c.args.iter().any(|a| a == "--yes")
                    && c.args.iter().any(|a| a == "ostree-override")
                    && c.args.iter().any(|a| a == expected_subcmd)
            })
        }));
        close_visible_dialog(win);
        calls.lock().expect("calls").clear();
    }
}

fn verify_part1_installed_lifecycle_ui(base_dir: &Path, shots_dir: Option<&Path>) {
    let icon_dir = base_dir.join("icons-part1");
    let _ = fs::create_dir_all(&icon_dir);
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(Part1LifecycleExecutor {
            calls: Arc::clone(&calls),
        }),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "part1-lifecycle",
        seed_part1_lifecycle_model(),
        sched,
        Some(icon_dir.clone()),
        1280,
        800,
    );
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    flush_events(12);
    let content_w = ctrl.widgets().content_box.clone();
    let content = content_w.upcast_ref::<gtk::Widget>();

    assert_part1_chips_adopt_and_trash(&ctrl, &win, content, &calls, shots_dir);
    assert_part1_select_batch_and_cleanup(&ctrl, &win, content, &calls, shots_dir);
    assert_part1_ostree_overrides(&ctrl, &win, content, &calls);
    close_controller(ctrl, &win);

    if shots_dir.is_some() {
        let c_sched = Arc::new(ExecutionScheduler::new(
            Arc::new(MockUiExecutor),
            SchedulerConfig::default(),
        ));
        let (c_ctrl, c_win) = launch_app_with_size(
            base_dir,
            "part1-compact-320",
            seed_part1_lifecycle_model(),
            c_sched,
            Some(icon_dir),
            320,
            700,
        );
        c_ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
        flush_events(12);
        let (min_w, _, _, _) = c_ctrl
            .widgets()
            .content_box
            .measure(gtk::Orientation::Horizontal, -1);
        assert!(min_w <= 320, "Part 1 compact min_w {min_w} exceeds 320");
        maybe_capture_shot(shots_dir, &c_win, "part1-installed-320.png", 320, 700);
        close_controller(c_ctrl, &c_win);
    }
}

fn run_xdg_isolated_reexec() {
    let _display_lock = acquire_display_test_lock();
    let iso_guard = TempDirGuard::create_private("rpmx-gtk-iso");
    let iso_dir = iso_guard.path();
    let cache_dir = iso_dir.join("cache");
    let config_dir = iso_dir.join("config");
    let gtk4_dir = config_dir.join("gtk-4.0");
    let data_dir = iso_dir.join("data");
    let state_dir = iso_dir.join("state");
    for d in [&cache_dir, &gtk4_dir, &data_dir, &state_dir] {
        let _ = fs::create_dir_all(d);
    }
    let visual_mode =
        env::var_os("RPMX_SHOTS_DIR").is_some() || env::var_os("RPMX_VISUAL_ONLY").is_some();
    let settings_ini = if visual_mode {
        "[Settings]\ngtk-enable-animations=0\ngtk-cursor-blink=0\ngtk-overlay-scrolling=0\ngtk-font-name=DejaVu Sans 10\ngtk-decoration-layout=:close\n"
    } else {
        "[Settings]\ngtk-enable-animations=0\n"
    };
    let _ = fs::write(gtk4_dir.join("settings.ini"), settings_ini);
    let exe = env::current_exe().expect("current_exe for gtk_widgets isolation");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(env::args_os().skip(1))
        .env("RPMX_GTK_TEST_ISOLATED", "1")
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_STATE_HOME", &state_dir);
    if visual_mode {
        cmd.env("GSETTINGS_BACKEND", "memory")
            .env("GTK_A11Y", "none");
    }
    let status = cmd.status().expect("spawn isolated gtk_widgets");
    drop(iso_guard);
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn assert_isolated_child_env_and_no_display() {
    for key in HOST_DISPLAY_ENV_KEYS {
        assert!(
            env::var_os(key).is_none(),
            "host display env var {key} leaked into isolated gtk_widgets child"
        );
    }
    assert_eq!(env::var("RPMX_ISOLATED_DISPLAY").as_deref(), Ok("1"));
    assert_eq!(env::var("RPMX_GTK_TEST_ISOLATED").as_deref(), Ok("1"));
    let runtime_dir = env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    assert_ne!(
        runtime_dir, "/tmp/host-runtime-leak",
        "host XDG_RUNTIME_DIR leaked into isolated gtk_widgets child"
    );
    assert!(
        gtk::init().is_err() || gtk::gdk::Display::default().is_none(),
        "host display must not be reachable in isolated headless fallback"
    );
}

fn write_dummy_exec(dir: &Path, name: &str) {
    let path = dir.join(name);
    fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write dummy executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("chmod dummy executable");
    }
}

fn assert_cmd_strips_host_env(cmd: &std::process::Command) {
    let envs: Vec<_> = cmd.get_envs().collect();
    for key in HOST_DISPLAY_ENV_KEYS {
        let key_os = std::ffi::OsStr::new(key);
        assert!(
            envs.iter().any(|(k, v)| *k == key_os && v.is_none()),
            "isolated command must explicitly env_remove {key}"
        );
    }
}

fn assert_cmd_env_equals(cmd: &std::process::Command, key: &str, expected: &std::ffi::OsStr) {
    let key_os = std::ffi::OsStr::new(key);
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == key_os && v == Some(expected)),
        "isolated command must set {key}={}",
        expected.to_string_lossy()
    );
}

fn verify_backend_resolution(script: &Path, probe_root: &Path) {
    assert!(should_isolate_display(None, None));
    assert!(should_isolate_display(Some("0"), None));
    assert!(!should_isolate_display(Some("1"), None));
    assert!(!should_isolate_display(None, Some("1")));

    let mutter_bin = probe_root.join("mutter-bin");
    let xvfb_dbus_bin = probe_root.join("xvfb-dbus-bin");
    let xvfb_only_bin = probe_root.join("xvfb-only-bin");
    let empty_bin = probe_root.join("empty-bin");
    for d in [&mutter_bin, &xvfb_dbus_bin, &xvfb_only_bin, &empty_bin] {
        fs::create_dir_all(d).expect("mkdir probe bin");
    }
    write_dummy_exec(&mutter_bin, "mutter");
    write_dummy_exec(&mutter_bin, "dbus-run-session");
    write_dummy_exec(&xvfb_dbus_bin, "xvfb-run");
    write_dummy_exec(&xvfb_dbus_bin, "dbus-run-session");
    write_dummy_exec(&xvfb_only_bin, "xvfb-run");

    assert_eq!(
        resolve_display_isolation_backend(Some(script), Some(mutter_bin.as_os_str())),
        DisplayIsolationBackend::WaylandMutter
    );
    assert_eq!(
        resolve_display_isolation_backend(None, Some(mutter_bin.as_os_str())),
        DisplayIsolationBackend::HeadlessNoDisplay
    );
    assert_eq!(
        resolve_display_isolation_backend(Some(script), Some(xvfb_dbus_bin.as_os_str())),
        DisplayIsolationBackend::Xvfb { with_dbus: true }
    );
    assert_eq!(
        resolve_display_isolation_backend(Some(script), Some(xvfb_only_bin.as_os_str())),
        DisplayIsolationBackend::Xvfb { with_dbus: false }
    );
    assert_eq!(
        resolve_display_isolation_backend(Some(script), Some(empty_bin.as_os_str())),
        DisplayIsolationBackend::HeadlessNoDisplay
    );
}

fn verify_wayland_and_headless_commands(
    script: &Path,
    exe: &Path,
    args: &[std::ffi::OsString],
    runtime: &Path,
) {
    let wayland_cmd = build_isolated_display_command(
        DisplayIsolationBackend::WaylandMutter,
        script,
        exe,
        args,
        None,
    );
    assert_eq!(wayland_cmd.get_program(), std::ffi::OsStr::new("sh"));
    assert_eq!(
        wayland_cmd.get_args().collect::<Vec<_>>(),
        vec![
            script.as_os_str(),
            exe.as_os_str(),
            std::ffi::OsStr::new("--nocapture")
        ]
    );
    assert_cmd_strips_host_env(&wayland_cmd);

    let headless_cmd = build_isolated_display_command(
        DisplayIsolationBackend::HeadlessNoDisplay,
        script,
        exe,
        args,
        Some(runtime),
    );
    assert_eq!(headless_cmd.get_program(), exe.as_os_str());
    assert_cmd_strips_host_env(&headless_cmd);
    assert_cmd_env_equals(
        &headless_cmd,
        "RPMX_ISOLATED_DISPLAY",
        std::ffi::OsStr::new("1"),
    );
    assert_cmd_env_equals(&headless_cmd, "XDG_RUNTIME_DIR", runtime.as_os_str());
}

fn verify_xvfb_commands(script: &Path, exe: &Path, args: &[std::ffi::OsString], runtime: &Path) {
    let xvfb_dbus_cmd = build_isolated_display_command(
        DisplayIsolationBackend::Xvfb { with_dbus: true },
        script,
        exe,
        args,
        Some(runtime),
    );
    assert_eq!(
        xvfb_dbus_cmd.get_program(),
        std::ffi::OsStr::new("dbus-run-session")
    );
    assert_eq!(
        xvfb_dbus_cmd.get_args().collect::<Vec<_>>(),
        vec![
            std::ffi::OsStr::new("--"),
            std::ffi::OsStr::new("xvfb-run"),
            std::ffi::OsStr::new("-a"),
            std::ffi::OsStr::new("-s"),
            std::ffi::OsStr::new("-screen 0 1440x900x24"),
            exe.as_os_str(),
            std::ffi::OsStr::new("--nocapture"),
        ]
    );
    assert_cmd_strips_host_env(&xvfb_dbus_cmd);
    assert_cmd_env_equals(
        &xvfb_dbus_cmd,
        "RPMX_ISOLATED_DISPLAY",
        std::ffi::OsStr::new("1"),
    );
    assert_cmd_env_equals(
        &xvfb_dbus_cmd,
        "GSK_RENDERER",
        std::ffi::OsStr::new("cairo"),
    );
    assert_cmd_env_equals(&xvfb_dbus_cmd, "XDG_RUNTIME_DIR", runtime.as_os_str());

    let xvfb_only_cmd = build_isolated_display_command(
        DisplayIsolationBackend::Xvfb { with_dbus: false },
        script,
        exe,
        args,
        Some(runtime),
    );
    assert_eq!(
        xvfb_only_cmd.get_program(),
        std::ffi::OsStr::new("xvfb-run")
    );
    assert_cmd_strips_host_env(&xvfb_only_cmd);
}

fn verify_isolation_command_builder() {
    let tmp = TempDirGuard::create_private("rpmx-gtk-iso-unit");
    let script = tmp.path().join("test-wayland.sh");
    fs::write(&script, "#!/bin/sh\nexit 0\n").expect("write dummy script");
    let runtime = tmp.path().join("runtime");
    let exe = Path::new("/tmp/fake-gtk-widgets");
    let args = [std::ffi::OsString::from("--nocapture")];
    verify_backend_resolution(&script, tmp.path());
    verify_wayland_and_headless_commands(&script, exe, &args, &runtime);
    verify_xvfb_commands(&script, exe, &args, &runtime);
}

fn verify_headless_reexec_blocks_host_display() {
    let exe = env::current_exe().expect("current_exe for isolation verification");
    let out = std::process::Command::new(exe)
        .arg("--verify-isolated-child")
        .env("PATH", "")
        .env_remove("RPMX_ISOLATED_DISPLAY")
        .env_remove("RPMX_ALLOW_HOST_DISPLAY")
        .env_remove("RPMX_REQUIRE_DISPLAY")
        .env_remove("RPMX_GTK_TEST_ISOLATED")
        .env("WAYLAND_DISPLAY", "host-wayland-leak")
        .env("DISPLAY", ":99")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/host-dbus-leak")
        .env("WAYLAND_SOCKET", "host-socket-leak")
        .env("AT_SPI_BUS_ADDRESS", "unix:path=/tmp/host-atspi-leak")
        .env("GDK_BACKEND", "wayland")
        .env("XDG_RUNTIME_DIR", "/tmp/host-runtime-leak")
        .output()
        .expect("run headless isolation verification child");
    assert!(
        out.status.success(),
        "isolated headless re-exec verification failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn verify_display_isolation_guards() {
    verify_isolation_command_builder();
    verify_headless_reexec_blocks_host_display();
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

fn init_live_display_or_skip() -> bool {
    if gtk::init().is_err() || gtk::gdk::Display::default().is_none() || adw::init().is_err() {
        assert!(
            env::var_os("RPMX_REQUIRE_DISPLAY").is_none(),
            "RPMX_REQUIRE_DISPLAY is set, but libadwaita failed to initialize a display"
        );
        eprintln!("skipping gtk_widgets live display checks (no Wayland/X11 socket reachable)");
        return false;
    }
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_enable_animations(false);
    }
    true
}

struct VisualSettingsGuard {
    settings: gtk::Settings,
    font_name: Option<String>,
    icon_theme: Option<String>,
    decoration_layout: Option<String>,
    animations: bool,
    cursor_blink: bool,
    overlay_scrolling: bool,
    dpi: i32,
}

impl VisualSettingsGuard {
    fn enter_deterministic() -> Self {
        let settings = gtk::Settings::default().expect("gtk::Settings");
        let guard = Self {
            font_name: settings.gtk_font_name().map(|s| s.to_string()),
            icon_theme: settings.gtk_icon_theme_name().map(|s| s.to_string()),
            decoration_layout: settings.gtk_decoration_layout().map(|s| s.to_string()),
            animations: settings.is_gtk_enable_animations(),
            cursor_blink: settings.is_gtk_cursor_blink(),
            overlay_scrolling: settings.is_gtk_overlay_scrolling(),
            dpi: settings.gtk_xft_dpi(),
            settings,
        };
        guard.settings.set_gtk_enable_animations(false);
        guard.settings.set_gtk_cursor_blink(false);
        guard.settings.set_gtk_overlay_scrolling(false);
        guard.settings.set_gtk_font_name(Some("DejaVu Sans 10"));
        guard.settings.set_gtk_icon_theme_name(Some("Adwaita"));
        guard.settings.set_gtk_decoration_layout(Some(":close"));
        guard.settings.set_gtk_xft_dpi(96 * 1024);
        guard
    }
}

impl Drop for VisualSettingsGuard {
    fn drop(&mut self) {
        self.settings.set_gtk_font_name(self.font_name.as_deref());
        self.settings
            .set_gtk_icon_theme_name(self.icon_theme.as_deref());
        self.settings
            .set_gtk_decoration_layout(self.decoration_layout.as_deref());
        self.settings.set_gtk_enable_animations(self.animations);
        self.settings.set_gtk_cursor_blink(self.cursor_blink);
        self.settings
            .set_gtk_overlay_scrolling(self.overlay_scrolling);
        self.settings.set_gtk_xft_dpi(self.dpi);
    }
}

fn capture_visual_shot(
    shots_dir: Option<&Path>,
    win: &adw::ApplicationWindow,
    scenario: &str,
    width: i32,
    height: i32,
) {
    win.set_default_size(width, height);
    let _ = wait_for_condition(Duration::from_secs(2), || {
        win.width() == width && win.height() == height
    });
    flush_events(12);
    if let Some(sd) = shots_dir {
        capture_png(
            win.upcast_ref(),
            &sd.join(format!("{scenario}.png")),
            width,
            height,
        );
    }
}

fn seed_visual_matrix_model(icon_dir: &Path) -> GuiModel {
    let mut model = seed_demo_model(icon_dir);
    let mut cfg = model.config().clone();
    cfg.ui.theme = rpmx_core::config::UiTheme::Cobalt;
    cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Subtle;
    model.apply_config(cfg);
    model
}

fn run_high_contrast_capture_child(shots_dir: Option<&Path>) {
    let exe = env::current_exe().expect("current_exe for high contrast");
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--capture-high-contrast")
        .env("ADW_DEBUG_HIGH_CONTRAST", "1")
        .env("RPMX_ISOLATED_DISPLAY", "1")
        .env("RPMX_GTK_TEST_ISOLATED", "1")
        .env("GSETTINGS_BACKEND", "memory")
        .env("GTK_A11Y", "none");
    if let Some(sd) = shots_dir {
        cmd.arg(sd);
    }
    let out = cmd.output().expect("spawn high contrast capture child");
    assert!(
        out.status.success(),
        "high-contrast capture child failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn capture_high_contrast_scenario(shots_dir: Option<&Path>) {
    assert!(
        adw::StyleManager::default().is_high_contrast(),
        "ADW_DEBUG_HIGH_CONTRAST=1 must enable AdwStyleManager::is_high_contrast"
    );
    let _vis_guard = VisualSettingsGuard::enter_deterministic();
    let tmp = TempDirGuard::create_private("rpmx-gtk-hc");
    let icon_dir = tmp.path().join("icons");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        tmp.path(),
        "visual-hc",
        seed_visual_matrix_model(&icon_dir),
        sched,
        Some(icon_dir),
        1280,
        800,
    );
    set_test_color_scheme(&win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(
        shots_dir,
        &win,
        "dashboard-high-contrast-1280x800",
        1280,
        800,
    );
    close_controller(ctrl, &win);
}

fn verify_extended_matrix_behaviors(base_dir: &Path) {
    let _vis_guard = VisualSettingsGuard::enter_deterministic();
    let icon_dir = base_dir.join("icons-ext-matrix");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "ext-matrix",
        seed_visual_matrix_model(&icon_dir),
        sched,
        Some(icon_dir),
        1280,
        800,
    );
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    for (dpi, w, h, tag) in [
        (96 * 1024 * 5 / 4, 1280, 800, "1.25x-1280x800"),
        (96 * 1024, 1440, 900, "1.0x-1440x900"),
        (96 * 1024, 1920, 1080, "1.0x-1920x1080"),
        (96 * 1024, 920, 800, "1.0x-920x800"),
    ] {
        gtk_settings.set_gtk_xft_dpi(dpi);
        win.set_default_size(w, h);
        flush_events(10);
        let grid =
            find_first_grid(ctrl.widgets().content_box.upcast_ref()).expect("Dashboard stat grid");
        assert_stat_strip_cells_unclipped(&grid, w, h, tag);
    }
    close_controller(ctrl, &win);
    run_high_contrast_capture_child(None);
}

fn capture_visual_per_commit_tier(
    base_dir: &Path,
    icon_dir: &Path,
    sched: &Arc<ExecutionScheduler>,
    shots_dir: Option<&Path>,
) {
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "visual-core",
        seed_visual_matrix_model(icon_dir),
        Arc::clone(sched),
        Some(icon_dir.to_path_buf()),
        1280,
        800,
    );
    set_test_color_scheme(&win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, &win, "dashboard-light-1280x800", 1280, 800);
    set_test_color_scheme(&win, true);
    capture_visual_shot(shots_dir, &win, "dashboard-dark-1280x800", 1280, 800);
    set_test_color_scheme(&win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    capture_visual_shot(shots_dir, &win, "browse-light-1280x800", 1280, 800);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    capture_visual_shot(shots_dir, &win, "installed-light-1280x800", 1280, 800);
    close_controller(ctrl, &win);

    let (c_ctrl, c_win) = launch_app_with_size(
        base_dir,
        "visual-compact",
        seed_visual_matrix_model(icon_dir),
        Arc::clone(sched),
        Some(icon_dir.to_path_buf()),
        320,
        700,
    );
    set_test_color_scheme(&c_win, false);
    c_ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, &c_win, "dashboard-compact-320x700", 320, 700);
    close_controller(c_ctrl, &c_win);
}

fn capture_visual_pr_and_nightly_tiers(
    base_dir: &Path,
    icon_dir: &Path,
    sched: &Arc<ExecutionScheduler>,
    shots_dir: Option<&Path>,
    full_matrix: bool,
) {
    let gtk_settings = gtk::Settings::default().expect("gtk::Settings");
    let (ctrl, win) = launch_app_with_size(
        base_dir,
        "visual-pr",
        seed_visual_matrix_model(icon_dir),
        Arc::clone(sched),
        Some(icon_dir.to_path_buf()),
        1440,
        900,
    );
    set_test_color_scheme(&win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, &win, "dashboard-light-1440x900", 1440, 900);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    capture_visual_shot(shots_dir, &win, "installed-medium-920x800", 920, 800);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Sources));
    capture_visual_shot(shots_dir, &win, "sources-light-1280x800", 1280, 800);
    set_test_color_scheme(&win, true);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Updates));
    capture_visual_shot(shots_dir, &win, "updates-dark-1280x800", 1280, 800);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Activity));
    capture_visual_shot(shots_dir, &win, "activity-dark-1280x800", 1280, 800);

    let cfg_snap = ctrl.model().state().config().clone();
    let draft = simple_confirm_draft(
        TaskId(901),
        "install",
        "native",
        "ripgrep",
        Some("14.1"),
        "Install ripgrep",
        &cfg_snap,
    );
    win.set_default_size(1024, 720);
    dialogs::present_confirmation_dialog(&win, &draft, sched, |_| {});
    capture_visual_shot(shots_dir, &win, "confirm-dark-1024x720", 1024, 720);
    close_visible_dialog(&win);

    let prefs = dialogs::present_preferences_dialog(&win, &cfg_snap, None, |_| {});
    flush_events(12);
    capture_visual_shot(shots_dir, &win, "prefs-dark-1024x720", 1024, 720);
    prefs.close();

    set_test_color_scheme(&win, false);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 5 / 4);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, &win, "dashboard-scale-125-1280x800", 1280, 800);
    gtk_settings.set_gtk_xft_dpi(96 * 1024);

    let mut vivid_cfg = cfg_snap;
    vivid_cfg.ui.theme = rpmx_core::config::UiTheme::Catppuccin;
    vivid_cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Vivid;
    vivid_cfg.ui.color_scheme = rpmx_core::config::UiColorScheme::Dark;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(vivid_cfg)));
    flush_events(12);
    set_test_color_scheme(&win, true);
    assert!(
        adw::StyleManager::default().is_dark(),
        "catppuccin vivid dark style manager must be dark before capture"
    );
    assert!(win.has_css_class("rpmx-vivid"));
    capture_visual_shot(
        shots_dir,
        &win,
        "dashboard-catppuccin-vivid-dark-1280x800",
        1280,
        800,
    );

    if full_matrix {
        capture_visual_full_matrix(&ctrl, &win, &gtk_settings, shots_dir);
    }
    close_controller(ctrl, &win);

    if full_matrix {
        let (c_ctrl, c_win) = launch_app_with_size(
            base_dir,
            "visual-compact-dark",
            seed_visual_matrix_model(icon_dir),
            Arc::clone(sched),
            Some(icon_dir.to_path_buf()),
            320,
            700,
        );
        set_test_color_scheme(&c_win, true);
        c_ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
        capture_visual_shot(shots_dir, &c_win, "browse-compact-320x700", 320, 700);
        close_controller(c_ctrl, &c_win);
    }
    if env::var_os("ADW_DEBUG_HIGH_CONTRAST").is_none() {
        run_high_contrast_capture_child(shots_dir);
    }
}

fn capture_visual_full_matrix(
    ctrl: &relm4::Controller<AppModel>,
    win: &adw::ApplicationWindow,
    gtk_settings: &gtk::Settings,
    shots_dir: Option<&Path>,
) {
    let mut norm_cfg = ctrl.model().state().config().clone();
    norm_cfg.ui.theme = rpmx_core::config::UiTheme::Cobalt;
    norm_cfg.ui.surface = rpmx_core::config::UiSurfaceStyle::Subtle;
    norm_cfg.ui.color_scheme = rpmx_core::config::UiColorScheme::Light;
    ctrl.emit(AppMsg::ApplySavedConfig(Box::new(norm_cfg)));
    flush_events(10);
    set_test_color_scheme(win, false);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, win, "dashboard-light-1920x1080", 1920, 1080);
    set_test_color_scheme(win, true);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Browse));
    capture_visual_shot(shots_dir, win, "browse-dark-1920x1080", 1920, 1080);
    set_test_color_scheme(win, false);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 3 / 2);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Installed));
    capture_visual_shot(shots_dir, win, "installed-scale-150-1280x800", 1280, 800);
    gtk_settings.set_gtk_xft_dpi(96 * 1024 * 2);
    set_test_color_scheme(win, true);
    ctrl.emit(AppMsg::SelectTab(ViewTab::Dashboard));
    capture_visual_shot(shots_dir, win, "dashboard-scale-200-1920x1080", 1920, 1080);
    gtk_settings.set_gtk_xft_dpi(96 * 1024);
}

fn run_visual_matrix_suite(base_dir: &Path, shots_dir: Option<&Path>, tier: &str) {
    let _vis_guard = VisualSettingsGuard::enter_deterministic();
    let icon_dir = base_dir.join("icons-visual");
    let _ = fs::create_dir_all(&icon_dir);
    let sched = Arc::new(ExecutionScheduler::new(
        Arc::new(MockUiExecutor),
        SchedulerConfig::default(),
    ));
    capture_visual_per_commit_tier(base_dir, &icon_dir, &sched, shots_dir);
    match tier {
        "per-commit" => {}
        "pr" => capture_visual_pr_and_nightly_tiers(base_dir, &icon_dir, &sched, shots_dir, false),
        _ => capture_visual_pr_and_nightly_tiers(base_dir, &icon_dir, &sched, shots_dir, true),
    }
}

fn main() {
    if env::args().any(|a| a == "--list") {
        if !env::args().any(|a| a == "--ignored") {
            println!("run_widget_checks: test");
        }
        return;
    }

    let isolated_display = env::var("RPMX_ISOLATED_DISPLAY").ok();
    let allow_host_display = env::var("RPMX_ALLOW_HOST_DISPLAY").ok();
    if should_isolate_display(isolated_display.as_deref(), allow_host_display.as_deref()) {
        run_in_isolated_display();
        return;
    }

    if env::var_os("RPMX_GTK_TEST_ISOLATED").is_none() {
        run_xdg_isolated_reexec();
        return;
    }

    if env::args().any(|a| a == "--verify-isolated-child") {
        assert_isolated_child_env_and_no_display();
        return;
    }

    if let Some(pos) = env::args().position(|a| a == "--capture-high-contrast") {
        let out_dir = env::args_os().nth(pos + 1).map(PathBuf::from);
        if init_live_display_or_skip() {
            capture_high_contrast_scenario(out_dir.as_deref());
        }
        return;
    }

    verify_display_isolation_guards();
    if init_live_display_or_skip() {
        run_widget_checks();
    }
}
