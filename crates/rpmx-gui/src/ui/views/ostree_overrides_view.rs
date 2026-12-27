//! Collapsible `Advanced -> Base Overrides` section for Fedora Atomic (`rpm-ostree`) hosts.

use std::collections::HashSet;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gio};
use rpmx_core::adapter::OstreeOverridesSummary;
use rpmx_core::scheduler::{ResourceLock, SchedulerSnapshot};

use super::{
    PageCallbacks, apply_lock_state, bind_row_action_button, pill_tag, plain_row,
    set_button_a11y_label, styled_button_compact,
};
use crate::model::{GuiModel, LayoutMode, action_availability_for_locks};

const BASE_OVERRIDES_WIDGET_NAME: &str = "ostree-base-overrides-expander";

fn parse_pkg_list(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn format_expander_subtitle(summary: Option<&OstreeOverridesSummary>) -> String {
    let Some(s) = summary else {
        return "Manage rpm-ostree base removals, local .rpm replacements, and resets".to_owned();
    };
    let rep_count = s.base_local_replacements.len() + s.base_remote_replacements.len();
    let mut text = format!(
        "{} layered • {} base removals • {} replacements",
        s.layered_packages.len(),
        s.base_removals.len(),
        rep_count
    );
    if s.staged_pending {
        text.push_str(" • Reboot pending");
    }
    text
}

fn append_staged_warning_row(exp: &adw::ExpanderRow, summary: &OstreeOverridesSummary) {
    if !summary.staged_pending {
        return;
    }
    let msg = summary
        .staged_summary
        .as_deref()
        .unwrap_or("A staged deployment is pending reboot before overrides take effect.");
    let row = adw::ActionRow::builder()
        .title("Staged Deployment Pending Reboot")
        .subtitle(msg)
        .subtitle_lines(3)
        .use_markup(false)
        .build();
    row.set_widget_name("ostree-staged-warning-row");
    row.add_css_class("warning");
    row.set_focusable(false);
    row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
    exp.add_row(&row);
}

fn append_rollback_guidance_row(exp: &adw::ExpanderRow, rollback_available: bool) {
    let sub = if rollback_available {
        "Previous deployment available. Use Activity → Rollback or `rpm-ostree rollback` to recover."
    } else {
        "Overrides stage a new deployment requiring reboot; run `rpm-ostree rollback` to revert."
    };
    let row = plain_row("Recovery & Rollback", Some(sub));
    row.set_subtitle_lines(3);
    if rollback_available {
        row.add_suffix(&pill_tag("Rollback ready", "rpmx-status-ok"));
    }
    exp.add_row(&row);
}

struct OverrideRenderCtx<'a> {
    snap: &'a SchedulerSnapshot,
    compact: bool,
}

struct OverrideEntrySpec<'a> {
    widget_name: &'a str,
    title: &'a str,
    btn_label: &'a str,
    destructive: bool,
}

fn append_active_override_category<C: PageCallbacks>(
    exp: &adw::ExpanderRow,
    items: &[String],
    category_label: &str,
    ctx: &OverrideRenderCtx<'_>,
    cb: &C,
) {
    let avail = action_availability_for_locks(ctx.snap, &[ResourceLock::NativeSystem]);
    for pkg in items {
        let row = plain_row(pkg, Some(category_label));
        let reset_btn = styled_button_compact("Reset", ctx.compact);
        reset_btn.set_valign(gtk::Align::Center);
        apply_lock_state(&reset_btn, avail);
        let (c, pkg_owned) = (cb.clone(), pkg.clone());
        reset_btn.connect_clicked(move |_| c.on_ostree_override_reset(vec![pkg_owned.clone()]));
        bind_row_action_button(&row, &reset_btn, &format!("Reset override for {pkg}"));
        exp.add_row(&row);
    }
}

fn append_summary_rows<C: PageCallbacks>(
    exp: &adw::ExpanderRow,
    summary: Option<&OstreeOverridesSummary>,
    ctx: &OverrideRenderCtx<'_>,
    cb: &C,
) {
    let Some(s) = summary else {
        exp.add_row(&plain_row(
            "Deployment Status",
            Some("Refresh Installed packages to query active rpm-ostree base overrides."),
        ));
        return;
    };
    append_staged_warning_row(exp, s);
    append_rollback_guidance_row(exp, s.rollback_available);
    let layered = if s.layered_packages.is_empty() {
        "None".to_owned()
    } else {
        s.layered_packages.join(", ")
    };
    let layered_row = plain_row("Layered Packages", Some(&layered));
    layered_row.set_subtitle_lines(3);
    exp.add_row(&layered_row);

    let no_overrides = s.base_removals.is_empty()
        && s.base_local_replacements.is_empty()
        && s.base_remote_replacements.is_empty();
    if no_overrides {
        exp.add_row(&plain_row("Active Base Overrides", Some("None")));
        return;
    }
    append_active_override_category(exp, &s.base_removals, "Base Removal", ctx, cb);
    append_active_override_category(
        exp,
        &s.base_local_replacements,
        "Local RPM Replacement",
        ctx,
        cb,
    );
    append_active_override_category(
        exp,
        &s.base_remote_replacements,
        "Remote Replacement",
        ctx,
        cb,
    );
}

fn clear_entry_error_on_change(entry: &adw::EntryRow) {
    entry.connect_changed(|e| {
        e.remove_css_class("error");
    });
}

fn build_override_entry_with_action(
    spec: &OverrideEntrySpec<'_>,
    ctx: &OverrideRenderCtx<'_>,
) -> (adw::EntryRow, gtk::Button) {
    let entry = adw::EntryRow::builder().title(spec.title).build();
    entry.set_widget_name(spec.widget_name);
    clear_entry_error_on_change(&entry);
    let btn = styled_button_compact(spec.btn_label, ctx.compact);
    if spec.destructive {
        btn.add_css_class("destructive-action");
    }
    btn.set_valign(gtk::Align::Center);
    apply_lock_state(
        &btn,
        action_availability_for_locks(ctx.snap, &[ResourceLock::NativeSystem]),
    );
    set_button_a11y_label(&btn, spec.btn_label, Some(entry.upcast_ref()));
    entry.add_suffix(&btn);
    (entry, btn)
}

fn wire_pkg_list_submit(
    entry: &adw::EntryRow,
    btn: &gtk::Button,
    on_submit: impl Fn(Vec<String>) + Clone + 'static,
) {
    let submit = {
        let ent = entry.clone();
        let b = btn.clone();
        move || {
            if !b.is_sensitive() {
                return;
            }
            let pkgs = parse_pkg_list(&ent.text());
            if pkgs.is_empty() {
                ent.add_css_class("error");
                ent.grab_focus();
                return;
            }
            ent.remove_css_class("error");
            on_submit(pkgs);
        }
    };
    let s1 = submit.clone();
    btn.connect_clicked(move |_| s1());
    entry.connect_entry_activated(move |_| submit());
}

fn build_rpm_browse_button(entry: &adw::EntryRow, compact: bool) -> gtk::Button {
    let browse_btn = styled_button_compact("Browse…", compact);
    browse_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(
        &browse_btn,
        "Choose local RPM file for override replace",
        Some(entry.upcast_ref()),
    );
    let ent = entry.clone();
    browse_btn.connect_clicked(move |btn| {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("RPM Packages (*.rpm)"));
        filter.add_pattern("*.rpm");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let chooser = gtk::FileDialog::builder()
            .title("Select Local RPM Replacement")
            .filters(&filters)
            .build();
        let parent = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
        let target = ent.clone();
        chooser.open(parent.as_ref(), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                target.set_text(&path.to_string_lossy());
            }
        });
    });
    browse_btn
}

fn wire_replace_submit<C: PageCallbacks>(entry: &adw::EntryRow, replace_btn: &gtk::Button, cb: &C) {
    let submit = {
        let ent = entry.clone();
        let btn = replace_btn.clone();
        let c = cb.clone();
        move || {
            if !btn.is_sensitive() {
                return;
            }
            let path = ent.text().trim().to_owned();
            if path.is_empty() {
                ent.add_css_class("error");
                ent.grab_focus();
                return;
            }
            ent.remove_css_class("error");
            c.on_ostree_override_replace(path);
        }
    };
    let s1 = submit.clone();
    replace_btn.connect_clicked(move |_| s1());
    entry.connect_entry_activated(move |_| submit());
}

fn append_override_controls<C: PageCallbacks>(
    exp: &adw::ExpanderRow,
    ctx: &OverrideRenderCtx<'_>,
    cb: &C,
) {
    let (rm_entry, rm_btn) = build_override_entry_with_action(
        &OverrideEntrySpec {
            widget_name: "ostree-override-remove-entry",
            title: "Override Remove (base package name)",
            btn_label: "Override Remove",
            destructive: true,
        },
        ctx,
    );
    let c_rm = cb.clone();
    wire_pkg_list_submit(&rm_entry, &rm_btn, move |pkgs| {
        c_rm.on_ostree_override_remove(pkgs);
    });
    exp.add_row(&rm_entry);

    let (rep_entry, rep_btn) = build_override_entry_with_action(
        &OverrideEntrySpec {
            widget_name: "ostree-override-replace-entry",
            title: "Override Replace (.rpm path)",
            btn_label: "Override Replace",
            destructive: false,
        },
        ctx,
    );
    rep_entry.add_suffix(&build_rpm_browse_button(&rep_entry, ctx.compact));
    wire_replace_submit(&rep_entry, &rep_btn, cb);
    exp.add_row(&rep_entry);

    let (reset_entry, reset_btn) = build_override_entry_with_action(
        &OverrideEntrySpec {
            widget_name: "ostree-override-reset-entry",
            title: "Reset Override (package name)",
            btn_label: "Reset Override",
            destructive: false,
        },
        ctx,
    );
    let c_reset = cb.clone();
    wire_pkg_list_submit(&reset_entry, &reset_btn, move |pkgs| {
        c_reset.on_ostree_override_reset(pkgs);
    });
    exp.add_row(&reset_entry);
}

/// Builds the collapsible `Advanced -> Base Overrides` group when running on `rpm-ostree`.
pub(super) fn build_ostree_overrides_group<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    expanded: &HashSet<String>,
    cb: &C,
) -> Option<adw::PreferencesGroup> {
    if !model.is_rpm_ostree_host() {
        return None;
    }
    let summary = model.ostree_overrides();
    let group = adw::PreferencesGroup::builder()
        .title("Advanced")
        .description("Fedora Atomic base image overrides and staged deployment state")
        .build();
    let exp = adw::ExpanderRow::builder()
        .title("Base Overrides")
        .subtitle(format_expander_subtitle(summary))
        .use_markup(false)
        .build();
    exp.set_widget_name(BASE_OVERRIDES_WIDGET_NAME);
    if expanded.contains(BASE_OVERRIDES_WIDGET_NAME) {
        exp.set_expanded(true);
    }
    let ctx = OverrideRenderCtx {
        snap,
        compact: model.layout() == LayoutMode::Compact,
    };
    append_summary_rows(&exp, summary, &ctx, cb);
    append_override_controls(&exp, &ctx, cb);
    group.add(&exp);
    Some(group)
}
