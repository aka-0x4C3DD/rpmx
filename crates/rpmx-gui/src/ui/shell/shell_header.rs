//! Window actions, accelerators, header bar, search/sidebar/filter builders, and startup dispatch.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::{
    AppCmd, AppModel, AppMsg, ExecutionScheduler, LIST_INSTALLED_ARGS, QueryKind, TABS, ViewTab,
    desktop_icon, load_default_catalog, pages, read_updates_cache_timestamp_at,
    should_refresh_updates_cache,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::gio;
use relm4::{ComponentSender, Sender, gtk};

pub(super) fn register_app_accels(app: &gtk::Application) {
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

pub(super) type MsgFactory = fn() -> AppMsg;

pub(super) const HEADER_ACTIONS: [(&str, MsgFactory); 15] = [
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

pub(super) fn build_main_menu_button() -> gtk::MenuButton {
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

pub(super) fn wire_window_actions(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    for (name, build_msg) in HEADER_ACTIONS {
        let act = gio::SimpleAction::new(name, None);
        let t = tx.clone();
        act.connect_activate(move |_, _| {
            let _ = t.send(build_msg());
        });
        root.add_action(&act);
    }
}

pub(super) fn build_header_bar(
    root: &adw::ApplicationWindow,
    tx: &Sender<AppMsg>,
) -> adw::HeaderBar {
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

fn build_search_filter_controls() -> (adw::WrapBox, gtk::ToggleButton, gtk::DropDown) {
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
    (filter_box, provides_toggle, source_dropdown)
}

/// Constructs header-bar search widgets (`SearchBar`, `SearchEntry`, capability toggle, and source filter).
pub(super) fn build_search_widgets() -> (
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

    let (filter_box, provides_toggle, source_dropdown) = build_search_filter_controls();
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

pub(super) fn label_buttons_recursive(root: &gtk::Widget, label: &str) {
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

pub(super) fn ensure_back_button_a11y(root: &gtk::Widget) {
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

pub(super) fn new_named_navigation_page(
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

pub(super) fn build_sidebar_nav_row(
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

pub(super) fn build_sidebar_header() -> adw::HeaderBar {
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

pub(super) fn build_sidebar_page() -> (adw::NavigationPage, gtk::ListBox, gtk::Label, gtk::Label) {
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

pub(super) fn build_list_filter_bar() -> (gtk::SearchBar, gtk::Box, gtk::SearchEntry, gtk::DropDown)
{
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

pub(super) fn subscribe_scheduler_batches(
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

pub(super) fn dispatch_startup_queries(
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
