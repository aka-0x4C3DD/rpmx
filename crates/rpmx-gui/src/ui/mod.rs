//! Relm4 `0.11.0` + GTK4 + libadwaita (`gnome_48`) graphical shell for `rpmx-gui`.

pub mod dialogs;
pub mod pages;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::{gdk, gio, glib};
use rpmx_core::APP_ID;
use rpmx_core::adapter::MutatingOp;
use rpmx_core::config::RpmxConfig;
use rpmx_core::events::unix_now_secs;
use rpmx_core::scheduler::{
    ExecutionScheduler, ResourceLock, SchedulerConfig, SubprocessExecutor, TaskRequest, TaskState,
};

use crate::bridge::{detect_cli_bridge, infer_locks_for_action};
use crate::catalog::load_default_catalog;
use crate::model::{
    ArtifactKind, ConfirmationDraft, GuiModel, TwoStepRepoTrust, UiBanner, ViewTab,
    classify_local_artifact, read_updates_cache_timestamp, record_updates_cache_now,
    should_refresh_updates_cache,
};

const APP_CSS: &str = "
.rpmx-btn {
  border-radius: 8px;
}
.rpmx-pill {
  border-radius: 8px;
  background-color: @card_bg_color;
  border: 1px solid @borders;
  padding: 8px 12px;
}
";

/// Sends an OS desktop notification when background update checks discover new updates.
pub fn send_update_notification(count: usize) {
    if gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).is_err() {
        return;
    }
    let app = gio::Application::new(Some(APP_ID), gio::ApplicationFlags::NON_UNIQUE);
    if app.register(gio::Cancellable::NONE).is_ok() {
        let notif = gio::Notification::new("Updates Available");
        notif.set_body(Some(&format!("{count} software update(s) ready in rpmX.")));
        notif.set_icon(&gio::ThemedIcon::new("system-software-update-symbolic"));
        app.send_notification(Some("rpmx-updates"), &notif);
    }
}

/// Launches the interactive Relm4 / Libadwaita desktop shell.
#[must_use]
pub fn launch_gtk(headless_smoke: bool, open_file: Option<&PathBuf>) -> i32 {
    if adw::init().is_err() {
        eprintln!("failed to initialize libadwaita runtime");
        return 1;
    }

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let open_shared = Rc::new(RefCell::new(open_file.cloned()));
    app.connect_activate(move |application| {
        if let Some(win) = application.active_window() {
            win.present();
            return;
        }
        install_css();
        let initial_file = open_shared.borrow_mut().take();
        build_and_present_window(application, headless_smoke, initial_file.as_deref());
    });

    i32::from(app.run_with_args::<&str>(&[]) != glib::ExitCode::SUCCESS)
}

fn install_css() {
    if let Some(display) = gdk::Display::default() {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[derive(Clone)]
struct Controller {
    window: adw::ApplicationWindow,
    scheduler: Arc<ExecutionScheduler>,
    model: Rc<RefCell<GuiModel>>,
    content_box: gtk::Box,
    search_bar: gtk::SearchBar,
    banner: adw::Banner,
    pill_revealer: gtk::Revealer,
    pill_label: gtk::Label,
    pill_progress: gtk::ProgressBar,
    toast_overlay: adw::ToastOverlay,
}

impl Controller {
    fn dispatch_query(&self, label: &str, args: &[&str], kind: QueryKind) {
        let Some(inv) = self.model.borrow().bridge().invocation(args) else {
            return;
        };
        self.model.borrow_mut().set_loading(true);
        let id = self.scheduler.submit(TaskRequest::direct(
            label.to_owned(),
            inv,
            Vec::new(),
            false,
        ));
        let mut m = self.model.borrow_mut();
        match kind {
            QueryKind::Detect => m.set_active_detect_task(Some(id)),
            QueryKind::Browse => m.set_active_browse_task(Some(id)),
            QueryKind::Installed => m.set_active_installed_task(Some(id)),
            QueryKind::Updates => m.set_active_updates_task(Some(id)),
            QueryKind::Sources => m.set_active_sources_task(Some(id)),
            QueryKind::History => {}
        }
    }

    fn dispatch_two_phase(
        &self,
        label: &str,
        plan_args: &[String],
        apply_args: &[String],
        locks: Vec<ResourceLock>,
    ) {
        let (plan_inv, apply_inv) = {
            let m = self.model.borrow();
            let Some(p) = m.bridge().invocation_strings(plan_args) else {
                return;
            };
            let Some(a) = m.bridge().invocation_strings(apply_args) else {
                return;
            };
            (p, a)
        };
        let _ = self.scheduler.submit(TaskRequest::two_phase(
            label.to_owned(),
            plan_inv,
            apply_inv,
            locks,
            true,
        ));
        self.refresh_ui();
    }

    fn handle_local_file(&self, path: &Path) {
        let path_str = path.to_string_lossy().into_owned();
        let kind = match classify_local_artifact(&path_str) {
            Ok(k) => k,
            Err(err) => {
                self.toast_overlay.add_toast(adw::Toast::new(&err));
                return;
            }
        };
        let from = match kind {
            ArtifactKind::LocalRpm => "native",
            ArtifactKind::AppImage => "appimage",
            ArtifactKind::Tarball => "tarball",
            ArtifactKind::FlatpakBundle => "flatpak",
        };
        let cfg = self.model.borrow().config().clone();
        let locks = infer_locks_for_action(
            from,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &path_str,
        );
        self.dispatch_two_phase(
            &format!(
                "Install {}",
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("artifact")
            ),
            &[
                "install".into(),
                "--from".into(),
                from.into(),
                path_str.clone(),
            ],
            &[
                "--yes".into(),
                "install".into(),
                "--from".into(),
                from.into(),
                path_str,
            ],
            locks,
        );
    }

    fn refresh_ui(&self) {
        let snap = self.scheduler.snapshot();
        let active_opt = snap.tasks.iter().rev().find(|t| !t.state.is_terminal());
        if let Some(task) = active_opt {
            let label = task.progress_message.as_deref().map_or_else(
                || format!("{} ({:?})", task.label, task.state),
                |msg| format!("{}: {msg}", task.label),
            );
            self.pill_label.set_text(&label);
            if let Some(pct) = task.progress_percent {
                self.pill_progress
                    .set_fraction(f64::from((pct / 100.0).clamp(0.0, 1.0)));
            } else {
                self.pill_progress.pulse();
            }
            self.pill_revealer.set_reveal_child(true);
        } else {
            self.pill_revealer.set_reveal_child(false);
        }

        let m = self.model.borrow();
        self.search_bar.set_search_mode(m.tab() == ViewTab::Browse);
        sync_banner(&self.banner, m.banner());
        match m.tab() {
            ViewTab::Dashboard => pages::populate_dashboard(&self.content_box, &m, &snap, self),
            ViewTab::Browse => pages::populate_browse(&self.content_box, &m, &snap, self),
            ViewTab::Installed => pages::populate_installed(&self.content_box, &m, &snap, self),
            ViewTab::Updates => pages::populate_updates(&self.content_box, &m, &snap, self),
            ViewTab::Sources => pages::populate_sources(&self.content_box, &m, &snap, self),
            ViewTab::Activity => pages::populate_activity(&self.content_box, &m, self),
        }
    }

    fn maybe_present_confirmation(&self) {
        let draft: Option<ConfirmationDraft> = self.model.borrow_mut().take_pending_confirmation();
        if let Some(d) = draft {
            let ctrl = self.clone();
            dialogs::present_confirmation_dialog(&self.window, &d, &self.scheduler, move |_| {
                ctrl.refresh_ui();
            });
        }
    }

    fn maybe_continue_two_step(&self) {
        let next: Option<TwoStepRepoTrust> = self.model.borrow_mut().take_pending_two_step();
        if let Some(flow) = next
            && let MutatingOp::Install { target } = flow.op_step_2()
        {
            let locks = infer_locks_for_action(
                &flow.repo_source,
                self.model.borrow().config().flatpak_scope_setting,
                self.model.borrow().config().tarball_scope_setting,
                &target,
            );
            self.dispatch_two_phase(
                &format!("Install {target}"),
                &[
                    "install".into(),
                    "--from".into(),
                    flow.repo_source.clone(),
                    target.clone(),
                ],
                &[
                    "--yes".into(),
                    "install".into(),
                    "--from".into(),
                    flow.repo_source,
                    target,
                ],
                locks,
            );
        }
    }
}

#[derive(Clone, Copy)]
enum QueryKind {
    Detect,
    Browse,
    Installed,
    Updates,
    Sources,
    History,
}

impl pages::PageCallbacks for Controller {
    fn on_check_updates(&self) {
        self.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
        record_updates_cache_now();
        self.refresh_ui();
    }

    fn on_upgrade(&self) {
        self.dispatch_two_phase(
            "System upgrade",
            &["upgrade".into()],
            &["--yes".into(), "upgrade".into()],
            vec![ResourceLock::NativeSystem],
        );
    }

    fn on_open_local_file(&self) {
        let chooser = gtk::FileDialog::builder()
            .title("Open Local Package")
            .build();
        let ctrl = self.clone();
        chooser.open(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                ctrl.handle_local_file(&path);
            }
        });
    }

    fn on_search(&self, query: String, provides: bool, source: Option<String>) {
        if query.trim().is_empty() {
            return;
        }
        let mut args = vec!["search".to_owned()];
        if provides {
            args.push("--provides".to_owned());
        }
        if let Some(src) = source {
            args.push("--from".to_owned());
            args.push(src);
        }
        args.push(query);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.dispatch_query("Search packages", &refs, QueryKind::Browse);
        self.refresh_ui();
    }

    fn on_browse_page(&self, page: usize) {
        self.model.borrow_mut().set_browse_page(page);
        self.refresh_ui();
    }

    fn on_install(&self, source: String, pkg: String, repo: Option<String>) {
        let cfg = self.model.borrow().config().clone();
        if let Some(repo_id) = repo.as_deref()
            && let Some(flow) = TwoStepRepoTrust::plan_if_needed(&source, repo_id, &pkg, &cfg)
        {
            self.model
                .borrow_mut()
                .set_pending_two_step(Some(flow.clone()));
            if let MutatingOp::SourceAdd { name, .. } = flow.op_step_1() {
                self.dispatch_two_phase(
                    &format!("Enable repo {name}"),
                    &[
                        "sources".into(),
                        "add".into(),
                        "--from".into(),
                        source.clone(),
                        name.clone(),
                    ],
                    &[
                        "--yes".into(),
                        "sources".into(),
                        "add".into(),
                        "--from".into(),
                        source,
                        name,
                    ],
                    vec![ResourceLock::NativeSystem],
                );
                return;
            }
        }
        let locks = infer_locks_for_action(
            &source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg,
        );
        self.dispatch_two_phase(
            &format!("Install {pkg}"),
            &[
                "install".into(),
                "--from".into(),
                source.clone(),
                pkg.clone(),
            ],
            &[
                "--yes".into(),
                "install".into(),
                "--from".into(),
                source,
                pkg,
            ],
            locks,
        );
    }

    fn on_remove(&self, source: String, pkg: String) {
        let cfg = self.model.borrow().config().clone();
        let locks = infer_locks_for_action(
            &source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg,
        );
        self.dispatch_two_phase(
            &format!("Remove {pkg}"),
            &[
                "remove".into(),
                "--from".into(),
                source.clone(),
                pkg.clone(),
            ],
            &[
                "--yes".into(),
                "remove".into(),
                "--from".into(),
                source,
                pkg,
            ],
            locks,
        );
    }

    fn on_update_pkg(&self, source: String, pkg: String) {
        let cfg = self.model.borrow().config().clone();
        let locks = infer_locks_for_action(
            &source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg,
        );
        self.dispatch_two_phase(
            &format!("Update {pkg}"),
            &[
                "update".into(),
                "--from".into(),
                source.clone(),
                pkg.clone(),
            ],
            &[
                "--yes".into(),
                "update".into(),
                "--from".into(),
                source,
                pkg,
            ],
            locks,
        );
    }

    fn on_source_add(&self, from: String, name: String, uri: Option<String>) {
        let mut plan = vec![
            "sources".into(),
            "add".into(),
            "--from".into(),
            from,
            name.clone(),
        ];
        if let Some(u) = uri {
            plan.push("--uri".into());
            plan.push(u);
        }
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        self.dispatch_two_phase(
            &format!("Add source {name}"),
            &plan,
            &apply,
            vec![ResourceLock::NativeSystem],
        );
    }

    fn on_source_toggle(&self, from: String, id: String, remove: bool) {
        let verb = if remove { "remove" } else { "disable" };
        let plan = vec![
            "sources".into(),
            verb.into(),
            "--from".into(),
            from,
            id.clone(),
        ];
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        self.dispatch_two_phase(
            &format!("Source {verb} {id}"),
            &plan,
            &apply,
            vec![ResourceLock::NativeSystem],
        );
    }

    fn on_export_diagnostics(&self) {
        let cfg = self.model.borrow().config().clone();
        dialogs::present_feedback_dialog(&self.window, &cfg);
    }
}

fn sync_banner(widget: &adw::Banner, state: &UiBanner) {
    match state {
        UiBanner::None => widget.set_revealed(false),
        UiBanner::MissingHostCli => {
            widget
                .set_title("Install host `rpmx` CLI to execute package operations inside Flatpak.");
            widget.set_revealed(true);
        }
        UiBanner::Offline => {
            widget.set_title("Offline Mode enabled — querying local caches only.");
            widget.set_revealed(true);
        }
        UiBanner::RebootRequired { summary } => {
            widget.set_title(&format!("Restart Required: {summary}"));
            widget.set_revealed(true);
        }
        UiBanner::PermissionDenied { message } => {
            widget.set_title(&format!("Authorization Cancelled: {message}"));
            widget.set_revealed(true);
        }
        UiBanner::Error { message, .. } => {
            widget.set_title(&format!("Error: {message}"));
            widget.set_revealed(true);
        }
        UiBanner::Success { message } => {
            widget.set_title(message);
            widget.set_revealed(true);
        }
    }
}

#[allow(clippy::too_many_lines)]
fn build_and_present_window(
    app: &adw::Application,
    headless_smoke: bool,
    open_file: Option<&Path>,
) {
    let config = RpmxConfig::load().unwrap_or_default();
    let bridge = detect_cli_bridge();
    let mut gui_model = GuiModel::new(config.clone(), bridge);
    if !headless_smoke {
        gui_model.set_catalog(load_default_catalog());
    }

    let scheduler = Arc::new(ExecutionScheduler::new(
        Arc::new(SubprocessExecutor),
        SchedulerConfig::default(),
    ));
    let rx = scheduler.subscribe();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("rpmX")
        .default_width(1024)
        .default_height(680)
        .build();

    let split_view = adw::NavigationSplitView::new();
    let bp_cond = adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Sp,
    );
    let breakpoint = adw::Breakpoint::new(bp_cond);
    breakpoint.add_setter(&split_view, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(breakpoint);

    // Sidebar navigation
    let nav_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    nav_list.add_css_class("navigation-sidebar");
    let tabs = [
        ("Dashboard", ViewTab::Dashboard),
        ("Browse & Search", ViewTab::Browse),
        ("Installed", ViewTab::Installed),
        ("Updates", ViewTab::Updates),
        ("Sources", ViewTab::Sources),
        ("Activity & History", ViewTab::Activity),
    ];
    for (title, _) in tabs {
        nav_list.append(
            &gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(12)
                .margin_end(12)
                .build(),
        );
    }
    let sidebar_page = adw::NavigationPage::builder()
        .title("rpmX")
        .child(&nav_list)
        .build();

    // Content chrome + persistent bottom progress pill
    let content_toolbar = adw::ToolbarView::new();
    let header_bar = adw::HeaderBar::new();
    let prefs_btn = gtk::Button::from_icon_name("preferences-system-symbolic");
    prefs_btn.set_tooltip_text(Some("Preferences"));
    let report_btn = gtk::Button::from_icon_name("dialog-warning-symbolic");
    report_btn.set_tooltip_text(Some("Report Issue / Send Feedback"));
    let about_btn = gtk::Button::from_icon_name("help-about-symbolic");
    about_btn.set_tooltip_text(Some("About rpmX"));
    header_bar.pack_end(&about_btn);
    header_bar.pack_end(&report_btn);
    header_bar.pack_end(&prefs_btn);
    content_toolbar.add_top_bar(&header_bar);

    let search_bar = gtk::SearchBar::new();
    let search_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("Search packages or file path…")
        .build();
    let provides_toggle = gtk::ToggleButton::with_label("--provides");
    provides_toggle.add_css_class("rpmx-btn");
    search_box.append(&search_entry);
    search_box.append(&provides_toggle);
    search_bar.set_child(Some(&search_box));
    content_toolbar.add_top_bar(&search_bar);

    let main_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    let banner = adw::Banner::new("");
    main_col.append(&banner);

    let content_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    let content_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&content_box)
        .build();
    main_col.append(&content_scroll);

    let pill_revealer = gtk::Revealer::new();
    let pill_btn = gtk::Button::new();
    pill_btn.add_css_class("rpmx-pill");
    let pill_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();
    let pill_label = gtk::Label::builder()
        .label("Idle")
        .xalign(0.0)
        .hexpand(true)
        .build();
    let pill_progress = gtk::ProgressBar::builder()
        .valign(gtk::Align::Center)
        .width_request(120)
        .build();
    pill_row.append(&pill_label);
    pill_row.append(&pill_progress);
    pill_btn.set_child(Some(&pill_row));
    pill_revealer.set_child(Some(&pill_btn));
    main_col.append(&pill_revealer);

    content_toolbar.set_content(Some(&main_col));
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&content_toolbar));

    let content_page = adw::NavigationPage::builder()
        .title("Software")
        .child(&toast_overlay)
        .build();
    split_view.set_sidebar(Some(&sidebar_page));
    split_view.set_content(Some(&content_page));
    window.set_content(Some(&split_view));

    let ctrl = Controller {
        window: window.clone(),
        scheduler: Arc::clone(&scheduler),
        model: Rc::new(RefCell::new(gui_model)),
        content_box,
        search_bar,
        banner,
        pill_revealer,
        pill_label,
        pill_progress,
        toast_overlay,
    };

    // Navigation & menu actions
    {
        let c = ctrl.clone();
        nav_list.connect_row_selected(move |_, row| {
            if let Some(r) = row
                && let Ok(idx) = usize::try_from(r.index())
                && let Some((_, tab)) = tabs.get(idx)
            {
                c.model.borrow_mut().set_tab(*tab);
                match tab {
                    ViewTab::Installed if c.model.borrow().installed_items().is_empty() => {
                        c.dispatch_query(
                            "List installed",
                            &["list", "--installed"],
                            QueryKind::Installed,
                        );
                    }
                    ViewTab::Sources if c.model.borrow().sources_items().is_empty() => {
                        c.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
                    }
                    ViewTab::Activity if c.model.borrow().history_items().is_empty() => {
                        c.dispatch_query("Load history", &["history"], QueryKind::History);
                    }
                    _ => {}
                }
                c.refresh_ui();
            }
        });
    }
    {
        let c = ctrl.clone();
        let pt = provides_toggle;
        search_entry.connect_activate(move |entry| {
            let q = entry.text().to_string();
            pages::PageCallbacks::on_search(&c, q, pt.is_active(), None);
        });
    }
    {
        let win = window.clone();
        let sched = Arc::clone(&scheduler);
        pill_btn.connect_clicked(move |_| dialogs::present_task_centre_dialog(&win, &sched));
    }
    {
        let c = ctrl.clone();
        prefs_btn.connect_clicked(move |_| {
            let cfg = c.model.borrow().config().clone();
            let c2 = c.clone();
            dialogs::present_preferences_dialog(&c.window, &cfg, move |new_cfg| {
                c2.model.borrow_mut().apply_config(new_cfg);
                c2.refresh_ui();
            });
        });
    }
    {
        let c = ctrl.clone();
        report_btn.connect_clicked(move |_| pages::PageCallbacks::on_export_diagnostics(&c));
    }
    {
        let win = window.clone();
        about_btn.connect_clicked(move |_| dialogs::present_about_dialog(&win));
    }

    // Drag & Drop support for local .rpm / .AppImage / .tar.* / .flatpak
    let drop_target = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
    {
        let c = ctrl.clone();
        drop_target.connect_drop(move |_, value, _, _| {
            if let Ok(file) = value.get::<gio::File>()
                && let Some(path) = file.path()
            {
                c.handle_local_file(&path);
                return true;
            }
            false
        });
    }
    window.add_controller(drop_target);

    // Event batch draining every 50ms + background update polling check
    {
        let c = ctrl.clone();
        glib::timeout_add_local(Duration::from_millis(50), move || {
            let mut batch = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                batch.push(ev);
            }
            if !batch.is_empty() {
                let any_repo_done = batch.iter().any(|e| {
                    matches!(
                        e,
                        rpmx_core::scheduler::SchedulerEvent::Finished {
                            state: TaskState::Succeeded,
                            ..
                        }
                    )
                });
                c.model.borrow_mut().ingest_events(&batch);
                c.maybe_present_confirmation();
                if any_repo_done {
                    c.maybe_continue_two_step();
                }
                c.refresh_ui();
            }
            glib::ControlFlow::Continue
        });
    }

    if !headless_smoke {
        ctrl.dispatch_query("Detect host", &["detect"], QueryKind::Detect);
        if should_refresh_updates_cache(
            read_updates_cache_timestamp(),
            unix_now_secs(),
            config.cache_ttl_minutes,
        ) {
            ctrl.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
            record_updates_cache_now();
        }
        if let Some(f) = open_file {
            ctrl.handle_local_file(f);
        }
    }

    ctrl.refresh_ui();
    window.present();

    if headless_smoke {
        let win_close = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            win_close.close();
        });
    }
}
