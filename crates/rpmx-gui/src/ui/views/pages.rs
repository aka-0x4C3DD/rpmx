//! View builders for Dashboard, Browse/Search, Installed, Updates, Sources, and Activity.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::config::{RpmxConfig, ScopeSetting};
use rpmx_core::distro::{DistroFamily, DistroInfo};
use rpmx_core::scheduler::{ResourceLock, SchedulerSnapshot};

use super::source_logos::source_logo_image;
use crate::bridge::infer_locks_for_action;
use crate::catalog::{
    AppStreamComponent, IconResolution, IconResolveQuery, resolve_package_icon_with,
};
use crate::model::{
    ActionAvailability, GuiModel, LayoutMode, PackageSortOrder, ViewTab,
    action_availability_for_locks, locks_for_updates, source_badge_label, source_css_class,
    source_icon_name, source_provider_id, source_supports_toggle, third_party_repo_id,
    verification_badge_label, verification_detail_text,
};

/// UI callbacks emitted from content pages back into the main Relm4 controller.
pub trait PageCallbacks: Clone + 'static {
    /// Triggers a refresh of available package updates.
    fn on_check_updates(&self);
    /// Starts a full system upgrade transaction.
    fn on_upgrade(&self);
    /// Opens the local package/manifest file chooser dialog.
    fn on_open_local_file(&self);
    /// Opens the active/queued Task Centre dialog.
    fn on_open_task_centre(&self);
    /// Opens the Preferences dialog.
    fn on_open_preferences(&self);
    /// Opens Preferences to manage ignored updates.
    fn on_manage_ignored(&self) {
        self.on_open_preferences();
    }
    /// Switches the main view to `tab`.
    fn on_select_tab(&self, tab: ViewTab);
    /// Refreshes the Installed packages listing.
    fn on_refresh_installed(&self);
    /// Refreshes configured repositories and remotes.
    fn on_refresh_sources(&self);
    /// Refreshes transaction history and redacted logs.
    fn on_refresh_history(&self);
    /// Retries the most recent failed Browse search query.
    fn on_retry_browse(&self);
    /// Submits a package/capability search query with optional source filter.
    fn on_search(&self, query: String, provides: bool, source: Option<String>);
    /// Selects a Day-1 `AppStream` category chip on Browse.
    fn on_select_category(&self, category: String);
    /// Clears active Browse search results and query text.
    fn on_clear_search(&self);
    /// Navigates Browse pagination to zero-based `page`.
    fn on_browse_page(&self, page: usize);
    /// Navigates Installed pagination to zero-based `page`.
    fn on_installed_page(&self, page: usize);
    /// Navigates Updates pagination to zero-based `page`.
    fn on_updates_page(&self, page: usize);
    /// Filters the Installed package list by `query`.
    fn on_installed_filter(&self, query: String);
    /// Changes the Installed package sort order.
    fn on_installed_sort(&self, sort: PackageSortOrder);
    /// Filters the Updates list by `query`.
    fn on_updates_filter(&self, query: String);
    /// Changes the Updates sort order.
    fn on_updates_sort(&self, sort: PackageSortOrder);
    /// Requests installation of `pkg` from `source` (and optional third-party `repo`).
    fn on_install(&self, source: String, pkg: String, repo: Option<String>);
    /// Requests removal of `pkg` from `source` using optional `scope`.
    fn on_remove(&self, source: String, pkg: String, scope: Option<String>);
    /// Requests updating a single `pkg` from `source`.
    fn on_update_pkg(&self, source: String, pkg: String);
    /// Requests updating all eligible packages.
    fn on_update_all(&self);
    /// Adds `pkg` to `updates.ignored`.
    fn on_ignore_update(&self, pkg: String);
    /// Adds a repository/remote/tap `name` with optional `uri` under provider `from`.
    fn on_source_add(&self, from: String, name: String, uri: Option<String>);
    /// Enables a disabled repository/remote `id` under provider `from`.
    fn on_source_enable(&self, from: String, id: String);
    /// Disables or removes (`remove = true`) repository `id` under provider `from`.
    fn on_source_toggle(&self, from: String, id: String, remove: bool);
    /// Moves source priority entry at `index` by `delta` (`-1` or `+1`).
    fn on_move_priority(&self, index: usize, delta: isize);
    /// Initiates a transaction rollback for `tx_id` on `source`.
    fn on_rollback(&self, source: String, tx_id: String);
    /// Opens the Feedback & Diagnostics export dialog.
    fn on_export_diagnostics(&self);
}

type SourcesLockContext = Rc<RefCell<(ScopeSetting, ScopeSetting, SchedulerSnapshot)>>;

/// Persistent widget slots for the Sources page so the Add Repository form survives background updates.
#[derive(Clone)]
pub struct SourcesWidgets {
    pub priority_slot: gtk::Box,
    pub add_group: adw::PreferencesGroup,
    pub src_combo: adw::ComboRow,
    pub add_btn: gtk::Button,
    pub configured_slot: gtk::Box,
    lock_ctx: SourcesLockContext,
}

/// Constructs persistent Sources page widget containers once for the shell lifetime.
pub fn build_sources_widgets<C: PageCallbacks>(cb: &C) -> SourcesWidgets {
    let priority_slot = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    let lock_ctx: SourcesLockContext = Rc::new(RefCell::new((
        ScopeSetting::Ask,
        ScopeSetting::Ask,
        SchedulerSnapshot {
            tasks: Vec::new(),
            held_locks: std::collections::BTreeSet::new(),
            auth_busy: false,
        },
    )));
    let (add_group, src_combo, add_btn) = build_add_source_group(cb, &lock_ctx);
    let configured_slot = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .build();
    SourcesWidgets {
        priority_slot,
        add_group,
        src_combo,
        add_btn,
        configured_slot,
        lock_ctx,
    }
}

/// Rebuilds the Dashboard view with system hero banner, clickable 4-metric strip, and active sources.
pub fn populate_dashboard<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    container.append(&build_dashboard_hero(model, snap, cb));
    container.append(&build_dashboard_stat_strip(model, cb));
    container.append(&build_dashboard_sources_and_actions(model, cb));
}

fn dashboard_hero_copy(distro: Option<&DistroInfo>) -> (&str, String, &'static str) {
    match distro {
        Some(info) => (
            info.pretty_name.as_str(),
            format!(
                "Backend: {} • Upgrade mode: {} • {}",
                info.package_manager.as_str(),
                info.upgrade_mode.as_str(),
                if info.supports_rollback {
                    "Rollback supported"
                } else {
                    "Standard rollback"
                }
            ),
            if info.is_immutable {
                "Immutable Root"
            } else {
                "Mutable Root"
            },
        ),
        None => (
            "Detecting Host System…",
            "Checking OS and available package backends".to_owned(),
            "Probing Host",
        ),
    }
}

fn build_hero_title_column(title: &str, subtitle: &str) -> gtk::Box {
    let info_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .hexpand(true)
        .build();
    let title_lbl = gtk::Label::builder()
        .label(title)
        .css_classes(["rpmx-hero-title"])
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .use_markup(false)
        .build();
    let sub_lbl = gtk::Label::builder()
        .label(subtitle)
        .css_classes(["dim-label"])
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .use_markup(false)
        .build();
    info_col.append(&title_lbl);
    info_col.append(&sub_lbl);
    info_col
}

fn build_dashboard_hero<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> gtk::Box {
    let hero = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(14)
        .css_classes(["rpmx-hero-card", "card"])
        .build();
    let top = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(14)
        .build();
    let emblem = gtk::Box::builder()
        .css_classes(["rpmx-hero-emblem"])
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Start)
        .build();
    let display_theme = gtk::gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
    emblem.append(&distro_logo_image_with_theme(
        model.distro(),
        display_theme.as_ref(),
    ));

    let (title_str, subtitle_str, immutable_text) = dashboard_hero_copy(model.distro());
    let info_col = build_hero_title_column(title_str, &subtitle_str);
    let badges = build_hero_status_badges(model, immutable_text);
    let compact = model.layout() == LayoutMode::Compact;
    if !compact {
        info_col.append(&badges);
    }
    top.append(&emblem);
    top.append(&info_col);
    hero.append(&top);
    if compact {
        hero.append(&badges);
    }
    hero.append(&build_hero_cta_bar(model, snap, cb));
    hero
}

/// Builds the status pill wrap box shown inside the `Dashboard` hero card.
fn build_hero_status_badges(model: &GuiModel, immutable_text: &str) -> adw::WrapBox {
    let badges = adw::WrapBox::builder()
        .child_spacing(6)
        .line_spacing(6)
        .build();
    badges.append(&pill_tag(immutable_text, "rpmx-status-muted"));
    badges.append(&pill_tag("System Mirrors", "rpmx-status-muted"));
    let upd_count = model.updates_items().len();
    let (upd_badge_txt, upd_badge_cls) =
        if model.is_updates_loading() && !model.has_queried_updates() {
            ("Checking Updates…".to_owned(), "rpmx-status-muted")
        } else if model.updates_error().is_some() {
            ("Update Check Failed".to_owned(), "rpmx-status-warn")
        } else if !model.has_queried_updates() {
            ("Updates Not Checked".to_owned(), "rpmx-status-muted")
        } else if upd_count == 0 {
            ("Up to Date".to_owned(), "rpmx-status-ok")
        } else {
            (
                format!(
                    "{upd_count} {} Ready",
                    if upd_count == 1 { "Update" } else { "Updates" }
                ),
                "rpmx-status-warn",
            )
        };
    badges.append(&pill_tag(&upd_badge_txt, upd_badge_cls));
    badges
}

fn build_hero_cta_bar<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::WrapBox {
    let cta_flow = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .build();
    let compact = model.layout() == LayoutMode::Compact;

    let upg_btn = styled_button_compact("System Upgrade", compact);
    upg_btn.add_css_class("suggested-action");
    apply_lock_state(
        &upg_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    {
        let c = cb.clone();
        upg_btn.connect_clicked(move |_| c.on_upgrade());
    }
    let refresh_btn = styled_button_compact("Check Updates", compact);
    set_button_a11y_label(&refresh_btn, "Check for updates", None);
    apply_loading_state(
        &refresh_btn,
        model.is_updates_loading(),
        "Checking for updates…",
    );
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_check_updates());
    }
    let browse_btn = styled_button_compact("Browse Packages", compact);
    {
        let c = cb.clone();
        browse_btn.connect_clicked(move |_| c.on_select_tab(ViewTab::Browse));
    }

    cta_flow.append(&upg_btn);
    cta_flow.append(&refresh_btn);
    cta_flow.append(&browse_btn);
    cta_flow
}

fn dashboard_stat_specs(model: &GuiModel) -> [StatCellSpec<'_>; 4] {
    let updates_n = model.updates_items().len();
    let enabled_n = model.sources_items().iter().filter(|s| s.enabled).count();
    let rollback_n = model
        .history_items()
        .iter()
        .filter(|h| h.rollback_id.is_some())
        .count();
    [
        StatCellSpec {
            count: model.installed_items().len(),
            queried: model.has_queried_installed(),
            error: model.installed_error(),
            label: "Installed",
            emphasize: false,
            tab: ViewTab::Installed,
        },
        StatCellSpec {
            count: updates_n,
            queried: model.has_queried_updates(),
            error: model.updates_error(),
            label: "Updates",
            emphasize: updates_n > 0,
            tab: ViewTab::Updates,
        },
        StatCellSpec {
            count: enabled_n,
            queried: model.has_queried_sources(),
            error: model.sources_error(),
            label: "Sources",
            emphasize: false,
            tab: ViewTab::Sources,
        },
        StatCellSpec {
            count: rollback_n,
            queried: model.has_queried_history(),
            error: model.history_error(),
            label: "Rollbacks",
            emphasize: false,
            tab: ViewTab::Activity,
        },
    ]
}

fn build_dashboard_stat_strip<C: PageCallbacks>(model: &GuiModel, cb: &C) -> gtk::Grid {
    let strip = gtk::Grid::builder()
        .column_homogeneous(true)
        .row_homogeneous(true)
        .row_spacing(4)
        .column_spacing(4)
        .css_classes(["rpmx-stat-strip", "card"])
        .build();
    let compact = model.is_stat_strip_compact();
    for (idx, spec) in dashboard_stat_specs(model).into_iter().enumerate() {
        let btn = build_stat_cell(&spec, cb);
        let idx_i32 = i32::try_from(idx).unwrap_or(0);
        let (col, row) = if compact {
            (idx_i32 % 2, idx_i32 / 2)
        } else {
            (idx_i32, 0)
        };
        strip.attach(&btn, col, row, 1, 1);
    }
    strip
}

struct StatCellSpec<'a> {
    count: usize,
    queried: bool,
    error: Option<&'a str>,
    label: &'a str,
    emphasize: bool,
    tab: ViewTab,
}

fn stat_cell_value_and_classes(spec: &StatCellSpec<'_>) -> (String, &'static [&'static str]) {
    let val_text = if spec.error.is_some() {
        "!".to_owned()
    } else if spec.queried {
        spec.count.to_string()
    } else {
        "—".to_owned()
    };
    let classes: &'static [&'static str] = if spec.queried && spec.emphasize && spec.error.is_none()
    {
        &["rpmx-stat-value", "rpmx-stat-value-accent", "numeric"]
    } else {
        &["rpmx-stat-value", "numeric"]
    };
    (val_text, classes)
}

fn apply_stat_cell_tooltip(btn: &gtk::Button, spec: &StatCellSpec<'_>, val_text: &str) {
    if spec.error.is_some() {
        btn.set_tooltip_text(Some(&format!(
            "Last check failed — open {} to retry",
            spec.label
        )));
    } else if !spec.queried {
        btn.set_tooltip_text(Some(&format!("Open {} to load", spec.label)));
    }
    btn.update_property(&[gtk::accessible::Property::Label(&format!(
        "Open {} ({val_text})",
        spec.label
    ))]);
}

fn build_stat_cell<C: PageCallbacks>(spec: &StatCellSpec<'_>, cb: &C) -> gtk::Button {
    let (val_text, val_classes) = stat_cell_value_and_classes(spec);
    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .margin_top(6)
        .margin_bottom(6)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    vbox.append(
        &gtk::Label::builder()
            .label(&val_text)
            .css_classes(val_classes.to_vec())
            .xalign(0.5)
            .justify(gtk::Justification::Center)
            .valign(gtk::Align::Center)
            .build(),
    );
    vbox.append(
        &gtk::Label::builder()
            .label(spec.label)
            .css_classes(["rpmx-stat-label"])
            .wrap(true)
            .xalign(0.5)
            .justify(gtk::Justification::Center)
            .build(),
    );
    let btn = gtk::Button::builder()
        .css_classes(["rpmx-stat-cell", "flat"])
        .child(&vbox)
        .hexpand(true)
        .build();
    apply_stat_cell_tooltip(&btn, spec, &val_text);
    let c = cb.clone();
    let tab = spec.tab;
    btn.connect_clicked(move |_| c.on_select_tab(tab));
    btn
}

fn build_dashboard_sources_and_actions<C: PageCallbacks>(
    model: &GuiModel,
    cb: &C,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Active Sources and Tools")
        .description("System mirror rankings remain untouched; priority order drives resolution")
        .build();

    let compact = model.layout() == LayoutMode::Compact;
    let manage_btn = styled_button(if compact { "Manage" } else { "Manage Sources" });
    manage_btn.set_valign(gtk::Align::Center);
    {
        let c = cb.clone();
        manage_btn.connect_clicked(move |_| c.on_select_tab(ViewTab::Sources));
    }
    let mirror_row = plain_row(
        "Mirror Policy & Resolution Order",
        Some("System-controlled (dnf and zypper mirror rankings preserved)"),
    );
    bind_row_action_button(&mirror_row, &manage_btn, "Manage Sources");
    group.add(&mirror_row);

    let enabled_sources = model.config().ordered_enabled_sources();
    if !enabled_sources.is_empty() {
        let src_flow = adw::WrapBox::builder()
            .child_spacing(6)
            .line_spacing(6)
            .margin_top(10)
            .margin_bottom(10)
            .margin_start(12)
            .margin_end(12)
            .build();
        let mut a11y_names = Vec::with_capacity(enabled_sources.len());
        for src in enabled_sources {
            a11y_names.push(source_badge_label(src));
            src_flow.append(&source_pill(src));
        }
        let src_row = adw::PreferencesRow::builder()
            .title(format!(
                "Active source resolution order: {}",
                a11y_names.join(", ")
            ))
            .use_markup(false)
            .activatable(false)
            .focusable(false)
            .selectable(false)
            .child(&src_flow)
            .build();
        group.add(&src_row);
    }

    let tool_flow = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .margin_top(10)
        .build();

    let open_btn = styled_button_compact("Install Local File…", compact);
    {
        let c = cb.clone();
        open_btn.connect_clicked(move |_| c.on_open_local_file());
    }
    let tasks_btn = styled_button_compact("Task Centre", compact);
    {
        let c = cb.clone();
        tasks_btn.connect_clicked(move |_| c.on_open_task_centre());
    }
    let prefs_btn = styled_button_compact("Preferences", compact);
    {
        let c = cb.clone();
        prefs_btn.connect_clicked(move |_| c.on_open_preferences());
    }

    tool_flow.append(&open_btn);
    tool_flow.append(&tasks_btn);
    tool_flow.append(&prefs_btn);
    group.add(&tool_flow);
    group
}

fn build_browse_results_group<C: PageCallbacks>(
    visible: &[rpmx_core::adapter::PackageSummary],
    ctx: &BrowseRowCtx<'_>,
    cb: &C,
) -> adw::PreferencesGroup {
    let total_results = ctx.model.browse_total_items();
    let noun = if total_results == 1 {
        "Result"
    } else {
        "Results"
    };
    let group = adw::PreferencesGroup::builder()
        .title(format!("{total_results} {noun}"))
        .build();
    let clear_btn = styled_button("Clear");
    clear_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(&clear_btn, "Clear search results", None);
    let c = cb.clone();
    clear_btn.connect_clicked(move |_| c.on_clear_search());
    group.set_header_suffix(Some(&clear_btn));

    for pkg in visible {
        group.add(&build_browse_package_row(pkg, ctx, cb));
    }
    group
}

fn begin_list_rebuild(container: &gtk::Box) -> HashSet<String> {
    let mut expanded = HashSet::new();
    collect_expanded_rows(container.upcast_ref(), &mut expanded);
    clear_children(container);
    expanded
}

/// Rebuilds the paginated Browse & Search list (`--provides`, `AppStream` icons, Day-1 suggestions, lock checks).
pub fn populate_browse<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    let expanded = begin_list_rebuild(container);

    if model.is_browse_loading() {
        container.append(&loading_status_page(
            "Searching Packages…",
            "Querying enabled sources in the background.",
        ));
        return;
    }
    let visible = model.browse_visible_page();
    if visible.is_empty() {
        if let Some(err) = model.browse_error() {
            let c = cb.clone();
            container.append(&error_status_page("Search Failed", err, move || {
                c.on_retry_browse();
            }));
        } else {
            container.append(&build_browse_empty_view(model, cb));
        }
        return;
    }
    let browse_ctx = BrowseRowCtx {
        model,
        snap,
        icon_dirs,
        expanded: &expanded,
        compact: model.layout() == LayoutMode::Compact,
    };
    container.append(&build_browse_results_group(visible, &browse_ctx, cb));
    let c = cb.clone();
    append_pagination(
        container,
        model.browse_page(),
        model.browse_total_pages(),
        move |p| c.on_browse_page(p),
    );
}

struct BrowseRowCtx<'a> {
    model: &'a GuiModel,
    snap: &'a SchedulerSnapshot,
    icon_dirs: &'a [PathBuf],
    expanded: &'a HashSet<String>,
    compact: bool,
}

fn build_browse_install_button<C: PageCallbacks>(
    pkg: &rpmx_core::adapter::PackageSummary,
    display_name: &str,
    ctx: &BrowseRowCtx<'_>,
    cb: &C,
) -> (gtk::Button, String) {
    let locks = infer_locks_for_action(
        &pkg.source,
        ctx.model.config().flatpak_scope_setting,
        ctx.model.config().tarball_scope_setting,
        &pkg.name,
    );
    let is_copr_repo = pkg.source.eq_ignore_ascii_case("copr") && pkg.name.contains('/');
    let btn = styled_button_compact(
        if is_copr_repo {
            "Enable Repo"
        } else {
            "Install"
        },
        ctx.compact && is_copr_repo,
    );
    btn.add_css_class("suggested-action");
    btn.set_valign(gtk::Align::Center);
    let a11y_label = if is_copr_repo {
        format!("Enable COPR repository {display_name}")
    } else {
        format!(
            "Install {display_name} ({})",
            source_badge_label(&pkg.source)
        )
    };
    apply_lock_state(&btn, action_availability_for_locks(ctx.snap, &locks));
    let (c, src, name, repo_opt) = (
        cb.clone(),
        pkg.source.clone(),
        pkg.name.clone(),
        third_party_repo_id(pkg),
    );
    btn.connect_clicked(move |_| c.on_install(src.clone(), name.clone(), repo_opt.clone()));
    (btn, a11y_label)
}

fn build_browse_package_row<C: PageCallbacks>(
    pkg: &rpmx_core::adapter::PackageSummary,
    ctx: &BrowseRowCtx<'_>,
    cb: &C,
) -> adw::ExpanderRow {
    let comp = ctx.model.catalog().find_for_package(&pkg.name);
    let display_name = comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let mut install_btn_a11y = None;
    let suffix: gtk::Widget = if pkg.installed {
        pill_tag("Installed", "rpmx-status-ok").upcast()
    } else {
        let (btn, a11y) = build_browse_install_button(pkg, display_name, ctx, cb);
        install_btn_a11y = Some((btn.clone(), a11y));
        btn.upcast()
    };
    let row = build_package_expander_row(&PackageRowSpec {
        pkg,
        comp,
        icon_dirs: ctx.icon_dirs,
        model: ctx.model,
        suffix: &suffix,
        expanded: ctx.expanded,
        scoped_dup_key: false,
        show_scope_pill: false,
    });
    if let Some((btn, a11y_label)) = install_btn_a11y {
        set_button_a11y_label(&btn, &a11y_label, Some(row.upcast_ref()));
    }
    row
}

fn resolve_pkg_scope(scope: Option<&str>, fallback: ScopeSetting) -> ScopeSetting {
    match scope {
        Some("user") => ScopeSetting::User,
        Some("system") => ScopeSetting::System,
        _ => fallback,
    }
}

struct InstalledGroupCtx<'a> {
    model: &'a GuiModel,
    snap: &'a SchedulerSnapshot,
    icon_dirs: &'a [PathBuf],
    expanded: &'a HashSet<String>,
}

fn build_installed_row<C: PageCallbacks>(
    pkg: &rpmx_core::adapter::PackageSummary,
    ctx: &InstalledGroupCtx<'_>,
    is_dup: bool,
    cb: &C,
) -> adw::ExpanderRow {
    let comp = ctx.model.catalog().find_for_package(&pkg.name);
    let cfg = ctx.model.config();
    let fp_scope = resolve_pkg_scope(pkg.scope.as_deref(), cfg.flatpak_scope_setting);
    let tb_scope = resolve_pkg_scope(pkg.scope.as_deref(), cfg.tarball_scope_setting);
    let locks = infer_locks_for_action(&pkg.source, fp_scope, tb_scope, &pkg.name);
    let display_name = comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let btn = styled_button("Remove");
    btn.set_valign(gtk::Align::Center);
    apply_lock_state(&btn, action_availability_for_locks(ctx.snap, &locks));
    let (c, src, name, scope) = (
        cb.clone(),
        pkg.source.clone(),
        pkg.name.clone(),
        pkg.scope.clone(),
    );
    btn.connect_clicked(move |_| c.on_remove(src.clone(), name.clone(), scope.clone()));
    let row = build_package_expander_row(&PackageRowSpec {
        pkg,
        comp,
        icon_dirs: ctx.icon_dirs,
        model: ctx.model,
        suffix: btn.upcast_ref(),
        expanded: ctx.expanded,
        scoped_dup_key: is_dup,
        show_scope_pill: true,
    });
    let a11y_label = match pkg.scope.as_deref() {
        Some(sc) if !sc.is_empty() => format!("Remove {display_name} ({sc})"),
        _ => format!("Remove {display_name}"),
    };
    set_button_a11y_label(&btn, &a11y_label, Some(row.upcast_ref()));
    row
}

fn build_installed_group<C: PageCallbacks>(
    inst_count: usize,
    ctx: &InstalledGroupCtx<'_>,
    cb: &C,
) -> adw::PreferencesGroup {
    let noun = if inst_count == 1 {
        "Package"
    } else {
        "Packages"
    };
    let group = adw::PreferencesGroup::builder()
        .title(format!("{inst_count} Installed {noun}"))
        .build();
    let refresh_btn = styled_button("Refresh");
    refresh_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(&refresh_btn, "Refresh installed packages", None);
    apply_loading_state(
        &refresh_btn,
        ctx.model.is_installed_loading(),
        "Refreshing installed packages…",
    );
    let c = cb.clone();
    refresh_btn.connect_clicked(move |_| c.on_refresh_installed());
    group.set_header_suffix(Some(&refresh_btn));

    let mut seen_row_pairs: HashSet<(&str, &str)> = HashSet::new();
    for pkg in ctx.model.installed_visible_page() {
        let is_dup = !seen_row_pairs.insert((pkg.source.as_str(), pkg.name.as_str()));
        group.add(&build_installed_row(pkg, ctx, is_dup, cb));
    }
    group
}

/// Rebuilds the paginated Installed packages view with `AppStream` icons, filter state, and details.
pub fn populate_installed<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    let expanded = begin_list_rebuild(container);

    if model.is_installed_loading() && model.installed_total_raw_items() == 0 {
        container.append(&loading_status_page(
            "Loading Installed Packages…",
            "Reading native packages, Flatpaks, AppImages, and tarballs.",
        ));
        return;
    }
    let items = model.installed_items();
    if items.is_empty() {
        container.append(&build_installed_empty_view(model, cb));
        return;
    }
    let ctx = InstalledGroupCtx {
        model,
        snap,
        icon_dirs,
        expanded: &expanded,
    };
    container.append(&build_installed_group(items.len(), &ctx, cb));
    let c = cb.clone();
    append_pagination(
        container,
        model.installed_page(),
        model.installed_total_pages(),
        move |p| c.on_installed_page(p),
    );
}

fn attach_updates_top_actions(
    container: &gtk::Box,
    group: &adw::PreferencesGroup,
    update_all_btn: &gtk::Button,
    check_btn: &gtk::Button,
    compact: bool,
) {
    if compact {
        let top_actions = adw::WrapBox::builder()
            .child_spacing(8)
            .line_spacing(8)
            .build();
        top_actions.append(update_all_btn);
        top_actions.append(check_btn);
        container.append(&top_actions);
    } else {
        let top_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        top_box.append(update_all_btn);
        top_box.append(check_btn);
        group.set_header_suffix(Some(&top_box));
    }
}

fn append_updates_empty_or_error<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    hidden_ignored: usize,
    cb: &C,
) {
    if let Some(err) = model.updates_error() {
        let c = cb.clone();
        container.append(&error_status_page(
            "Could Not Check for Updates",
            err,
            move || c.on_check_updates(),
        ));
    } else {
        container.append(&build_updates_empty_view(model, hidden_ignored, cb));
    }
}

fn append_updates_list<C: PageCallbacks>(
    container: &gtk::Box,
    updates: &[rpmx_core::adapter::PackageSummary],
    hidden_ignored: usize,
    ctx: &UpdatesGroupCtx<'_>,
    cb: &C,
) {
    let (update_all_btn, check_btn) = build_updates_top_actions(updates, ctx.model, ctx.snap, cb);
    let compact = ctx.model.layout() == LayoutMode::Compact;
    let group = build_updates_group(ctx, cb);
    attach_updates_top_actions(container, &group, &update_all_btn, &check_btn, compact);
    if hidden_ignored > 0 {
        container.append(&build_ignored_notice_group(hidden_ignored, compact, cb));
    }
    container.append(&group);
    let c = cb.clone();
    append_pagination(
        container,
        ctx.model.updates_page(),
        ctx.model.updates_total_pages(),
        move |p| c.on_updates_page(p),
    );
}

/// Rebuilds the Updates view (`updates.ignored` filtered, hidden-count notice, icons, and details).
pub fn populate_updates<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    let expanded = begin_list_rebuild(container);
    if model.is_updates_loading()
        && model.updates_items().is_empty()
        && model.updates_filter().trim().is_empty()
    {
        container.append(&loading_status_page(
            "Checking for Updates…",
            "Querying available updates across configured sources.",
        ));
        return;
    }

    let updates = model.updates_items();
    let hidden_ignored = model.hidden_ignored_updates_count();
    if updates.is_empty() {
        append_updates_empty_or_error(container, model, hidden_ignored, cb);
        return;
    }
    let ctx = UpdatesGroupCtx {
        total_count: updates.len(),
        visible: model.updates_visible_page(),
        model,
        snap,
        icon_dirs,
        expanded: &expanded,
    };
    append_updates_list(container, updates, hidden_ignored, &ctx, cb);
}

fn build_updates_top_actions<C: PageCallbacks>(
    updates: &[rpmx_core::adapter::PackageSummary],
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> (gtk::Button, gtk::Button) {
    let compact = model.layout() == LayoutMode::Compact;
    let update_all_btn = styled_button_compact("Update All", compact);
    update_all_btn.add_css_class("suggested-action");
    set_button_a11y_label(
        &update_all_btn,
        &format!(
            "Update all {} available {}",
            updates.len(),
            if updates.len() == 1 {
                "package"
            } else {
                "packages"
            }
        ),
        None,
    );
    let update_locks = locks_for_updates(updates, model.config());
    if update_locks.is_empty() {
        let reason = "Update All covers Native, Flatpak, AppImage, Cargo, and GitHub Releases; update Tarball packages individually.";
        update_all_btn.set_sensitive(false);
        update_all_btn.set_tooltip_text(Some(reason));
        update_all_btn.update_property(&[gtk::accessible::Property::Description(reason)]);
    } else {
        apply_lock_state(
            &update_all_btn,
            action_availability_for_locks(snap, &update_locks),
        );
    }
    {
        let c = cb.clone();
        update_all_btn.connect_clicked(move |_| c.on_update_all());
    }
    let check_btn = styled_button_compact("Check Again", compact);
    set_button_a11y_label(&check_btn, "Check for updates again", None);
    apply_loading_state(
        &check_btn,
        model.is_updates_loading(),
        "Checking for updates…",
    );
    {
        let c = cb.clone();
        check_btn.connect_clicked(move |_| c.on_check_updates());
    }
    (update_all_btn, check_btn)
}

fn build_installed_empty_view<C: PageCallbacks>(model: &GuiModel, cb: &C) -> adw::StatusPage {
    if model.installed_total_raw_items() > 0 && !model.installed_filter().trim().is_empty() {
        let compact = model.layout() == LayoutMode::Compact;
        let clear_btn = styled_button_compact("Clear Filter", compact);
        clear_btn.set_halign(gtk::Align::Center);
        set_button_a11y_label(&clear_btn, "Clear installed filter", None);
        let c = cb.clone();
        clear_btn.connect_clicked(move |_| c.on_installed_filter(String::new()));
        return adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Matching Installed Packages")
            .description(format!(
                "No installed packages matched \"{}\".",
                model.installed_filter().trim()
            ))
            .child(&clear_btn)
            .build();
    }
    if let Some(err) = model.installed_error() {
        let c = cb.clone();
        return error_status_page("Could Not Load Installed Packages", err, move || {
            c.on_refresh_installed();
        });
    }
    let compact = model.layout() == LayoutMode::Compact;
    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .build();
    let refresh_btn = styled_button_compact("Refresh List", compact);
    set_button_a11y_label(&refresh_btn, "Refresh installed packages", None);
    apply_loading_state(
        &refresh_btn,
        model.is_installed_loading(),
        "Refreshing installed packages…",
    );
    let browse_btn = styled_button_compact("Browse Packages", compact);
    browse_btn.add_css_class("suggested-action");
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_refresh_installed());
    }
    {
        let c = cb.clone();
        browse_btn.connect_clicked(move |_| c.on_select_tab(ViewTab::Browse));
    }
    actions.append(&refresh_btn);
    actions.append(&browse_btn);
    adw::StatusPage::builder()
        .icon_name("application-x-executable-symbolic")
        .title("No Installed Packages Loaded")
        .description("Refresh to inspect installed software or switch to Browse.")
        .child(&actions)
        .build()
}

fn build_browse_empty_view<C: PageCallbacks>(model: &GuiModel, cb: &C) -> adw::StatusPage {
    let compact = model.layout() == LayoutMode::Compact;
    if model.browse_has_searched() {
        let clear_btn = styled_button_compact("Clear Search", compact);
        clear_btn.set_halign(gtk::Align::Center);
        set_button_a11y_label(&clear_btn, "Clear search results", None);
        let c = cb.clone();
        clear_btn.connect_clicked(move |_| c.on_clear_search());
        let q = model.last_browse_query().unwrap_or("");
        return adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Packages Matched")
            .description(format!(
                "No packages matched \"{q}\" across the active source filters."
            ))
            .child(&clear_btn)
            .build();
    }
    let chips = if model.config().ui.browse_suggestions {
        model.catalog().category_chips()
    } else {
        Vec::new()
    };
    let mut builder = adw::StatusPage::builder()
        .icon_name("system-search-symbolic")
        .title("Browse and Search Packages")
        .description(
            "Type a package or binary name above, or toggle Match Files to search provided capabilities.",
        );
    if !chips.is_empty() {
        let flow = adw::WrapBox::builder()
            .child_spacing(8)
            .line_spacing(8)
            .align(0.5)
            .build();
        for (cat, count) in chips.into_iter().take(8) {
            let card_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(4)
                .build();
            let top = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .build();
            let cat_icon = gtk::Image::builder()
                .icon_name(browse_category_icon(&cat))
                .pixel_size(18)
                .valign(gtk::Align::Center)
                .build();
            cat_icon.set_accessible_role(gtk::AccessibleRole::Presentation);
            top.append(&cat_icon);
            top.append(
                &gtk::Label::builder()
                    .label(&cat)
                    .css_classes(["heading"])
                    .xalign(0.0)
                    .build(),
            );
            let pkg_noun = if count == 1 { "package" } else { "packages" };
            let sub = gtk::Label::builder()
                .label(format!("{count} {pkg_noun}"))
                .css_classes(["dim-label", "caption"])
                .xalign(0.0)
                .build();
            card_box.append(&top);
            card_box.append(&sub);

            let chip = gtk::Button::builder()
                .css_classes(["rpmx-btn", "rpmx-category-card", "card"])
                .child(&card_box)
                .build();
            chip.update_property(&[gtk::accessible::Property::Label(&format!(
                "{cat}, {count} {pkg_noun}"
            ))]);
            chip.set_tooltip_text(Some(&format!(
                "Browse {count} local AppStream {pkg_noun} in {cat}"
            )));
            let c = cb.clone();
            let chosen = cat.clone();
            chip.connect_clicked(move |_| c.on_select_category(chosen.clone()));
            flow.append(&chip);
        }
        builder = builder.child(&flow);
    }
    builder.build()
}

fn build_updates_empty_view<C: PageCallbacks>(
    model: &GuiModel,
    hidden_ignored: usize,
    cb: &C,
) -> adw::StatusPage {
    let compact = model.layout() == LayoutMode::Compact;
    if !model.updates_filter().trim().is_empty() {
        let clear_btn = styled_button_compact("Clear Filter", compact);
        clear_btn.set_halign(gtk::Align::Center);
        set_button_a11y_label(&clear_btn, "Clear updates filter", None);
        let c = cb.clone();
        clear_btn.connect_clicked(move |_| c.on_updates_filter(String::new()));
        return adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Matching Updates")
            .description(format!(
                "No pending updates matched \"{}\".",
                model.updates_filter().trim()
            ))
            .child(&clear_btn)
            .build();
    }

    if !model.has_queried_updates() {
        let check_btn = styled_button_compact("Check Updates", compact);
        check_btn.add_css_class("suggested-action");
        check_btn.set_halign(gtk::Align::Center);
        set_button_a11y_label(&check_btn, "Check for updates", None);
        apply_loading_state(
            &check_btn,
            model.is_updates_loading(),
            "Checking for updates…",
        );
        let c = cb.clone();
        check_btn.connect_clicked(move |_| c.on_check_updates());
        return adw::StatusPage::builder()
            .icon_name("software-update-available-symbolic")
            .title("Updates Not Checked")
            .description("Check for updates to inspect pending changes across enabled sources.")
            .child(&check_btn)
            .build();
    }

    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .build();
    let check_btn = styled_button_compact("Check Again", compact);
    set_button_a11y_label(&check_btn, "Check for updates again", None);
    apply_loading_state(
        &check_btn,
        model.is_updates_loading(),
        "Checking for updates…",
    );
    {
        let c = cb.clone();
        check_btn.connect_clicked(move |_| c.on_check_updates());
    }
    actions.append(&check_btn);
    let desc = if hidden_ignored > 0 {
        let manage_btn = styled_button_compact("Manage Ignored", compact);
        set_button_a11y_label(&manage_btn, "Manage ignored updates", None);
        let c = cb.clone();
        manage_btn.connect_clicked(move |_| c.on_manage_ignored());
        actions.append(&manage_btn);
        format!(
            "No pending updates shown ({hidden_ignored} ignored {} hidden by your preferences).",
            if hidden_ignored == 1 {
                "update"
            } else {
                "updates"
            }
        )
    } else {
        "No pending updates across enabled sources.".to_owned()
    };
    adw::StatusPage::builder()
        .icon_name("object-select-symbolic")
        .title("System Is Up to Date")
        .description(desc)
        .child(&actions)
        .build()
}

fn build_ignored_notice_group<C: PageCallbacks>(
    hidden_ignored: usize,
    compact: bool,
    cb: &C,
) -> adw::PreferencesGroup {
    let ign_group = adw::PreferencesGroup::new();
    let hint_row = adw::ActionRow::builder()
        .title(format!(
            "{hidden_ignored} Ignored {} Hidden",
            if hidden_ignored == 1 {
                "Update"
            } else {
                "Updates"
            }
        ))
        .subtitle("Open Preferences → Updates to un-ignore suppressed packages.")
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    hint_row.set_focusable(false);
    let manage_btn = styled_button_compact("Manage Ignored", compact);
    manage_btn.set_valign(gtk::Align::Center);
    let c = cb.clone();
    manage_btn.connect_clicked(move |_| c.on_manage_ignored());
    bind_row_action_button(&hint_row, &manage_btn, "Manage ignored updates");
    ign_group.add(&hint_row);
    ign_group
}

struct UpdatesGroupCtx<'a> {
    total_count: usize,
    visible: &'a [rpmx_core::adapter::PackageSummary],
    model: &'a GuiModel,
    snap: &'a SchedulerSnapshot,
    icon_dirs: &'a [PathBuf],
    expanded: &'a HashSet<String>,
}

fn build_updates_group<C: PageCallbacks>(
    ctx: &UpdatesGroupCtx<'_>,
    cb: &C,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(format!(
            "{} Available {}",
            ctx.total_count,
            if ctx.total_count == 1 {
                "Update"
            } else {
                "Updates"
            }
        ))
        .build();
    let compact = ctx.model.layout() == LayoutMode::Compact;
    for (idx, pkg) in ctx.visible.iter().enumerate() {
        group.add(&build_update_row(idx, pkg, ctx, compact, cb));
    }
    group
}

fn build_update_action_buttons<C: PageCallbacks>(
    idx: usize,
    pkg: &rpmx_core::adapter::PackageSummary,
    ctx: &UpdatesGroupCtx<'_>,
    compact: bool,
    cb: &C,
) -> (gtk::Box, gtk::Button, gtk::Button) {
    let locks = infer_locks_for_action(
        &pkg.source,
        ctx.model.config().flatpak_scope_setting,
        ctx.model.config().tarball_scope_setting,
        &pkg.name,
    );
    let btn_box = gtk::Box::builder()
        .orientation(if compact {
            gtk::Orientation::Vertical
        } else {
            gtk::Orientation::Horizontal
        })
        .spacing(if compact { 4 } else { 6 })
        .valign(gtk::Align::Center)
        .build();
    let ignore_btn = styled_button("Ignore");
    ignore_btn.set_widget_name(&format!("ignore-btn:{idx}"));
    let (c, name) = (cb.clone(), pkg.name.clone());
    ignore_btn.connect_clicked(move |_| c.on_ignore_update(name.clone()));

    let btn = styled_button("Update");
    btn.add_css_class("suggested-action");
    apply_lock_state(&btn, action_availability_for_locks(ctx.snap, &locks));
    let (c, src, name) = (cb.clone(), pkg.source.clone(), pkg.name.clone());
    btn.connect_clicked(move |_| c.on_update_pkg(src.clone(), name.clone()));
    btn_box.append(&ignore_btn);
    btn_box.append(&btn);
    (btn_box, ignore_btn, btn)
}

fn build_update_row<C: PageCallbacks>(
    idx: usize,
    pkg: &rpmx_core::adapter::PackageSummary,
    ctx: &UpdatesGroupCtx<'_>,
    compact: bool,
    cb: &C,
) -> adw::ExpanderRow {
    let comp = ctx.model.catalog().find_for_package(&pkg.name);
    let display_name = comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let (btn_box, ignore_btn, btn) = build_update_action_buttons(idx, pkg, ctx, compact, cb);
    let row = build_package_expander_row(&PackageRowSpec {
        pkg,
        comp,
        icon_dirs: ctx.icon_dirs,
        model: ctx.model,
        suffix: btn_box.upcast_ref(),
        expanded: ctx.expanded,
        scoped_dup_key: false,
        show_scope_pill: false,
    });
    set_button_a11y_label(
        &ignore_btn,
        &format!("Ignore update for {display_name}"),
        Some(row.upcast_ref()),
    );
    set_button_a11y_label(
        &btn,
        &format!("Update {display_name}"),
        Some(row.upcast_ref()),
    );
    row
}

fn populate_configured_sources_slot<C: PageCallbacks>(
    slot: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(slot);
    if model.is_sources_loading() && model.sources_items().is_empty() {
        slot.append(&inline_loading_group(
            "Loading Configured Sources…",
            "Querying active repositories and remotes.",
        ));
    } else if model.sources_items().is_empty()
        && let Some(err) = model.sources_error()
    {
        let c = cb.clone();
        slot.append(&inline_error_group(
            "Could Not Load Sources",
            err,
            move || {
                c.on_refresh_sources();
            },
        ));
    } else {
        slot.append(&build_configured_sources_group(model, snap, cb));
    }
}

/// Rebuilds the Sources view with priority ordering, persistent add repository form, and provider-routed rows.
pub fn populate_sources<C: PageCallbacks>(
    container: &gtk::Box,
    sw: &SourcesWidgets,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    if sw.priority_slot.parent().as_ref() != Some(container.upcast_ref::<gtk::Widget>()) {
        clear_children(container);
        container.append(&sw.priority_slot);
        container.append(&sw.add_group);
        container.append(&sw.configured_slot);
    }
    *sw.lock_ctx.borrow_mut() = (
        model.config().flatpak_scope_setting,
        model.config().tarball_scope_setting,
        snap.clone(),
    );
    sync_add_source_btn_lock(
        &sw.add_btn,
        sw.src_combo.selected(),
        model.config().flatpak_scope_setting,
        model.config().tarball_scope_setting,
        snap,
    );
    set_button_wrap(&sw.add_btn, model.layout() == LayoutMode::Compact);
    clear_children(&sw.priority_slot);
    sw.priority_slot.append(&build_priority_group(model, cb));
    populate_configured_sources_slot(&sw.configured_slot, model, snap, cb);
}

#[derive(Clone, Copy)]
enum MoveDirection {
    Up,
    Down,
}

impl MoveDirection {
    const fn meta(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Up => ("up", "go-up-symbolic", "up"),
            Self::Down => ("dn", "go-down-symbolic", "down"),
        }
    }
}

/// Builds an accessible priority reorder button for a source `row`.
fn priority_move_button(
    direction: MoveDirection,
    idx: usize,
    label: &str,
    row: &adw::ActionRow,
    sensitive: bool,
) -> gtk::Button {
    let (short_id, icon_name, dir_word) = direction.meta();
    let btn = gtk::Button::from_icon_name(icon_name);
    btn.add_css_class("rpmx-btn");
    btn.set_widget_name(&format!("prio-{short_id}:{idx}"));
    btn.set_valign(gtk::Align::Center);
    btn.set_tooltip_text(Some(&format!("Move {label} {dir_word}")));
    set_button_a11y_label(
        &btn,
        &format!("Move {label} {dir_word} in priority"),
        Some(row.upcast_ref()),
    );
    btn.set_sensitive(sensitive);
    btn
}

/// Builds a source priority row shell with its provider logo badge and reorder buttons.
pub(super) fn build_priority_row_shell(
    idx: usize,
    len: usize,
    src_id: &str,
    distro: Option<&DistroInfo>,
    compact: bool,
) -> (adw::ActionRow, gtk::Button, gtk::Button) {
    let label = source_badge_label(src_id);
    let row = plain_row(label, None);
    let logo = source_logo_image(src_id, distro, compact);
    logo.set_widget_name(&format!("prio-logo:{src_id}"));
    row.add_prefix(&icon_frame(&logo));
    let ctrl_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk::Align::Center)
        .build();
    let up_btn = priority_move_button(MoveDirection::Up, idx, label, &row, idx > 0);
    let dn_btn = priority_move_button(MoveDirection::Down, idx, label, &row, idx + 1 < len);
    ctrl_box.append(&up_btn);
    ctrl_box.append(&dn_btn);
    row.add_suffix(&ctrl_box);
    if len <= 1 {
        row.set_title_selectable(true);
    }
    (row, up_btn, dn_btn)
}

/// Builds the `Source Priority Order` preferences group with reorder controls.
fn build_priority_group<C: PageCallbacks>(model: &GuiModel, cb: &C) -> adw::PreferencesGroup {
    let prio_group = adw::PreferencesGroup::builder()
        .title("Source Priority Order")
        .description("Search and default install precedence across enabled sources.")
        .build();
    let prio_len = model.config().priority.len();
    let compact = model.layout() == LayoutMode::Compact;
    for (idx, src_id) in model.config().priority.iter().enumerate() {
        let (row, up_btn, dn_btn) =
            build_priority_row_shell(idx, prio_len, src_id, model.distro(), compact);
        {
            let c = cb.clone();
            up_btn.connect_clicked(move |_| c.on_move_priority(idx, -1));
        }
        {
            let c = cb.clone();
            dn_btn.connect_clicked(move |_| c.on_move_priority(idx, 1));
        }
        prio_group.add(&row);
    }
    prio_group
}

/// Updates `Add Repository or Remote` hints and entry titles when the provider selection changes.
fn apply_add_source_provider_copy(
    selected: u32,
    add_group: &adw::PreferencesGroup,
    name_entry: &adw::EntryRow,
    uri_entry: &adw::EntryRow,
) {
    let (desc, name_title, uri_title) = match selected {
        1 => (
            "Enable an openSUSE OBS project repository (e.g., home:user:project).",
            "OBS Project (project:subproject)",
            "Optional Repository URL",
        ),
        2 => (
            "Add a Flatpak remote by name (e.g., flathub) and .flatpakrepo / repository URL.",
            "Flatpak Remote Name",
            "Remote URL (.flatpakrepo)",
        ),
        3 => (
            "Add a native DNF or Zypper repository by alias (e.g., rpmfusion-free) or .repo URL.",
            "Repository Alias or Name",
            "Repository URL (.repo)",
        ),
        4 => (
            "Tap a Linux Homebrew repository (e.g., oven-sh/bun or homebrew/cask-fonts).",
            "Homebrew Tap (owner/repo)",
            "Optional Git HTTPS URL",
        ),
        _ => (
            "Enable a Fedora COPR repository using owner/project (e.g., atim/lazygit).",
            "COPR Repository (owner/project)",
            "Optional Custom Base URL",
        ),
    };
    add_group.set_description(Some(desc));
    name_entry.set_title(name_title);
    uri_entry.set_title(uri_title);
}

/// Maps an `Add Repository or Remote` dropdown index to its backend provider identifier.
const fn add_source_provider_id(selected: u32) -> &'static str {
    match selected {
        1 => "obs",
        2 => "flatpak",
        3 => "native",
        4 => "homebrew",
        _ => "copr",
    }
}

fn sync_add_source_btn_lock(
    btn: &gtk::Button,
    selected: u32,
    flatpak_scope: ScopeSetting,
    tarball_scope: ScopeSetting,
    snap: &SchedulerSnapshot,
) {
    let from = add_source_provider_id(selected);
    let locks = infer_locks_for_action(from, flatpak_scope, tarball_scope, from);
    apply_lock_state(btn, action_availability_for_locks(snap, &locks));
}

fn build_add_source_error_row() -> (gtk::Label, adw::PreferencesRow) {
    let err_lbl = gtk::Label::new(None);
    err_lbl.add_css_class("error");
    err_lbl.set_halign(gtk::Align::Start);
    err_lbl.set_margin_top(6);
    err_lbl.set_margin_bottom(6);
    err_lbl.set_margin_start(12);
    err_lbl.set_margin_end(12);
    err_lbl.set_wrap(true);
    let err_row = adw::PreferencesRow::builder()
        .activatable(false)
        .focusable(false)
        .visible(false)
        .child(&err_lbl)
        .build();
    (err_lbl, err_row)
}

fn build_add_source_inputs() -> (
    adw::PreferencesGroup,
    adw::ComboRow,
    adw::EntryRow,
    adw::EntryRow,
    gtk::Button,
) {
    let add_group = adw::PreferencesGroup::builder()
        .title("Add Repository or Remote")
        .build();
    let src_model = gtk::StringList::new(&[
        "Fedora COPR",
        "openSUSE OBS",
        "Flatpak",
        "Native",
        "Homebrew Tap",
    ]);
    let src_combo = adw::ComboRow::builder()
        .title("Source Provider")
        .model(&src_model)
        .build();
    let name_entry = adw::EntryRow::builder()
        .title("COPR Repository (owner/project)")
        .build();
    name_entry.set_widget_name("sources-name-entry");
    let uri_entry = adw::EntryRow::builder()
        .title("Optional Custom Base URL")
        .build();
    uri_entry.set_widget_name("sources-uri-entry");
    apply_add_source_provider_copy(0, &add_group, &name_entry, &uri_entry);
    let add_btn = styled_button("Add Source");
    add_btn.add_css_class("suggested-action");
    add_btn.set_valign(gtk::Align::Center);
    (add_group, src_combo, name_entry, uri_entry, add_btn)
}

/// Builds the persistent `Add Repository or Remote` preferences group for adding repositories and taps.
fn build_add_source_group<C: PageCallbacks>(
    cb: &C,
    lock_ctx: &SourcesLockContext,
) -> (adw::PreferencesGroup, adw::ComboRow, gtk::Button) {
    let (add_group, src_combo, name_entry, uri_entry, add_btn) = build_add_source_inputs();
    let (ag, ne, ue, btn_lock, ctx_ref) = (
        add_group.clone(),
        name_entry.clone(),
        uri_entry.clone(),
        add_btn.clone(),
        Rc::clone(lock_ctx),
    );
    src_combo.connect_selected_notify(move |c| {
        let sel = c.selected();
        apply_add_source_provider_copy(sel, &ag, &ne, &ue);
        let (fp_scope, tb_scope, ref snap) = *ctx_ref.borrow();
        sync_add_source_btn_lock(&btn_lock, sel, fp_scope, tb_scope, snap);
    });
    let (err_lbl, err_row) = build_add_source_error_row();
    link_entry_error_relation(&name_entry, &err_lbl);
    wire_add_source_form(
        cb,
        &AddSourceFormRefs {
            src_combo: &src_combo,
            name_entry: &name_entry,
            uri_entry: &uri_entry,
            add_btn: &add_btn,
            err_lbl: &err_lbl,
            err_row: &err_row,
        },
    );
    let submit_row = adw::ActionRow::builder()
        .title("Verify and Add Repository")
        .subtitle("COPR/OBS repos prompt two-step confirmation when enabled")
        .build();
    submit_row.set_focusable(false);
    bind_row_action_button(&submit_row, &add_btn, "Add Source");
    for w in [
        src_combo.upcast_ref::<gtk::Widget>(),
        name_entry.upcast_ref(),
        uri_entry.upcast_ref(),
        submit_row.upcast_ref(),
        err_row.upcast_ref(),
    ] {
        add_group.add(w);
    }
    (add_group, src_combo, add_btn)
}

struct AddSourceFormRefs<'a> {
    src_combo: &'a adw::ComboRow,
    name_entry: &'a adw::EntryRow,
    uri_entry: &'a adw::EntryRow,
    add_btn: &'a gtk::Button,
    err_lbl: &'a gtk::Label,
    err_row: &'a adw::PreferencesRow,
}

fn clear_source_error_on_change(
    entry: &adw::EntryRow,
    err_row: &adw::PreferencesRow,
    name_entry: &adw::EntryRow,
) {
    let er = err_row.clone();
    let ne = name_entry.clone();
    entry.connect_changed(move |_| {
        er.set_visible(false);
        ne.remove_css_class("error");
    });
}

#[derive(Clone)]
struct OwnedAddSourceRefs {
    src_combo: adw::ComboRow,
    name_entry: adw::EntryRow,
    uri_entry: adw::EntryRow,
    add_btn: gtk::Button,
    err_lbl: gtk::Label,
    err_row: adw::PreferencesRow,
}

fn submit_add_source_form<C: PageCallbacks>(cb: &C, form: &OwnedAddSourceRefs) {
    if !form.add_btn.is_sensitive() {
        return;
    }
    let from = add_source_provider_id(form.src_combo.selected()).to_owned();
    let name = form.name_entry.text().trim().to_owned();
    if name.is_empty() {
        form.err_lbl
            .set_text("Enter a repository name or URL before adding a source.");
        form.err_row.set_visible(true);
        form.name_entry.add_css_class("error");
        form.name_entry.grab_focus();
        return;
    }
    form.err_row.set_visible(false);
    form.name_entry.remove_css_class("error");
    let u_raw = form.uri_entry.text().trim().to_owned();
    cb.on_source_add(from, name, (!u_raw.is_empty()).then_some(u_raw));
}

/// Wires form validation, enter-key submission, and click handlers for adding a source.
fn wire_add_source_form<C: PageCallbacks>(cb: &C, refs: &AddSourceFormRefs<'_>) {
    clear_source_error_on_change(refs.name_entry, refs.err_row, refs.name_entry);
    clear_source_error_on_change(refs.uri_entry, refs.err_row, refs.name_entry);
    let submit = {
        let c = cb.clone();
        let form = OwnedAddSourceRefs {
            src_combo: refs.src_combo.clone(),
            name_entry: refs.name_entry.clone(),
            uri_entry: refs.uri_entry.clone(),
            add_btn: refs.add_btn.clone(),
            err_lbl: refs.err_lbl.clone(),
            err_row: refs.err_row.clone(),
        };
        move || submit_add_source_form(&c, &form)
    };
    let s1 = submit.clone();
    refs.add_btn.connect_clicked(move |_| s1());
    let s2 = submit.clone();
    refs.name_entry.connect_entry_activated(move |_| s2());
    refs.uri_entry.connect_entry_activated(move |_| submit());
}

fn build_configured_sources_group<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::PreferencesGroup {
    let list_group = adw::PreferencesGroup::builder()
        .title("Configured Repositories")
        .build();
    let refresh_btn = styled_button("Refresh");
    refresh_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(&refresh_btn, "Refresh configured sources", None);
    apply_loading_state(
        &refresh_btn,
        model.is_sources_loading(),
        "Refreshing configured sources…",
    );
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_refresh_sources());
    }
    list_group.set_header_suffix(Some(&refresh_btn));

    if model.sources_items().is_empty() {
        let empty_row = plain_row(
            "No Configured Repositories",
            Some("Refresh to inspect active repositories and remotes, or add one above."),
        );
        empty_row.set_subtitle_lines(2);
        list_group.add(&empty_row);
        return list_group;
    }

    let compact = model.layout() == LayoutMode::Compact;
    for src in model.sources_items() {
        list_group.add(&build_configured_source_row(src, compact, model, snap, cb));
    }
    list_group
}

/// Computes resource locks for toggling or removing a configured repository.
pub(crate) fn configured_source_locks_for_config(
    provider: &str,
    source_id: &str,
    config: &RpmxConfig,
) -> Vec<ResourceLock> {
    if provider.eq_ignore_ascii_case("flatpak") || provider.eq_ignore_ascii_case("homebrew") {
        infer_locks_for_action(
            provider,
            config.flatpak_scope_setting,
            config.tarball_scope_setting,
            source_id,
        )
    } else {
        vec![ResourceLock::NativeSystem]
    }
}

/// Computes resource locks for toggling or removing a configured repository against `model`.
pub(crate) fn configured_source_locks(
    provider: &str,
    source_id: &str,
    model: &GuiModel,
) -> Vec<ResourceLock> {
    configured_source_locks_for_config(provider, source_id, model.config())
}

struct SourceBtnStyle<'a> {
    title: &'a str,
    a11y_label: &'a str,
    suggested: bool,
}

/// Builds an accessible repository toggle or removal button with lock state applied.
fn configured_source_btn(
    style: &SourceBtnStyle<'_>,
    avail: ActionAvailability,
    row: &adw::ActionRow,
    on_click: impl Fn() + 'static,
) -> gtk::Button {
    let btn = styled_button(style.title);
    if style.suggested {
        btn.add_css_class("suggested-action");
    }
    set_button_a11y_label(&btn, style.a11y_label, Some(row.upcast_ref()));
    apply_lock_state(&btn, avail);
    btn.connect_clicked(move |_| on_click());
    btn
}

struct ConfiguredSourceRowCtx<'a> {
    src: &'a rpmx_core::adapter::RepoSource,
    provider: &'a str,
    compact: bool,
    avail: ActionAvailability,
    row: &'a adw::ActionRow,
}

fn build_source_state_button<C: PageCallbacks>(
    ctx: &ConfiguredSourceRowCtx<'_>,
    cb: &C,
) -> gtk::Button {
    let (c, id, prov) = (cb.clone(), ctx.src.id.clone(), ctx.provider.to_owned());
    let (title, verb, suggested) = if ctx.src.enabled {
        ("Disable", "Disable", false)
    } else {
        ("Enable", "Enable", true)
    };
    let a11y = format!("{verb} source {}", ctx.src.name);
    let enabled = ctx.src.enabled;
    configured_source_btn(
        &SourceBtnStyle {
            title,
            a11y_label: &a11y,
            suggested,
        },
        ctx.avail,
        ctx.row,
        move || {
            if enabled {
                c.on_source_toggle(prov.clone(), id.clone(), false);
            } else {
                c.on_source_enable(prov.clone(), id.clone());
            }
        },
    )
}

/// Builds the suffix action button box for a toggleable configured repository `row`.
fn build_configured_source_actions<C: PageCallbacks>(
    ctx: &ConfiguredSourceRowCtx<'_>,
    cb: &C,
) -> gtk::Box {
    let orientation = if ctx.compact {
        gtk::Orientation::Vertical
    } else {
        gtk::Orientation::Horizontal
    };
    let act_box = gtk::Box::builder()
        .orientation(orientation)
        .spacing(if ctx.compact { 4 } else { 6 })
        .valign(gtk::Align::Center)
        .build();
    let state_btn = build_source_state_button(ctx, cb);
    let (c, id, prov) = (cb.clone(), ctx.src.id.clone(), ctx.provider.to_owned());
    let rm_a11y = format!("Remove source {}", ctx.src.name);
    let rm_btn = configured_source_btn(
        &SourceBtnStyle {
            title: "Remove",
            a11y_label: &rm_a11y,
            suggested: false,
        },
        ctx.avail,
        ctx.row,
        move || c.on_source_toggle(prov.clone(), id.clone(), true),
    );
    act_box.append(&state_btn);
    act_box.append(&rm_btn);
    act_box
}

/// Formats the accessible row description announcing a configured repository's provider.
#[must_use]
pub fn configured_source_a11y_description(provider: &str) -> String {
    format!("Provider: {}", source_badge_label(provider))
}

fn configured_source_subtitle(src: &rpmx_core::adapter::RepoSource, compact: bool) -> String {
    let raw_sub = src.uri.as_deref().unwrap_or(&src.id);
    if compact {
        let state = if src.enabled { "Enabled" } else { "Disabled" };
        format!("{raw_sub} • {state}")
    } else {
        raw_sub.to_owned()
    }
}

/// Builds a `Configured Repositories` row with its provider logo, status pill, and action buttons.
fn build_configured_source_row<C: PageCallbacks>(
    src: &rpmx_core::adapter::RepoSource,
    compact: bool,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::ActionRow {
    let provider = source_provider_id(src);
    let row = plain_row(&src.name, Some(&configured_source_subtitle(src, compact)));
    row.upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Description(
            &configured_source_a11y_description(provider),
        )]);
    row.set_subtitle_lines(2);
    let logo = source_logo_image(provider, model.distro(), compact);
    logo.set_tooltip_text(Some(source_badge_label(provider)));
    row.add_prefix(&icon_frame(&logo));
    if !compact {
        let (label, cls) = if src.enabled {
            ("Enabled", "rpmx-status-ok")
        } else {
            ("Disabled", "rpmx-status-muted")
        };
        row.add_suffix(&pill_tag(label, cls));
    }
    if source_supports_toggle(src) {
        let locks = configured_source_locks(provider, &src.id, model);
        let avail = action_availability_for_locks(snap, &locks);
        row.add_suffix(&build_configured_source_actions(
            &ConfiguredSourceRowCtx {
                src,
                provider,
                compact,
                avail,
                row: &row,
            },
            cb,
        ));
    } else {
        row.set_title_selectable(true);
    }
    row
}

/// Rebuilds the Activity & History view with redacted streaming logs and export trigger.
pub fn populate_activity<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    let compact = model.layout() == LayoutMode::Compact;
    let export_btn = styled_button_compact("Diagnostics & Feedback", compact);
    export_btn.set_tooltip_text(Some("Export redacted diagnostics or open a GitHub issue"));
    {
        let c = cb.clone();
        export_btn.connect_clicked(move |_| c.on_export_diagnostics());
    }
    let refresh_btn = styled_button_compact("Refresh History", compact);
    set_button_a11y_label(&refresh_btn, "Refresh transaction history", None);
    apply_loading_state(
        &refresh_btn,
        model.is_history_loading(),
        "Refreshing transaction history…",
    );
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_refresh_history());
    }

    if compact {
        let bar = adw::WrapBox::builder()
            .child_spacing(8)
            .line_spacing(8)
            .build();
        bar.append(&export_btn);
        bar.append(&refresh_btn);
        container.append(&bar);
    }

    let logs_group = adw::PreferencesGroup::builder()
        .title("Recent Activity Stream")
        .build();
    if !compact {
        let bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        bar.append(&export_btn);
        bar.append(&refresh_btn);
        logs_group.set_header_suffix(Some(&bar));
    }
    let tv = gtk::TextView::builder()
        .editable(false)
        .accepts_tab(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .css_classes(["rpmx-terminal-text"])
        .build();
    tv.set_widget_name("rpmx-activity-log-tv");
    tv.update_property(&[gtk::accessible::Property::Label("Recent activity log")]);
    tv.buffer().set_text(&format_activity_log_text(model));
    let sw = gtk::ScrolledWindow::builder()
        .min_content_height(200)
        .child(&tv)
        .build();
    let term_card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["rpmx-terminal-card", "card"])
        .build();
    term_card.append(&sw);
    logs_group.add(&term_card);
    container.append(&logs_group);

    if model.is_history_loading() && model.history_items().is_empty() {
        container.append(&inline_loading_group(
            "Loading Activity History…",
            "Merging system and user transaction records.",
        ));
        return;
    }

    if model.history_items().is_empty()
        && let Some(err) = model.history_error()
    {
        let c = cb.clone();
        container.append(&inline_error_group(
            "Could Not Load Activity History",
            err,
            move || c.on_refresh_history(),
        ));
        return;
    }

    container.append(&build_activity_history_group(model, snap, cb));
}

fn build_activity_history_group<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::PreferencesGroup {
    let total_history = model.history_items().len();
    let hist_group = adw::PreferencesGroup::builder()
        .title("Transaction History")
        .build();
    if total_history > 40 {
        hist_group.set_description(Some(&format!(
            "Showing most recent 40 of {total_history} recorded transactions."
        )));
    }
    let compact = model.layout() == LayoutMode::Compact;
    if model.history_items().is_empty() {
        let empty_row = plain_row(
            "No History Recorded Yet",
            Some("Installed transactions will appear here."),
        );
        empty_row.set_subtitle_lines(2);
        let load_btn = styled_button_compact("Load History", compact);
        load_btn.set_valign(gtk::Align::Center);
        apply_loading_state(
            &load_btn,
            model.is_history_loading(),
            "Loading transaction history…",
        );
        {
            let c = cb.clone();
            load_btn.connect_clicked(move |_| c.on_refresh_history());
        }
        bind_row_action_button(&empty_row, &load_btn, "Load transaction history");
        hist_group.add(&empty_row);
    } else {
        for h in model.history_items().iter().take(40) {
            hist_group.add(&build_history_row(h, compact, model, snap, cb));
        }
        if total_history > 40 {
            let omitted = total_history - 40;
            hist_group.add(&plain_row(
                "Older Transactions Omitted",
                Some(&format!("{omitted} older transactions are not shown here.")),
            ));
        }
    }
    hist_group
}

fn build_history_row<C: PageCallbacks>(
    h: &rpmx_core::adapter::HistoryRecord,
    compact: bool,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::ActionRow {
    let mut sub = format!(
        "{}{}",
        h.timestamp.as_deref().unwrap_or("Recent"),
        h.summary
            .as_deref()
            .map_or_else(String::new, |s| format!(" • {s}"))
    );
    if compact {
        if let Some(ref src) = h.source {
            let _ = write!(sub, " • {}", source_badge_label(src));
        }
        if h.rollback_id.is_some() {
            sub.push_str(" • Rollback ready");
        }
    }
    let row = plain_row(&h.command, Some(&sub));
    row.set_subtitle_lines(2);
    let hist_icon = gtk::Image::builder()
        .icon_name(if h.rollback_id.is_some() {
            "view-refresh-symbolic"
        } else {
            "document-open-recent-symbolic"
        })
        .pixel_size(18)
        .build();
    row.add_prefix(&icon_frame(&hist_icon));
    if !compact && let Some(ref src) = h.source {
        row.add_suffix(&source_pill(src));
    }
    if let Some(rb_id) = h.rollback_id.as_deref() {
        if !compact {
            row.add_suffix(&pill_tag("Rollback ready", "rpmx-status-ok"));
        }
        let btn = styled_button_compact("Roll Back", compact);
        btn.set_valign(gtk::Align::Center);
        let source = h.source.as_deref().unwrap_or("native").to_owned();
        let provider_from = match source.as_str() {
            "dnf" | "dnf5" | "zypper" | "rpm-ostree" | "transactional-update" => "native",
            other => other,
        };
        let rb_locks = infer_locks_for_action(
            provider_from,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            rb_id,
        );
        let availability = action_availability_for_locks(snap, &rb_locks);
        apply_lock_state(&btn, availability);
        if availability == ActionAvailability::Available {
            btn.set_tooltip_text(Some("Roll back this transaction"));
        }
        let c = cb.clone();
        let id_owned = rb_id.to_owned();
        btn.connect_clicked(move |_| c.on_rollback(source.clone(), id_owned.clone()));
        bind_row_action_button(&row, &btn, &format!("Roll back {}", h.command));
    } else {
        row.set_title_selectable(true);
    }
    row
}

/// Formats Activity log lines or returns a helpful empty-state placeholder.
#[must_use]
pub fn format_activity_log_text(model: &GuiModel) -> String {
    if model.activity_logs().is_empty() {
        "No activity events recorded in this session yet.\nPackage searches, installs, updates, and errors will appear here.".to_owned()
    } else {
        model
            .activity_logs()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn inline_error_group(
    title: &str,
    err: &str,
    on_retry: impl Fn() + 'static,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(title)
        .description(err)
        .build();
    let retry_btn = styled_button("Try Again");
    retry_btn.add_css_class("suggested-action");
    retry_btn.set_valign(gtk::Align::Center);
    retry_btn.connect_clicked(move |_| on_retry());
    let row = adw::ActionRow::builder()
        .title("Retry Request")
        .subtitle(err)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    bind_row_action_button(&row, &retry_btn, "Try Again");
    group.add(&row);
    group
}

fn inline_loading_group(title: &str, description: &str) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(title)
        .description(description)
        .build();
    let spinner = adw::Spinner::new();
    spinner.set_width_request(24);
    spinner.set_height_request(24);
    spinner.set_valign(gtk::Align::Center);
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(description)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    row.add_suffix(&spinner);
    group.add(&row);
    group
}

fn error_status_page(title: &str, err: &str, on_retry: impl Fn() + 'static) -> adw::StatusPage {
    let retry_btn = styled_button("Try Again");
    retry_btn.add_css_class("suggested-action");
    retry_btn.set_halign(gtk::Align::Center);
    retry_btn.connect_clicked(move |_| on_retry());
    adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title(title)
        .description(err)
        .child(&retry_btn)
        .build()
}

fn loading_status_page(title: &str, description: &str) -> adw::StatusPage {
    let spinner = adw::Spinner::new();
    spinner.set_width_request(32);
    spinner.set_height_request(32);
    spinner.set_halign(gtk::Align::Center);
    adw::StatusPage::builder()
        .title(title)
        .description(description)
        .child(&spinner)
        .build()
}

fn collect_expanded_rows(root: &gtk::Widget, out: &mut HashSet<String>) {
    if let Ok(exp) = root.clone().downcast::<adw::ExpanderRow>()
        && exp.is_expanded()
    {
        let name = exp.widget_name().to_string();
        if !name.is_empty() {
            out.insert(name);
        }
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        collect_expanded_rows(&c, out);
        child = c.next_sibling();
    }
}

struct PackageRowSpec<'a> {
    pkg: &'a rpmx_core::adapter::PackageSummary,
    comp: Option<&'a AppStreamComponent>,
    icon_dirs: &'a [PathBuf],
    model: &'a GuiModel,
    suffix: &'a gtk::Widget,
    expanded: &'a HashSet<String>,
    scoped_dup_key: bool,
    show_scope_pill: bool,
}

fn add_selectable_detail_row(
    expander: &adw::ExpanderRow,
    title: &str,
    subtitle: &str,
) -> adw::ActionRow {
    let detail = plain_row(title, Some(subtitle));
    detail.set_title_selectable(true);
    detail.set_subtitle_selectable(true);
    expander.add_row(&detail);
    detail
}

fn append_package_detail_rows(
    row: &adw::ExpanderRow,
    pkg: &rpmx_core::adapter::PackageSummary,
    comp: Option<&AppStreamComponent>,
    display_name: &str,
    desc_text: &str,
) {
    let id_subtitle = pkg.scope.as_deref().map_or_else(
        || format!("{} ({})", pkg.name, pkg.source),
        |sc| format!("{} ({} • {sc})", pkg.name, pkg.source),
    );
    add_selectable_detail_row(row, "Identifier & Source", &id_subtitle);
    let verif_row =
        add_selectable_detail_row(row, "Verification", verification_detail_text(pkg.verified));
    if verification_badge_label(pkg.verified).is_some() {
        verif_row.add_suffix(&verified_badge());
    }
    add_selectable_detail_row(row, "Description", desc_text);
    let Some(c) = comp else {
        return;
    };
    if let Some(ref lic) = c.license {
        add_selectable_detail_row(row, "License", lic);
    }
    if !c.categories.is_empty() {
        add_selectable_detail_row(row, "Categories", &c.categories.join(", "));
    }
    if let Some(ref url) = c.homepage {
        let link_row = plain_row("Homepage", Some(url));
        link_row.set_subtitle_selectable(true);
        if url.starts_with("https://") {
            let link_btn = gtk::LinkButton::with_label(url, "Website");
            link_btn.set_valign(gtk::Align::Center);
            bind_row_action_button(
                &link_row,
                &link_btn,
                &format!("Open {display_name} website"),
            );
        } else {
            link_row.set_title_selectable(true);
        }
        row.add_row(&link_row);
    }
}

fn package_row_widget_key(
    pkg: &rpmx_core::adapter::PackageSummary,
    scoped_dup_key: bool,
) -> String {
    if scoped_dup_key {
        let sc = pkg.scope.as_deref().unwrap_or("dup");
        format!("pkg-row::{}::{}::{sc}", pkg.source, pkg.name)
    } else {
        format!("pkg-row::{}::{}", pkg.source, pkg.name)
    }
}

fn append_package_row_pills(
    row: &adw::ExpanderRow,
    pkg: &rpmx_core::adapter::PackageSummary,
    show_scope_pill: bool,
    compact: bool,
) {
    if compact {
        return;
    }
    if show_scope_pill
        && matches!(pkg.source.as_str(), "flatpak" | "tarball")
        && let Some(ref sc) = pkg.scope
    {
        row.add_suffix(&scope_pill(sc));
    }
    row.add_suffix(&source_pill(&pkg.source));
}

fn build_package_expander_row(spec: &PackageRowSpec<'_>) -> adw::ExpanderRow {
    let pkg = spec.pkg;
    let display_name = spec.comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let desc_text = pkg
        .summary
        .as_deref()
        .or_else(|| spec.comp.and_then(|c| c.summary.as_deref()))
        .unwrap_or("No summary available");
    let compact = spec.model.layout() == LayoutMode::Compact;
    let ver = pkg.version.as_deref().unwrap_or("latest");
    let subtitle = if compact {
        format!("{ver} • {} • {desc_text}", source_badge_label(&pkg.source))
    } else {
        format!("{ver} • {desc_text}")
    };
    let row = adw::ExpanderRow::builder()
        .use_markup(false)
        .title_lines(2)
        .subtitle_lines(2)
        .build();
    let key = package_row_widget_key(pkg, spec.scoped_dup_key);
    row.set_widget_name(&key);
    if spec.expanded.contains(&key) {
        row.set_expanded(true);
    }
    row.set_title(display_name);
    row.set_subtitle(&subtitle);
    let icon = package_icon_widget(&pkg.name, &pkg.source, spec.icon_dirs, spec.model, compact);
    row.add_prefix(&icon_frame(&icon));
    row.add_suffix(spec.suffix);
    append_package_row_pills(&row, pkg, spec.show_scope_pill, compact);
    if verification_badge_label(pkg.verified).is_some() {
        attach_expander_title_badge(&row, &verified_badge());
    }
    append_package_detail_rows(&row, pkg, spec.comp, display_name, desc_text);
    row
}

/// Bundled fallback vector logos for supported host distribution families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundledDistroSvg {
    Fedora,
    OpenSuse,
}

/// Prioritized resolution result for the Dashboard hero host OS logo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistroLogoResolution {
    ThemeIcon(String),
    BundledSvg(BundledDistroSvg),
    GenericFallback(&'static str),
}

fn is_fedora_distro(info: &DistroInfo) -> bool {
    if info.id.eq_ignore_ascii_case("generic-linux") {
        return false;
    }
    matches!(info.family, DistroFamily::Fedora)
}

fn is_opensuse_distro(info: &DistroInfo) -> bool {
    if info.id.eq_ignore_ascii_case("generic-linux") {
        return false;
    }
    matches!(info.family, DistroFamily::OpenSuse)
}

fn push_unique_trimmed_candidate(candidates: &mut Vec<String>, cand: &str) {
    let trimmed = cand.trim();
    if !trimmed.is_empty() && !candidates.iter().any(|c| c == trimmed) {
        candidates.push(trimmed.to_owned());
    }
}

fn distro_family_logo_extras(info: &DistroInfo) -> &'static [&'static str] {
    if is_fedora_distro(info) {
        &[
            "fedora-logo-icon",
            "distributor-logo-fedora",
            "org.fedoraproject.Fedora",
        ]
    } else if is_opensuse_distro(info) {
        &["distributor-logo-opensuse", "opensuse-logo", "opensuse"]
    } else {
        &[]
    }
}

fn collect_distro_logo_candidates(info: &DistroInfo) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(ref logo) = info.logo {
        push_unique_trimmed_candidate(&mut candidates, logo);
    }
    if !info.id.is_empty() && !info.id.eq_ignore_ascii_case("generic-linux") {
        push_unique_trimmed_candidate(&mut candidates, &format!("distributor-logo-{}", info.id));
    }
    for name in distro_family_logo_extras(info) {
        push_unique_trimmed_candidate(&mut candidates, name);
    }
    candidates
}

fn resolve_generic_distro_fallback(
    theme_has_full_color: impl Fn(&str) -> bool,
    theme_has_any: impl Fn(&str) -> bool,
) -> DistroLogoResolution {
    if theme_has_full_color("distributor-logo") {
        return DistroLogoResolution::ThemeIcon("distributor-logo".to_owned());
    }
    if theme_has_any("computer-symbolic") {
        return DistroLogoResolution::GenericFallback("computer-symbolic");
    }
    if theme_has_any("application-x-appliance-symbolic") {
        return DistroLogoResolution::GenericFallback("application-x-appliance-symbolic");
    }
    DistroLogoResolution::GenericFallback("computer-symbolic")
}

/// Resolves the Dashboard OS logo in priority order: host theme full-color icon -> bundled SVG -> generic icon.
pub fn resolve_distro_logo_with(
    distro: Option<&DistroInfo>,
    theme_has_full_color: impl Fn(&str) -> bool,
    theme_has_any: impl Fn(&str) -> bool,
) -> DistroLogoResolution {
    if let Some(info) = distro {
        for candidate in collect_distro_logo_candidates(info) {
            if theme_has_full_color(&candidate) {
                return DistroLogoResolution::ThemeIcon(candidate);
            }
        }
        if is_fedora_distro(info) {
            return DistroLogoResolution::BundledSvg(BundledDistroSvg::Fedora);
        }
        if is_opensuse_distro(info) {
            return DistroLogoResolution::BundledSvg(BundledDistroSvg::OpenSuse);
        }
    }
    resolve_generic_distro_fallback(theme_has_full_color, theme_has_any)
}

/// Checks whether `theme` resolves `name` to a genuine non-symbolic icon at `pixel_size`.
#[must_use]
pub fn theme_has_full_color_icon(theme: &gtk::IconTheme, name: &str, pixel_size: i32) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.ends_with("-symbolic") || !theme.has_icon(trimmed) {
        return false;
    }
    let paintable = theme.lookup_icon(
        trimmed,
        &[],
        pixel_size,
        1,
        gtk::TextDirection::None,
        gtk::IconLookupFlags::FORCE_REGULAR,
    );
    if paintable.is_symbolic() {
        return false;
    }
    if let Some(path) = paintable.file().and_then(|f| f.path()) {
        let lossy = path.to_string_lossy();
        if lossy.contains("/symbolic/")
            || lossy.ends_with("-symbolic.svg")
            || lossy.ends_with(".symbolic.png")
        {
            return false;
        }
    }
    true
}

fn decode_bundled_distro_texture(svg: BundledDistroSvg) -> Option<gtk::gdk::Texture> {
    const DISTRO_FEDORA_SVG: &[u8] =
        include_bytes!("../../../../../assets/icons/distro/distro-fedora.svg");
    const DISTRO_OPENSUSE_SVG: &[u8] =
        include_bytes!("../../../../../assets/icons/distro/distro-opensuse.svg");

    let bytes = match svg {
        BundledDistroSvg::Fedora => DISTRO_FEDORA_SVG,
        BundledDistroSvg::OpenSuse => DISTRO_OPENSUSE_SVG,
    };
    if let Ok(tex) = gtk::gdk::Texture::from_bytes(&gtk::glib::Bytes::from_static(bytes)) {
        return Some(tex);
    }
    let loader = gtk::gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(64, 64);
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(gtk::gdk::Texture::for_pixbuf(&pixbuf))
}

/// Builds a `32px` decorative Dashboard hero OS logo `gtk::Image` using `theme` and bundled SVGs.
#[must_use]
pub fn distro_logo_image_with_theme(
    distro: Option<&DistroInfo>,
    theme: Option<&gtk::IconTheme>,
) -> gtk::Image {
    let resolved = resolve_distro_logo_with(
        distro,
        |name| theme.is_some_and(|t| theme_has_full_color_icon(t, name, 32)),
        |name| theme.is_some_and(|t| t.has_icon(name)),
    );
    let img = match resolved {
        DistroLogoResolution::ThemeIcon(name) => gtk::Image::from_icon_name(&name),
        DistroLogoResolution::BundledSvg(svg) => decode_bundled_distro_texture(svg).map_or_else(
            || gtk::Image::from_icon_name("computer-symbolic"),
            |tex| gtk::Image::from_paintable(Some(&tex)),
        ),
        DistroLogoResolution::GenericFallback(name) => gtk::Image::from_icon_name(name),
    };
    img.set_pixel_size(32);
    img.set_accessible_role(gtk::AccessibleRole::Presentation);
    img
}

pub(super) fn resolve_full_color_theme_icon(
    theme: Option<&gtk::IconTheme>,
    name: &str,
    pixel_size: i32,
) -> Option<String> {
    let theme = theme?;
    let trimmed = name.trim();
    let candidate = trimmed.strip_suffix("-symbolic").unwrap_or(trimmed);
    if theme_has_full_color_icon(theme, candidate, pixel_size) {
        return Some(candidate.to_owned());
    }
    if !theme.has_icon(candidate)
        && let Some((stem, ext)) = candidate.rsplit_once('.')
        && matches!(ext.to_ascii_lowercase().as_str(), "png" | "svg" | "xpm")
        && !stem.is_empty()
    {
        let stem_cand = stem.strip_suffix("-symbolic").unwrap_or(stem);
        if theme_has_full_color_icon(theme, stem_cand, pixel_size) {
            return Some(stem_cand.to_owned());
        }
    }
    None
}

pub(super) fn can_load_icon_file(path: &Path) -> bool {
    gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(path)).is_ok()
}

fn package_icon_widget(
    pkg_name: &str,
    source: &str,
    icon_dirs: &[PathBuf],
    model: &GuiModel,
    compact: bool,
) -> gtk::Image {
    let pixel_size = if compact { 24 } else { 32 };
    let display_theme = gtk::gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
    let resolved = resolve_package_icon_with(
        IconResolveQuery {
            catalog: model.catalog(),
            pkg_name,
            icon_dirs,
            config: model.config(),
            force_offline: model.is_effective_offline(),
        },
        can_load_icon_file,
        |name| resolve_full_color_theme_icon(display_theme.as_ref(), name, pixel_size),
    );
    let img = match resolved {
        IconResolution::CachedFile(path) => {
            if let Ok(tex) = gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(&path)) {
                if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
                {
                    gtk::Image::from_file(&path)
                } else {
                    gtk::Image::from_paintable(Some(&tex))
                }
            } else {
                gtk::Image::from_icon_name(resolve_source_row_icon(source_icon_name(source)))
            }
        }
        IconResolution::ThemeIcon(name) => gtk::Image::from_icon_name(&name),
        IconResolution::FallbackIcon(_) | IconResolution::RemoteDownload(_) => {
            gtk::Image::from_icon_name(resolve_source_row_icon(source_icon_name(source)))
        }
    };
    img.set_pixel_size(pixel_size);
    img.set_valign(gtk::Align::Center);
    img
}

fn append_pagination<F>(container: &gtk::Box, current_page: usize, total_pages: usize, on_page: F)
where
    F: Fn(usize) + Clone + 'static,
{
    if total_pages <= 1 {
        return;
    }
    let nav = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(6)
        .align(0.5)
        .justify(adw::JustifyMode::None)
        .build();
    let prev_btn = styled_button("Previous");
    prev_btn.set_widget_name("page-prev");
    prev_btn.set_sensitive(current_page > 0);
    {
        let cb = on_page.clone();
        prev_btn.connect_clicked(move |_| cb(current_page.saturating_sub(1)));
    }
    let lbl = gtk::Label::builder()
        .label(format!("Page {} of {}", current_page + 1, total_pages))
        .css_classes(["dim-label"])
        .build();
    let next_btn = styled_button("Next");
    next_btn.set_widget_name("page-next");
    next_btn.set_sensitive(current_page + 1 < total_pages);
    next_btn.connect_clicked(move |_| on_page(current_page + 1));
    set_button_a11y_label(&prev_btn, "Previous page", Some(lbl.upcast_ref()));
    set_button_a11y_label(&next_btn, "Next page", Some(lbl.upcast_ref()));
    nav.append(&prev_btn);
    nav.append(&lbl);
    nav.append(&next_btn);
    container.append(&nav);
}

fn set_button_wrap(btn: &gtk::Button, wrap: bool) {
    if let Some(lbl) = btn.child().and_downcast::<gtk::Label>() {
        lbl.set_wrap(wrap);
        if wrap {
            lbl.set_wrap_mode(gtk::pango::WrapMode::Word);
            lbl.set_justify(gtk::Justification::Center);
        }
    }
}

fn styled_button(label: &str) -> gtk::Button {
    let btn = gtk::Button::with_label(label);
    set_button_wrap(&btn, false);
    btn.add_css_class("rpmx-btn");
    btn
}

fn styled_button_compact(label: &str, compact: bool) -> gtk::Button {
    let btn = styled_button(label);
    if compact {
        set_button_wrap(&btn, true);
    }
    btn
}

fn resolve_source_row_icon(primary: &str) -> &str {
    let Some(display) = gtk::gdk::Display::default() else {
        return primary;
    };
    let theme = gtk::IconTheme::for_display(&display);
    if theme.has_icon(primary) {
        return primary;
    }
    [
        "package-x-generic-symbolic",
        "system-software-install-symbolic",
    ]
    .into_iter()
    .find(|name| theme.has_icon(name))
    .unwrap_or("package-x-generic-symbolic")
}

pub(super) fn pill_tag(text: &str, css_class: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .css_classes(["rpmx-pill-tag", css_class])
        .valign(gtk::Align::Center)
        .use_markup(false)
        .build()
}

pub(super) fn source_pill(source: &str) -> gtk::Label {
    pill_tag(source_badge_label(source), source_css_class(source))
}

fn scope_pill(scope: &str) -> gtk::Label {
    let clean = scope.trim().to_ascii_lowercase();
    let label = if clean == "system" { "System" } else { "User" };
    let pill = pill_tag(label, "rpmx-scope-pill");
    pill.set_widget_name(&format!("scope-pill:{clean}"));
    pill
}

fn find_expander_header_title_box_and_label(
    widget: &gtk::Widget,
) -> Option<(gtk::Box, gtk::Label)> {
    if let Ok(title_box) = widget.clone().downcast::<gtk::Box>()
        && title_box.has_css_class("title")
    {
        let mut ch = title_box.first_child();
        while let Some(c) = ch {
            if let Ok(lbl) = c.clone().downcast::<gtk::Label>()
                && lbl.has_css_class("title")
            {
                return Some((title_box, lbl));
            }
            ch = c.next_sibling();
        }
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if !c.is::<gtk::Revealer>()
            && let Some(found) = find_expander_header_title_box_and_label(&c)
        {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn attach_expander_title_badge(row: &adw::ExpanderRow, badge: &impl IsA<gtk::Widget>) {
    if let Some((title_box, title_lbl)) = find_expander_header_title_box_and_label(row.upcast_ref())
    {
        title_lbl.set_hexpand(false);
        title_lbl.set_halign(gtk::Align::Start);
        title_box.remove(&title_lbl);
        let hbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Center)
            .build();
        hbox.append(&title_lbl);
        hbox.append(badge);
        title_box.prepend(&hbox);
    }
}

pub(super) fn verified_badge() -> gtk::Image {
    let detail = verification_detail_text(Some(true));
    let badge = gtk::Image::builder()
        .icon_name("object-select-symbolic")
        .pixel_size(10)
        .valign(gtk::Align::Center)
        .css_classes(["rpmx-verified-badge"])
        .tooltip_text(detail)
        .build();
    badge.set_accessible_role(gtk::AccessibleRole::Img);
    badge.update_property(&[
        gtk::accessible::Property::Label(
            verification_badge_label(Some(true)).unwrap_or("Verified"),
        ),
        gtk::accessible::Property::Description(detail),
    ]);
    badge
}

/// Wraps a decorative `gtk::Image` inside an `.rpmx-icon-frame` badge container.
pub(super) fn icon_frame(img: &gtk::Image) -> gtk::Box {
    img.set_accessible_role(gtk::AccessibleRole::Presentation);
    let frame = gtk::Box::builder()
        .css_classes(["rpmx-icon-frame"])
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    frame.append(img);
    frame
}

fn browse_category_icon(category: &str) -> &'static str {
    match category.trim().to_ascii_lowercase().as_str() {
        "development" => "utilities-terminal-symbolic",
        "utility" | "utilities" => "applications-utilities-symbolic",
        "internet" | "network" => "network-workgroup-symbolic",
        "graphics" => "applications-graphics-symbolic",
        "audiovideo" | "audio" | "video" | "multimedia" => "applications-multimedia-symbolic",
        "game" | "games" => "applications-games-symbolic",
        "system" => "applications-system-symbolic",
        _ => "application-x-executable-symbolic",
    }
}

fn plain_row(title: &str, subtitle: Option<&str>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .use_markup(false)
        .title_lines(2)
        .build();
    row.set_focusable(false);
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    row
}

pub(super) fn set_button_a11y_label(
    btn: &impl IsA<gtk::Widget>,
    label: &str,
    described_by: Option<&gtk::Widget>,
) {
    let widget = btn.as_ref();
    widget.reset_relation(gtk::AccessibleRelation::LabelledBy);
    widget.update_property(&[gtk::accessible::Property::Label(label)]);
    if widget.tooltip_text().is_none() {
        widget.set_tooltip_text(Some(label));
    }
    if let Some(desc) = described_by {
        widget.update_relation(&[gtk::accessible::Relation::DescribedBy(&[desc.upcast_ref()])]);
    }
}

pub(super) fn bind_row_action_button(
    row: &adw::ActionRow,
    btn: &impl IsA<gtk::Widget>,
    a11y_label: &str,
) {
    let widget = btn.as_ref();
    row.add_suffix(widget);
    row.set_activatable_widget(Some(widget));
    set_button_a11y_label(widget, a11y_label, Some(row.upcast_ref()));
}

pub(super) fn link_entry_error_relation(entry: &adw::EntryRow, err_lbl: &gtk::Label) {
    let relations = [
        gtk::accessible::Relation::DescribedBy(&[err_lbl.upcast_ref()]),
        gtk::accessible::Relation::ErrorMessage(&[err_lbl.upcast_ref()]),
    ];
    entry
        .upcast_ref::<gtk::Widget>()
        .update_relation(&relations);
    if let Some(delegate) = entry.delegate()
        && let Ok(text) = delegate.downcast::<gtk::Text>()
    {
        text.update_relation(&relations);
    }
}

fn apply_loading_state(btn: &gtk::Button, loading: bool, busy_reason: &str) {
    btn.set_sensitive(!loading);
    if loading {
        btn.set_tooltip_text(Some(busy_reason));
        btn.update_property(&[gtk::accessible::Property::Description(busy_reason)]);
    } else {
        btn.set_tooltip_text(None);
        btn.reset_property(gtk::AccessibleProperty::Description);
    }
}

fn apply_lock_state(btn: &gtk::Button, availability: ActionAvailability) {
    match availability {
        ActionAvailability::Available => {
            btn.set_sensitive(true);
            btn.set_tooltip_text(None);
            btn.reset_property(gtk::AccessibleProperty::Description);
        }
        ActionAvailability::Busy(reason) => {
            btn.set_sensitive(false);
            btn.set_tooltip_text(Some(reason));
            btn.update_property(&[gtk::accessible::Property::Description(reason)]);
        }
    }
}

fn clear_children(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

    use super::{BundledDistroSvg, DistroLogoResolution, resolve_distro_logo_with};

    fn sample_info(id: &str, family: DistroFamily, logo: Option<&str>) -> DistroInfo {
        DistroInfo {
            id: id.to_owned(),
            family,
            variant: None,
            version_id: None,
            pretty_name: "Sample Linux".to_owned(),
            logo: logo.map(str::to_owned),
            is_immutable: false,
            package_manager: PackageManager::Dnf5,
            upgrade_mode: UpgradeMode::Upgrade,
            supports_rollback: true,
        }
    }

    #[test]
    fn distro_logo_resolution_prefers_host_theme_then_bundled_svg_then_generic() {
        let fedora_with_logo = sample_info("fedora", DistroFamily::Fedora, Some("custom-fedora"));
        assert_eq!(
            resolve_distro_logo_with(
                Some(&fedora_with_logo),
                |n| matches!(n, "custom-fedora" | "fedora-logo-icon"),
                |_| true,
            ),
            DistroLogoResolution::ThemeIcon("custom-fedora".to_owned())
        );

        let fedora_no_logo = sample_info("fedora", DistroFamily::Fedora, None);
        assert_eq!(
            resolve_distro_logo_with(
                Some(&fedora_no_logo),
                |n| n == "distributor-logo-fedora",
                |_| true,
            ),
            DistroLogoResolution::ThemeIcon("distributor-logo-fedora".to_owned())
        );

        assert_eq!(
            resolve_distro_logo_with(Some(&fedora_no_logo), |n| n == "distributor-logo", |_| true,),
            DistroLogoResolution::BundledSvg(BundledDistroSvg::Fedora)
        );

        let suse = sample_info("opensuse-tumbleweed", DistroFamily::OpenSuse, None);
        assert_eq!(
            resolve_distro_logo_with(Some(&suse), |_| false, |_| false),
            DistroLogoResolution::BundledSvg(BundledDistroSvg::OpenSuse)
        );

        let generic = sample_info("generic-linux", DistroFamily::Fedora, None);
        assert_eq!(
            resolve_distro_logo_with(Some(&generic), |n| n == "distributor-logo", |_| true),
            DistroLogoResolution::ThemeIcon("distributor-logo".to_owned())
        );
        assert_eq!(
            resolve_distro_logo_with(Some(&generic), |_| false, |n| n == "computer-symbolic"),
            DistroLogoResolution::GenericFallback("computer-symbolic")
        );
        assert_eq!(
            resolve_distro_logo_with(None, |_| false, |_| false),
            DistroLogoResolution::GenericFallback("computer-symbolic")
        );
    }

    #[test]
    fn configured_source_locks_routes_homebrew_flatpak_and_native_locks() {
        let mut config = super::RpmxConfig::default();
        assert_eq!(
            super::configured_source_locks_for_config("homebrew", "homebrew/cask", &config),
            vec![super::ResourceLock::TarballTarget("homebrew".to_owned())]
        );
        config.flatpak_scope_setting = super::ScopeSetting::User;
        assert_eq!(
            super::configured_source_locks_for_config("flatpak", "flathub", &config),
            vec![super::ResourceLock::FlatpakUser]
        );
        config.flatpak_scope_setting = super::ScopeSetting::System;
        assert_eq!(
            super::configured_source_locks_for_config("flatpak", "flathub", &config),
            vec![super::ResourceLock::NativeSystem]
        );
        assert_eq!(
            super::configured_source_locks_for_config("copr", "atim/starship", &config),
            vec![super::ResourceLock::NativeSystem]
        );
    }
}
