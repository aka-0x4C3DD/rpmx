//! Top-level shell toolbar assembly, widget scaffold wiring, and progress pill construction.

use std::cell::Cell;
use std::rc::Rc;

use super::{
    AppModel, AppMsg, AppWidgets, CollapsedLayoutTargets, ShellContentParts, ShellEventBindings,
    ShellFilterWidgets, attach_shell_split_view, build_header_bar, build_list_filter_bar,
    build_search_widgets, build_sidebar_page, connect_split_collapse_sync, finish_shell_content,
    install_shortcuts, wire_shell_events,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::{ComponentSender, Sender, gtk};

pub(super) struct ShellBarParts {
    pub(super) content_toolbar: adw::ToolbarView,
    pub(super) search_bar: gtk::SearchBar,
    pub(super) search_box: gtk::Box,
    pub(super) search_entry: gtk::SearchEntry,
    pub(super) provides_toggle: gtk::ToggleButton,
    pub(super) source_dropdown: gtk::DropDown,
    pub(super) list_filter_bar: gtk::SearchBar,
    pub(super) list_filter_box: gtk::Box,
    pub(super) list_filter_entry: gtk::SearchEntry,
    pub(super) list_sort_dropdown: gtk::DropDown,
    pub(super) top_bar_slot: adw::Bin,
}

pub(super) fn build_shell_toolbars(
    root: &adw::ApplicationWindow,
    tx: &Sender<AppMsg>,
) -> ShellBarParts {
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

pub(super) type SyncFlags = (Rc<Cell<bool>>, Rc<Cell<bool>>, Rc<Cell<bool>>);

pub(super) struct ShellScaffold {
    pub(super) root: adw::ApplicationWindow,
    pub(super) split_view: adw::NavigationSplitView,
    pub(super) content_page: adw::NavigationPage,
    pub(super) nav: (gtk::ListBox, gtk::Label, gtk::Label),
    pub(super) bars: ShellBarParts,
    pub(super) sync_flags: SyncFlags,
    pub(super) parts: ShellContentParts,
    pub(super) toast_overlay: adw::ToastOverlay,
}

pub(super) fn connect_shell_events(s: &ShellScaffold, tx: &Sender<AppMsg>) {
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

pub(super) fn build_shell_widgets(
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

pub(super) fn assemble_app_widgets(s: ShellScaffold) -> AppWidgets {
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

pub(super) fn build_progress_pill() -> (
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
