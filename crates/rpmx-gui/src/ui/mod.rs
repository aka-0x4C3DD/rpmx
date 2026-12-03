//! Relm4 `0.11.0` + GTK4 + libadwaita (`gnome_48`) graphical shell for `rpmx-gui`.

pub mod dialogs;
pub mod pages;
pub mod themes;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{gdk, gio, glib};
use relm4::{Component, ComponentParts, ComponentSender, RelmApp, Sender, gtk};
use rpmx_core::APP_ID;
use rpmx_core::adapter::MutatingOp;
use rpmx_core::config::RpmxConfig;
use rpmx_core::events::unix_now_secs;
use rpmx_core::scheduler::{
    ExecutionScheduler, ResourceLock, SchedulerConfig, SchedulerEvent, SubprocessExecutor, TaskId,
    TaskRequest, TaskState,
};

use crate::bridge::{detect_cli_bridge, infer_locks_for_action};
use crate::catalog::{
    AppStreamCatalog, IconResolution, default_icon_cache_dirs, load_default_catalog,
    resolve_cached_or_policy, spawn_remote_icon_downloads, user_icon_cache_dir,
};
use crate::model::{
    GuiLaunchOptions, GuiModel, MAX_CONCURRENT_ICON_DOWNLOADS, PackageSortOrder, TwoStepRepoTrust,
    UiBanner, ViewTab, classify_local_artifact, format_task_state_label, ignore_update_package,
    move_source_priority, read_updates_cache_timestamp, record_updates_cache_now,
    should_refresh_updates_cache,
};

const TABS: [(&str, &str, ViewTab); 6] = [
    ("Dashboard", "user-home-symbolic", ViewTab::Dashboard),
    ("Browse", "system-search-symbolic", ViewTab::Browse),
    (
        "Installed",
        "application-x-executable-symbolic",
        ViewTab::Installed,
    ),
    (
        "Updates",
        "software-update-available-symbolic",
        ViewTab::Updates,
    ),
    ("Sources", "network-server-symbolic", ViewTab::Sources),
    (
        "Activity",
        "document-open-recent-symbolic",
        ViewTab::Activity,
    ),
];

/// Initialization payload for [`AppModel`].
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct AppInit {
    pub headless_smoke: bool,
    pub open_file: Option<PathBuf>,
    pub open_settings: bool,
    pub force_offline: bool,
    pub initial_tab: Option<ViewTab>,
    pub model: Option<GuiModel>,
    pub scheduler: Option<Arc<ExecutionScheduler>>,
    pub icon_cache_dirs: Option<Vec<PathBuf>>,
    pub skip_startup_queries: bool,
}

/// UI inputs handled cleanly inside the Relm4 event loop.
#[derive(Debug)]
pub enum AppMsg {
    SelectTab(ViewTab),
    OpenPreferences,
    OpenAbout,
    OpenShortcuts,
    OpenTaskCentre,
    OpenFeedback,
    BannerAction,
    CheckUpdates,
    SystemUpgrade,
    OpenLocalFileChooser,
    DropLocalFile(PathBuf),
    Search {
        query: String,
        provides: bool,
        source: Option<String>,
    },
    SelectBrowseCategory(String),
    ClearSearch,
    BrowsePage(usize),
    InstalledPage(usize),
    UpdatesPage(usize),
    InstalledFilter(String),
    InstalledSort(PackageSortOrder),
    UpdatesFilter(String),
    UpdatesSort(PackageSortOrder),
    ListFilterInput(String),
    ListSortInput(PackageSortOrder),
    RefreshInstalled,
    RefreshHistory,
    RefreshActiveTab,
    Install {
        source: String,
        pkg: String,
        repo: Option<String>,
    },
    Remove {
        source: String,
        pkg: String,
    },
    UpdatePkg {
        source: String,
        pkg: String,
    },
    UpdateAll,
    IgnoreUpdate(String),
    SourceAdd {
        from: String,
        name: String,
        uri: Option<String>,
    },
    SourceEnable {
        from: String,
        id: String,
    },
    SourceToggle {
        from: String,
        id: String,
        remove: bool,
    },
    MoveSourcePriority {
        index: usize,
        delta: isize,
    },
    Rollback {
        source: String,
        tx_id: String,
    },
    ApplySavedConfig(Box<RpmxConfig>),
    ThemeAppearanceChanged,
    RefreshAfterConfirm,
    FocusSearch,
    QuitApp,
}

/// Background command messages delivered into [`AppModel::update_cmd`].
#[derive(Debug)]
pub enum AppCmd {
    SchedulerBatch(Vec<SchedulerEvent>),
    IconsCached(usize),
    CatalogLoaded(AppStreamCatalog),
}

/// Main Relm4 component owning application state and scheduler coordination.
pub struct AppModel {
    model: GuiModel,
    scheduler: Arc<ExecutionScheduler>,
    icon_cache_dirs: Vec<PathBuf>,
    theme_css: themes::ThemeCssController,
    content_dirty: bool,
    toast_queue: Vec<String>,
    sender: ComponentSender<Self>,
}

/// Widget references retained by [`AppModel`] across updates.
pub struct AppWidgets {
    pub window: adw::ApplicationWindow,
    pub split_view: adw::NavigationSplitView,
    pub content_page: adw::NavigationPage,
    pub nav_list: gtk::ListBox,
    pub nav_updates_badge: gtk::Label,
    pub nav_activity_badge: gtk::Label,
    pub search_bar: gtk::SearchBar,
    pub search_entry: gtk::SearchEntry,
    pub provides_toggle: gtk::ToggleButton,
    pub source_dropdown: gtk::DropDown,
    pub list_filter_bar: gtk::Box,
    pub list_filter_entry: gtk::SearchEntry,
    pub list_sort_dropdown: gtk::DropDown,
    pub syncing_list_bar: Rc<Cell<bool>>,
    pub banner: adw::Banner,
    pub content_box: gtk::Box,
    pub pill_revealer: gtk::Revealer,
    pub pill_label: gtk::Label,
    pub pill_progress: gtk::ProgressBar,
    pub toast_overlay: adw::ToastOverlay,
}

#[derive(Clone, Copy)]
enum QueryKind {
    Detect,
    Installed,
    Updates,
    Sources,
    History,
}

/// Cloneable Relm4 callback wrapper passed to pure GTK page builders.
#[derive(Clone)]
pub struct UiCallbacks(pub Sender<AppMsg>);

impl pages::PageCallbacks for UiCallbacks {
    fn on_check_updates(&self) {
        let _ = self.0.send(AppMsg::CheckUpdates);
    }

    fn on_upgrade(&self) {
        let _ = self.0.send(AppMsg::SystemUpgrade);
    }

    fn on_open_local_file(&self) {
        let _ = self.0.send(AppMsg::OpenLocalFileChooser);
    }

    fn on_open_task_centre(&self) {
        let _ = self.0.send(AppMsg::OpenTaskCentre);
    }

    fn on_open_preferences(&self) {
        let _ = self.0.send(AppMsg::OpenPreferences);
    }

    fn on_select_tab(&self, tab: ViewTab) {
        let _ = self.0.send(AppMsg::SelectTab(tab));
    }

    fn on_refresh_installed(&self) {
        let _ = self.0.send(AppMsg::RefreshInstalled);
    }

    fn on_refresh_history(&self) {
        let _ = self.0.send(AppMsg::RefreshHistory);
    }

    fn on_search(&self, query: String, provides: bool, source: Option<String>) {
        let _ = self.0.send(AppMsg::Search {
            query,
            provides,
            source,
        });
    }

    fn on_select_category(&self, category: String) {
        let _ = self.0.send(AppMsg::SelectBrowseCategory(category));
    }

    fn on_clear_search(&self) {
        let _ = self.0.send(AppMsg::ClearSearch);
    }

    fn on_browse_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::BrowsePage(page));
    }

    fn on_installed_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::InstalledPage(page));
    }

    fn on_updates_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::UpdatesPage(page));
    }

    fn on_installed_filter(&self, query: String) {
        let _ = self.0.send(AppMsg::InstalledFilter(query));
    }

    fn on_installed_sort(&self, sort: PackageSortOrder) {
        let _ = self.0.send(AppMsg::InstalledSort(sort));
    }

    fn on_updates_filter(&self, query: String) {
        let _ = self.0.send(AppMsg::UpdatesFilter(query));
    }

    fn on_updates_sort(&self, sort: PackageSortOrder) {
        let _ = self.0.send(AppMsg::UpdatesSort(sort));
    }

    fn on_install(&self, source: String, pkg: String, repo: Option<String>) {
        let _ = self.0.send(AppMsg::Install { source, pkg, repo });
    }

    fn on_remove(&self, source: String, pkg: String) {
        let _ = self.0.send(AppMsg::Remove { source, pkg });
    }

    fn on_update_pkg(&self, source: String, pkg: String) {
        let _ = self.0.send(AppMsg::UpdatePkg { source, pkg });
    }

    fn on_update_all(&self) {
        let _ = self.0.send(AppMsg::UpdateAll);
    }

    fn on_ignore_update(&self, pkg: String) {
        let _ = self.0.send(AppMsg::IgnoreUpdate(pkg));
    }

    fn on_source_add(&self, from: String, name: String, uri: Option<String>) {
        let _ = self.0.send(AppMsg::SourceAdd { from, name, uri });
    }

    fn on_source_enable(&self, from: String, id: String) {
        let _ = self.0.send(AppMsg::SourceEnable { from, id });
    }

    fn on_source_toggle(&self, from: String, id: String, remove: bool) {
        let _ = self.0.send(AppMsg::SourceToggle { from, id, remove });
    }

    fn on_move_priority(&self, index: usize, delta: isize) {
        let _ = self.0.send(AppMsg::MoveSourcePriority { index, delta });
    }

    fn on_rollback(&self, source: String, tx_id: String) {
        let _ = self.0.send(AppMsg::Rollback { source, tx_id });
    }

    fn on_export_diagnostics(&self) {
        let _ = self.0.send(AppMsg::OpenFeedback);
    }
}

/// Launches the interactive Relm4 / Libadwaita desktop shell cleanly.
#[must_use]
pub fn launch_gtk(headless_smoke: bool, open_file: Option<&PathBuf>) -> i32 {
    launch_gtk_with(GuiLaunchOptions {
        headless_smoke,
        open_file: open_file.cloned(),
        ..Default::default()
    })
}

/// Launches the interactive Relm4 / Libadwaita shell honoring startup tab, settings, and offline flags.
#[must_use]
pub fn launch_gtk_with(opts: GuiLaunchOptions) -> i32 {
    if adw::init().is_err() {
        eprintln!("failed to initialize libadwaita runtime");
        return 1;
    }

    let adw_app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let relm_app = RelmApp::from_app(adw_app).with_args(Vec::new());
    relm_app.run::<AppModel>(AppInit {
        headless_smoke: opts.headless_smoke,
        open_file: opts.open_file,
        open_settings: opts.open_settings,
        force_offline: opts.force_offline,
        initial_tab: opts.initial_tab,
        ..Default::default()
    });
    0
}

impl Component for AppModel {
    type CommandOutput = AppCmd;
    type Input = AppMsg;
    type Output = ();
    type Init = AppInit;
    type Root = adw::ApplicationWindow;
    type Widgets = AppWidgets;

    fn init_root() -> Self::Root {
        adw::ApplicationWindow::builder()
            .title("YAPA")
            .default_width(1024)
            .default_height(680)
            .build()
    }

    fn init(
        init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let theme_css =
            themes::ThemeCssController::install(&gtk::prelude::WidgetExt::display(&root));
        let dark_tx = sender.input_sender().clone();
        adw::StyleManager::default().connect_dark_notify(move |_| {
            let _ = dark_tx.send(AppMsg::ThemeAppearanceChanged);
        });

        let model = init.model.unwrap_or_else(|| {
            GuiModel::new_with_startup(
                RpmxConfig::load().unwrap_or_default(),
                detect_cli_bridge(),
                init.initial_tab,
                init.force_offline,
            )
        });
        let scheduler = init.scheduler.unwrap_or_else(|| {
            Arc::new(ExecutionScheduler::new(
                Arc::new(SubprocessExecutor),
                SchedulerConfig::default(),
            ))
        });
        let icon_cache_dirs = init.icon_cache_dirs.unwrap_or_else(default_icon_cache_dirs);

        let widgets = build_shell_widgets(&root, &sender);

        // Event-driven scheduler subscription (zero polling timer).
        let rx = scheduler.subscribe();
        sender.spawn_command(move |out| {
            while let Ok(first) = rx.recv() {
                let mut batch = vec![first];
                while batch.len() < 256 {
                    match rx.try_recv() {
                        Ok(ev) => batch.push(ev),
                        Err(_) => break,
                    }
                }
                if out.send(AppCmd::SchedulerBatch(batch)).is_err() {
                    break;
                }
            }
        });

        let mut app = Self {
            model,
            scheduler,
            icon_cache_dirs,
            theme_css,
            content_dirty: true,
            toast_queue: Vec::new(),
            sender: sender.clone(),
        };

        if !init.headless_smoke && !init.skip_startup_queries {
            sender.spawn_command(move |out| {
                let cat = load_default_catalog();
                let _ = out.send(AppCmd::CatalogLoaded(cat));
            });
            app.dispatch_query("Detect host", &["detect"], QueryKind::Detect);
            let ttl = app.model.config().cache_ttl_minutes;
            if app.model.config().updates.check_on_startup
                && should_refresh_updates_cache(
                    read_updates_cache_timestamp(),
                    unix_now_secs(),
                    ttl,
                )
            {
                app.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
                record_updates_cache_now();
            }
            if let Some(ref f) = init.open_file {
                app.handle_local_file(f);
            }
            if init.open_settings {
                let _ = sender.input_sender().send(AppMsg::OpenPreferences);
            }
        }

        app.theme_css
            .apply(&root, app.model.config(), app.model.distro(), true);

        if init.headless_smoke {
            let win_close = root.clone();
            glib::timeout_add_local_once(Duration::from_millis(100), move || {
                win_close.close();
            });
        }

        app.update_view(&mut widgets_clone_ref(&widgets), sender);
        ComponentParts {
            model: app,
            widgets,
        }
    }

    fn update(&mut self, message: Self::Input, _sender: ComponentSender<Self>, root: &Self::Root) {
        self.handle_input(message, root);
    }

    fn update_cmd(
        &mut self,
        message: Self::CommandOutput,
        _sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match message {
            AppCmd::SchedulerBatch(batch) => self.handle_scheduler_batch(&batch, root),
            AppCmd::IconsCached(count) => {
                if count > 0 {
                    self.content_dirty = true;
                }
            }
            AppCmd::CatalogLoaded(catalog) => {
                self.model.set_catalog(catalog);
                self.content_dirty = true;
            }
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        let snap = self.scheduler.snapshot();
        sync_progress_pill(
            &widgets.pill_revealer,
            &widgets.pill_label,
            &widgets.pill_progress,
            &snap,
        );
        sync_nav_badges(
            &widgets.nav_updates_badge,
            &widgets.nav_activity_badge,
            &self.model,
            &snap,
        );
        let is_browse = self.model.tab() == ViewTab::Browse;
        let show_list_filter = matches!(self.model.tab(), ViewTab::Installed | ViewTab::Updates);
        widgets.split_view.set_show_content(true);
        widgets.content_page.set_title(tab_title(self.model.tab()));
        widgets.search_bar.set_visible(is_browse);
        widgets.search_bar.set_search_mode(is_browse);
        widgets.list_filter_bar.set_visible(show_list_filter);
        if show_list_filter {
            let (expected_filter, expected_sort) = match self.model.tab() {
                ViewTab::Installed => (self.model.installed_filter(), self.model.installed_sort()),
                _ => (self.model.updates_filter(), self.model.updates_sort()),
            };
            let sort_idx = match expected_sort {
                PackageSortOrder::NameAsc => 0,
                PackageSortOrder::SourceThenName => 1,
            };
            widgets.syncing_list_bar.set(true);
            if widgets.list_filter_entry.text().as_str() != expected_filter {
                widgets.list_filter_entry.set_text(expected_filter);
            }
            if widgets.list_sort_dropdown.selected() != sort_idx {
                widgets.list_sort_dropdown.set_selected(sort_idx);
            }
            widgets.syncing_list_bar.set(false);
        }
        sync_banner(&widgets.banner, self.model.banner());

        if let Some(idx) = TABS.iter().position(|(_, _, t)| *t == self.model.tab())
            && let Some(row) = widgets
                .nav_list
                .row_at_index(i32::try_from(idx).unwrap_or(0))
            && widgets.nav_list.selected_row().as_ref() != Some(&row)
        {
            widgets.nav_list.select_row(Some(&row));
        }

        let cb = UiCallbacks(self.sender.input_sender().clone());
        match self.model.tab() {
            ViewTab::Dashboard => {
                pages::populate_dashboard(&widgets.content_box, &self.model, &snap, &cb);
            }
            ViewTab::Browse => pages::populate_browse(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Installed => pages::populate_installed(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Updates => pages::populate_updates(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Sources => {
                pages::populate_sources(&widgets.content_box, &self.model, &snap, &cb);
            }
            ViewTab::Activity => pages::populate_activity(&widgets.content_box, &self.model, &cb),
        }
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.content_dirty = false;
        let handle_focus = matches!(message, AppMsg::FocusSearch);
        let clear_entry = matches!(message, AppMsg::ClearSearch);
        self.handle_input(message, root);
        self.flush_toasts(&widgets.toast_overlay);
        if handle_focus {
            widgets.search_entry.grab_focus();
        }
        if clear_entry {
            widgets.search_entry.set_text("");
            widgets.source_dropdown.set_selected(0);
        }
        if self.content_dirty {
            self.update_view(widgets, sender);
        } else {
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, self.model.banner());
        }
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.content_dirty = false;
        self.update_cmd(message, sender.clone(), root);
        self.flush_toasts(&widgets.toast_overlay);
        if self.content_dirty {
            self.update_view(widgets, sender);
        } else {
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, self.model.banner());
        }
    }
}

fn widgets_clone_ref(w: &AppWidgets) -> AppWidgets {
    AppWidgets {
        window: w.window.clone(),
        split_view: w.split_view.clone(),
        content_page: w.content_page.clone(),
        nav_list: w.nav_list.clone(),
        nav_updates_badge: w.nav_updates_badge.clone(),
        nav_activity_badge: w.nav_activity_badge.clone(),
        search_bar: w.search_bar.clone(),
        search_entry: w.search_entry.clone(),
        provides_toggle: w.provides_toggle.clone(),
        source_dropdown: w.source_dropdown.clone(),
        list_filter_bar: w.list_filter_bar.clone(),
        list_filter_entry: w.list_filter_entry.clone(),
        list_sort_dropdown: w.list_sort_dropdown.clone(),
        syncing_list_bar: Rc::clone(&w.syncing_list_bar),
        banner: w.banner.clone(),
        content_box: w.content_box.clone(),
        pill_revealer: w.pill_revealer.clone(),
        pill_label: w.pill_label.clone(),
        pill_progress: w.pill_progress.clone(),
        toast_overlay: w.toast_overlay.clone(),
    }
}

impl AppModel {
    fn flush_toasts(&mut self, overlay: &adw::ToastOverlay) {
        for msg in self.toast_queue.drain(..) {
            let toast = adw::Toast::new(&msg);
            toast.set_use_markup(false);
            overlay.add_toast(toast);
        }
    }

    fn dispatch_query(&mut self, label: &str, args: &[&str], kind: QueryKind) {
        let Some(inv) = self.model.bridge().invocation(args) else {
            return;
        };
        let id = self.scheduler.submit(TaskRequest::direct(
            label.to_owned(),
            inv,
            Vec::new(),
            false,
        ));
        self.assign_query_task(id, kind);
        self.content_dirty = true;
    }

    fn assign_query_task(&mut self, id: TaskId, kind: QueryKind) {
        match kind {
            QueryKind::Detect => self.model.set_active_detect_task(Some(id)),
            QueryKind::Installed => self.model.set_active_installed_task(Some(id)),
            QueryKind::Updates => self.model.set_active_updates_task(Some(id)),
            QueryKind::Sources => self.model.set_active_sources_task(Some(id)),
            QueryKind::History => self.model.set_active_history_task(Some(id)),
        }
    }

    fn dispatch_two_phase(
        &mut self,
        label: &str,
        plan_args: &[String],
        apply_args: &[String],
        locks: Vec<ResourceLock>,
    ) {
        let Some(plan_inv) = self.model.bridge().invocation_strings(plan_args) else {
            return;
        };
        let Some(apply_inv) = self.model.bridge().invocation_strings(apply_args) else {
            return;
        };
        let _ = self.scheduler.submit(TaskRequest::two_phase(
            label.to_owned(),
            plan_inv,
            apply_inv,
            locks,
            true,
        ));
        self.content_dirty = true;
    }

    fn handle_local_file(&mut self, path: &Path) {
        let path_str = path.to_string_lossy().into_owned();
        let kind = match classify_local_artifact(&path_str) {
            Ok(k) => k,
            Err(err) => {
                self.toast_queue.push(err);
                return;
            }
        };
        let from = match kind {
            crate::model::ArtifactKind::LocalRpm => "native",
            crate::model::ArtifactKind::AppImage => "appimage",
            crate::model::ArtifactKind::Tarball => "tarball",
            crate::model::ArtifactKind::FlatpakBundle => "flatpak",
        };
        let cfg = self.model.config();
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

    fn maybe_fetch_remote_icons(&self) {
        let cfg = self.model.config();
        if self.model.is_effective_offline() || !cfg.downloads.icons {
            return;
        }
        let mut urls = Vec::new();
        for pkg in self.model.browse_visible_page() {
            if let Some(comp) = self.model.catalog().find_for_package(&pkg.name)
                && let IconResolution::RemoteDownload(url) =
                    resolve_cached_or_policy(comp, &self.icon_cache_dirs, cfg)
                && !urls.contains(&url)
            {
                urls.push(url);
            }
        }
        if urls.is_empty() {
            return;
        }
        let cmd_sender = self.sender.command_sender().clone();
        spawn_remote_icon_downloads(
            urls,
            user_icon_cache_dir(),
            MAX_CONCURRENT_ICON_DOWNLOADS,
            move |count| {
                let _ = cmd_sender.send(AppCmd::IconsCached(count));
            },
        );
    }

    fn handle_scheduler_batch(&mut self, batch: &[SchedulerEvent], root: &adw::ApplicationWindow) {
        let mut completed_mutation = false;
        let mut mutation_toast: Option<String> = None;
        let mut finished_browse = false;
        let mut saw_structural_change = false;
        let mut saw_distro = false;

        for ev in batch {
            match ev {
                SchedulerEvent::StateChanged { .. }
                | SchedulerEvent::TaskSubmitted { .. }
                | SchedulerEvent::PlanReady { .. }
                | SchedulerEvent::Error { .. } => {
                    saw_structural_change = true;
                }
                SchedulerEvent::Item { kind, .. } => {
                    if kind == "distro" {
                        saw_distro = true;
                    }
                    saw_structural_change = true;
                }
                SchedulerEvent::Finished {
                    task_id,
                    state,
                    summary,
                    ..
                } => {
                    saw_structural_change = true;
                    if self.model.is_query_task(*task_id) {
                        finished_browse = true;
                    } else if matches!(state, TaskState::Succeeded | TaskState::RebootRequired) {
                        completed_mutation = true;
                        if *state == TaskState::Succeeded {
                            mutation_toast = Some(
                                summary
                                    .clone()
                                    .unwrap_or_else(|| "Operation completed.".to_owned()),
                            );
                        }
                    }
                }
                SchedulerEvent::Progress { .. } | SchedulerEvent::Warning { .. } => {}
            }
        }

        self.model.ingest_events(batch);
        if saw_distro {
            self.theme_css
                .apply(root, self.model.config(), self.model.distro(), false);
        }
        if saw_structural_change {
            self.content_dirty = true;
        }

        if let Some(toast_msg) = mutation_toast {
            self.toast_queue.push(toast_msg);
            if matches!(self.model.banner(), UiBanner::Success { .. }) {
                self.model.dismiss_banner();
            }
        }

        if let Some(draft) = self.model.take_pending_confirmation() {
            let input_tx = self.sender.input_sender().clone();
            dialogs::present_confirmation_dialog(root, &draft, &self.scheduler, move |_| {
                let _ = input_tx.send(AppMsg::RefreshAfterConfirm);
            });
        }

        if completed_mutation {
            if let Some(flow) = self.model.take_pending_two_step()
                && let MutatingOp::Install { target } = flow.op_step_2()
            {
                let cfg = self.model.config();
                let locks = infer_locks_for_action(
                    &flow.repo_source,
                    cfg.flatpak_scope_setting,
                    cfg.tarball_scope_setting,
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
            } else {
                self.refresh_lists_after_mutation();
            }
        }

        if finished_browse && self.model.tab() == ViewTab::Browse {
            self.maybe_fetch_remote_icons();
        }
    }

    fn refresh_lists_after_mutation(&mut self) {
        self.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
        if self.model.tab() == ViewTab::Installed || !self.model.installed_items().is_empty() {
            self.dispatch_query(
                "List installed",
                &["list", "--installed"],
                QueryKind::Installed,
            );
        }
        if self.model.tab() == ViewTab::Sources || !self.model.sources_items().is_empty() {
            self.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_input(&mut self, msg: AppMsg, root: &adw::ApplicationWindow) {
        match msg {
            AppMsg::SelectTab(tab) => {
                self.model.set_tab(tab);
                match tab {
                    ViewTab::Installed if self.model.installed_items().is_empty() => {
                        self.dispatch_query(
                            "List installed",
                            &["list", "--installed"],
                            QueryKind::Installed,
                        );
                    }
                    ViewTab::Sources if self.model.sources_items().is_empty() => {
                        self.dispatch_query(
                            "List sources",
                            &["sources", "list"],
                            QueryKind::Sources,
                        );
                    }
                    ViewTab::Activity if self.model.history_items().is_empty() => {
                        self.dispatch_query("Load history", &["history"], QueryKind::History);
                    }
                    _ => {}
                }
                self.content_dirty = true;
            }
            AppMsg::OpenPreferences => {
                let cfg = self.model.config().clone();
                let input_tx = self.sender.input_sender().clone();
                dialogs::present_preferences_dialog(root, &cfg, move |new_cfg| {
                    let _ = input_tx.send(AppMsg::ApplySavedConfig(Box::new(new_cfg)));
                });
            }
            AppMsg::OpenAbout => dialogs::present_about_dialog(root),
            AppMsg::OpenShortcuts => dialogs::present_shortcuts_dialog(root),
            AppMsg::OpenTaskCentre => dialogs::present_task_centre_dialog(root, &self.scheduler),
            AppMsg::OpenFeedback => dialogs::present_feedback_dialog(root, self.model.config()),
            AppMsg::BannerAction => match self.model.banner().clone() {
                UiBanner::Error { .. } | UiBanner::MissingHostCli => {
                    dialogs::present_feedback_dialog(root, self.model.config());
                }
                UiBanner::Offline => {
                    let cfg = self.model.config().clone();
                    let input_tx = self.sender.input_sender().clone();
                    dialogs::present_preferences_dialog(root, &cfg, move |new_cfg| {
                        let _ = input_tx.send(AppMsg::ApplySavedConfig(Box::new(new_cfg)));
                    });
                }
                _ => {
                    self.model.dismiss_banner();
                    self.content_dirty = true;
                }
            },
            AppMsg::CheckUpdates => {
                self.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
                record_updates_cache_now();
            }
            AppMsg::SystemUpgrade => {
                self.dispatch_two_phase(
                    "System upgrade",
                    &["upgrade".into()],
                    &["--yes".into(), "upgrade".into()],
                    vec![ResourceLock::NativeSystem],
                );
            }
            AppMsg::OpenLocalFileChooser => {
                let chooser = gtk::FileDialog::builder()
                    .title("Open Local Package")
                    .build();
                let input_tx = self.sender.input_sender().clone();
                chooser.open(Some(root), gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res
                        && let Some(path) = file.path()
                    {
                        let _ = input_tx.send(AppMsg::DropLocalFile(path));
                    }
                });
            }
            AppMsg::DropLocalFile(path) => self.handle_local_file(&path),
            AppMsg::Search {
                query,
                provides,
                source,
            } => {
                let q = query.trim().to_owned();
                if q.is_empty() {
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
                args.push(q.clone());
                if let Some(inv) = self.model.bridge().invocation_strings(&args) {
                    let id = self.scheduler.submit(TaskRequest::direct(
                        format!("Search {q}"),
                        inv,
                        Vec::new(),
                        false,
                    ));
                    self.model.begin_browse_search(&q, Some(id));
                    self.content_dirty = true;
                }
            }
            AppMsg::SelectBrowseCategory(category) => {
                self.model.select_browse_category(&category);
                self.content_dirty = true;
                self.maybe_fetch_remote_icons();
            }
            AppMsg::ClearSearch => {
                self.model.clear_browse_search();
                self.content_dirty = true;
            }
            AppMsg::BrowsePage(p) => {
                self.model.set_browse_page(p);
                self.content_dirty = true;
                self.maybe_fetch_remote_icons();
            }
            AppMsg::InstalledPage(p) => {
                self.model.set_installed_page(p);
                self.content_dirty = true;
            }
            AppMsg::UpdatesPage(p) => {
                self.model.set_updates_page(p);
                self.content_dirty = true;
            }
            AppMsg::InstalledFilter(q) => {
                self.model.set_installed_filter(&q);
                self.content_dirty = true;
            }
            AppMsg::InstalledSort(s) => {
                self.model.set_installed_sort(s);
                self.content_dirty = true;
            }
            AppMsg::UpdatesFilter(q) => {
                self.model.set_updates_filter(&q);
                self.content_dirty = true;
            }
            AppMsg::UpdatesSort(s) => {
                self.model.set_updates_sort(s);
                self.content_dirty = true;
            }
            AppMsg::ListFilterInput(q) => {
                match self.model.tab() {
                    ViewTab::Installed => self.model.set_installed_filter(&q),
                    ViewTab::Updates => self.model.set_updates_filter(&q),
                    _ => return,
                }
                self.content_dirty = true;
            }
            AppMsg::ListSortInput(s) => {
                match self.model.tab() {
                    ViewTab::Installed => self.model.set_installed_sort(s),
                    ViewTab::Updates => self.model.set_updates_sort(s),
                    _ => return,
                }
                self.content_dirty = true;
            }
            AppMsg::RefreshInstalled => {
                self.dispatch_query(
                    "List installed",
                    &["list", "--installed"],
                    QueryKind::Installed,
                );
            }
            AppMsg::RefreshHistory => {
                self.dispatch_query("Load history", &["history"], QueryKind::History);
            }
            AppMsg::RefreshActiveTab => match self.model.tab() {
                ViewTab::Dashboard | ViewTab::Updates => {
                    self.dispatch_query(
                        "Check updates",
                        &["list", "--updates"],
                        QueryKind::Updates,
                    );
                }
                ViewTab::Installed => {
                    self.dispatch_query(
                        "List installed",
                        &["list", "--installed"],
                        QueryKind::Installed,
                    );
                }
                ViewTab::Sources => {
                    self.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
                }
                ViewTab::Activity => {
                    self.dispatch_query("Load history", &["history"], QueryKind::History);
                }
                ViewTab::Browse => {
                    if let Some(q) = self.model.last_browse_query().map(str::to_owned) {
                        let _ = self.sender.input_sender().send(AppMsg::Search {
                            query: q,
                            provides: false,
                            source: None,
                        });
                    }
                }
            },
            AppMsg::Install { source, pkg, repo } => {
                self.handle_install(source, pkg, repo.as_deref());
            }
            AppMsg::Remove { source, pkg } => {
                let cfg = self.model.config();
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
            AppMsg::UpdatePkg { source, pkg } => {
                let cfg = self.model.config();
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
            AppMsg::UpdateAll => self.handle_update_all(),
            AppMsg::IgnoreUpdate(pkg) => {
                if ignore_update_package(self.model.config_mut(), &pkg)
                    && self.model.config().save().is_ok()
                {
                    self.model.drop_ignored_update(&pkg);
                    self.toast_queue.push(format!("Ignored updates for {pkg}."));
                    self.content_dirty = true;
                }
            }
            AppMsg::SourceAdd { from, name, uri } => {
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
            AppMsg::SourceEnable { from, id } => {
                let plan = vec![
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    from.clone(),
                    id.clone(),
                ];
                let mut apply = vec!["--yes".into()];
                apply.extend(plan.iter().cloned());
                let locks = if from == "flatpak" {
                    infer_locks_for_action(
                        "flatpak",
                        self.model.config().flatpak_scope_setting,
                        self.model.config().tarball_scope_setting,
                        &id,
                    )
                } else {
                    vec![ResourceLock::NativeSystem]
                };
                self.dispatch_two_phase(&format!("Enable source {id}"), &plan, &apply, locks);
            }
            AppMsg::SourceToggle { from, id, remove } => {
                let verb = if remove { "remove" } else { "disable" };
                let plan = vec![
                    "sources".into(),
                    verb.into(),
                    "--from".into(),
                    from.clone(),
                    id.clone(),
                ];
                let mut apply = vec!["--yes".into()];
                apply.extend(plan.iter().cloned());
                let locks = if from == "flatpak" {
                    infer_locks_for_action(
                        "flatpak",
                        self.model.config().flatpak_scope_setting,
                        self.model.config().tarball_scope_setting,
                        &id,
                    )
                } else {
                    vec![ResourceLock::NativeSystem]
                };
                self.dispatch_two_phase(&format!("Source {verb} {id}"), &plan, &apply, locks);
            }
            AppMsg::MoveSourcePriority { index, delta } => {
                if move_source_priority(self.model.config_mut(), index, delta)
                    && self.model.config().save().is_ok()
                {
                    self.toast_queue
                        .push("Saved source priority order.".to_owned());
                    self.content_dirty = true;
                }
            }
            AppMsg::Rollback { source, tx_id } => self.handle_rollback(&source, &tx_id),
            AppMsg::ApplySavedConfig(cfg) => {
                self.model.apply_config(*cfg);
                self.theme_css
                    .apply(root, self.model.config(), self.model.distro(), true);
                self.content_dirty = true;
            }
            AppMsg::ThemeAppearanceChanged => {
                self.theme_css
                    .apply(root, self.model.config(), self.model.distro(), false);
            }
            AppMsg::RefreshAfterConfirm => self.content_dirty = true,
            AppMsg::FocusSearch => {
                self.model.set_tab(ViewTab::Browse);
                self.content_dirty = true;
            }
            AppMsg::QuitApp => root.close(),
        }
    }

    /// Returns an immutable reference to the underlying pure-Rust [`GuiModel`].
    #[must_use]
    pub const fn state(&self) -> &GuiModel {
        &self.model
    }

    /// Returns the shared [`ExecutionScheduler`].
    #[must_use]
    pub const fn scheduler(&self) -> &Arc<ExecutionScheduler> {
        &self.scheduler
    }

    fn handle_install(&mut self, source: String, pkg: String, repo: Option<&str>) {
        let cfg = self.model.config().clone();
        if let Some(repo_id) = repo
            && let Some(flow) = TwoStepRepoTrust::plan_if_needed(&source, repo_id, &pkg, &cfg)
        {
            self.model.set_pending_two_step(Some(flow.clone()));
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

    fn handle_rollback(&mut self, source: &str, tx_id: &str) {
        let provider_from = match source {
            "dnf" | "dnf5" | "zypper" | "rpm-ostree" | "transactional-update" => "native",
            other => other,
        };
        let cfg = self.model.config();
        let locks = infer_locks_for_action(
            provider_from,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            tx_id,
        );
        let mut plan = vec!["rollback".into(), "--from".into(), provider_from.to_owned()];
        match provider_from {
            "flatpak" => plan.push(cfg.effective_flatpak_scope().flag().to_owned()),
            "tarball" => plan.push(match cfg.tarball_scope_setting {
                rpmx_core::config::ScopeSetting::System => "--system".into(),
                rpmx_core::config::ScopeSetting::User | rpmx_core::config::ScopeSetting::Ask => {
                    "--user".into()
                }
            }),
            _ => {}
        }
        plan.push(tx_id.to_owned());
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        self.dispatch_two_phase(
            &format!("Rollback {provider_from} #{tx_id}"),
            &plan,
            &apply,
            locks,
        );
    }

    fn handle_update_all(&mut self) {
        let updates = self.model.updates_items().to_vec();
        if updates.is_empty() {
            return;
        }
        let has_native = updates.iter().any(|u| u.source == "native");
        let has_flatpak = updates.iter().any(|u| u.source == "flatpak");
        if has_native {
            self.dispatch_two_phase(
                "Update all native packages",
                &["update".into(), "--from".into(), "native".into()],
                &[
                    "--yes".into(),
                    "update".into(),
                    "--from".into(),
                    "native".into(),
                ],
                vec![ResourceLock::NativeSystem],
            );
        }
        if has_flatpak {
            let locks = infer_locks_for_action(
                "flatpak",
                self.model.config().flatpak_scope_setting,
                self.model.config().tarball_scope_setting,
                "flatpak",
            );
            self.dispatch_two_phase(
                "Update all Flatpaks",
                &["update".into(), "--from".into(), "flatpak".into()],
                &[
                    "--yes".into(),
                    "update".into(),
                    "--from".into(),
                    "flatpak".into(),
                ],
                locks,
            );
        }
        for pkg in updates.into_iter().filter(|u| u.source == "appimage") {
            let locks = infer_locks_for_action(
                "appimage",
                self.model.config().flatpak_scope_setting,
                self.model.config().tarball_scope_setting,
                &pkg.name,
            );
            self.dispatch_two_phase(
                &format!("Update {}", pkg.name),
                &[
                    "update".into(),
                    "--from".into(),
                    "appimage".into(),
                    pkg.name.clone(),
                ],
                &[
                    "--yes".into(),
                    "update".into(),
                    "--from".into(),
                    "appimage".into(),
                    pkg.name,
                ],
                locks,
            );
        }
    }
}

fn build_header_bar(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) -> adw::HeaderBar {
    let header_bar = adw::HeaderBar::new();
    header_bar.add_css_class("rpmx-content-header");
    let menu_model = gio::Menu::new();
    menu_model.append(Some("Task Centre"), Some("win.tasks"));
    menu_model.append(Some("Preferences"), Some("win.preferences"));
    menu_model.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    menu_model.append(Some("Report Issue or Feedback"), Some("win.feedback"));
    menu_model.append(Some("About YAPA"), Some("win.about"));

    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu_model)
        .primary(true)
        .tooltip_text("Main Menu")
        .build();
    menu_btn.update_property(&[gtk::accessible::Property::Label("Main menu")]);

    let actions: [(&str, u8); 5] = [
        ("tasks", 0),
        ("preferences", 1),
        ("shortcuts", 2),
        ("feedback", 3),
        ("about", 4),
    ];
    for (name, kind) in actions {
        let act = gio::SimpleAction::new(name, None);
        let t = tx.clone();
        act.connect_activate(move |_, _| {
            let msg = match kind {
                0 => AppMsg::OpenTaskCentre,
                1 => AppMsg::OpenPreferences,
                2 => AppMsg::OpenShortcuts,
                3 => AppMsg::OpenFeedback,
                _ => AppMsg::OpenAbout,
            };
            let _ = t.send(msg);
        });
        root.add_action(&act);
    }

    header_bar.pack_end(&menu_btn);
    header_bar
}

fn build_search_widgets() -> (
    gtk::SearchBar,
    gtk::Box,
    gtk::SearchEntry,
    gtk::ToggleButton,
    gtk::DropDown,
) {
    let search_bar = gtk::SearchBar::new();
    let search_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .width_chars(8)
        .placeholder_text("Search packages or file capabilities…")
        .build();
    search_entry.update_property(&[gtk::accessible::Property::Label("Search packages")]);

    let filter_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let provides_toggle = gtk::ToggleButton::with_label("Match Files");
    provides_toggle.add_css_class("rpmx-btn");
    provides_toggle.set_tooltip_text(Some(
        "Match package file paths and provided capabilities (--provides)",
    ));
    provides_toggle.update_property(&[gtk::accessible::Property::Label("Match provided files")]);

    let source_items = [
        "All Sources",
        "native",
        "flatpak",
        "copr",
        "obs",
        "appimage",
        "tarball",
        "cargo-binstall",
        "github-releases",
    ];
    let source_model = gtk::StringList::new(&source_items);
    let source_dropdown = gtk::DropDown::new(Some(source_model), gtk::Expression::NONE);
    source_dropdown.set_tooltip_text(Some("Filter search results by package source"));
    source_dropdown.update_property(&[gtk::accessible::Property::Label("Filter by source")]);

    filter_box.append(&source_dropdown);
    filter_box.append(&provides_toggle);
    search_box.append(&search_entry);
    search_box.append(&filter_box);
    search_bar.set_child(Some(&search_box));
    (
        search_bar,
        search_box,
        search_entry,
        provides_toggle,
        source_dropdown,
    )
}

fn build_sidebar_page() -> (adw::NavigationPage, gtk::ListBox, gtk::Label, gtk::Label) {
    let nav_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    nav_list.add_css_class("navigation-sidebar");
    nav_list.add_css_class("rpmx-sidebar-list");
    nav_list.update_property(&[gtk::accessible::Property::Label("Primary sections")]);

    let nav_updates_badge = gtk::Label::builder()
        .css_classes(["rpmx-nav-badge", "rpmx-nav-badge-accent", "numeric"])
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    let nav_activity_badge = gtk::Label::builder()
        .css_classes(["rpmx-nav-badge", "rpmx-nav-badge-muted", "numeric"])
        .valign(gtk::Align::Center)
        .visible(false)
        .build();

    for (title, icon_name, tab) in TABS {
        let row_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(10)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(8)
            .margin_end(8)
            .build();
        let icon = gtk::Image::builder()
            .icon_name(icon_name)
            .pixel_size(16)
            .valign(gtk::Align::Center)
            .build();
        let lbl = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .hexpand(true)
            .build();
        row_box.append(&icon);
        row_box.append(&lbl);
        if tab == ViewTab::Updates {
            row_box.append(&nav_updates_badge);
        } else if tab == ViewTab::Activity {
            row_box.append(&nav_activity_badge);
        }
        nav_list.append(&row_box);
    }

    let brand_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .build();
    let emblem = gtk::Box::builder()
        .css_classes(["rpmx-brand-badge"])
        .valign(gtk::Align::Center)
        .build();
    emblem.append(
        &gtk::Image::builder()
            .icon_name("package-x-generic-symbolic")
            .pixel_size(14)
            .build(),
    );
    let brand_lbl = gtk::Label::builder()
        .label("YAPA")
        .css_classes(["heading"])
        .build();
    brand_box.append(&emblem);
    brand_box.append(&brand_lbl);
    let side_hb = adw::HeaderBar::builder().title_widget(&brand_box).build();
    side_hb.add_css_class("rpmx-sidebar-bar");

    let sidebar_toolbar = adw::ToolbarView::new();
    sidebar_toolbar.add_top_bar(&side_hb);
    sidebar_toolbar.set_content(Some(&nav_list));
    let sidebar_page = adw::NavigationPage::builder()
        .title("YAPA")
        .child(&sidebar_toolbar)
        .build();
    (
        sidebar_page,
        nav_list,
        nav_updates_badge,
        nav_activity_badge,
    )
}

fn build_list_filter_bar() -> (gtk::Box, gtk::SearchEntry, gtk::DropDown) {
    let bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .visible(false)
        .build();
    let entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .width_chars(8)
        .placeholder_text("Filter list by package or source…")
        .build();
    entry.update_property(&[gtk::accessible::Property::Label("Filter listed packages")]);
    let sort_model = gtk::StringList::new(&["Sort: Name (A–Z)", "Sort: Source"]);
    let sort_dd = gtk::DropDown::new(Some(sort_model), gtk::Expression::NONE);
    sort_dd.update_property(&[gtk::accessible::Property::Label("Sort package list")]);
    bar.append(&entry);
    bar.append(&sort_dd);
    (bar, entry, sort_dd)
}

fn build_shell_widgets(
    root: &adw::ApplicationWindow,
    sender: &ComponentSender<AppModel>,
) -> AppWidgets {
    let split_view = adw::NavigationSplitView::new();
    let bp_cond = adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Sp,
    );
    let breakpoint = adw::Breakpoint::new(bp_cond);
    breakpoint.add_setter(&split_view, "collapsed", Some(&true.to_value()));
    root.add_breakpoint(breakpoint);

    let (sidebar_page, nav_list, nav_updates_badge, nav_activity_badge) = build_sidebar_page();

    let content_toolbar = adw::ToolbarView::new();
    let header_bar = build_header_bar(root, sender.input_sender());
    content_toolbar.add_top_bar(&header_bar);
    let (search_bar, search_box, search_entry, provides_toggle, source_dropdown) =
        build_search_widgets();
    search_bar.set_visible(false);
    let (list_filter_bar, list_filter_entry, list_sort_dropdown) = build_list_filter_bar();
    let syncing_list_bar = Rc::new(Cell::new(false));
    let sb_ref = search_box.clone();
    let lfb_ref = list_filter_bar.clone();
    split_view.connect_collapsed_notify(move |sv| {
        let orient = if sv.is_collapsed() {
            gtk::Orientation::Vertical
        } else {
            gtk::Orientation::Horizontal
        };
        sb_ref.set_orientation(orient);
        lfb_ref.set_orientation(orient);
    });
    content_toolbar.add_top_bar(&search_bar);
    content_toolbar.add_top_bar(&list_filter_bar);

    let main_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    let banner = adw::Banner::new("");
    banner.set_use_markup(false);
    main_col.append(&banner);

    let content_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(12)
        .margin_end(12)
        .build();
    let content_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&content_box)
        .build();
    main_col.append(&content_scroll);

    let (pill_revealer, pill_btn, pill_label, pill_progress) = build_progress_pill();
    main_col.append(&pill_revealer);

    content_toolbar.set_content(Some(&main_col));
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&content_toolbar));

    let content_page = adw::NavigationPage::builder()
        .title("Dashboard")
        .child(&toast_overlay)
        .build();
    split_view.set_sidebar(Some(&sidebar_page));
    split_view.set_content(Some(&content_page));
    split_view.set_show_content(true);
    root.set_content(Some(&split_view));

    wire_shell_events(
        root,
        &nav_list,
        &search_entry,
        &provides_toggle,
        &source_dropdown,
        &list_filter_entry,
        &list_sort_dropdown,
        &syncing_list_bar,
        &banner,
        &pill_btn,
        sender.input_sender(),
    );
    install_shortcuts(root, sender.input_sender());

    AppWidgets {
        window: root.clone(),
        split_view,
        content_page,
        nav_list,
        nav_updates_badge,
        nav_activity_badge,
        search_bar,
        search_entry,
        provides_toggle,
        source_dropdown,
        list_filter_bar,
        list_filter_entry,
        list_sort_dropdown,
        syncing_list_bar,
        banner,
        content_box,
        pill_revealer,
        pill_label,
        pill_progress,
        toast_overlay,
    }
}

fn build_progress_pill() -> (gtk::Revealer, gtk::Button, gtk::Label, gtk::ProgressBar) {
    let pill_revealer = gtk::Revealer::new();
    let pill_btn = gtk::Button::new();
    pill_btn.add_css_class("rpmx-pill");
    pill_btn.update_property(&[gtk::accessible::Property::Label("Open Task Centre")]);
    let pill_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();
    let pill_label = gtk::Label::builder()
        .label("Idle")
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(relm4::gtk::pango::EllipsizeMode::End)
        .build();
    let pill_progress = gtk::ProgressBar::builder()
        .valign(gtk::Align::Center)
        .width_request(120)
        .build();
    pill_row.append(&pill_label);
    pill_row.append(&pill_progress);
    pill_btn.set_child(Some(&pill_row));
    pill_revealer.set_child(Some(&pill_btn));
    (pill_revealer, pill_btn, pill_label, pill_progress)
}

#[allow(clippy::too_many_arguments)]
fn wire_shell_events(
    root: &adw::ApplicationWindow,
    nav_list: &gtk::ListBox,
    search_entry: &gtk::SearchEntry,
    provides_toggle: &gtk::ToggleButton,
    source_dropdown: &gtk::DropDown,
    list_filter_entry: &gtk::SearchEntry,
    list_sort_dropdown: &gtk::DropDown,
    syncing_list_bar: &Rc<Cell<bool>>,
    banner: &adw::Banner,
    pill_btn: &gtk::Button,
    tx: &Sender<AppMsg>,
) {
    let nav_tx = tx.clone();
    nav_list.connect_row_selected(move |_, row| {
        if let Some(r) = row
            && let Ok(idx) = usize::try_from(r.index())
            && let Some((_, _, tab)) = TABS.get(idx)
        {
            let _ = nav_tx.send(AppMsg::SelectTab(*tab));
        }
    });

    let search_tx = tx.clone();
    let pt = provides_toggle.clone();
    let sd = source_dropdown.clone();
    search_entry.connect_activate(move |entry| {
        let query = entry.text().to_string();
        let src = selected_source_filter(&sd);
        let _ = search_tx.send(AppMsg::Search {
            query,
            provides: pt.is_active(),
            source: src,
        });
    });

    let lf_tx = tx.clone();
    let filter_sync = Rc::clone(syncing_list_bar);
    list_filter_entry.connect_search_changed(move |entry| {
        if filter_sync.get() {
            return;
        }
        let _ = lf_tx.send(AppMsg::ListFilterInput(entry.text().to_string()));
    });

    let ls_tx = tx.clone();
    let sort_sync = Rc::clone(syncing_list_bar);
    list_sort_dropdown.connect_selected_notify(move |dd| {
        if sort_sync.get() {
            return;
        }
        let order = if dd.selected() == 1 {
            PackageSortOrder::SourceThenName
        } else {
            PackageSortOrder::NameAsc
        };
        let _ = ls_tx.send(AppMsg::ListSortInput(order));
    });

    let b_tx = tx.clone();
    banner.connect_button_clicked(move |_| {
        let _ = b_tx.send(AppMsg::BannerAction);
    });

    let p_tx = tx.clone();
    pill_btn.connect_clicked(move |_| {
        let _ = p_tx.send(AppMsg::OpenTaskCentre);
    });

    let drop_target = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
    let d_tx = tx.clone();
    drop_target.connect_drop(move |_, value, _, _| {
        if let Ok(file) = value.get::<gio::File>()
            && let Some(path) = file.path()
        {
            let _ = d_tx.send(AppMsg::DropLocalFile(path));
            return true;
        }
        false
    });
    root.add_controller(drop_target);
}

fn install_shortcuts(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    let ctrl = gtk::ShortcutController::new();
    ctrl.set_scope(gtk::ShortcutScope::Local);
    let pairs: [(&str, u8); 6] = [
        ("<Primary>f", 0),
        ("<Primary>comma", 1),
        ("F5", 2),
        ("<Primary>o", 3),
        ("<Primary>question", 4),
        ("<Primary>q", 5),
    ];
    for (accel, variant) in pairs {
        let t = tx.clone();
        let action = gtk::CallbackAction::new(move |_, _| {
            let next = match variant {
                0 => AppMsg::FocusSearch,
                1 => AppMsg::OpenPreferences,
                2 => AppMsg::RefreshActiveTab,
                3 => AppMsg::OpenLocalFileChooser,
                4 => AppMsg::OpenShortcuts,
                _ => AppMsg::QuitApp,
            };
            let _ = t.send(next);
            glib::Propagation::Stop
        });
        if let Some(trigger) = gtk::ShortcutTrigger::parse_string(accel) {
            ctrl.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(action)));
        }
    }
    root.add_controller(ctrl);
}

const fn tab_title(tab: ViewTab) -> &'static str {
    match tab {
        ViewTab::Dashboard => "Dashboard",
        ViewTab::Browse => "Browse",
        ViewTab::Installed => "Installed",
        ViewTab::Updates => "Updates",
        ViewTab::Sources => "Sources",
        ViewTab::Activity => "Activity",
    }
}

fn sync_nav_badges(
    updates_badge: &gtk::Label,
    activity_badge: &gtk::Label,
    model: &GuiModel,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    let upd_count = model.updates_items().len();
    updates_badge.set_visible(upd_count > 0);
    if upd_count > 0 {
        updates_badge.set_text(&upd_count.to_string());
    }

    let active_tasks = snap.tasks.iter().filter(|t| !t.state.is_terminal()).count();
    activity_badge.set_visible(active_tasks > 0);
    if active_tasks > 0 {
        activity_badge.set_text(&active_tasks.to_string());
    }
}

fn selected_source_filter(dd: &gtk::DropDown) -> Option<String> {
    match dd.selected() {
        1 => Some("native".to_owned()),
        2 => Some("flatpak".to_owned()),
        3 => Some("copr".to_owned()),
        4 => Some("obs".to_owned()),
        5 => Some("appimage".to_owned()),
        6 => Some("tarball".to_owned()),
        7 => Some("cargo-binstall".to_owned()),
        8 => Some("github-releases".to_owned()),
        _ => None,
    }
}

fn sync_progress_pill(
    revealer: &gtk::Revealer,
    label: &gtk::Label,
    progress: &gtk::ProgressBar,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    if let Some(task) = snap.tasks.iter().rev().find(|t| !t.state.is_terminal()) {
        let text = task.progress_message.as_deref().map_or_else(
            || format!("{} — {}", task.label, format_task_state_label(task.state)),
            |msg| format!("{}: {msg}", task.label),
        );
        label.set_text(&text);
        if let Some(pct) = task.progress_percent {
            progress.set_fraction(f64::from((pct / 100.0).clamp(0.0, 1.0)));
        } else {
            progress.pulse();
        }
        revealer.set_reveal_child(true);
    } else {
        revealer.set_reveal_child(false);
    }
}

fn sync_banner(widget: &adw::Banner, state: &UiBanner) {
    match state {
        UiBanner::None => {
            widget.set_button_label(None);
            widget.set_revealed(false);
        }
        UiBanner::MissingHostCli => {
            widget.set_title(
                "Host rpmx CLI not found. Install rpmx on the host to execute package actions.",
            );
            widget.set_button_label(Some("Report Issue"));
            widget.set_revealed(true);
        }
        UiBanner::Offline => {
            widget.set_title("Offline Mode enabled — querying local caches only.");
            widget.set_button_label(Some("Preferences"));
            widget.set_revealed(true);
        }
        UiBanner::RebootRequired { summary } => {
            widget.set_title(&format!("Restart Required: {summary}"));
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
        UiBanner::PermissionDenied { message } => {
            widget.set_title(&format!("Authorization Cancelled: {message}"));
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
        UiBanner::Error { message, .. } => {
            widget.set_title(message);
            widget.set_button_label(Some("Report Issue"));
            widget.set_revealed(true);
        }
        UiBanner::Success { message } => {
            widget.set_title(message);
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
    }
}
