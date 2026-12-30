//! Responsive collapse sync, breakpoint overlays, runtime init, and split-view assembly.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{
    AppInit, AppModel, AppMsg, ExecutionScheduler, GuiModel, RpmxConfig, SchedulerConfig,
    SubprocessExecutor, UiCallbacks, build_progress_pill, default_icon_cache_dirs,
    detect_cli_bridge, ensure_back_button_a11y, new_named_navigation_page, pages, themes,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::glib;
use relm4::{ComponentSender, Sender, gtk};

#[derive(Clone)]
pub(super) struct CollapsedLayoutTargets {
    pub(super) search_box: gtk::Box,
    pub(super) list_filter_box: gtk::Box,
    pub(super) content_box: gtk::Box,
    pub(super) pill_row: gtk::Box,
    pub(super) pill_label: gtk::Label,
    pub(super) pill_progress: gtk::ProgressBar,
}

pub(super) fn sync_collapsed_layout(collapsed: bool, t: &CollapsedLayoutTargets) {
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

pub(super) fn connect_split_collapse_sync(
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

pub(super) fn build_sp_breakpoint(max_width_sp: f64) -> adw::Breakpoint {
    adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        max_width_sp,
        adw::LengthUnit::Sp,
    ))
}

pub(super) fn build_stat_strip_breakpoint_overlay(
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

pub(super) struct ShellContentParts {
    pub(super) main_col: gtk::Box,
    pub(super) content_box: gtk::Box,
    pub(super) content_stack: gtk::Stack,
    pub(super) content_scroll: gtk::ScrolledWindow,
    pub(super) status_box: gtk::Box,
    pub(super) sources_widgets: pages::SourcesWidgets,
    pub(super) banner: adw::Banner,
    pub(super) pill_revealer: gtk::Revealer,
    pub(super) pill_btn: gtk::Button,
    pub(super) pill_row: gtk::Box,
    pub(super) pill_label: gtk::Label,
    pub(super) pill_progress: gtk::ProgressBar,
}

pub(super) fn init_runtime_deps(
    init: &mut AppInit,
) -> (GuiModel, Arc<ExecutionScheduler>, Vec<PathBuf>) {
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

pub(super) fn build_app_model(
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

pub(super) fn schedule_headless_smoke_close(root: &adw::ApplicationWindow, headless_smoke: bool) {
    if headless_smoke {
        let win_close = root.clone();
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            win_close.close();
        });
    }
}

pub(super) fn build_shell_content_stack() -> (gtk::Box, gtk::Stack, gtk::ScrolledWindow, gtk::Box) {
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

pub(super) fn finish_shell_content(sender: &ComponentSender<AppModel>) -> ShellContentParts {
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

pub(super) fn attach_shell_split_view(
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
