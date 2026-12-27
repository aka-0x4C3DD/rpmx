//! Opt-in multi-package selection checkboxes and batch action bar for Installed.

use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::adapter::PackageSummary;
use rpmx_core::config::ScopeSetting;
use rpmx_core::scheduler::{ResourceLock, SchedulerSnapshot};

use super::installed_page::wrap_box_with_spacing;
use super::{PageCallbacks, apply_lock_state, set_button_a11y_label, styled_button_compact};
use crate::bridge::infer_locks_for_action;
use crate::model::{
    BatchSelectionTarget, GuiModel, InstalledRowRole, LayoutMode, action_availability_for_locks,
    classify_installed_row, is_batch_selectable,
};

pub(super) fn pkg_locks_for(
    model: &GuiModel,
    source: &str,
    scope: Option<&str>,
    name: &str,
) -> Vec<ResourceLock> {
    let pick = |fallback: ScopeSetting| match scope {
        Some("user") => ScopeSetting::User,
        Some("system") => ScopeSetting::System,
        _ => fallback,
    };
    let cfg = model.config();
    infer_locks_for_action(
        source,
        pick(cfg.flatpak_scope_setting),
        pick(cfg.tarball_scope_setting),
        name,
    )
}

fn build_batch_locks(model: &GuiModel) -> Vec<ResourceLock> {
    let mut locks = Vec::new();
    for target in model.selected_installed_targets() {
        for lock in pkg_locks_for(model, &target.source, target.scope.as_deref(), &target.name) {
            if !locks.contains(&lock) {
                locks.push(lock);
            }
        }
    }
    locks
}

fn batch_selection_label(count: usize) -> String {
    match count {
        0 => "Select removable packages below".to_owned(),
        1 => "1 package selected".to_owned(),
        n => format!("{n} packages selected"),
    }
}

/// Builds the contextual `Remove Selected (N)` batch bar when opt-in `Select` mode is active.
pub(super) fn build_batch_action_bar<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> Option<gtk::Box> {
    if !model.is_installed_select_mode() {
        return None;
    }
    let count = model.selected_installed_count();
    let status_lbl = gtk::Label::new(Some(&batch_selection_label(count)));
    status_lbl.set_xalign(0.0);
    status_lbl.set_hexpand(true);
    status_lbl.set_wrap(true);
    let remove_btn = styled_button_compact(
        &format!("Remove Selected ({count})"),
        model.layout() == LayoutMode::Compact,
    );
    remove_btn.add_css_class("destructive-action");
    remove_btn.add_css_class("pill");
    remove_btn.set_widget_name("installed-remove-selected-btn");
    set_button_a11y_label(
        &remove_btn,
        &format!("Remove {count} selected packages"),
        None,
    );
    if count == 0 {
        remove_btn.set_sensitive(false);
        remove_btn.set_tooltip_text(Some("Select one or more eligible packages first"));
    } else {
        apply_lock_state(
            &remove_btn,
            action_availability_for_locks(snap, &build_batch_locks(model)),
        );
    }
    let c = cb.clone();
    remove_btn.connect_clicked(move |_| c.on_installed_remove_selected());
    let row = wrap_box_with_spacing(8);
    row.append(&status_lbl);
    row.append(&remove_btn);
    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("card");
    card.add_css_class("rpmx-pill");
    card.set_widget_name("installed-batch-bar");
    card.append(&row);
    Some(card)
}

const fn non_selectable_reason(role: InstalledRowRole) -> &'static str {
    match role {
        InstalledRowRole::ExternalAppImage => {
            "External AppImage must be managed with YAPA before removal"
        }
        InstalledRowRole::BaseImage => {
            "Base image packages cannot be batch-removed; use Advanced → Base Overrides"
        }
        InstalledRowRole::ProtectedSystem => "Protected system package cannot be selected",
        InstalledRowRole::Standard => "",
    }
}

/// Builds a prefix `CheckButton` for `pkg` when opt-in `Select` mode is active.
pub(super) fn build_row_select_check<C: PageCallbacks>(
    pkg: &PackageSummary,
    display_name: &str,
    model: &GuiModel,
    cb: &C,
) -> Option<gtk::CheckButton> {
    if !model.is_installed_select_mode() {
        return None;
    }
    let role = classify_installed_row(pkg, model.installed_meta());
    let target = BatchSelectionTarget::from_package(pkg);
    let check = gtk::CheckButton::new();
    check.set_valign(gtk::Align::Center);
    check.set_widget_name(&format!("installed-select::{}", target.widget_key()));
    if is_batch_selectable(pkg, model.installed_meta()) {
        check.set_active(model.is_installed_pkg_selected(pkg));
        let label = format!("Select {display_name} for removal");
        check.set_tooltip_text(Some(&label));
        check.update_property(&[gtk::accessible::Property::Label(&label)]);
        let c = cb.clone();
        check
            .connect_toggled(move |chk| c.on_installed_toggle_pkg(target.clone(), chk.is_active()));
    } else {
        check.set_sensitive(false);
        let reason = non_selectable_reason(role);
        check.set_tooltip_text(Some(reason));
        let label = format!("{display_name} unavailable for selection");
        check.update_property(&[
            gtk::accessible::Property::Label(&label),
            gtk::accessible::Property::Description(reason),
        ]);
    }
    Some(check)
}
