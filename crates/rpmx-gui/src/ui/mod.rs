//! Relm4 `0.11.0` + GTK4 + libadwaita (`gnome_48`) graphical shell for `rpmx-gui`.

/// Runtime staging for the bundled desktop entry and `hicolor` application icon.
#[path = "resources/desktop_icon.rs"]
pub mod desktop_icon;
/// Libadwaita dialogs (Task Centre, confirmation sheet, preferences, feedback, about, shortcuts).
#[path = "views/dialogs/mod.rs"]
pub mod dialogs;
/// Content page builders for Dashboard, Browse, Installed, Updates, Sources, and Activity.
#[path = "views/pages.rs"]
pub mod pages;
/// Distribution and repository source logo widgets.
#[path = "resources/source_logos.rs"]
pub mod source_logos;
/// Semantic CSS palette tokens and structural CSS kit.
#[path = "theme/themes.rs"]
pub mod themes;

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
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
use rpmx_core::config::{RpmxConfig, ScopeSetting};
use rpmx_core::scheduler::{
    ExecutionScheduler, ResourceLock, SchedulerConfig, SchedulerEvent, SubprocessExecutor, TaskId,
    TaskRequest, TaskState,
};

use crate::bridge::{detect_cli_bridge, infer_locks_for_action};
use crate::catalog::{
    AppStreamCatalog, IconResolution, IconResolveQuery, cached_flathub_icon_candidates,
    cached_icon_filename, default_icon_cache_dirs, is_valid_flatpak_app_id, load_default_catalog,
    resolve_package_icon_with, spawn_remote_and_flathub_icon_downloads, user_icon_cache_dir,
};
use crate::model::{
    BatchSelectionTarget, GuiLaunchOptions, GuiModel, InstalledFilterChip, LayoutMode,
    MAX_CONCURRENT_ICON_DOWNLOADS, PackageSortOrder, TwoStepRepoTrust, UiBanner, ViewTab,
    classify_local_artifact, format_task_state_label, ignore_update_package, local_cache_root,
    move_source_priority, read_updates_cache_timestamp_at, record_updates_cache_now_at,
    should_refresh_updates_cache, unignore_update_package,
};

const LIST_INSTALLED_ARGS: &[&str] = &["list", "--installed", "--include-meta"];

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
    pub config_path: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
}

/// UI inputs handled cleanly inside the Relm4 event loop.
#[derive(Debug)]
pub enum AppMsg {
    SelectTab(ViewTab),
    OpenPreferences,
    OpenPreferencesPage(&'static str),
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
    ClearSearchIfSearched,
    RetryBrowse,
    BrowsePage(usize),
    InstalledPage(usize),
    UpdatesPage(usize),
    InstalledFilter(String),
    InstalledSort(PackageSortOrder),
    InstalledChip(InstalledFilterChip),
    InstalledToggleSelect(bool),
    InstalledTogglePkg {
        target: BatchSelectionTarget,
        selected: bool,
    },
    InstalledRemoveSelected,
    InstalledCleanUnused,
    AdoptAppImage(String),
    OstreeOverrideRemove(Vec<String>),
    OstreeOverrideReplace(String),
    OstreeOverrideReset(Vec<String>),
    UpdatesFilter(String),
    UpdatesSort(PackageSortOrder),
    ListFilterInput(String),
    ListSortInput(PackageSortOrder),
    RefreshInstalled,
    RefreshSources,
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
        scope: Option<String>,
    },
    UpdatePkg {
        source: String,
        pkg: String,
    },
    UpdateAll,
    IgnoreUpdate(String),
    UnignoreUpdate(String),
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
    ViewportCollapsed(bool),
    StatStripCompact(bool),
    PackageRowCompact(bool),
    RefreshAfterConfirm,
    FocusSearch,
    QuitApp,
}

/// Background command messages delivered into [`AppModel::update_cmd`].
#[derive(Debug)]
pub enum AppCmd {
    SchedulerBatch(Vec<SchedulerEvent>),
    IconsCached(usize),
    CatalogLoaded(Box<AppStreamCatalog>),
}

#[derive(Debug, Clone)]
struct ToastItem {
    title: String,
    undo_ignore_pkg: Option<String>,
}

impl ToastItem {
    const fn plain(title: String) -> Self {
        Self {
            title,
            undo_ignore_pkg: None,
        }
    }

    const fn with_undo(title: String, pkg: String) -> Self {
        Self {
            title,
            undo_ignore_pkg: Some(pkg),
        }
    }
}

/// Main Relm4 component owning application state and scheduler coordination.
pub struct AppModel {
    model: GuiModel,
    scheduler: Arc<ExecutionScheduler>,
    icon_cache_dirs: Vec<PathBuf>,
    in_flight_icon_urls: HashSet<String>,
    attempted_flathub_ids: HashSet<String>,
    theme_css: themes::ThemeCssController,
    content_dirty: bool,
    pending_show_content: bool,
    prev_held_locks: BTreeSet<ResourceLock>,
    toast_queue: Vec<ToastItem>,
    config_path: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    skip_startup_queries: bool,
    pending_batch_remove_task: Option<TaskId>,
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
    pub top_bar_slot: adw::Bin,
    pub search_bar: gtk::SearchBar,
    pub search_entry: gtk::SearchEntry,
    pub syncing_search_entry: Rc<Cell<bool>>,
    pub provides_toggle: gtk::ToggleButton,
    pub source_dropdown: gtk::DropDown,
    pub list_filter_bar: gtk::SearchBar,
    pub list_filter_entry: gtk::SearchEntry,
    pub list_sort_dropdown: gtk::DropDown,
    pub syncing_list_bar: Rc<Cell<bool>>,
    pub syncing_nav_list: Rc<Cell<bool>>,
    pub banner: adw::Banner,
    pub content_stack: gtk::Stack,
    pub content_scroll: gtk::ScrolledWindow,
    pub status_box: gtk::Box,
    pub content_box: gtk::Box,
    pub sources_widgets: pages::SourcesWidgets,
    pub pill_revealer: gtk::Revealer,
    pub pill_btn: gtk::Button,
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

    fn on_manage_ignored(&self) {
        let _ = self.0.send(AppMsg::OpenPreferencesPage("updates"));
    }

    fn on_select_tab(&self, tab: ViewTab) {
        let _ = self.0.send(AppMsg::SelectTab(tab));
    }

    fn on_refresh_installed(&self) {
        let _ = self.0.send(AppMsg::RefreshInstalled);
    }

    fn on_refresh_sources(&self) {
        let _ = self.0.send(AppMsg::RefreshSources);
    }

    fn on_refresh_history(&self) {
        let _ = self.0.send(AppMsg::RefreshHistory);
    }

    fn on_retry_browse(&self) {
        let _ = self.0.send(AppMsg::RetryBrowse);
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

    fn on_installed_chip(&self, chip: InstalledFilterChip) {
        let _ = self.0.send(AppMsg::InstalledChip(chip));
    }

    fn on_installed_toggle_select(&self, active: bool) {
        let _ = self.0.send(AppMsg::InstalledToggleSelect(active));
    }

    fn on_installed_toggle_pkg(&self, target: BatchSelectionTarget, selected: bool) {
        let _ = self.0.send(AppMsg::InstalledTogglePkg { target, selected });
    }

    fn on_installed_remove_selected(&self) {
        let _ = self.0.send(AppMsg::InstalledRemoveSelected);
    }

    fn on_installed_clean_unused(&self) {
        let _ = self.0.send(AppMsg::InstalledCleanUnused);
    }

    fn on_adopt_appimage(&self, binary_path: String) {
        let _ = self.0.send(AppMsg::AdoptAppImage(binary_path));
    }

    fn on_ostree_override_remove(&self, pkgs: Vec<String>) {
        let _ = self.0.send(AppMsg::OstreeOverrideRemove(pkgs));
    }

    fn on_ostree_override_replace(&self, rpm_path: String) {
        let _ = self.0.send(AppMsg::OstreeOverrideReplace(rpm_path));
    }

    fn on_ostree_override_reset(&self, pkgs: Vec<String>) {
        let _ = self.0.send(AppMsg::OstreeOverrideReset(pkgs));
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

    fn on_remove(&self, source: String, pkg: String, scope: Option<String>) {
        let _ = self.0.send(AppMsg::Remove { source, pkg, scope });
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
    desktop_icon::ensure_runtime_desktop_icon_fallback();
    gtk::Window::set_default_icon_name(APP_ID);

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

fn register_startup_app_icon(
    root: &adw::ApplicationWindow,
    cache_dir: Option<&Path>,
) -> gtk::gdk::Display {
    let display = gtk::prelude::WidgetExt::display(root);
    let cache_root = cache_dir.map_or_else(local_cache_root, Path::to_path_buf);
    desktop_icon::ensure_bundled_app_icon_at(&gtk::IconTheme::for_display(&display), &cache_root);
    gtk::Window::set_default_icon_name(APP_ID);
    root.set_icon_name(Some(APP_ID));
    display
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
        mut init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let display = register_startup_app_icon(&root, init.cache_dir.as_deref());
        let theme_css = themes::ThemeCssController::install(&display);
        let dark_tx = sender.input_sender().clone();
        adw::StyleManager::default().connect_dark_notify(move |_| {
            let _ = dark_tx.send(AppMsg::ThemeAppearanceChanged);
        });

        let (model, scheduler, icon_cache_dirs) = init_runtime_deps(&mut init);
        let widgets = build_shell_widgets(&root, &sender);
        subscribe_scheduler_batches(&scheduler, &sender);
        let run_startup = !init.headless_smoke && !init.skip_startup_queries;
        let mut app = build_app_model(
            &init,
            (model, scheduler, icon_cache_dirs),
            theme_css,
            &sender,
        );

        if run_startup {
            dispatch_startup_queries(
                &mut app,
                init.open_file.as_deref(),
                init.open_settings,
                &sender,
            );
        }
        app.theme_css
            .apply(&root, app.model.config(), app.model.distro(), true);
        schedule_headless_smoke_close(&root, init.headless_smoke);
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
                if count > 0
                    && matches!(
                        self.model.tab(),
                        ViewTab::Browse | ViewTab::Installed | ViewTab::Updates
                    )
                {
                    self.content_dirty = true;
                }
            }
            AppCmd::CatalogLoaded(catalog) => {
                self.model.set_catalog(*catalog);
                if let Some(cat) = self.model.active_browse_category().map(str::to_owned) {
                    self.model.select_browse_category(&cat);
                }
                if matches!(
                    self.model.tab(),
                    ViewTab::Browse | ViewTab::Installed | ViewTab::Updates
                ) {
                    self.content_dirty = true;
                    self.maybe_fetch_remote_icons();
                }
            }
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        let snap = self.scheduler.snapshot();
        sync_progress_pill(
            &widgets.pill_revealer,
            &widgets.pill_btn,
            &widgets.pill_label,
            &widgets.pill_progress,
            &snap,
        );
        sync_nav_badges(
            &widgets.nav_list,
            &widgets.nav_updates_badge,
            &widgets.nav_activity_badge,
            &self.model,
            &snap,
        );
        let is_browse = self.model.tab() == ViewTab::Browse;
        let show_list_filter = should_show_list_filter(&self.model);
        widgets.content_page.set_title(tab_title(self.model.tab()));
        ensure_back_button_a11y(widgets.content_page.upcast_ref());
        sync_top_bar_slot(
            &widgets.top_bar_slot,
            &widgets.search_bar,
            &widgets.list_filter_bar,
            is_browse,
            show_list_filter,
        );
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
        sync_banner(&widgets.banner, &self.model);

        if let Some(idx) = TABS.iter().position(|(_, _, t)| *t == self.model.tab())
            && let Some(row) = widgets
                .nav_list
                .row_at_index(i32::try_from(idx).unwrap_or(0))
            && widgets.nav_list.selected_row().as_ref() != Some(&row)
        {
            widgets.syncing_nav_list.set(true);
            widgets.nav_list.select_row(Some(&row));
            widgets.syncing_nav_list.set(false);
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
                pages::populate_sources(
                    &widgets.content_box,
                    &widgets.sources_widgets,
                    &self.model,
                    &snap,
                    &cb,
                );
            }
            ViewTab::Activity => {
                pages::populate_activity(&widgets.content_box, &self.model, &snap, &cb);
            }
        }
        sync_content_stack(
            &widgets.content_stack,
            &widgets.content_scroll,
            &widgets.content_box,
            &widgets.status_box,
        );
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.content_dirty = false;
        let (prev_focus, prev_focus_name) = capture_focus_state(root);
        let prev_priority = matches!(message, AppMsg::MoveSourcePriority { .. })
            .then(|| self.model.config().priority.clone());
        let mut focus_ctx = focus_context_for_msg(&message);
        let handle_focus = matches!(message, AppMsg::FocusSearch);
        let clear_entry = matches!(message, AppMsg::ClearSearch);
        self.handle_input(message, root);
        if let Some(ref before) = prev_priority
            && self.model.config().priority == *before
        {
            focus_ctx = FocusContext::Preserved;
        }
        self.flush_toasts(&widgets.toast_overlay);
        if self.pending_show_content {
            widgets.split_view.set_show_content(true);
            self.pending_show_content = false;
        }
        if clear_entry {
            widgets.syncing_search_entry.set(true);
            widgets.search_entry.set_text("");
            widgets.source_dropdown.set_selected(0);
            widgets.syncing_search_entry.set(false);
        }
        if self.content_dirty {
            self.update_view(widgets, sender);
            restore_focus_after_rebuild(
                widgets.content_stack.upcast_ref(),
                prev_focus.as_ref(),
                prev_focus_name.as_deref(),
                focus_ctx,
                &self.model,
            );
        } else {
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_btn,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_list,
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, &self.model);
        }
        if handle_focus {
            if matches!(self.model.tab(), ViewTab::Installed | ViewTab::Updates)
                && should_show_list_filter(&self.model)
            {
                let _ = widgets.list_filter_entry.grab_focus();
            } else {
                let _ = widgets.search_entry.grab_focus();
            }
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
        let (prev_focus, prev_focus_name) = capture_focus_state(root);
        self.update_cmd(message, sender.clone(), root);
        self.flush_toasts(&widgets.toast_overlay);
        if self.content_dirty {
            self.update_view(widgets, sender);
            restore_focus_after_rebuild(
                widgets.content_stack.upcast_ref(),
                prev_focus.as_ref(),
                prev_focus_name.as_deref(),
                FocusContext::Preserved,
                &self.model,
            );
        } else {
            if self.model.tab() == ViewTab::Activity
                && let Some(tv_w) = find_descendant_by_name_any(
                    widgets.content_box.upcast_ref(),
                    "rpmx-activity-log-tv",
                )
                && let Ok(tv) = tv_w.downcast::<gtk::TextView>()
            {
                tv.buffer()
                    .set_text(&pages::format_activity_log_text(&self.model));
            }
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_btn,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_list,
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, &self.model);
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
        top_bar_slot: w.top_bar_slot.clone(),
        search_bar: w.search_bar.clone(),
        search_entry: w.search_entry.clone(),
        syncing_search_entry: Rc::clone(&w.syncing_search_entry),
        provides_toggle: w.provides_toggle.clone(),
        source_dropdown: w.source_dropdown.clone(),
        list_filter_bar: w.list_filter_bar.clone(),
        list_filter_entry: w.list_filter_entry.clone(),
        list_sort_dropdown: w.list_sort_dropdown.clone(),
        syncing_list_bar: Rc::clone(&w.syncing_list_bar),
        syncing_nav_list: Rc::clone(&w.syncing_nav_list),
        banner: w.banner.clone(),
        content_stack: w.content_stack.clone(),
        content_scroll: w.content_scroll.clone(),
        status_box: w.status_box.clone(),
        content_box: w.content_box.clone(),
        sources_widgets: w.sources_widgets.clone(),
        pill_revealer: w.pill_revealer.clone(),
        pill_btn: w.pill_btn.clone(),
        pill_label: w.pill_label.clone(),
        pill_progress: w.pill_progress.clone(),
        toast_overlay: w.toast_overlay.clone(),
    }
}

impl AppModel {
    fn save_config(&self) -> Result<(), String> {
        if let Some(ref path) = self.config_path {
            self.model.config().save_to(path)
        } else {
            self.model.config().save().map(|_| ())
        }
    }

    fn commit_config_change(
        &mut self,
        mutate: impl FnOnce(&mut RpmxConfig) -> bool,
        on_ok: impl FnOnce(&mut Self),
    ) {
        let prev_cfg = self.model.config().clone();
        if mutate(self.model.config_mut()) {
            match self.save_config() {
                Ok(()) => {
                    on_ok(self);
                    self.content_dirty = true;
                }
                Err(err) => {
                    *self.model.config_mut() = prev_cfg;
                    let msg = format!("Could not save configuration: {err}");
                    self.toast_queue.push(ToastItem::plain(msg.clone()));
                    self.model
                        .set_error_banner("config_save_failed", &msg, None);
                    self.content_dirty = true;
                }
            }
        }
    }

    fn flush_toasts(&mut self, overlay: &adw::ToastOverlay) {
        for item in self.toast_queue.drain(..) {
            let toast = adw::Toast::new(&item.title);
            toast.set_use_markup(false);
            if let Some(pkg) = item.undo_ignore_pkg {
                toast.set_button_label(Some("Undo"));
                let tx = self.sender.input_sender().clone();
                toast.connect_button_clicked(move |_| {
                    let _ = tx.send(AppMsg::UnignoreUpdate(pkg.clone()));
                });
            }
            overlay.add_toast(toast);
        }
    }

    fn effective_cache_root(&self) -> PathBuf {
        self.cache_dir.clone().unwrap_or_else(local_cache_root)
    }

    fn dispatch_query(&mut self, label: &str, args: &[&str], kind: QueryKind) {
        let Some(inv) = self
            .model
            .invocation_with_cache_root(args, &self.effective_cache_root())
        else {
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
    ) -> Option<TaskId> {
        let cache_root = self.effective_cache_root();
        let plan_inv = self
            .model
            .invocation_strings_with_cache_root(plan_args, &cache_root)?;
        let apply_inv = self
            .model
            .invocation_strings_with_cache_root(apply_args, &cache_root)?;
        let id = self.scheduler.submit(TaskRequest::two_phase(
            label.to_owned(),
            plan_inv,
            apply_inv,
            locks,
            true,
        ));
        self.content_dirty = true;
        Some(id)
    }

    fn maybe_present_next_confirmation(&mut self, root: &adw::ApplicationWindow) {
        if root.visible_dialog().is_some() {
            return;
        }
        let snap = self.scheduler.snapshot();
        while let Some(draft) = self.model.take_pending_confirmation() {
            let awaiting = snap
                .tasks
                .iter()
                .find(|t| t.id == draft.task_id)
                .is_some_and(|t| t.state == TaskState::AwaitingConfirmation);
            if awaiting {
                let input_tx = self.sender.input_sender().clone();
                dialogs::present_confirmation_dialog(root, &draft, &self.scheduler, move |_| {
                    let _ = input_tx.send(AppMsg::RefreshAfterConfirm);
                });
                break;
            }
        }
    }

    fn handle_local_file(&mut self, path: &Path) {
        let path_str = path.to_string_lossy().into_owned();
        let kind = match classify_local_artifact(&path_str) {
            Ok(k) => k,
            Err(err) => {
                self.toast_queue.push(ToastItem::plain(err));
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

    fn clear_stale_icon_file(path: &Path) {
        if path.is_file() && !pages::can_load_icon_file(path) {
            let _ = std::fs::remove_file(path);
        }
    }

    fn collect_single_pending_icon(
        &mut self,
        pkg: &rpmx_core::adapter::PackageSummary,
        display_theme: Option<&gtk::IconTheme>,
        pixel_size: i32,
        user_cache: &Path,
    ) -> (Option<String>, Option<String>) {
        match resolve_package_icon_with(
            IconResolveQuery {
                catalog: self.model.catalog(),
                pkg_name: &pkg.name,
                icon_dirs: &self.icon_cache_dirs,
                config: self.model.config(),
                force_offline: false,
            },
            pages::can_load_icon_file,
            |name| pages::resolve_full_color_theme_icon(display_theme, name, pixel_size),
        ) {
            IconResolution::RemoteDownload(url) if self.in_flight_icon_urls.insert(url.clone()) => {
                Self::clear_stale_icon_file(&user_cache.join(cached_icon_filename(&url)));
                (Some(url), None)
            }
            IconResolution::FallbackIcon(_) if pkg.source.eq_ignore_ascii_case("flatpak") => {
                if is_valid_flatpak_app_id(&pkg.name)
                    && self.attempted_flathub_ids.insert(pkg.name.clone())
                {
                    for cached in cached_flathub_icon_candidates(user_cache, &pkg.name) {
                        Self::clear_stale_icon_file(&cached);
                    }
                    return (None, Some(pkg.name.clone()));
                }
                (None, None)
            }
            _ => (None, None),
        }
    }

    fn collect_pending_icon_fetches(
        &mut self,
        visible: &[rpmx_core::adapter::PackageSummary],
    ) -> (Vec<String>, Vec<String>) {
        let display_theme = gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
        let pixel_size = if self.model.layout() == LayoutMode::Compact {
            24
        } else {
            32
        };
        let mut urls = Vec::new();
        let mut flathub_ids = Vec::new();
        let user_cache = user_icon_cache_dir();
        for pkg in visible {
            if urls.len() + flathub_ids.len() >= 32 {
                break;
            }
            let (url_hit, fb_hit) = self.collect_single_pending_icon(
                pkg,
                display_theme.as_ref(),
                pixel_size,
                &user_cache,
            );
            if let Some(url) = url_hit {
                urls.push(url);
            }
            if let Some(fb) = fb_hit {
                flathub_ids.push(fb);
            }
        }
        (urls, flathub_ids)
    }

    fn maybe_fetch_remote_icons(&mut self) {
        if self.model.is_effective_offline() || !self.model.config().downloads.icons {
            return;
        }
        let visible = match self.model.tab() {
            ViewTab::Browse => self.model.browse_visible_page(),
            ViewTab::Installed => self.model.installed_visible_page(),
            ViewTab::Updates => self.model.updates_visible_page(),
            _ => return,
        }
        .to_vec();
        let (urls, flathub_ids) = self.collect_pending_icon_fetches(&visible);
        if urls.is_empty() && flathub_ids.is_empty() {
            return;
        }
        let cmd_sender = self.sender.command_sender().clone();
        spawn_remote_and_flathub_icon_downloads(
            urls,
            flathub_ids,
            user_icon_cache_dir(),
            MAX_CONCURRENT_ICON_DOWNLOADS,
            move |count| {
                let _ = cmd_sender.send(AppCmd::IconsCached(count));
            },
        );
    }

    fn handle_scheduler_batch(&mut self, batch: &[SchedulerEvent], root: &adw::ApplicationWindow) {
        let mut summary = SchedulerBatchSummary::default();
        for ev in batch {
            self.classify_scheduler_event(ev, &mut summary);
        }

        self.model.ingest_events(batch);
        let snap = self.scheduler.snapshot();
        let locks_changed = snap.held_locks != self.prev_held_locks;
        self.prev_held_locks = snap.held_locks;

        if summary.saw_distro {
            self.theme_css
                .apply(root, self.model.config(), self.model.distro(), false);
        }
        if summary.saw_structural_change || locks_changed {
            self.content_dirty = true;
        }
        if let Some(toast_msg) = summary.mutation_toast {
            self.toast_queue.push(ToastItem::plain(toast_msg));
            if matches!(self.model.banner(), UiBanner::Success { .. }) {
                self.model.dismiss_banner();
            }
        }

        self.maybe_present_next_confirmation(root);
        self.process_completed_mutations(summary.completed_mutations);

        if summary.finished_list_tab {
            self.maybe_fetch_remote_icons();
        }
    }

    fn is_active_list_tab_task(&self, task_id: TaskId, tab: ViewTab) -> bool {
        matches!(
            tab,
            ViewTab::Browse if self.model.is_browse_task(task_id)
        ) || matches!(
            tab,
            ViewTab::Installed if self.model.is_installed_task(task_id)
        ) || matches!(
            tab,
            ViewTab::Updates if self.model.is_updates_task(task_id)
        )
    }

    fn maybe_mark_mutation_completed(
        summary_txt: Option<&str>,
        task_id: TaskId,
        state: TaskState,
        out: &mut SchedulerBatchSummary,
    ) {
        if matches!(state, TaskState::Succeeded | TaskState::RebootRequired) {
            out.completed_mutations.push(task_id);
        }
        if state == TaskState::Succeeded {
            out.mutation_toast =
                Some(summary_txt.map_or_else(|| "Operation completed.".to_owned(), str::to_owned));
        }
    }

    fn classify_finished_event(
        &self,
        task_id: TaskId,
        state: TaskState,
        summary_txt: Option<&str>,
        tab: ViewTab,
        out: &mut SchedulerBatchSummary,
    ) {
        if self.is_active_list_tab_task(task_id, tab) {
            out.finished_list_tab = true;
        }
        if self.model.is_updates_task(task_id) && state == TaskState::Succeeded {
            record_updates_cache_now_at(&self.effective_cache_root());
        }
        if self.model.is_query_task(task_id) {
            if tab == ViewTab::Dashboard || self.task_matches_tab(task_id, tab) {
                out.saw_structural_change = true;
            }
            return;
        }
        out.saw_structural_change = true;
        Self::maybe_mark_mutation_completed(summary_txt, task_id, state, out);
    }

    fn classify_scheduler_event(&self, ev: &SchedulerEvent, out: &mut SchedulerBatchSummary) {
        let tab = self.model.tab();
        match ev {
            SchedulerEvent::TaskSubmitted { .. }
            | SchedulerEvent::StateChanged { .. }
            | SchedulerEvent::PlanReady { .. }
            | SchedulerEvent::Progress { .. }
            | SchedulerEvent::Warning { .. } => {}
            SchedulerEvent::Error { task_id, .. } => {
                if tab == ViewTab::Dashboard || self.task_matches_tab(*task_id, tab) {
                    out.saw_structural_change = true;
                }
            }
            SchedulerEvent::Item { task_id, kind, .. } => {
                if kind == "distro" {
                    out.saw_distro = true;
                }
                if self.item_matches_tab(*task_id, kind, tab) {
                    out.saw_structural_change = true;
                }
            }
            SchedulerEvent::Finished {
                task_id,
                state,
                summary,
                ..
            } => self.classify_finished_event(*task_id, *state, summary.as_deref(), tab, out),
        }
    }

    const fn task_matches_tab(&self, task_id: TaskId, tab: ViewTab) -> bool {
        match tab {
            ViewTab::Dashboard => true,
            ViewTab::Browse => self.model.is_browse_task(task_id),
            ViewTab::Installed => self.model.is_installed_task(task_id),
            ViewTab::Updates => self.model.is_updates_task(task_id),
            ViewTab::Sources => self.model.is_sources_task(task_id),
            ViewTab::Activity => self.model.is_history_task(task_id),
        }
    }

    fn package_item_matches_tab(&self, task_id: TaskId, tab: ViewTab) -> bool {
        (self.model.is_browse_task(task_id) && tab == ViewTab::Browse)
            || (self.model.is_installed_task(task_id)
                && matches!(tab, ViewTab::Installed | ViewTab::Dashboard))
            || (self.model.is_updates_task(task_id)
                && matches!(tab, ViewTab::Updates | ViewTab::Dashboard))
    }

    fn item_matches_tab(&self, task_id: TaskId, kind: &str, tab: ViewTab) -> bool {
        match kind {
            "distro" => tab == ViewTab::Dashboard,
            "package" => self.package_item_matches_tab(task_id, tab),
            "source" => matches!(tab, ViewTab::Sources | ViewTab::Dashboard),
            "history-entry" => matches!(tab, ViewTab::Activity | ViewTab::Dashboard),
            "installed-meta" => {
                self.model.is_installed_task(task_id)
                    && matches!(tab, ViewTab::Installed | ViewTab::Dashboard)
            }
            _ => false,
        }
    }

    fn clear_completed_batch_selection(&mut self, tid: TaskId) {
        if self.pending_batch_remove_task == Some(tid) {
            self.pending_batch_remove_task = None;
            self.model.set_installed_select_mode(false);
            self.content_dirty = true;
        }
    }

    fn process_completed_mutations(&mut self, completed_mutations: Vec<TaskId>) {
        let mut need_refresh = false;
        for tid in completed_mutations {
            self.clear_completed_batch_selection(tid);
            if let Some(flow) = self.model.take_ready_two_step(tid)
                && let MutatingOp::Install { target } = flow.op_step_2()
            {
                if flow.repo_source == "copr" && target.contains('/') {
                    self.toast_queue.push(ToastItem::plain(format!(
                        "Enabled COPR repository {}. Search for a package name to install from it.",
                        flow.repo_id
                    )));
                    need_refresh = true;
                } else {
                    let step2_source = if matches!(flow.repo_source.as_str(), "copr" | "obs") {
                        "native"
                    } else {
                        flow.repo_source.as_str()
                    };
                    let cfg = self.model.config();
                    let locks = infer_locks_for_action(
                        step2_source,
                        cfg.flatpak_scope_setting,
                        cfg.tarball_scope_setting,
                        &target,
                    );
                    let _ = self.dispatch_two_phase(
                        &format!("Install {target}"),
                        &[
                            "install".into(),
                            "--from".into(),
                            step2_source.into(),
                            target.clone(),
                        ],
                        &[
                            "--yes".into(),
                            "install".into(),
                            "--from".into(),
                            step2_source.into(),
                            target,
                        ],
                        locks,
                    );
                }
            } else {
                need_refresh = true;
            }
        }
        if need_refresh {
            self.refresh_lists_after_mutation();
        }
    }

    fn refresh_lists_after_mutation(&mut self) {
        if !self.model.is_updates_loading() {
            self.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
        }
        if !self.model.is_installed_loading()
            && (self.model.tab() == ViewTab::Installed
                || self.model.has_queried_installed()
                || !self.model.installed_items().is_empty())
        {
            self.dispatch_query("List installed", LIST_INSTALLED_ARGS, QueryKind::Installed);
        }
        if !self.model.is_sources_loading()
            && (self.model.tab() == ViewTab::Sources
                || self.model.has_queried_sources()
                || !self.model.sources_items().is_empty())
        {
            self.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
        }
    }

    const fn is_tab_query_unstarted(is_loading: bool, has_queried: bool, has_error: bool) -> bool {
        !is_loading && !has_queried && !has_error
    }

    fn can_run_initial_updates_query(&self) -> bool {
        let model = &self.model;
        !self.skip_startup_queries
            && !model.is_effective_offline()
            && Self::is_tab_query_unstarted(
                model.is_updates_loading(),
                model.has_queried_updates(),
                model.updates_error().is_some(),
            )
    }

    fn is_tab_initial_query_ready(&self, tab: ViewTab) -> bool {
        let model = &self.model;
        match tab {
            ViewTab::Installed => Self::is_tab_query_unstarted(
                model.is_installed_loading(),
                model.has_queried_installed(),
                model.installed_error().is_some(),
            ),
            ViewTab::Sources => Self::is_tab_query_unstarted(
                model.is_sources_loading(),
                model.has_queried_sources(),
                model.sources_error().is_some(),
            ),
            ViewTab::Updates => self.can_run_initial_updates_query(),
            ViewTab::Activity => Self::is_tab_query_unstarted(
                model.is_history_loading(),
                model.has_queried_history(),
                model.history_error().is_some(),
            ),
            ViewTab::Dashboard | ViewTab::Browse => false,
        }
    }

    fn tab_initial_query_spec(
        &self,
        tab: ViewTab,
    ) -> Option<(&'static str, &'static [&'static str], QueryKind)> {
        if !self.is_tab_initial_query_ready(tab) {
            return None;
        }
        match tab {
            ViewTab::Installed => {
                Some(("List installed", LIST_INSTALLED_ARGS, QueryKind::Installed))
            }
            ViewTab::Sources => Some(("List sources", &["sources", "list"], QueryKind::Sources)),
            ViewTab::Updates => Some(("Check updates", &["list", "--updates"], QueryKind::Updates)),
            ViewTab::Activity => Some(("Load history", &["history"], QueryKind::History)),
            ViewTab::Dashboard | ViewTab::Browse => None,
        }
    }

    fn dispatch_tab_initial_query(&mut self, tab: ViewTab) {
        if let Some((title, args, kind)) = self.tab_initial_query_spec(tab) {
            self.dispatch_query(title, args, kind);
        }
    }

    fn handle_select_tab(&mut self, tab: ViewTab) {
        let changed = self.model.tab() != tab;
        self.pending_show_content = true;
        self.model.set_tab(tab);
        self.dispatch_tab_initial_query(tab);
        if changed {
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        }
    }

    fn handle_banner_action(&mut self, root: &adw::ApplicationWindow) {
        match self.model.banner().clone() {
            UiBanner::MissingHostCli => self.present_feedback(root),
            UiBanner::Offline if self.model.is_transient_offline() => {
                self.model.clear_transient_offline();
                self.in_flight_icon_urls.clear();
                self.attempted_flathub_ids.clear();
                self.toast_queue.push(ToastItem::plain(
                    "Returned online for this session.".to_owned(),
                ));
                self.content_dirty = true;
                self.maybe_fetch_remote_icons();
            }
            UiBanner::Offline => self.open_preferences_dialog(root, None),
            _ => {
                self.model.dismiss_banner();
                self.content_dirty = true;
            }
        }
    }

    fn present_feedback(&self, root: &adw::ApplicationWindow) {
        let logs: Vec<String> = self.model.activity_logs().iter().cloned().collect();
        dialogs::present_feedback_dialog_with_context(
            root,
            self.model.config(),
            self.model.bridge(),
            self.model.distro(),
            &logs,
        );
    }

    fn handle_search_msg(&mut self, query: &str, provides: bool, source: Option<String>) {
        let q = query.trim().to_owned();
        if q.is_empty() {
            return;
        }
        let mut args = vec!["search".to_owned()];
        if provides {
            args.push("--provides".to_owned());
        }
        if let Some(ref src) = source {
            args.push("--from".to_owned());
            args.push(src.clone());
        }
        args.push(q.clone());
        let Some(inv) = self
            .model
            .invocation_strings_with_cache_root(&args, &self.effective_cache_root())
        else {
            return;
        };
        if let Some(prev_id) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(prev_id);
        }
        let id = self.scheduler.submit(TaskRequest::direct(
            format!("Search {q}"),
            inv,
            Vec::new(),
            false,
        ));
        self.model
            .begin_browse_search_with_opts(&q, provides, source, Some(id));
        self.content_dirty = true;
    }

    fn dispatch_query_if_idle(
        &mut self,
        loading: bool,
        title: &str,
        args: &[&str],
        kind: QueryKind,
    ) {
        if !loading {
            self.dispatch_query(title, args, kind);
        }
    }

    fn handle_refresh_active_tab(&mut self) {
        match self.model.tab() {
            ViewTab::Dashboard | ViewTab::Updates => self.dispatch_query_if_idle(
                self.model.is_updates_loading(),
                "Check updates",
                &["list", "--updates"],
                QueryKind::Updates,
            ),
            ViewTab::Installed => self.dispatch_query_if_idle(
                self.model.is_installed_loading(),
                "List installed",
                LIST_INSTALLED_ARGS,
                QueryKind::Installed,
            ),
            ViewTab::Sources => self.dispatch_query_if_idle(
                self.model.is_sources_loading(),
                "List sources",
                &["sources", "list"],
                QueryKind::Sources,
            ),
            ViewTab::Activity => self.dispatch_query_if_idle(
                self.model.is_history_loading(),
                "Load history",
                &["history"],
                QueryKind::History,
            ),
            ViewTab::Browse => self.refresh_or_retry_browse(),
        }
    }

    fn dispatch_scoped_pkg_action(
        &mut self,
        title_verb: &str,
        subcmd: &str,
        source: String,
        pkg: String,
    ) {
        let cfg = self.model.config();
        let locks = infer_locks_for_action(
            &source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg,
        );
        let _ = self.dispatch_two_phase(
            &format!("{title_verb} {pkg}"),
            &[subcmd.into(), "--from".into(), source.clone(), pkg.clone()],
            &["--yes".into(), subcmd.into(), "--from".into(), source, pkg],
            locks,
        );
    }

    fn dispatch_source_verb(&mut self, title_verb: &str, verb: &str, from: &str, source_id: &str) {
        let plan = vec![
            "sources".into(),
            verb.into(),
            "--from".into(),
            from.into(),
            source_id.into(),
        ];
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let locks = pages::configured_source_locks(from, source_id, &self.model);
        let _ = self.dispatch_two_phase(&format!("{title_verb} {source_id}"), &plan, &apply, locks);
    }

    fn handle_remove_msg(
        &mut self,
        source: String,
        pkg: String,
        scope: Option<&str>,
    ) -> Option<TaskId> {
        let cfg = self.model.config();
        let explicit_scope = match scope.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("user") => Some(ScopeSetting::User),
            Some(s) if s.eq_ignore_ascii_case("system") => Some(ScopeSetting::System),
            _ => None,
        };
        let locks = infer_locks_for_action(
            &source,
            explicit_scope.unwrap_or(cfg.flatpak_scope_setting),
            explicit_scope.unwrap_or(cfg.tarball_scope_setting),
            &pkg,
        );
        let label = format!("Remove {pkg}");
        let mut plan_args: Vec<String> = Vec::with_capacity(5);
        let mut apply_args: Vec<String> = Vec::with_capacity(6);
        if let Some(sc) = explicit_scope {
            let flag = match sc {
                ScopeSetting::User => "--user",
                ScopeSetting::System => "--system",
                ScopeSetting::Ask => unreachable!("explicit_scope is User or System"),
            };
            plan_args.push(flag.into());
            apply_args.push(flag.into());
        }
        plan_args.extend([
            "remove".into(),
            "--from".into(),
            source.clone(),
            pkg.clone(),
        ]);
        apply_args.extend([
            "--yes".into(),
            "remove".into(),
            "--from".into(),
            source,
            pkg,
        ]);
        self.dispatch_two_phase(&label, &plan_args, &apply_args, locks)
    }

    fn explicit_scope_for_str(raw: Option<&str>) -> Option<ScopeSetting> {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("user") => Some(ScopeSetting::User),
            Some(s) if s.eq_ignore_ascii_case("system") => Some(ScopeSetting::System),
            _ => None,
        }
    }

    fn build_batch_remove_locks(&self, targets: &[BatchSelectionTarget]) -> Vec<ResourceLock> {
        let cfg = self.model.config();
        let mut locks = Vec::new();
        for target in targets {
            let explicit = Self::explicit_scope_for_str(target.scope.as_deref());
            let fp = explicit.unwrap_or(cfg.flatpak_scope_setting);
            let tb = explicit.unwrap_or(cfg.tarball_scope_setting);
            for lock in infer_locks_for_action(&target.source, fp, tb, &target.name) {
                if !locks.contains(&lock) {
                    locks.push(lock);
                }
            }
        }
        locks
    }

    fn homogeneous_target_source(targets: &[BatchSelectionTarget]) -> Option<&str> {
        let first = targets.first()?.source.as_str();
        targets.iter().all(|t| t.source == first).then_some(first)
    }

    fn homogeneous_target_scope(targets: &[BatchSelectionTarget]) -> Option<ScopeSetting> {
        let first = Self::explicit_scope_for_str(targets.first()?.scope.as_deref())?;
        targets
            .iter()
            .all(|t| Self::explicit_scope_for_str(t.scope.as_deref()) == Some(first))
            .then_some(first)
    }

    fn build_batch_plan_args(targets: &[BatchSelectionTarget]) -> Vec<String> {
        let homogeneous_source = Self::homogeneous_target_source(targets);
        let mut plan_args = Vec::with_capacity(targets.len() + 4);
        if homogeneous_source.is_some()
            && let Some(sc) = Self::homogeneous_target_scope(targets)
        {
            let flag = match sc {
                ScopeSetting::User => "--user",
                ScopeSetting::System => "--system",
                ScopeSetting::Ask => unreachable!("explicit scope"),
            };
            plan_args.push(flag.into());
        }
        plan_args.push("remove".into());
        if let Some(src) = homogeneous_source {
            plan_args.extend(["--from".into(), src.into()]);
        }
        plan_args.extend(targets.iter().map(|t| t.name.clone()));
        plan_args
    }

    fn handle_batch_remove_msg(&mut self) {
        let targets = self.model.selected_installed_targets();
        if targets.is_empty() {
            return;
        }
        if targets.len() == 1 {
            let t = &targets[0];
            self.pending_batch_remove_task =
                self.handle_remove_msg(t.source.clone(), t.name.clone(), t.scope.as_deref());
            return;
        }
        let plan_args = Self::build_batch_plan_args(&targets);
        let mut apply_args = Vec::with_capacity(plan_args.len() + 1);
        apply_args.push("--yes".into());
        apply_args.extend(plan_args.iter().cloned());
        let label = format!("Remove {} packages", targets.len());
        let locks = self.build_batch_remove_locks(&targets);
        self.pending_batch_remove_task =
            self.dispatch_two_phase(&label, &plan_args, &apply_args, locks);
    }

    fn handle_clean_unused_msg(&mut self) {
        let plan_args = vec!["cleanup".to_owned()];
        let apply_args = vec!["--yes".to_owned(), "cleanup".to_owned()];
        let locks = crate::model::clean_unused_locks(self.model.config().flatpak_scope_setting);
        let _ = self.dispatch_two_phase("Clean unused packages", &plan_args, &apply_args, locks);
    }

    fn handle_adopt_appimage_msg(&mut self, binary_path: &str) {
        let trimmed = binary_path.trim();
        if trimmed.is_empty() {
            return;
        }
        let plan_args = vec!["adopt".to_owned(), "--".to_owned(), trimmed.to_owned()];
        let apply_args = vec![
            "--yes".to_owned(),
            "adopt".to_owned(),
            "--".to_owned(),
            trimmed.to_owned(),
        ];
        let locks = infer_locks_for_action(
            "appimage",
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            trimmed,
        );
        let _ = self.dispatch_two_phase("Adopt AppImage", &plan_args, &apply_args, locks);
    }

    fn handle_ostree_override_msg(&mut self, subcmd: &str, targets: Vec<String>) {
        let clean: Vec<String> = targets
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        if clean.is_empty() {
            return;
        }
        let mut plan_args = Vec::with_capacity(clean.len() + 3);
        plan_args.extend([
            "ostree-override".to_owned(),
            subcmd.to_owned(),
            "--".to_owned(),
        ]);
        plan_args.extend(clean);
        let mut apply_args = Vec::with_capacity(plan_args.len() + 1);
        apply_args.push("--yes".to_owned());
        apply_args.extend(plan_args.iter().cloned());
        let label = format!("Base override {subcmd}");
        let _ = self.dispatch_two_phase(
            &label,
            &plan_args,
            &apply_args,
            vec![ResourceLock::NativeSystem],
        );
    }

    fn open_local_file_chooser(&self, root: &adw::ApplicationWindow) {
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

    fn handle_clear_search(&mut self, only_if_active: bool) {
        let should_clear = !only_if_active
            || self.model.browse_has_searched()
            || self.model.is_browse_loading()
            || self.model.browse_error().is_some();
        if !should_clear {
            return;
        }
        if let Some(tid) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(tid);
        }
        self.model.clear_browse_search();
        self.content_dirty = true;
    }

    fn apply_active_list_filter(&mut self, query: &str) -> bool {
        match self.model.tab() {
            ViewTab::Installed => self.model.set_installed_filter(query),
            ViewTab::Updates => self.model.set_updates_filter(query),
            _ => return false,
        }
        true
    }

    fn apply_active_list_sort(&mut self, sort_order: PackageSortOrder) -> bool {
        match self.model.tab() {
            ViewTab::Installed => self.model.set_installed_sort(sort_order),
            ViewTab::Updates => self.model.set_updates_sort(sort_order),
            _ => return false,
        }
        true
    }

    fn apply_direct_list_bar_state(&mut self, msg: AppMsg) -> Result<(), AppMsg> {
        match msg {
            AppMsg::BrowsePage(page) => self.model.set_browse_page(page),
            AppMsg::InstalledPage(page) => self.model.set_installed_page(page),
            AppMsg::UpdatesPage(page) => self.model.set_updates_page(page),
            AppMsg::InstalledFilter(query) => self.model.set_installed_filter(&query),
            AppMsg::InstalledSort(sort_order) => self.model.set_installed_sort(sort_order),
            unhandled_msg => return Err(unhandled_msg),
        }
        Ok(())
    }

    fn apply_active_or_updates_list_bar_state(&mut self, msg: AppMsg) -> Result<bool, AppMsg> {
        let changed = match msg {
            AppMsg::UpdatesFilter(query) => {
                self.model.set_updates_filter(&query);
                true
            }
            AppMsg::UpdatesSort(sort_order) => {
                self.model.set_updates_sort(sort_order);
                true
            }
            AppMsg::ListFilterInput(query) => self.apply_active_list_filter(&query),
            AppMsg::ListSortInput(sort_order) => self.apply_active_list_sort(sort_order),
            unhandled_msg => return Err(unhandled_msg),
        };
        Ok(changed)
    }

    fn handle_list_bar_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        let changed = match self.apply_direct_list_bar_state(msg) {
            Ok(()) => true,
            Err(next_msg) => match self.apply_active_or_updates_list_bar_state(next_msg) {
                Ok(applied) => applied,
                Err(unhandled_msg) => return Some(unhandled_msg),
            },
        };
        if changed {
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        }
        None
    }

    fn handle_ignore_update_msg(&mut self, pkg: String, ignore: bool) {
        let pkg_cb = pkg.clone();
        self.commit_config_change(
            move |cfg| {
                if ignore {
                    ignore_update_package(cfg, &pkg)
                } else {
                    unignore_update_package(cfg, &pkg)
                }
            },
            move |app| {
                app.model.drop_ignored_update(&pkg_cb);
                let toast = if ignore {
                    ToastItem::with_undo(format!("Ignored updates for {pkg_cb}."), pkg_cb)
                } else {
                    ToastItem::plain(format!("Restored updates for {pkg_cb}."))
                };
                app.toast_queue.push(toast);
            },
        );
    }

    fn handle_source_add_msg(&mut self, from: &str, name: &str, uri: Option<&str>) {
        let mut plan = vec![
            "sources".into(),
            "add".into(),
            "--from".into(),
            from.into(),
            name.into(),
        ];
        if let Some(u) = uri {
            plan.push(u.into());
        }
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let locks = infer_locks_for_action(
            from,
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            name,
        );
        let _ = self.dispatch_two_phase(&format!("Add source {name}"), &plan, &apply, locks);
    }

    fn handle_viewport_collapsed(&mut self, collapsed: bool) {
        let prev = self.model.layout();
        let prev_stats = self.model.is_stat_strip_compact();
        self.model.set_layout_collapsed(collapsed);
        if self.model.layout() != prev || self.model.is_stat_strip_compact() != prev_stats {
            self.content_dirty = true;
        }
    }

    fn handle_focus_search_msg(&mut self) {
        let keep_list_filter = matches!(self.model.tab(), ViewTab::Installed | ViewTab::Updates)
            && should_show_list_filter(&self.model);
        self.pending_show_content = true;
        if !keep_list_filter {
            self.model.set_tab(ViewTab::Browse);
            self.content_dirty = true;
        }
    }

    fn update_compact_flag(&mut self, is_row: bool, compact: bool) {
        let changed = if is_row {
            let prev = self.model.is_package_row_compact();
            self.model.set_package_row_compact(compact);
            self.model.is_package_row_compact() != prev
        } else {
            let prev = self.model.is_stat_strip_compact();
            self.model.set_stat_strip_compact(compact);
            self.model.is_stat_strip_compact() != prev
        };
        if changed {
            self.content_dirty = true;
        }
    }

    fn handle_ui_layout_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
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
            AppMsg::ViewportCollapsed(collapsed) => self.handle_viewport_collapsed(collapsed),
            AppMsg::StatStripCompact(compact) => self.update_compact_flag(false, compact),
            AppMsg::PackageRowCompact(compact) => self.update_compact_flag(true, compact),
            AppMsg::RefreshAfterConfirm => {
                self.content_dirty = true;
                self.maybe_present_next_confirmation(root);
            }
            AppMsg::FocusSearch => self.handle_focus_search_msg(),
            other => return Some(other),
        }
        None
    }

    fn handle_select_browse_category_msg(&mut self, category: &str) {
        if let Some(prev_id) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(prev_id);
        }
        self.pending_show_content = true;
        self.model.select_browse_category(category);
        self.content_dirty = true;
        self.maybe_fetch_remote_icons();
    }

    fn handle_refresh_query_msg(&mut self, msg: &AppMsg) -> bool {
        match msg {
            AppMsg::CheckUpdates => self.dispatch_query_if_idle(
                self.model.is_updates_loading(),
                "Check updates",
                &["list", "--updates"],
                QueryKind::Updates,
            ),
            AppMsg::RefreshInstalled => self.dispatch_query_if_idle(
                self.model.is_installed_loading(),
                "List installed",
                LIST_INSTALLED_ARGS,
                QueryKind::Installed,
            ),
            AppMsg::RefreshSources => self.dispatch_query_if_idle(
                self.model.is_sources_loading(),
                "List sources",
                &["sources", "list"],
                QueryKind::Sources,
            ),
            AppMsg::RefreshHistory => self.dispatch_query_if_idle(
                self.model.is_history_loading(),
                "Load history",
                &["history"],
                QueryKind::History,
            ),
            AppMsg::RefreshActiveTab => self.handle_refresh_active_tab(),
            _ => return false,
        }
        true
    }

    fn handle_modal_dialog_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
            AppMsg::OpenPreferences => self.open_preferences_dialog(root, None),
            AppMsg::OpenPreferencesPage(page_name) => {
                self.open_preferences_dialog(root, Some(page_name));
            }
            AppMsg::OpenAbout => dialogs::present_about_dialog(root),
            AppMsg::OpenShortcuts => dialogs::present_shortcuts_dialog(root),
            AppMsg::OpenTaskCentre => dialogs::present_task_centre_dialog(root, &self.scheduler),
            AppMsg::OpenFeedback => self.present_feedback(root),
            unhandled_msg => return Some(unhandled_msg),
        }
        None
    }

    fn handle_window_or_dialog_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        let next_msg = self.handle_modal_dialog_msg(msg, root)?;
        match next_msg {
            AppMsg::SelectTab(tab) => self.handle_select_tab(tab),
            AppMsg::BannerAction => self.handle_banner_action(root),
            AppMsg::QuitApp => root.close(),
            unhandled_msg => return Some(unhandled_msg),
        }
        None
    }

    fn handle_browse_or_file_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
            AppMsg::OpenLocalFileChooser => self.open_local_file_chooser(root),
            AppMsg::DropLocalFile(path) => self.handle_local_file(&path),
            AppMsg::Search {
                query,
                provides,
                source,
            } => self.handle_search_msg(&query, provides, source),
            AppMsg::SelectBrowseCategory(category) => {
                self.handle_select_browse_category_msg(&category);
            }
            AppMsg::ClearSearch => self.handle_clear_search(false),
            AppMsg::ClearSearchIfSearched => self.handle_clear_search(true),
            AppMsg::RetryBrowse => self.refresh_or_retry_browse(),
            other => return Some(other),
        }
        None
    }

    fn handle_pkg_mutation_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::SystemUpgrade => {
                let _ = self.dispatch_two_phase(
                    "System upgrade",
                    &["upgrade".into()],
                    &["--yes".into(), "upgrade".into()],
                    vec![ResourceLock::NativeSystem],
                );
            }
            AppMsg::Install { source, pkg, repo } => {
                self.handle_install(source, pkg, repo.as_deref());
            }
            AppMsg::Remove { source, pkg, scope } => {
                let _ = self.handle_remove_msg(source, pkg, scope.as_deref());
            }
            AppMsg::UpdatePkg { source, pkg } => {
                self.dispatch_scoped_pkg_action("Update", "update", source, pkg);
            }
            AppMsg::UpdateAll => self.handle_update_all(),
            AppMsg::IgnoreUpdate(pkg) => self.handle_ignore_update_msg(pkg, true),
            AppMsg::UnignoreUpdate(pkg) => self.handle_ignore_update_msg(pkg, false),
            other => return Some(other),
        }
        None
    }

    fn handle_source_or_rollback_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::SourceAdd { from, name, uri } => {
                self.handle_source_add_msg(&from, &name, uri.as_deref());
            }
            AppMsg::SourceEnable { from, id } => {
                self.dispatch_source_verb("Enable source", "add", &from, &id);
            }
            AppMsg::SourceToggle { from, id, remove } => {
                let verb = if remove { "remove" } else { "disable" };
                self.dispatch_source_verb("Source", verb, &from, &id);
            }
            AppMsg::MoveSourcePriority { index, delta } => self.commit_config_change(
                |cfg| move_source_priority(cfg, index, delta),
                |app| {
                    app.toast_queue
                        .push(ToastItem::plain("Saved source priority order.".to_owned()));
                },
            ),
            AppMsg::Rollback { source, tx_id } => self.handle_rollback(&source, &tx_id),
            _ => {}
        }
    }

    fn handle_installed_batch_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::InstalledChip(chip) => {
                self.model.set_installed_chip(chip);
                self.content_dirty = true;
            }
            AppMsg::InstalledToggleSelect(active) => {
                self.model.set_installed_select_mode(active);
                self.content_dirty = true;
            }
            AppMsg::InstalledTogglePkg { target, selected } => {
                self.model.set_installed_pkg_selected(&target, selected);
                self.content_dirty = true;
            }
            AppMsg::InstalledRemoveSelected => self.handle_batch_remove_msg(),
            AppMsg::InstalledCleanUnused => self.handle_clean_unused_msg(),
            other => return Some(other),
        }
        None
    }

    fn handle_installed_adopt_ostree_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::AdoptAppImage(path) => self.handle_adopt_appimage_msg(&path),
            AppMsg::OstreeOverrideRemove(pkgs) => {
                self.handle_ostree_override_msg("remove", pkgs);
            }
            AppMsg::OstreeOverrideReplace(rpm_path) => {
                self.handle_ostree_override_msg("replace", vec![rpm_path]);
            }
            AppMsg::OstreeOverrideReset(pkgs) => {
                self.handle_ostree_override_msg("reset", pkgs);
            }
            other => return Some(other),
        }
        None
    }

    fn handle_input(&mut self, msg: AppMsg, root: &adw::ApplicationWindow) {
        if self.handle_refresh_query_msg(&msg) {
            return;
        }
        if let Some(rest) = self
            .handle_window_or_dialog_msg(msg, root)
            .and_then(|m| self.handle_browse_or_file_msg(m, root))
            .and_then(|m| self.handle_pkg_mutation_msg(m))
            .and_then(|m| self.handle_installed_batch_msg(m))
            .and_then(|m| self.handle_installed_adopt_ostree_msg(m))
            .and_then(|m| self.handle_list_bar_msg(m))
            .and_then(|m| self.handle_ui_layout_msg(m, root))
        {
            self.handle_source_or_rollback_msg(rest);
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

    fn open_preferences_dialog(&self, root: &adw::ApplicationWindow, page_name: Option<&str>) {
        let cfg = self.model.config().clone();
        let input_tx = self.sender.input_sender().clone();
        let dlg = dialogs::present_preferences_dialog_with_path(
            root,
            &cfg,
            self.model.distro(),
            self.config_path.clone(),
            move |new_cfg| {
                let _ = input_tx.send(AppMsg::ApplySavedConfig(Box::new(new_cfg)));
            },
        );
        if let Some(page) = page_name {
            dlg.set_visible_page_name(page);
        }
    }

    fn refresh_or_retry_browse(&mut self) {
        if self.model.is_browse_loading() {
            return;
        }
        if let Some(cat) = self.model.active_browse_category().map(str::to_owned) {
            self.model.select_browse_category(&cat);
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        } else if let Some(q) = self.model.last_browse_query().map(str::to_owned) {
            let provides = self.model.last_browse_provides();
            let source = self.model.last_browse_source().map(str::to_owned);
            let _ = self.sender.input_sender().send(AppMsg::Search {
                query: q,
                provides,
                source,
            });
        }
    }

    fn handle_install(&mut self, source: String, pkg: String, repo: Option<&str>) {
        let cfg = self.model.config().clone();
        if let Some(repo_id) = repo
            && let Some(flow) = TwoStepRepoTrust::plan_if_needed(&source, repo_id, &pkg, &cfg)
            && let MutatingOp::SourceAdd { name, .. } = flow.op_step_1()
            && let Some(step1_id) = self.dispatch_two_phase(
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
                    source.clone(),
                    name,
                ],
                vec![ResourceLock::NativeSystem],
            )
        {
            self.model.register_two_step(step1_id, flow);
            return;
        }
        if source.eq_ignore_ascii_case("copr") && pkg.contains('/') {
            let _ = self.dispatch_two_phase(
                &format!("Enable repo {pkg}"),
                &[
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    "copr".into(),
                    pkg.clone(),
                ],
                &[
                    "--yes".into(),
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    "copr".into(),
                    pkg,
                ],
                vec![ResourceLock::NativeSystem],
            );
            return;
        }
        let effective_source = if source.eq_ignore_ascii_case("obs") {
            "native".to_owned()
        } else {
            source
        };
        self.dispatch_scoped_pkg_action("Install", "install", effective_source, pkg);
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
            "flatpak" => match cfg.flatpak_scope_setting {
                rpmx_core::config::ScopeSetting::User => plan.push("--user".into()),
                rpmx_core::config::ScopeSetting::System => plan.push("--system".into()),
                rpmx_core::config::ScopeSetting::Ask => {}
            },
            "tarball" => match cfg.tarball_scope_setting {
                rpmx_core::config::ScopeSetting::User => plan.push("--user".into()),
                rpmx_core::config::ScopeSetting::System => plan.push("--system".into()),
                rpmx_core::config::ScopeSetting::Ask => {}
            },
            _ => {}
        }
        plan.push(tx_id.to_owned());
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let _ = self.dispatch_two_phase(
            &format!("Rollback {provider_from} #{tx_id}"),
            &plan,
            &apply,
            locks,
        );
    }

    /// Dispatches one bulk `--from <src>` two-phase update request.
    fn dispatch_bulk_source_update(&mut self, src: &str, label: &str) {
        let locks = if src == "native" {
            vec![ResourceLock::NativeSystem]
        } else {
            infer_locks_for_action(
                src,
                self.model.config().flatpak_scope_setting,
                self.model.config().tarball_scope_setting,
                src,
            )
        };
        let _ = self.dispatch_two_phase(
            label,
            &["update".into(), "--from".into(), src.into()],
            &["--yes".into(), "update".into(), "--from".into(), src.into()],
            locks,
        );
    }

    /// Dispatches a two-phase update for a single user-scoped package (`appimage` or `github-releases`).
    fn dispatch_single_pkg_update(&mut self, pkg: &rpmx_core::adapter::PackageSummary) {
        let locks = infer_locks_for_action(
            &pkg.source,
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            &pkg.name,
        );
        let _ = self.dispatch_two_phase(
            &format!("Update {}", pkg.name),
            &[
                "update".into(),
                "--from".into(),
                pkg.source.clone(),
                pkg.name.clone(),
            ],
            &[
                "--yes".into(),
                "update".into(),
                "--from".into(),
                pkg.source.clone(),
                pkg.name.clone(),
            ],
            locks,
        );
    }

    /// Updates all pending packages across bulk sources first, then single-item providers.
    fn handle_update_all(&mut self) {
        const BULK_SOURCES: [(&str, &str); 4] = [
            ("native", "Update all native packages"),
            ("flatpak", "Update all Flatpaks"),
            ("homebrew", "Update all Homebrew formulae"),
            ("cargo-binstall", "Update all Cargo packages"),
        ];
        let updates = self.model.updates_items().to_vec();
        if updates.is_empty() {
            return;
        }
        for (src, label) in BULK_SOURCES {
            if updates.iter().any(|u| u.source == src) {
                self.dispatch_bulk_source_update(src, label);
            }
        }
        let mut skipped: Vec<String> = Vec::new();
        for pkg in updates {
            match pkg.source.as_str() {
                "appimage" | "github-releases" => self.dispatch_single_pkg_update(&pkg),
                "native" | "flatpak" | "homebrew" | "cargo-binstall" => {}
                _ => skipped.push(pkg.name),
            }
        }
        if !skipped.is_empty() {
            self.toast_queue.push(ToastItem::plain(format!(
                "Update individually ({}): automatic bulk update unsupported for this source.",
                skipped.join(", ")
            )));
        }
    }
}

fn register_app_accels(app: &gtk::Application) {
    app.set_accels_for_action("win.preferences", &["<Primary>comma"]);
    app.set_accels_for_action(
        "win.shortcuts",
        &["<Primary>question", "<Primary><Shift>slash"],
    );
    app.set_accels_for_action("win.refresh", &["F5", "<Primary>r"]);
    app.set_accels_for_action("win.open-local", &["<Primary>o"]);
    app.set_accels_for_action("win.focus-search", &["<Primary>f"]);
    app.set_accels_for_action("win.quit", &["<Primary>q"]);
    app.set_accels_for_action("win.tab-1", &["<Alt>1"]);
    app.set_accels_for_action("win.tab-2", &["<Alt>2"]);
    app.set_accels_for_action("win.tab-3", &["<Alt>3"]);
    app.set_accels_for_action("win.tab-4", &["<Alt>4"]);
    app.set_accels_for_action("win.tab-5", &["<Alt>5"]);
    app.set_accels_for_action("win.tab-6", &["<Alt>6"]);
}

type MsgFactory = fn() -> AppMsg;

const HEADER_ACTIONS: [(&str, MsgFactory); 15] = [
    ("tasks", || AppMsg::OpenTaskCentre),
    ("preferences", || AppMsg::OpenPreferences),
    ("shortcuts", || AppMsg::OpenShortcuts),
    ("feedback", || AppMsg::OpenFeedback),
    ("about", || AppMsg::OpenAbout),
    ("refresh", || AppMsg::RefreshActiveTab),
    ("open-local", || AppMsg::OpenLocalFileChooser),
    ("focus-search", || AppMsg::FocusSearch),
    ("quit", || AppMsg::QuitApp),
    ("tab-1", || AppMsg::SelectTab(ViewTab::Dashboard)),
    ("tab-2", || AppMsg::SelectTab(ViewTab::Browse)),
    ("tab-3", || AppMsg::SelectTab(ViewTab::Installed)),
    ("tab-4", || AppMsg::SelectTab(ViewTab::Updates)),
    ("tab-5", || AppMsg::SelectTab(ViewTab::Sources)),
    ("tab-6", || AppMsg::SelectTab(ViewTab::Activity)),
];

fn build_main_menu_button() -> gtk::MenuButton {
    let menu_model = gio::Menu::new();
    for (label, action) in [
        ("_Task Centre", "win.tasks"),
        ("_Preferences", "win.preferences"),
        ("_Keyboard Shortcuts", "win.shortcuts"),
        ("_Report Issue or Feedback", "win.feedback"),
        ("_About YAPA", "win.about"),
    ] {
        menu_model.append(Some(label), Some(action));
    }
    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu_model)
        .primary(true)
        .tooltip_text("Main Menu")
        .build();
    menu_btn.update_property(&[gtk::accessible::Property::Label("Main menu")]);
    menu_btn
}

fn wire_window_actions(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    for (name, build_msg) in HEADER_ACTIONS {
        let act = gio::SimpleAction::new(name, None);
        let t = tx.clone();
        act.connect_activate(move |_, _| {
            let _ = t.send(build_msg());
        });
        root.add_action(&act);
    }
}

fn build_header_bar(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) -> adw::HeaderBar {
    let header_bar = adw::HeaderBar::new();
    header_bar.add_css_class("rpmx-content-header");
    let menu_btn = build_main_menu_button();
    wire_window_actions(root, tx);
    if let Some(app) = root.application() {
        register_app_accels(&app);
    }
    root.connect_application_notify(|win| {
        if let Some(app) = win.application() {
            register_app_accels(&app);
        }
    });
    header_bar.pack_end(&menu_btn);
    header_bar
}

/// Constructs header-bar search widgets (`SearchBar`, `SearchEntry`, capability toggle, and source filter).
fn build_search_widgets() -> (
    gtk::SearchBar,
    gtk::Box,
    gtk::SearchEntry,
    gtk::ToggleButton,
    gtk::DropDown,
) {
    let search_bar = gtk::SearchBar::new();
    search_bar.connect_search_mode_enabled_notify(|bar| {
        if bar.is_visible() && !bar.is_search_mode() {
            bar.set_search_mode(true);
        }
    });
    let search_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .build();
    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .width_chars(8)
        .placeholder_text("Search packages or file capabilities…")
        .build();
    search_entry.update_property(&[gtk::accessible::Property::Label("Search packages")]);

    let filter_box = adw::WrapBox::builder()
        .child_spacing(6)
        .line_spacing(6)
        .build();
    let provides_toggle = gtk::ToggleButton::with_label("Match Files");
    provides_toggle.add_css_class("rpmx-btn");
    provides_toggle.set_tooltip_text(Some(
        "Match package file paths and provided capabilities (--provides)",
    ));
    pages::set_button_a11y_label(&provides_toggle, "Match provided files", None);

    let source_items = [
        "All Sources",
        "Native",
        "Flatpak",
        "COPR",
        "OBS",
        "AppImage",
        "Tarball",
        "Cargo",
        "GitHub",
        "Homebrew",
    ];
    let source_model = gtk::StringList::new(&source_items);
    let source_dropdown = gtk::DropDown::new(Some(source_model), gtk::Expression::NONE);
    source_dropdown.add_css_class("rpmx-btn");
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

fn label_buttons_recursive(root: &gtk::Widget, label: &str) {
    if root.is::<gtk::Button>() {
        root.set_tooltip_text(Some(label));
        root.update_property(&[gtk::accessible::Property::Label(label)]);
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        label_buttons_recursive(&c, label);
        child = c.next_sibling();
    }
}

fn ensure_back_button_a11y(root: &gtk::Widget) {
    if root.type_().name() == "AdwBackButton" {
        root.set_tooltip_text(Some("Back"));
        root.update_property(&[gtk::accessible::Property::Label("Back")]);
        label_buttons_recursive(root, "Back");
        return;
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        ensure_back_button_a11y(&c);
        child = c.next_sibling();
    }
}

fn new_named_navigation_page(
    id: &str,
    title: &str,
    child: &impl IsA<gtk::Widget>,
) -> adw::NavigationPage {
    let _ = adw::NavigationPage::static_type();
    let xml = format!(r#"<interface><object class="AdwNavigationPage" id="{id}"/></interface>"#);
    let page: adw::NavigationPage = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwNavigationPage builder XML");
    page.set_title(title);
    page.set_child(Some(child));
    page
}

fn build_sidebar_nav_row(
    title: &str,
    icon_name: &str,
    tab: ViewTab,
    updates_badge: &gtk::Label,
    activity_badge: &gtk::Label,
) -> gtk::Box {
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
    icon.set_accessible_role(gtk::AccessibleRole::Presentation);
    let lbl = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .hexpand(true)
        .build();
    row_box.append(&icon);
    row_box.append(&lbl);
    if tab == ViewTab::Updates {
        row_box.append(updates_badge);
    } else if tab == ViewTab::Activity {
        row_box.append(activity_badge);
    }
    row_box
}

fn build_sidebar_header() -> adw::HeaderBar {
    let brand_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .build();
    let emblem = gtk::Box::builder()
        .css_classes(["rpmx-brand-badge"])
        .valign(gtk::Align::Center)
        .build();
    emblem.append(&desktop_icon::bundled_app_icon_image(24));
    let brand_lbl = gtk::Label::builder()
        .label("YAPA")
        .css_classes(["heading"])
        .build();
    brand_box.append(&emblem);
    brand_box.append(&brand_lbl);
    let side_hb = adw::HeaderBar::builder().title_widget(&brand_box).build();
    side_hb.add_css_class("rpmx-sidebar-bar");
    side_hb
}

fn build_sidebar_page() -> (adw::NavigationPage, gtk::ListBox, gtk::Label, gtk::Label) {
    let nav_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(true)
        .build();
    nav_list.set_tab_behavior(gtk::ListTabBehavior::Item);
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

    for (idx, (title, icon_name, tab)) in TABS.into_iter().enumerate() {
        let row_box = build_sidebar_nav_row(
            title,
            icon_name,
            tab,
            &nav_updates_badge,
            &nav_activity_badge,
        );
        nav_list.append(&row_box);
        if let Some(row) = nav_list.row_at_index(i32::try_from(idx).unwrap_or(0)) {
            row.update_property(&[gtk::accessible::Property::Label(title)]);
        }
    }

    let sidebar_toolbar = adw::ToolbarView::new();
    sidebar_toolbar.add_top_bar(&build_sidebar_header());
    sidebar_toolbar.set_content(Some(&nav_list));
    let sidebar_page = new_named_navigation_page("nav-page-sidebar", "YAPA", &sidebar_toolbar);
    (
        sidebar_page,
        nav_list,
        nav_updates_badge,
        nav_activity_badge,
    )
}

fn build_list_filter_bar() -> (gtk::SearchBar, gtk::Box, gtk::SearchEntry, gtk::DropDown) {
    let search_bar = gtk::SearchBar::builder().visible(false).build();
    search_bar.connect_search_mode_enabled_notify(|bar| {
        if bar.is_visible() && !bar.is_search_mode() {
            bar.set_search_mode(true);
        }
    });
    let bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .build();
    let entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .width_chars(8)
        .placeholder_text("Filter list by package or source…")
        .build();
    entry.update_property(&[gtk::accessible::Property::Label("Filter listed packages")]);
    let sort_model = gtk::StringList::new(&["Sort: Name", "Sort: Source"]);
    let sort_dd = gtk::DropDown::new(Some(sort_model), gtk::Expression::NONE);
    sort_dd.add_css_class("rpmx-btn");
    sort_dd.set_tooltip_text(Some("Sort listed packages"));
    sort_dd.update_property(&[gtk::accessible::Property::Label("Sort package list")]);
    bar.append(&entry);
    bar.append(&sort_dd);
    search_bar.set_child(Some(&bar));
    (search_bar, bar, entry, sort_dd)
}

fn subscribe_scheduler_batches(
    scheduler: &Arc<ExecutionScheduler>,
    sender: &ComponentSender<AppModel>,
) {
    // Event-driven scheduler subscription (zero polling timer).
    let rx = scheduler.subscribe();
    sender.spawn_command(move |out| {
        while let Ok(first) = rx.recv() {
            let mut batch = vec![first];
            while batch.len() < 2048 {
                match rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => match rx.recv_timeout(Duration::from_millis(4)) {
                        Ok(ev) => batch.push(ev),
                        Err(_) => break,
                    },
                }
            }
            if out.send(AppCmd::SchedulerBatch(batch)).is_err() {
                break;
            }
        }
    });
}

fn dispatch_startup_queries(
    app: &mut AppModel,
    open_file: Option<&Path>,
    open_settings: bool,
    sender: &ComponentSender<AppModel>,
) {
    sender.spawn_command(move |out| {
        let cat = load_default_catalog();
        let _ = out.send(AppCmd::CatalogLoaded(Box::new(cat)));
    });
    app.dispatch_query("Detect host", &["detect"], QueryKind::Detect);
    app.dispatch_query("List installed", LIST_INSTALLED_ARGS, QueryKind::Installed);
    app.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
    app.dispatch_query("Load history", &["history"], QueryKind::History);
    let ttl = app.model.config().cache_ttl_minutes;
    if app.model.config().updates.check_on_startup
        && should_refresh_updates_cache(
            read_updates_cache_timestamp_at(&app.effective_cache_root()),
            rpmx_core::events::unix_now_secs(),
            ttl,
        )
    {
        app.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
    }
    if let Some(f) = open_file {
        app.handle_local_file(f);
    }
    if open_settings {
        let _ = sender.input_sender().send(AppMsg::OpenPreferences);
    }
}

#[derive(Clone)]
struct CollapsedLayoutTargets {
    search_box: gtk::Box,
    list_filter_box: gtk::Box,
    content_box: gtk::Box,
    pill_row: gtk::Box,
    pill_label: gtk::Label,
    pill_progress: gtk::ProgressBar,
}

fn sync_collapsed_layout(collapsed: bool, t: &CollapsedLayoutTargets) {
    let orient = if collapsed {
        gtk::Orientation::Vertical
    } else {
        gtk::Orientation::Horizontal
    };
    let margin_x = if collapsed { 6 } else { 12 };
    for b in [&t.content_box, &t.search_box, &t.list_filter_box] {
        b.set_margin_start(margin_x);
        b.set_margin_end(margin_x);
    }
    if collapsed {
        t.content_box.add_css_class("rpmx-collapsed");
    } else {
        t.content_box.remove_css_class("rpmx-collapsed");
    }
    t.search_box.set_orientation(orient);
    t.list_filter_box.set_orientation(orient);
    t.pill_row.set_orientation(orient);
    t.pill_row.set_spacing(if collapsed { 6 } else { 10 });
    t.pill_label.set_wrap(collapsed);
    t.pill_label.set_ellipsize(if collapsed {
        relm4::gtk::pango::EllipsizeMode::None
    } else {
        relm4::gtk::pango::EllipsizeMode::End
    });
    t.pill_progress
        .set_width_request(if collapsed { 72 } else { 110 });
}

fn connect_split_collapse_sync(
    root: &adw::ApplicationWindow,
    split_view: &adw::NavigationSplitView,
    targets: CollapsedLayoutTargets,
    tx: &relm4::Sender<AppMsg>,
) {
    let bp_cond = adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        720.0,
        adw::LengthUnit::Sp,
    );
    let breakpoint = adw::Breakpoint::new(bp_cond);
    breakpoint.add_setter(split_view, "collapsed", Some(&true.to_value()));
    root.add_breakpoint(breakpoint);

    let sv_tx = tx.clone();
    split_view.connect_collapsed_notify(move |sv| {
        let collapsed = sv.is_collapsed();
        sync_collapsed_layout(collapsed, &targets);
        ensure_back_button_a11y(sv.upcast_ref());
        let _ = sv_tx.send(AppMsg::ViewportCollapsed(collapsed));
    });
}

fn build_sp_breakpoint(max_width_sp: f64) -> adw::Breakpoint {
    adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        max_width_sp,
        adw::LengthUnit::Sp,
    ))
}

fn build_stat_strip_breakpoint_overlay(
    main_col: &gtk::Box,
    tx: &relm4::Sender<AppMsg>,
) -> gtk::Overlay {
    let bp_probe_bin = adw::BreakpointBin::builder()
        .width_request(1)
        .height_request(1)
        .can_target(false)
        .can_focus(false)
        .child(&gtk::Box::new(gtk::Orientation::Horizontal, 0))
        .build();
    let row_medium_bp = build_sp_breakpoint(760.0);
    let row_compact_bp = build_sp_breakpoint(600.0);
    let stat_bp = build_sp_breakpoint(480.0);
    for bp in [&row_medium_bp, &row_compact_bp, &stat_bp] {
        bp_probe_bin.add_breakpoint(bp.clone());
    }

    let col_apply = main_col.clone();
    let tx_bp = tx.clone();
    let prev_row = Cell::new(false);
    let prev_stat = Cell::new(false);
    bp_probe_bin.connect_current_breakpoint_notify(move |bin| {
        let cur = bin.current_breakpoint();
        let is_stat = cur.as_ref() == Some(&stat_bp);
        let is_row = is_stat || cur.as_ref() == Some(&row_compact_bp);
        let is_medium = is_row || cur.as_ref() == Some(&row_medium_bp);
        if is_medium {
            col_apply.add_css_class("rpmx-row-medium");
        } else {
            col_apply.remove_css_class("rpmx-row-medium");
        }
        if prev_row.replace(is_row) != is_row {
            let _ = tx_bp.send(AppMsg::PackageRowCompact(is_row));
        }
        if prev_stat.replace(is_stat) != is_stat {
            let _ = tx_bp.send(AppMsg::StatStripCompact(is_stat));
        }
    });

    let content_overlay = gtk::Overlay::new();
    content_overlay.set_child(Some(main_col));
    content_overlay.add_overlay(&bp_probe_bin);
    content_overlay
}

struct ShellContentParts {
    main_col: gtk::Box,
    content_box: gtk::Box,
    content_stack: gtk::Stack,
    content_scroll: gtk::ScrolledWindow,
    status_box: gtk::Box,
    sources_widgets: pages::SourcesWidgets,
    banner: adw::Banner,
    pill_revealer: gtk::Revealer,
    pill_btn: gtk::Button,
    pill_row: gtk::Box,
    pill_label: gtk::Label,
    pill_progress: gtk::ProgressBar,
}

fn init_runtime_deps(init: &mut AppInit) -> (GuiModel, Arc<ExecutionScheduler>, Vec<PathBuf>) {
    let model = init.model.take().unwrap_or_else(|| {
        GuiModel::new_with_startup(
            RpmxConfig::load().unwrap_or_default(),
            detect_cli_bridge(),
            init.initial_tab,
            init.force_offline,
        )
    });
    let scheduler = init.scheduler.take().unwrap_or_else(|| {
        Arc::new(ExecutionScheduler::new(
            Arc::new(SubprocessExecutor),
            SchedulerConfig::default(),
        ))
    });
    let icon_cache_dirs = init
        .icon_cache_dirs
        .take()
        .unwrap_or_else(default_icon_cache_dirs);
    (model, scheduler, icon_cache_dirs)
}

fn build_app_model(
    init: &AppInit,
    deps: (GuiModel, Arc<ExecutionScheduler>, Vec<PathBuf>),
    theme_css: themes::ThemeCssController,
    sender: &ComponentSender<AppModel>,
) -> AppModel {
    let (model, scheduler, icon_cache_dirs) = deps;
    AppModel {
        model,
        scheduler,
        icon_cache_dirs,
        in_flight_icon_urls: HashSet::new(),
        attempted_flathub_ids: HashSet::new(),
        theme_css,
        content_dirty: true,
        pending_show_content: true,
        prev_held_locks: BTreeSet::new(),
        toast_queue: Vec::new(),
        config_path: init.config_path.clone(),
        cache_dir: init.cache_dir.clone(),
        skip_startup_queries: init.skip_startup_queries,
        pending_batch_remove_task: None,
        sender: sender.clone(),
    }
}

fn schedule_headless_smoke_close(root: &adw::ApplicationWindow, headless_smoke: bool) {
    if headless_smoke {
        let win_close = root.clone();
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            win_close.close();
        });
    }
}

fn build_shell_content_stack() -> (gtk::Box, gtk::Stack, gtk::ScrolledWindow, gtk::Box) {
    let content_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(12)
        .margin_end(12)
        .build();
    let clamp = adw::Clamp::builder()
        .maximum_size(860)
        .tightening_threshold(600)
        .child(&content_box)
        .build();
    let content_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();
    let status_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .vexpand(true)
        .hexpand(true)
        .build();
    let content_stack = gtk::Stack::builder().vexpand(true).build();
    content_stack.add_named(&content_scroll, Some("content"));
    content_stack.set_visible_child_name("content");
    (content_box, content_stack, content_scroll, status_box)
}

fn finish_shell_content(sender: &ComponentSender<AppModel>) -> ShellContentParts {
    let main_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    let banner = adw::Banner::new("");
    banner.set_use_markup(false);
    main_col.append(&banner);

    let sources_widgets = pages::build_sources_widgets(&UiCallbacks(sender.input_sender().clone()));
    let (content_box, content_stack, content_scroll, status_box) = build_shell_content_stack();
    main_col.append(&content_stack);

    let (pill_revealer, pill_btn, pill_row, pill_label, pill_progress) = build_progress_pill();
    main_col.append(&pill_revealer);
    ShellContentParts {
        main_col,
        content_box,
        content_stack,
        content_scroll,
        status_box,
        sources_widgets,
        banner,
        pill_revealer,
        pill_btn,
        pill_row,
        pill_label,
        pill_progress,
    }
}

fn attach_shell_split_view(
    root: &adw::ApplicationWindow,
    sidebar_page: &adw::NavigationPage,
    content_toolbar: &adw::ToolbarView,
    main_col: &gtk::Box,
    tx: &Sender<AppMsg>,
) -> (
    adw::NavigationSplitView,
    adw::NavigationPage,
    adw::ToastOverlay,
) {
    let split_view = adw::NavigationSplitView::new();
    let content_overlay = build_stat_strip_breakpoint_overlay(main_col, tx);
    content_toolbar.set_content(Some(&content_overlay));
    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(content_toolbar));

    let content_page = new_named_navigation_page("nav-page-content", "Dashboard", &toast_overlay);
    split_view.set_sidebar(Some(sidebar_page));
    split_view.set_content(Some(&content_page));
    split_view.set_show_content(true);
    ensure_back_button_a11y(split_view.upcast_ref());
    root.set_content(Some(&split_view));
    (split_view, content_page, toast_overlay)
}

struct ShellBarParts {
    content_toolbar: adw::ToolbarView,
    search_bar: gtk::SearchBar,
    search_box: gtk::Box,
    search_entry: gtk::SearchEntry,
    provides_toggle: gtk::ToggleButton,
    source_dropdown: gtk::DropDown,
    list_filter_bar: gtk::SearchBar,
    list_filter_box: gtk::Box,
    list_filter_entry: gtk::SearchEntry,
    list_sort_dropdown: gtk::DropDown,
    top_bar_slot: adw::Bin,
}

fn build_shell_toolbars(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) -> ShellBarParts {
    let content_toolbar = adw::ToolbarView::new();
    content_toolbar.add_top_bar(&build_header_bar(root, tx));
    let (search_bar, search_box, search_entry, provides_toggle, source_dropdown) =
        build_search_widgets();
    search_bar.set_visible(false);
    let (list_filter_bar, list_filter_box, list_filter_entry, list_sort_dropdown) =
        build_list_filter_bar();
    let top_bar_slot = adw::Bin::builder().visible(false).build();
    content_toolbar.add_top_bar(&top_bar_slot);
    ShellBarParts {
        content_toolbar,
        search_bar,
        search_box,
        search_entry,
        provides_toggle,
        source_dropdown,
        list_filter_bar,
        list_filter_box,
        list_filter_entry,
        list_sort_dropdown,
        top_bar_slot,
    }
}

type SyncFlags = (Rc<Cell<bool>>, Rc<Cell<bool>>, Rc<Cell<bool>>);

struct ShellScaffold {
    root: adw::ApplicationWindow,
    split_view: adw::NavigationSplitView,
    content_page: adw::NavigationPage,
    nav: (gtk::ListBox, gtk::Label, gtk::Label),
    bars: ShellBarParts,
    sync_flags: SyncFlags,
    parts: ShellContentParts,
    toast_overlay: adw::ToastOverlay,
}

fn connect_shell_events(s: &ShellScaffold, tx: &Sender<AppMsg>) {
    connect_split_collapse_sync(
        &s.root,
        &s.split_view,
        CollapsedLayoutTargets {
            search_box: s.bars.search_box.clone(),
            list_filter_box: s.bars.list_filter_box.clone(),
            content_box: s.parts.content_box.clone(),
            pill_row: s.parts.pill_row.clone(),
            pill_label: s.parts.pill_label.clone(),
            pill_progress: s.parts.pill_progress.clone(),
        },
        tx,
    );
    wire_shell_events(&ShellEventBindings {
        root: &s.root,
        split_view: &s.split_view,
        nav_list: &s.nav.0,
        syncing_nav_list: &s.sync_flags.2,
        filters: ShellFilterWidgets {
            search_entry: &s.bars.search_entry,
            syncing_search_entry: &s.sync_flags.0,
            provides_toggle: &s.bars.provides_toggle,
            source_dropdown: &s.bars.source_dropdown,
            list_filter_entry: &s.bars.list_filter_entry,
            list_sort_dropdown: &s.bars.list_sort_dropdown,
            syncing_list_bar: &s.sync_flags.1,
        },
        banner: &s.parts.banner,
        pill_btn: &s.parts.pill_btn,
        tx,
    });
}

fn build_shell_widgets(
    root: &adw::ApplicationWindow,
    sender: &ComponentSender<AppModel>,
) -> AppWidgets {
    let tx = sender.input_sender();
    let (sidebar_page, nav_list, nav_updates_badge, nav_activity_badge) = build_sidebar_page();
    let bars = build_shell_toolbars(root, tx);
    let parts = finish_shell_content(sender);
    let (split_view, content_page, toast_overlay) = attach_shell_split_view(
        root,
        &sidebar_page,
        &bars.content_toolbar,
        &parts.main_col,
        tx,
    );
    let scaffold = ShellScaffold {
        root: root.clone(),
        split_view,
        content_page,
        nav: (nav_list, nav_updates_badge, nav_activity_badge),
        bars,
        sync_flags: (
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
        ),
        parts,
        toast_overlay,
    };
    connect_shell_events(&scaffold, tx);
    install_shortcuts(root, tx);
    assemble_app_widgets(scaffold)
}

fn assemble_app_widgets(s: ShellScaffold) -> AppWidgets {
    let (nav_list, nav_updates_badge, nav_activity_badge) = s.nav;
    let (syncing_search_entry, syncing_list_bar, syncing_nav_list) = s.sync_flags;
    AppWidgets {
        window: s.root,
        split_view: s.split_view,
        content_page: s.content_page,
        nav_list,
        nav_updates_badge,
        nav_activity_badge,
        top_bar_slot: s.bars.top_bar_slot,
        search_bar: s.bars.search_bar,
        search_entry: s.bars.search_entry,
        syncing_search_entry,
        provides_toggle: s.bars.provides_toggle,
        source_dropdown: s.bars.source_dropdown,
        list_filter_bar: s.bars.list_filter_bar,
        list_filter_entry: s.bars.list_filter_entry,
        list_sort_dropdown: s.bars.list_sort_dropdown,
        syncing_list_bar,
        syncing_nav_list,
        banner: s.parts.banner,
        content_stack: s.parts.content_stack,
        content_scroll: s.parts.content_scroll,
        status_box: s.parts.status_box,
        content_box: s.parts.content_box,
        sources_widgets: s.parts.sources_widgets,
        pill_revealer: s.parts.pill_revealer,
        pill_btn: s.parts.pill_btn,
        pill_label: s.parts.pill_label,
        pill_progress: s.parts.pill_progress,
        toast_overlay: s.toast_overlay,
    }
}

fn build_progress_pill() -> (
    gtk::Revealer,
    gtk::Button,
    gtk::Box,
    gtk::Label,
    gtk::ProgressBar,
) {
    let pill_revealer = gtk::Revealer::builder().visible(false).build();
    let pill_btn = gtk::Button::builder()
        .margin_top(6)
        .margin_bottom(10)
        .margin_start(12)
        .margin_end(12)
        .tooltip_text("Open Task Centre")
        .build();
    pill_btn.add_css_class("rpmx-pill");
    pill_btn.add_css_class("card");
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
        .width_request(110)
        .build();
    pill_progress.update_property(&[gtk::accessible::Property::Label("Active task progress")]);
    pill_row.append(&pill_label);
    pill_row.append(&pill_progress);
    pill_btn.set_child(Some(&pill_row));
    pill_revealer.set_child(Some(&pill_btn));
    (pill_revealer, pill_btn, pill_row, pill_label, pill_progress)
}

#[derive(Default)]
struct SchedulerBatchSummary {
    completed_mutations: Vec<TaskId>,
    mutation_toast: Option<String>,
    finished_list_tab: bool,
    saw_structural_change: bool,
    saw_distro: bool,
}

struct ShellFilterWidgets<'a> {
    search_entry: &'a gtk::SearchEntry,
    syncing_search_entry: &'a Rc<Cell<bool>>,
    provides_toggle: &'a gtk::ToggleButton,
    source_dropdown: &'a gtk::DropDown,
    list_filter_entry: &'a gtk::SearchEntry,
    list_sort_dropdown: &'a gtk::DropDown,
    syncing_list_bar: &'a Rc<Cell<bool>>,
}

struct ShellEventBindings<'a> {
    root: &'a adw::ApplicationWindow,
    split_view: &'a adw::NavigationSplitView,
    nav_list: &'a gtk::ListBox,
    syncing_nav_list: &'a Rc<Cell<bool>>,
    filters: ShellFilterWidgets<'a>,
    banner: &'a adw::Banner,
    pill_btn: &'a gtk::Button,
    tx: &'a Sender<AppMsg>,
}

fn wire_nav_selection_events(bindings: &ShellEventBindings<'_>) {
    let nav_tx = bindings.tx.clone();
    let sv_sel = bindings.split_view.clone();
    let nav_sync = Rc::clone(bindings.syncing_nav_list);
    bindings.nav_list.connect_row_selected(move |_, row| {
        if nav_sync.get() || sv_sel.is_collapsed() {
            return;
        }
        if let Some(r) = row
            && let Ok(idx) = usize::try_from(r.index())
            && let Some((_, _, tab)) = TABS.get(idx)
        {
            let _ = nav_tx.send(AppMsg::SelectTab(*tab));
        }
    });

    let act_tx = bindings.tx.clone();
    let sv_act = bindings.split_view.clone();
    bindings.nav_list.connect_row_activated(move |_, row| {
        sv_act.set_show_content(true);
        if let Ok(idx) = usize::try_from(row.index())
            && let Some((_, _, tab)) = TABS.get(idx)
        {
            let _ = act_tx.send(AppMsg::SelectTab(*tab));
        }
    });
}

fn wire_shell_drop_target(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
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

fn wire_shell_events(bindings: &ShellEventBindings<'_>) {
    wire_nav_selection_events(bindings);

    let dlg_tx = bindings.tx.clone();
    bindings.root.connect_visible_dialog_notify(move |win| {
        if win.visible_dialog().is_none() {
            let _ = dlg_tx.send(AppMsg::RefreshAfterConfirm);
        }
    });

    wire_search_and_filter_events(&bindings.filters, bindings.tx);

    let b_tx = bindings.tx.clone();
    bindings.banner.connect_button_clicked(move |_| {
        let _ = b_tx.send(AppMsg::BannerAction);
    });

    let p_tx = bindings.tx.clone();
    bindings.pill_btn.connect_clicked(move |_| {
        let _ = p_tx.send(AppMsg::OpenTaskCentre);
    });

    wire_shell_drop_target(bindings.root, bindings.tx);
}

fn wire_browse_search_widgets(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    let search_tx = tx.clone();
    let pt = filters.provides_toggle.clone();
    let sd = filters.source_dropdown.clone();
    filters.search_entry.connect_activate(move |entry| {
        let _ = search_tx.send(AppMsg::Search {
            query: entry.text().to_string(),
            provides: pt.is_active(),
            source: selected_source_filter(&sd),
        });
    });

    let toggle_tx = tx.clone();
    let entry_ref = filters.search_entry.clone();
    let dropdown_ref = filters.source_dropdown.clone();
    let sync_toggle = Rc::clone(filters.syncing_search_entry);
    filters.provides_toggle.connect_toggled(move |btn| {
        let query = entry_ref.text().trim().to_owned();
        if !sync_toggle.get() && !query.is_empty() {
            let _ = toggle_tx.send(AppMsg::Search {
                query,
                provides: btn.is_active(),
                source: selected_source_filter(&dropdown_ref),
            });
        }
    });

    let drop_tx = tx.clone();
    let entry_ref2 = filters.search_entry.clone();
    let toggle_ref = filters.provides_toggle.clone();
    let sync_drop = Rc::clone(filters.syncing_search_entry);
    filters.source_dropdown.connect_selected_notify(move |dd| {
        let query = entry_ref2.text().trim().to_owned();
        if !sync_drop.get() && !query.is_empty() {
            let _ = drop_tx.send(AppMsg::Search {
                query,
                provides: toggle_ref.is_active(),
                source: selected_source_filter(dd),
            });
        }
    });
}

fn wire_list_bar_widgets(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    let sc_tx = tx.clone();
    let sc_sync = Rc::clone(filters.syncing_search_entry);
    filters.search_entry.connect_search_changed(move |entry| {
        if !sc_sync.get() && entry.text().trim().is_empty() {
            let _ = sc_tx.send(AppMsg::ClearSearchIfSearched);
        }
    });

    let stop_search_tx = tx.clone();
    filters.search_entry.connect_stop_search(move |entry| {
        if !entry.text().is_empty() {
            entry.set_text("");
        }
        let _ = stop_search_tx.send(AppMsg::ClearSearchIfSearched);
    });
    install_escape_stop_search_guard(filters.search_entry);

    let lf_tx = tx.clone();
    let filter_sync = Rc::clone(filters.syncing_list_bar);
    filters
        .list_filter_entry
        .connect_search_changed(move |entry| {
            if !filter_sync.get() {
                let _ = lf_tx.send(AppMsg::ListFilterInput(entry.text().to_string()));
            }
        });
    filters.list_filter_entry.connect_stop_search(|entry| {
        if !entry.text().is_empty() {
            entry.set_text("");
        }
    });
    install_escape_stop_search_guard(filters.list_filter_entry);

    let ls_tx = tx.clone();
    let sort_sync = Rc::clone(filters.syncing_list_bar);
    filters
        .list_sort_dropdown
        .connect_selected_notify(move |dd| {
            if !sort_sync.get() {
                let order = if dd.selected() == 1 {
                    PackageSortOrder::SourceThenName
                } else {
                    PackageSortOrder::NameAsc
                };
                let _ = ls_tx.send(AppMsg::ListSortInput(order));
            }
        });
}

fn wire_search_and_filter_events(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    wire_browse_search_widgets(filters, tx);
    wire_list_bar_widgets(filters, tx);
}

fn install_escape_stop_search_guard(entry: &gtk::SearchEntry) {
    let key_ctrl = gtk::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    let entry_ref = entry.clone();
    key_ctrl.connect_key_pressed(move |_, key, _, mods| {
        let active_mods = mods
            & (gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SHIFT_MASK
                | gdk::ModifierType::SUPER_MASK);
        if key == gdk::Key::Escape && active_mods.is_empty() {
            entry_ref.emit_by_name::<()>("stop-search", &[]);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    entry.add_controller(key_ctrl);
}

const SHORTCUT_ACTIONS: [(&str, MsgFactory); 14] = [
    ("<Primary>f", || AppMsg::FocusSearch),
    ("<Primary>comma", || AppMsg::OpenPreferences),
    ("F5", || AppMsg::RefreshActiveTab),
    ("<Primary>r", || AppMsg::RefreshActiveTab),
    ("<Primary>o", || AppMsg::OpenLocalFileChooser),
    ("<Primary>question", || AppMsg::OpenShortcuts),
    ("<Primary><Shift>slash", || AppMsg::OpenShortcuts),
    ("<Primary>q", || AppMsg::QuitApp),
    ("<Alt>1", || AppMsg::SelectTab(ViewTab::Dashboard)),
    ("<Alt>2", || AppMsg::SelectTab(ViewTab::Browse)),
    ("<Alt>3", || AppMsg::SelectTab(ViewTab::Installed)),
    ("<Alt>4", || AppMsg::SelectTab(ViewTab::Updates)),
    ("<Alt>5", || AppMsg::SelectTab(ViewTab::Sources)),
    ("<Alt>6", || AppMsg::SelectTab(ViewTab::Activity)),
];

fn install_shortcuts(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    let ctrl = gtk::ShortcutController::new();
    ctrl.set_scope(gtk::ShortcutScope::Global);
    for (accel, build_msg) in SHORTCUT_ACTIONS {
        let t = tx.clone();
        let action = gtk::CallbackAction::new(move |_, _| {
            let _ = t.send(build_msg());
            glib::Propagation::Stop
        });
        if let Some(trigger) = gtk::ShortcutTrigger::parse_string(accel) {
            ctrl.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(action)));
        }
    }
    root.add_controller(ctrl);
}

fn should_show_list_filter(model: &GuiModel) -> bool {
    match model.tab() {
        ViewTab::Installed => {
            model.installed_total_raw_items() > 0
                || (!model.installed_filter().trim().is_empty()
                    && !model.is_installed_loading()
                    && model.installed_error().is_none())
        }
        ViewTab::Updates => {
            !model.updates_items().is_empty()
                || (!model.updates_filter().trim().is_empty()
                    && !model.is_updates_loading()
                    && model.updates_error().is_none())
        }
        _ => false,
    }
}

fn sync_top_bar_slot(
    slot: &adw::Bin,
    search_bar: &gtk::SearchBar,
    list_filter_bar: &gtk::SearchBar,
    is_browse: bool,
    show_list_filter: bool,
) {
    if is_browse {
        list_filter_bar.set_visible(false);
        list_filter_bar.set_search_mode(false);
        if slot.child().as_ref() != Some(search_bar.upcast_ref()) {
            slot.set_child(Some(search_bar));
        }
        search_bar.set_visible(true);
        search_bar.set_search_mode(true);
        slot.set_visible(true);
    } else if show_list_filter {
        search_bar.set_visible(false);
        search_bar.set_search_mode(false);
        if slot.child().as_ref() != Some(list_filter_bar.upcast_ref()) {
            slot.set_child(Some(list_filter_bar));
        }
        list_filter_bar.set_visible(true);
        list_filter_bar.set_search_mode(true);
        slot.set_visible(true);
    } else {
        search_bar.set_visible(false);
        search_bar.set_search_mode(false);
        list_filter_bar.set_visible(false);
        list_filter_bar.set_search_mode(false);
        if slot.child().is_some() {
            slot.set_child(None::<&gtk::Widget>);
        }
        slot.set_visible(false);
    }
}

fn sync_content_stack(
    stack: &gtk::Stack,
    content_scroll: &gtk::ScrolledWindow,
    content_box: &gtk::Box,
    status_box: &gtk::Box,
) {
    while let Some(child) = status_box.first_child() {
        status_box.remove(&child);
    }
    if let Some(first) = content_box.first_child()
        && first.next_sibling().is_none()
        && first.is::<adw::StatusPage>()
    {
        content_box.remove(&first);
        first.set_vexpand(true);
        status_box.append(&first);
        if content_scroll.parent().is_some() {
            stack.remove(content_scroll);
        }
        if status_box.parent().is_none() {
            stack.add_named(status_box, Some("status"));
        }
        stack.set_visible_child_name("status");
    } else {
        if status_box.parent().is_some() {
            stack.remove(status_box);
        }
        if content_scroll.parent().is_none() {
            stack.add_named(content_scroll, Some("content"));
        }
        stack.set_visible_child_name("content");
    }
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

fn sync_single_nav_badge(
    nav_list: &gtk::ListBox,
    badge: &gtk::Label,
    row_index: i32,
    count: usize,
    labels: (&str, &str, &str, &str),
) {
    let (tab_title, state_adj, singular, plural) = labels;
    badge.set_visible(count > 0);
    if count > 0 {
        let noun = if count == 1 { singular } else { plural };
        let detail = format!("{count} {state_adj} {noun}");
        badge.set_text(&count.to_string());
        badge.update_property(&[gtk::accessible::Property::Label(&detail)]);
        if let Some(row) = nav_list.row_at_index(row_index) {
            row.update_property(&[gtk::accessible::Property::Label(&format!(
                "{tab_title}, {detail}"
            ))]);
        }
    } else if let Some(row) = nav_list.row_at_index(row_index) {
        row.update_property(&[gtk::accessible::Property::Label(tab_title)]);
    }
}

fn sync_nav_badges(
    nav_list: &gtk::ListBox,
    updates_badge: &gtk::Label,
    activity_badge: &gtk::Label,
    model: &GuiModel,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    let upd_count = model.updates_items().len();
    sync_single_nav_badge(
        nav_list,
        updates_badge,
        3,
        upd_count,
        ("Updates", "pending", "update", "updates"),
    );

    let active_tasks = snap.tasks.iter().filter(|t| !t.state.is_terminal()).count();
    sync_single_nav_badge(
        nav_list,
        activity_badge,
        5,
        active_tasks,
        ("Activity", "active", "task", "tasks"),
    );
}

/// Resolves the selected source filter identifier from the browse source dropdown index.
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
        9 => Some("homebrew".to_owned()),
        _ => None,
    }
}

fn sync_progress_pill(
    revealer: &gtk::Revealer,
    btn: &gtk::Button,
    label: &gtk::Label,
    progress: &gtk::ProgressBar,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    let active_task = snap
        .tasks
        .iter()
        .find(|t| {
            matches!(
                t.state,
                TaskState::Running
                    | TaskState::RunningNonInterruptible
                    | TaskState::AwaitingAuthorization
            )
        })
        .or_else(|| snap.tasks.iter().find(|t| !t.state.is_terminal()));
    if let Some(task) = active_task {
        let text = task.progress_message.as_deref().map_or_else(
            || format!("{} — {}", task.label, format_task_state_label(task.state)),
            |msg| format!("{}: {msg}", task.label),
        );
        label.set_text(&text);
        btn.update_property(&[gtk::accessible::Property::Description(&text)]);
        if let Some(pct) = task.progress_percent {
            progress.set_fraction(f64::from((pct / 100.0).clamp(0.0, 1.0)));
        } else {
            progress.pulse();
        }
        revealer.set_visible(true);
        revealer.set_reveal_child(true);
    } else {
        btn.reset_property(gtk::AccessibleProperty::Description);
        revealer.set_reveal_child(false);
        revealer.set_visible(false);
    }
}

fn sync_banner(widget: &adw::Banner, model: &GuiModel) {
    match model.banner() {
        UiBanner::None => {
            widget.set_button_label(None);
            widget.set_revealed(false);
        }
        UiBanner::MissingHostCli => {
            widget.set_title(
                "Host rpmx CLI not found. Install yapa-cli or place rpmx on host PATH (/usr/bin/rpmx or /usr/local/bin/rpmx).",
            );
            widget.set_button_label(Some("Report Issue"));
            widget.set_revealed(true);
        }
        UiBanner::Offline => {
            if model.is_transient_offline() {
                widget.set_title(
                    "Offline Mode active for this session (--offline) — querying local caches only.",
                );
                widget.set_button_label(Some("Go Online"));
            } else {
                widget.set_title("Offline Mode enabled — querying local caches only.");
                widget.set_button_label(Some("Preferences"));
            }
            widget.set_revealed(true);
        }
        UiBanner::RebootRequired { summary } => {
            widget.set_title(&format!("Restart Required: {summary}"));
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
        UiBanner::PermissionDenied { message } => {
            let lower = message.to_ascii_lowercase();
            let title = if lower.contains("cancelled") || lower.contains("denied") {
                message.clone()
            } else {
                format!("Authorization Cancelled: {message}")
            };
            widget.set_title(&title);
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
        UiBanner::Error { message, hint, .. } => {
            let title = match hint.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                Some(h) if !message.contains(h) => {
                    if message.ends_with('.') || message.ends_with('!') || message.ends_with('?') {
                        format!("{message} {h}")
                    } else {
                        format!("{message}. {h}")
                    }
                }
                _ => message.clone(),
            };
            widget.set_title(&title);
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
        UiBanner::Success { message } => {
            widget.set_title(message);
            widget.set_button_label(Some("Dismiss"));
            widget.set_revealed(true);
        }
    }
}

#[derive(Clone, Copy)]
enum FocusContext {
    Preserved,
    MovePriority { index: usize, delta: isize },
    Pagination,
    IgnoreUpdate,
}

const fn focus_context_for_msg(msg: &AppMsg) -> FocusContext {
    match msg {
        AppMsg::MoveSourcePriority { index, delta } => FocusContext::MovePriority {
            index: *index,
            delta: *delta,
        },
        AppMsg::BrowsePage(_) | AppMsg::InstalledPage(_) | AppMsg::UpdatesPage(_) => {
            FocusContext::Pagination
        }
        AppMsg::IgnoreUpdate(_) => FocusContext::IgnoreUpdate,
        _ => FocusContext::Preserved,
    }
}

fn capture_focus_state(root: &adw::ApplicationWindow) -> (Option<gtk::Widget>, Option<String>) {
    let widget = gtk::prelude::RootExt::focus(root);
    let custom_name = widget.as_ref().and_then(|w| {
        let name = w.widget_name();
        (name.as_str() != w.type_().name() && !name.is_empty()).then(|| name.to_string())
    });
    (widget, custom_name)
}

fn find_descendant_by_name_any(root: &gtk::Widget, target: &str) -> Option<gtk::Widget> {
    if root.widget_name() == target {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_descendant_by_name_any(&c, target) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn find_descendant_by_name(root: &gtk::Widget, target: &str) -> Option<gtk::Widget> {
    if root.widget_name() == target && root.is_mapped() && root.is_visible() {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if c.is_mapped()
            && c.is_visible()
            && let Some(found) = find_descendant_by_name(&c, target)
        {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn compute_priority_focus_name(index: usize, delta: isize, len: usize) -> Option<String> {
    index
        .checked_add_signed(delta)
        .filter(|&i| i < len)
        .map(|new_idx| {
            let prefer_up = if delta < 0 {
                new_idx > 0
            } else {
                new_idx + 1 >= len
            };
            let prefix = if prefer_up { "prio-up" } else { "prio-dn" };
            format!("{prefix}:{new_idx}")
        })
}

fn resolve_pagination_focus(root_widget: &gtk::Widget, prev: &str) -> String {
    if find_descendant_by_name(root_widget, prev).is_some_and(|w| w.is_sensitive()) {
        return prev.to_owned();
    }
    if prev == "page-prev" {
        "page-next".to_owned()
    } else {
        "page-prev".to_owned()
    }
}

fn resolve_ignore_focus(prev: &str, rem: usize) -> Option<String> {
    if rem == 0 {
        return None;
    }
    let idx = prev
        .strip_prefix("ignore-btn:")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(rem - 1);
    Some(format!("ignore-btn:{idx}"))
}

fn resolve_fallback_focus_name(
    root_widget: &gtk::Widget,
    prev: &str,
    ctx: FocusContext,
    model: &GuiModel,
) -> Option<String> {
    match ctx {
        FocusContext::MovePriority { index, delta }
            if ["prio-up:", "prio-dn:"].iter().any(|p| prev.starts_with(p)) =>
        {
            compute_priority_focus_name(index, delta, model.config().priority.len())
        }
        FocusContext::Pagination if ["page-prev", "page-next"].contains(&prev) => {
            Some(resolve_pagination_focus(root_widget, prev))
        }
        FocusContext::IgnoreUpdate if prev.starts_with("ignore-btn:") => {
            resolve_ignore_focus(prev, model.updates_visible_page().len())
        }
        _ => Some(prev.to_owned()),
    }
}

fn can_keep_existing_focus(w: &gtk::Widget, container: &gtk::Widget) -> bool {
    w.is_ancestor(container) && w.is_mapped() && w.is_visible() && w.is_sensitive()
}

fn restore_focus_after_rebuild(
    container: &gtk::Widget,
    prev_focus: Option<&gtk::Widget>,
    prev_focus_name: Option<&str>,
    ctx: FocusContext,
    model: &GuiModel,
) {
    if let Some(w) = prev_focus.filter(|w| can_keep_existing_focus(w, container)) {
        if !w.is_focus() {
            let _ = w.grab_focus();
        }
        return;
    }
    let Some(name) =
        prev_focus_name.and_then(|prev| resolve_fallback_focus_name(container, prev, ctx, model))
    else {
        return;
    };
    if let Some(w) = find_descendant_by_name(container, &name)
        && w.is_sensitive()
    {
        let _ = w.grab_focus();
    }
}
