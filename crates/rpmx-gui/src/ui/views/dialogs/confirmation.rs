//! Transaction confirmation sheet displaying planned changes, deltas, and reboot warnings.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::scheduler::{ExecutionScheduler, PlanDelta};

use super::super::pages::source_pill;
use super::confirmation_options::{
    ConfirmActionCtx, append_confirmation_options, build_confirmation_actions,
};
use super::{
    build_dialog_toolbar_chrome, build_padded_vbox, build_scrolled_never, is_narrow_parent,
};
use crate::model::ConfirmationDraft;

/// Maps a [`rpmx_core::scheduler::ConfirmPlan`] action string to a verb label and destructive flag.
#[must_use]
pub fn confirmation_action_style(action: &str) -> (&'static str, bool) {
    const TABLE: &[(&str, (&str, bool))] = &[
        ("remove", ("Remove", true)),
        ("sources-remove", ("Remove", true)),
        ("source-remove", ("Remove", true)),
        ("cleanup", ("Clean Unused", true)),
        ("ostree-override-remove", ("Override Remove", true)),
        ("override-remove", ("Override Remove", true)),
        ("ostree-override-replace", ("Override Replace", false)),
        ("override-replace", ("Override Replace", false)),
        ("ostree-override-reset", ("Reset Override", false)),
        ("override-reset", ("Reset Override", false)),
        ("adopt", ("Adopt", false)),
        ("rollback", ("Roll Back", true)),
        ("install", ("Install", false)),
        ("update", ("Update", false)),
        ("upgrade", ("Upgrade", false)),
        ("sources-add", ("Add Source", false)),
        ("source-add", ("Add Source", false)),
        ("sources-disable", ("Disable", false)),
        ("source-disable", ("Disable", false)),
    ];
    let key = action.trim();
    TABLE
        .iter()
        .find(|(name, _)| key.eq_ignore_ascii_case(name))
        .map_or(("Apply", false), |(_, style)| *style)
}

fn build_confirm_dialog_chrome() -> (adw::Dialog, adw::ToolbarView, gtk::Box, gtk::Box, gtk::Box) {
    let (dialog, toolbar) = build_dialog_toolbar_chrome("Review Transaction", 500, 460, true);
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .build();
    let header_box = build_padded_vbox(0, 16, 4);
    let body = build_padded_vbox(12, 8, 16);
    (dialog, toolbar, outer, header_box, body)
}

fn maybe_append_reboot_warning(body: &gtk::Box, msg: Option<&str>) {
    let Some(msg) = msg else {
        return;
    };
    let warn_group = adw::PreferencesGroup::builder().build();
    let warn_row = adw::ActionRow::builder()
        .title("Reboot Already Pending")
        .subtitle(msg)
        .subtitle_lines(3)
        .use_markup(false)
        .build();
    warn_row.set_widget_name("confirm-pending-reboot-warning");
    warn_row.add_css_class("warning");
    warn_row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
    warn_group.add(&warn_row);
    body.append(&warn_group);
}

fn maybe_append_lifecycle_notice(body: &gtk::Box, draft: &ConfirmationDraft) {
    let is_adopt = draft.plan.action.trim().eq_ignore_ascii_case("adopt");
    let is_appimage_remove = draft.plan.action.trim().eq_ignore_ascii_case("remove")
        && draft.plan.source.trim().eq_ignore_ascii_case("appimage");
    let (widget_name, icon, title, subtitle) = if is_adopt {
        (
            "confirm-adopt-notice",
            "emblem-readonly-symbolic",
            "Keep Files in Place (Read-Only Adoption)",
            "Verified binary and .desktop launchers stay in place without auto-moving until you remove them later.",
        )
    } else if is_appimage_remove {
        (
            "confirm-trash-default-notice",
            "user-trash-symbolic",
            "Moves to Trash by Default",
            "AppImage binary and verified .desktop launchers move to Trash. User data and config stay untouched unless enabled below.",
        )
    } else {
        return;
    };
    let group = adw::PreferencesGroup::builder().build();
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .subtitle_lines(3)
        .use_markup(false)
        .build();
    row.set_widget_name(widget_name);
    row.set_focusable(false);
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    group.add(&row);
    body.append(&group);
}

/// Presents a non-blocking Confirmation sheet supporting `ask` scope toggle, SHA256, and delta diff.
pub fn present_confirmation_dialog<F>(
    parent: &adw::ApplicationWindow,
    draft: &ConfirmationDraft,
    scheduler: &Arc<ExecutionScheduler>,
    on_complete: F,
) where
    F: Fn(bool) + 'static,
{
    let (dialog, toolbar, outer, header_box, body) = build_confirm_dialog_chrome();
    let header_row = append_confirmation_header(&header_box, draft);
    outer.append(&header_box);

    maybe_append_reboot_warning(&body, draft.pending_reboot_warning.as_deref());
    maybe_append_lifecycle_notice(&body, draft);
    append_confirmation_changes(&body, draft);
    if let Some(ref delta) = draft.delta {
        append_delta_group(&body, delta);
    }

    let state = Rc::new(RefCell::new(draft.clone()));
    let (sha_err_lbl, sha_err_row, sha_row) =
        append_confirmation_options(&body, &header_row, draft, &state);
    let actions = build_confirmation_actions(
        &ConfirmActionCtx {
            dialog: &dialog,
            draft,
            state: &state,
            sha_err_lbl,
            sha_err_row,
            sha_row: sha_row.as_ref(),
            scheduler,
            narrow: is_narrow_parent(parent),
        },
        on_complete,
    );

    let scrolled = build_scrolled_never(&body);
    scrolled.set_vexpand(true);
    outer.append(&scrolled);
    toolbar.set_content(Some(&outer));
    toolbar.add_bottom_bar(&actions);
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

pub(super) fn format_change_action_verb(action: &str) -> String {
    const TABLE: &[(&str, &str)] = &[
        ("rollback", "Roll Back"),
        ("adopt", "Adopt"),
        ("cleanup", "Clean Unused"),
        ("ostree-override-remove", "Override Remove"),
        ("override-remove", "Override Remove"),
        ("ostree-override-replace", "Override Replace"),
        ("override-replace", "Override Replace"),
        ("ostree-override-reset", "Reset Override"),
        ("override-reset", "Reset Override"),
        ("sources-add", "Add Source"),
        ("source-add", "Add Source"),
        ("sources-remove", "Remove Source"),
        ("source-remove", "Remove Source"),
        ("sources-enable", "Enable Source"),
        ("source-enable", "Enable Source"),
        ("sources-disable", "Disable Source"),
        ("source-disable", "Disable Source"),
    ];
    let trimmed = action.trim();
    if let Some((_, label)) = TABLE
        .iter()
        .find(|(name, _)| trimmed.eq_ignore_ascii_case(name))
    {
        return (*label).to_owned();
    }
    trimmed
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(capitalize_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn append_confirmation_header(container: &gtk::Box, draft: &ConfirmationDraft) -> adw::ActionRow {
    let header = adw::ActionRow::builder()
        .title(&draft.plan.summary)
        .subtitle(draft.header_subtitle())
        .use_markup(false)
        .build();
    header.set_focusable(false);
    let header_group = adw::PreferencesGroup::new();
    header_group.add(&header);
    container.append(&header_group);
    header
}

fn append_confirmation_changes(body: &gtk::Box, draft: &ConfirmationDraft) {
    if draft.plan.changes.is_empty() {
        return;
    }
    let ch_group = adw::PreferencesGroup::builder()
        .title("Planned Changes")
        .build();
    for ch in draft.plan.changes.iter().take(15) {
        let mut builder = adw::ActionRow::builder()
            .title(format!(
                "{} {}",
                format_change_action_verb(&ch.action),
                ch.name
            ))
            .use_markup(false);
        if let Some(ref ver) = ch.version {
            builder = builder.subtitle(ver);
        }
        let row = builder.build();
        row.set_focusable(false);
        row.add_suffix(&source_pill(&ch.source));
        ch_group.add(&row);
    }
    if draft.plan.changes.len() > 15 {
        let remaining = draft.plan.changes.len() - 15;
        let more_row = adw::ActionRow::builder()
            .title(format!(
                "and {remaining} more {}",
                if remaining == 1 { "change" } else { "changes" }
            ))
            .use_markup(false)
            .build();
        more_row.add_css_class("dim-label");
        more_row.set_focusable(false);
        ch_group.add(&more_row);
    }
    body.append(&ch_group);
}

fn add_delta_row(group: &adw::PreferencesGroup, title: &str, subtitle: Option<&str>) {
    let mut builder = adw::ActionRow::builder().title(title).use_markup(false);
    if let Some(sub) = subtitle {
        builder = builder.subtitle(sub);
    }
    let row = builder.build();
    row.set_focusable(false);
    group.add(&row);
}

fn append_delta_group(body: &gtk::Box, delta: &PlanDelta) {
    let delta_group = adw::PreferencesGroup::builder()
        .title("Transaction Plan Updated Before Commit")
        .description("System state changed while queued; confirm the updated changes below.")
        .build();
    for ch in &delta.added {
        let title = format!("+ {} {}", format_change_action_verb(&ch.action), ch.name);
        let sub = ch.version.as_deref().unwrap_or("latest");
        add_delta_row(&delta_group, &title, Some(sub));
    }
    for ch in &delta.removed {
        let title = format!("- {} {}", format_change_action_verb(&ch.action), ch.name);
        add_delta_row(&delta_group, &title, None);
    }
    for (old, new) in &delta.version_changed {
        let title = format!("~ {}", new.name);
        let sub = format!(
            "{} → {}",
            old.version.as_deref().unwrap_or("?"),
            new.version.as_deref().unwrap_or("?")
        );
        add_delta_row(&delta_group, &title, Some(&sub));
    }
    if delta.elevation_changed {
        add_delta_row(
            &delta_group,
            "Privilege Requirement Updated",
            Some("Administrator authorization requirement changed since initial plan."),
        );
    }
    if delta.reboot_changed {
        add_delta_row(
            &delta_group,
            "System Restart Requirement Updated",
            Some("Staged reboot requirement changed since initial plan."),
        );
    }
    body.append(&delta_group);
}
