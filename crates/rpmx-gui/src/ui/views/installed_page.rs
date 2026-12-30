//! Installed packages page view builder (filter chips, opt-in batch removal, and row roles).

use std::collections::HashSet;
use std::path::PathBuf;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::adapter::PackageSummary;
use rpmx_core::scheduler::SchedulerSnapshot;

use super::installed_batch::{build_batch_action_bar, build_row_select_check, pkg_locks_for};
use super::ostree_overrides_view::build_ostree_overrides_group;
use super::package_row::{PackageRowColumns, PackageRowSpec, build_package_expander_row};
use super::{
    PageCallbacks, append_pagination, apply_loading_state, apply_lock_state, begin_list_rebuild,
    build_installed_empty_view, loading_status_page, set_button_a11y_label, styled_button,
    styled_button_compact,
};
use crate::model::{
    ActionAvailability, GuiModel, InstalledFilterChip, InstalledRowRole, LayoutMode,
    action_availability_for_locks, classify_installed_row, clean_unused_locks,
    parse_external_binary_from_summary,
};

struct InstalledGroupCtx<'a> {
    model: &'a GuiModel,
    snap: &'a SchedulerSnapshot,
    icon_dirs: &'a [PathBuf],
    expanded: &'a HashSet<String>,
}

pub(super) fn wrap_box_with_spacing(spacing: i32) -> adw::WrapBox {
    let wrap = adw::WrapBox::new();
    wrap.set_child_spacing(spacing);
    wrap.set_line_spacing(spacing);
    wrap
}

const fn chip_a11y_description(chip: InstalledFilterChip) -> &'static str {
    match chip {
        InstalledFilterChip::UserInstalled => {
            "Show explicitly user-installed native packages and user-scoped applications"
        }
        InstalledFilterChip::Apps => {
            "Show graphical applications, Flatpaks, AppImages, and user desktop apps"
        }
        InstalledFilterChip::All => {
            "Show every installed package including system and base image layers"
        }
    }
}

fn build_chip_toggle<C: PageCallbacks>(
    chip: InstalledFilterChip,
    active_chip: InstalledFilterChip,
    cb: &C,
) -> gtk::ToggleButton {
    let btn = gtk::ToggleButton::with_label(chip.label());
    btn.add_css_class("rpmx-btn");
    btn.set_widget_name(chip.widget_name());
    btn.set_active(chip == active_chip);
    let desc = chip_a11y_description(chip);
    btn.set_tooltip_text(Some(desc));
    set_button_a11y_label(&btn, chip.label(), None);
    btn.update_property(&[gtk::accessible::Property::Description(desc)]);
    let c = cb.clone();
    btn.connect_toggled(move |toggle| {
        if toggle.is_active() && chip != active_chip {
            c.on_installed_chip(chip);
        } else if !toggle.is_active() && chip == active_chip {
            toggle.set_active(true);
        }
    });
    btn
}

fn build_filter_chips_bar<C: PageCallbacks>(model: &GuiModel, cb: &C) -> gtk::Widget {
    let active_chip = model.installed_chip();
    if model.layout() == LayoutMode::Compact {
        let wrap = wrap_box_with_spacing(6);
        for chip in InstalledFilterChip::ALL {
            wrap.append(&build_chip_toggle(chip, active_chip, cb));
        }
        return wrap.upcast();
    }
    let linked = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    linked.add_css_class("linked");
    linked.set_halign(gtk::Align::Start);
    linked.set_valign(gtk::Align::Center);
    for chip in InstalledFilterChip::ALL {
        linked.append(&build_chip_toggle(chip, active_chip, cb));
    }
    linked.upcast()
}

fn build_installed_header_controls<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> (gtk::Button, gtk::ToggleButton, gtk::Button) {
    let compact = model.layout() == LayoutMode::Compact;
    let clean_btn = styled_button_compact("Clean Unused", compact);
    clean_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(&clean_btn, "Clean unused packages and runtimes", None);
    let clean_locks = clean_unused_locks(model.config().flatpak_scope_setting);
    apply_lock_state(
        &clean_btn,
        action_availability_for_locks(snap, &clean_locks),
    );
    let c_clean = cb.clone();
    clean_btn.connect_clicked(move |_| c_clean.on_installed_clean_unused());

    let select_btn = gtk::ToggleButton::with_label("Select");
    select_btn.add_css_class("rpmx-btn");
    select_btn.set_widget_name("installed-select-toggle");
    select_btn.set_valign(gtk::Align::Center);
    select_btn.set_active(model.is_installed_select_mode());
    set_button_a11y_label(&select_btn, "Select multiple packages for removal", None);
    let c_sel = cb.clone();
    select_btn.connect_toggled(move |btn| c_sel.on_installed_toggle_select(btn.is_active()));

    let refresh_btn = styled_button_compact("Refresh", compact);
    refresh_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(&refresh_btn, "Refresh installed packages", None);
    apply_loading_state(
        &refresh_btn,
        model.is_installed_loading(),
        "Refreshing installed packages…",
    );
    let c_ref = cb.clone();
    refresh_btn.connect_clicked(move |_| c_ref.on_refresh_installed());
    (clean_btn, select_btn, refresh_btn)
}

fn build_standard_remove_button<C: PageCallbacks>(
    pkg: &PackageSummary,
    display_name: &str,
    ctx: &InstalledGroupCtx<'_>,
    cb: &C,
) -> (gtk::Button, String) {
    let locks = pkg_locks_for(ctx.model, &pkg.source, pkg.scope.as_deref(), &pkg.name);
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
    let a11y_label = match pkg.scope.as_deref() {
        Some(sc) if !sc.is_empty() => format!("Remove {display_name} ({sc})"),
        _ => format!("Remove {display_name}"),
    };
    (btn, a11y_label)
}

fn build_external_adopt_button<C: PageCallbacks>(
    pkg: &PackageSummary,
    display_name: &str,
    ctx: &InstalledGroupCtx<'_>,
    cb: &C,
) -> (gtk::Button, String) {
    let bin_path = ctx
        .model
        .external_appimage_for(pkg)
        .map(|ext| ext.binary_path.clone())
        .or_else(|| parse_external_binary_from_summary(pkg.summary.as_deref()).map(str::to_owned));
    let btn = styled_button("Manage with YAPA");
    btn.set_valign(gtk::Align::Center);
    if let Some(path) = bin_path {
        btn.add_css_class("suggested-action");
        let locks = pkg_locks_for(ctx.model, "appimage", None, &pkg.name);
        let avail = action_availability_for_locks(ctx.snap, &locks);
        apply_lock_state(&btn, avail);
        if avail == ActionAvailability::Available {
            btn.set_tooltip_text(Some(
                "Adopt this external AppImage into YAPA without moving files",
            ));
        }
        let c = cb.clone();
        btn.connect_clicked(move |_| c.on_adopt_appimage(path.clone()));
    } else {
        btn.set_sensitive(false);
        btn.set_tooltip_text(Some("External AppImage path unavailable; click Refresh"));
    }
    (btn, format!("Manage {display_name} with YAPA"))
}

fn build_installed_row_action<C: PageCallbacks>(
    pkg: &PackageSummary,
    display_name: &str,
    ctx: &InstalledGroupCtx<'_>,
    cb: &C,
) -> (gtk::Button, String) {
    let (label, a11y, tip) = match classify_installed_row(pkg, ctx.model.installed_meta()) {
        InstalledRowRole::Standard => {
            return build_standard_remove_button(pkg, display_name, ctx, cb);
        }
        InstalledRowRole::ExternalAppImage => {
            return build_external_adopt_button(pkg, display_name, ctx, cb);
        }
        InstalledRowRole::BaseImage => (
            "Base Image",
            format!("Base Image package {display_name} (read-only)"),
            format!(
                "{display_name} belongs to the immutable OS base layer. Use Advanced → Base Overrides below."
            ),
        ),
        InstalledRowRole::ProtectedSystem => (
            "Protected",
            format!("Protected system package {display_name}"),
            format!("{display_name} is a protected critical system package and cannot be removed."),
        ),
    };
    let btn = styled_button(label);
    btn.set_valign(gtk::Align::Center);
    btn.set_sensitive(false);
    btn.set_tooltip_text(Some(&tip));
    btn.update_property(&[
        gtk::accessible::Property::Description(&tip),
        gtk::accessible::Property::Label(&a11y),
    ]);
    (btn, a11y)
}

fn build_installed_row<C: PageCallbacks>(
    pkg: &PackageSummary,
    ctx: &InstalledGroupCtx<'_>,
    is_dup: bool,
    columns: &PackageRowColumns,
    cb: &C,
) -> adw::ExpanderRow {
    let comp = ctx.model.catalog().find_for_package(&pkg.name);
    let display_name = comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let check = build_row_select_check(pkg, display_name, ctx.model, cb);
    let (btn, a11y_label) = build_installed_row_action(pkg, display_name, ctx, cb);
    let row = build_package_expander_row(&PackageRowSpec {
        pkg,
        comp,
        icon_dirs: ctx.icon_dirs,
        model: ctx.model,
        columns,
        prefix: check.as_ref().map(Cast::upcast_ref),
        suffix: btn.upcast_ref(),
        expanded: ctx.expanded,
        scoped_dup_key: is_dup,
    });
    set_button_a11y_label(&btn, &a11y_label, Some(row.upcast_ref()));
    row
}

fn attach_installed_header_controls<C: PageCallbacks>(
    container: &gtk::Box,
    group: &adw::PreferencesGroup,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    let (clean_btn, select_btn, refresh_btn) = build_installed_header_controls(model, snap, cb);
    if model.layout() == LayoutMode::Compact {
        let wrap = wrap_box_with_spacing(6);
        wrap.append(&clean_btn);
        wrap.append(&select_btn);
        wrap.append(&refresh_btn);
        container.append(&wrap);
        return;
    }
    let suffix_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    suffix_box.set_valign(gtk::Align::Center);
    suffix_box.append(&clean_btn);
    suffix_box.append(&select_btn);
    suffix_box.append(&refresh_btn);
    group.set_header_suffix(Some(&suffix_box));
}

fn append_filtered_empty_notice<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    let (clean_btn, _, refresh_btn) = build_installed_header_controls(model, snap, cb);
    let top = wrap_box_with_spacing(6);
    top.append(&clean_btn);
    top.append(&refresh_btn);
    container.append(&top);
    if !model.installed_filter().trim().is_empty() {
        container.append(&build_installed_empty_view(model, cb));
        return;
    }
    let show_all_btn =
        styled_button_compact("Show All Packages", model.layout() == LayoutMode::Compact);
    show_all_btn.add_css_class("suggested-action");
    show_all_btn.set_halign(gtk::Align::Center);
    let c = cb.clone();
    show_all_btn.connect_clicked(move |_| c.on_installed_chip(InstalledFilterChip::All));
    let page = adw::StatusPage::new();
    page.set_icon_name(Some("application-x-executable-symbolic"));
    page.set_title("No Packages in This Filter");
    page.set_description(Some(
        "Switch to All Packages to inspect base image and system packages.",
    ));
    page.set_child(Some(&show_all_btn));
    container.append(&page);
}

fn populate_installed_results<C: PageCallbacks>(
    container: &gtk::Box,
    count: usize,
    ctx: &InstalledGroupCtx<'_>,
    cb: &C,
) {
    let noun = if count == 1 { "Package" } else { "Packages" };
    let group = adw::PreferencesGroup::new();
    group.set_title(&format!("{count} Installed {noun}"));
    let cols = PackageRowColumns::new();
    let mut seen_row_pairs: HashSet<(&str, &str)> = HashSet::new();
    for pkg in ctx.model.installed_visible_page() {
        let is_dup = !seen_row_pairs.insert((pkg.source.as_str(), pkg.name.as_str()));
        group.add(&build_installed_row(pkg, ctx, is_dup, &cols, cb));
    }
    attach_installed_header_controls(container, &group, ctx.model, ctx.snap, cb);
    if let Some(batch_bar) = build_batch_action_bar(ctx.model, ctx.snap, cb) {
        container.append(&batch_bar);
    }
    container.append(&group);
    let c = cb.clone();
    append_pagination(
        container,
        ctx.model.installed_page(),
        ctx.model.installed_total_pages(),
        move |p| c.on_installed_page(p),
    );
}

/// Rebuilds the Installed packages view (filter chips, opt-in `Select` batch mode, `Base Overrides`).
pub(super) fn populate_installed_view<C: PageCallbacks>(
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
    if model.installed_total_raw_items() == 0 {
        container.append(&build_installed_empty_view(model, cb));
    } else {
        container.append(&build_filter_chips_bar(model, cb));
        let items = model.installed_items();
        if items.is_empty() {
            append_filtered_empty_notice(container, model, snap, cb);
        } else {
            let ctx = InstalledGroupCtx {
                model,
                snap,
                icon_dirs,
                expanded: &expanded,
            };
            populate_installed_results(container, items.len(), &ctx, cb);
        }
    }
    if let Some(grp) = build_ostree_overrides_group(model, snap, &expanded, cb) {
        container.append(&grp);
    }
}
