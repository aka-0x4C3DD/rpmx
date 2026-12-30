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

#[path = "shell/app_actions.rs"]
mod app_actions;
#[path = "shell/app_dispatch.rs"]
mod app_dispatch;
#[path = "shell/app_queries.rs"]
mod app_queries;
#[path = "shell/app_tabs.rs"]
mod app_tabs;
#[path = "shell/callbacks.rs"]
mod callbacks;
#[path = "shell/component.rs"]
mod component;
#[path = "shell/shell_events.rs"]
mod shell_events;
#[path = "shell/shell_header.rs"]
mod shell_header;
#[path = "shell/shell_layout.rs"]
mod shell_layout;
#[path = "shell/shell_scaffold.rs"]
mod shell_scaffold;
#[path = "shell/shell_sync.rs"]
mod shell_sync;

use self::shell_events::{
    SchedulerBatchSummary, ShellEventBindings, ShellFilterWidgets, install_shortcuts,
    wire_shell_events,
};
use self::shell_header::{
    MsgFactory, build_header_bar, build_list_filter_bar, build_search_widgets, build_sidebar_page,
    dispatch_startup_queries, ensure_back_button_a11y, new_named_navigation_page,
    subscribe_scheduler_batches,
};
use self::shell_layout::{
    CollapsedLayoutTargets, ShellContentParts, attach_shell_split_view, build_app_model,
    connect_split_collapse_sync, finish_shell_content, init_runtime_deps,
    schedule_headless_smoke_close,
};
use self::shell_scaffold::{build_progress_pill, build_shell_widgets};
use self::shell_sync::{
    FocusContext, capture_focus_state, find_descendant_by_name_any, focus_context_for_msg,
    restore_focus_after_rebuild, selected_source_filter, should_show_list_filter, sync_banner,
    sync_content_stack, sync_nav_badges, sync_progress_pill, sync_top_bar_slot, tab_title,
};

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use relm4::adw;
use relm4::gtk::gio;
use relm4::{ComponentSender, RelmApp, Sender, gtk};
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
