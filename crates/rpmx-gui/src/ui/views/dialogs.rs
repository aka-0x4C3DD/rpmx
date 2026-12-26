//! Libadwaita dialogs: Task Centre, Confirmation Sheet, 4-page Preferences, Feedback, About, and Shortcuts.

use std::cell::{Cell, RefCell};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::{gdk, gio, glib};
use rpmx_core::APP_ID;
use rpmx_core::config::{
    DownloadAccelerator, RpmxConfig, ScopeSetting, StartupTab, UiColorScheme, UiDensity,
    UiSurfaceStyle, UiTheme,
};
use rpmx_core::diagnostics::{
    DiagnosticReport, IssueTemplate, RedactionContext, export_report, redact_text,
};
use rpmx_core::distro::DistroInfo;
use rpmx_core::events::unix_now_secs;
use rpmx_core::scheduler::{
    ExecutionScheduler, PlanDelta, ScopeChoice, TaskId, TaskSnapshot, TaskState,
};

use super::pages::{
    bind_row_action_button, build_priority_row_shell, icon_frame, link_entry_error_relation,
    set_button_a11y_label, source_pill,
};
use super::source_logos::source_logo_image;
use super::themes::preview_accent_rgb;
use crate::bridge::CliBridge;
use crate::model::{
    ConfirmationDraft, FeedbackDraft, PreferencesPageId, clear_local_caches,
    fetch_host_diagnostics_via_bridge, format_bytes_human, format_task_state_label,
    ignore_update_package, measure_local_cache_bytes, move_source_priority,
    read_updates_cache_timestamp, reset_preferences_page, toggle_enabled_source,
    unignore_update_package,
};
use crate::systemd::{TimerOperation, TimerStatus, apply_timer_operation, query_timer_status};

fn is_narrow_parent(parent: &adw::ApplicationWindow) -> bool {
    parent.width() > 0 && parent.width() < 520
}

fn configure_button_wrap(btn: &gtk::Button, narrow: bool) {
    if narrow {
        btn.add_css_class("rpmx-narrow-wrap");
    } else {
        btn.remove_css_class("rpmx-narrow-wrap");
    }
    if let Some(lbl) = btn.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
        lbl.set_wrap(narrow);
        if narrow {
            lbl.set_wrap_mode(gtk::pango::WrapMode::Word);
            lbl.set_justify(gtk::Justification::Center);
        }
    }
}

fn configure_row_suffix_button(btn: &gtk::Button, narrow: bool) {
    if narrow {
        btn.add_css_class("rpmx-narrow-wrap");
    } else {
        btn.remove_css_class("rpmx-narrow-wrap");
    }
    if let Some(lbl) = btn.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
        lbl.set_wrap(narrow);
        if narrow {
            // shortcut: WordChar min-width in ActionRow suffixes at <=520px, replace if GTK adds flex-wrapping ActionRow suffixes
            lbl.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            lbl.set_justify(gtk::Justification::Center);
        }
    }
}

fn set_row_a11y_description(row: &impl IsA<gtk::Widget>, description: &str) {
    let w = row.as_ref();
    w.set_tooltip_text(Some(description));
    w.update_property(&[gtk::accessible::Property::Description(description)]);
}

/// Shows the multi-row Task Centre dialog listing queued, active, and recent tasks.
pub fn present_task_centre_dialog(
    parent: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    let dialog = adw::Dialog::builder()
        .title("Task Centre")
        .content_width(520)
        .content_height(420)
        .build();

    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let stack = gtk::Stack::new();
    let empty_status = adw::StatusPage::builder()
        .icon_name("object-select-symbolic")
        .title("No Active Tasks")
        .description("Queued, awaiting, and completed package tasks appear here.")
        .build();
    stack.add_named(&empty_status, Some("empty"));

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&content)
        .build();
    stack.add_named(&scrolled, Some("list"));

    let first_cancel = rebuild_task_centre_content(&stack, &content, scheduler);

    toolbar.set_content(Some(&stack));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
    if let Some(btn) = first_cancel {
        btn.grab_focus();
    }
}

struct TaskCentreViews<'a> {
    stack: &'a gtk::Stack,
    content: &'a gtk::Box,
    scheduler: &'a Arc<ExecutionScheduler>,
}

fn append_task_centre_row(
    group: &adw::PreferencesGroup,
    views: &TaskCentreViews<'_>,
    task: &TaskSnapshot,
    has_cancellable_after: bool,
) -> Option<gtk::Button> {
    let state_label = format_task_state_label(task.state);
    let subtitle = task.progress_message.as_deref().map_or_else(
        || state_label.to_owned(),
        |msg| format!("{state_label} — {msg}"),
    );
    let row = adw::ActionRow::builder()
        .title(&task.label)
        .subtitle(&subtitle)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    if let Some(pct) = task.progress_percent {
        let pct_lbl = gtk::Label::new(Some(&format!("{pct:.0}%")));
        pct_lbl.add_css_class("dim-label");
        pct_lbl.set_valign(gtk::Align::Center);
        row.add_suffix(&pct_lbl);
        row.upcast_ref::<gtk::Widget>()
            .update_relation(&[gtk::accessible::Relation::DescribedBy(&[
                pct_lbl.upcast_ref()
            ])]);
    }
    let cancel_focus_out = if task.state.is_terminal() {
        if has_cancellable_after {
            row.set_title_selectable(true);
        }
        None
    } else {
        let btn = build_task_cancel_button(&row, views, task, has_cancellable_after);
        let focus_candidate = (task.state != TaskState::RunningNonInterruptible
            && task.cancellable)
            .then(|| btn.clone());
        row.add_suffix(&btn);
        focus_candidate
    };
    group.add(&row);
    cancel_focus_out
}

fn build_task_cancel_button(
    row: &adw::ActionRow,
    views: &TaskCentreViews<'_>,
    task: &TaskSnapshot,
    has_cancellable_after: bool,
) -> gtk::Button {
    let btn = gtk::Button::with_label("Cancel");
    btn.add_css_class("rpmx-btn");
    btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(
        &btn,
        &format!("Cancel {}", task.label),
        Some(row.upcast_ref()),
    );
    if task.state == TaskState::RunningNonInterruptible || !task.cancellable {
        let reason = "Transaction is committing cleanly and cannot be interrupted safely.";
        btn.set_sensitive(false);
        btn.set_tooltip_text(Some(reason));
        btn.update_property(&[gtk::accessible::Property::Description(reason)]);
        if has_cancellable_after {
            row.set_title_selectable(true);
        }
        return btn;
    }
    let sched = Arc::clone(views.scheduler);
    let id = task.id;
    let stack_ref = views.stack.clone();
    let content_ref = views.content.clone();
    btn.connect_clicked(move |_| {
        let _ = sched.cancel(id);
        let _ = rebuild_task_centre_content(&stack_ref, &content_ref, &sched);
        let sched2 = Arc::clone(&sched);
        let stack2 = stack_ref.clone();
        let content2 = content_ref.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(40), move || {
            if stack2.root().is_some() {
                let _ = rebuild_task_centre_content(&stack2, &content2, &sched2);
            }
        });
    });
    btn
}

fn rebuild_task_centre_content(
    stack: &gtk::Stack,
    content: &gtk::Box,
    scheduler: &Arc<ExecutionScheduler>,
) -> Option<gtk::Button> {
    while let Some(child) = content.first_child() {
        content.remove(&child);
    }

    let snap = scheduler.snapshot();
    if snap.tasks.is_empty() {
        stack.set_visible_child_name("empty");
        return None;
    }
    stack.set_visible_child_name("list");

    let group = adw::PreferencesGroup::builder()
        .title("Scheduled and Active Operations")
        .build();
    let visible_tasks: Vec<_> = snap.tasks.iter().rev().take(20).collect();
    let views = TaskCentreViews {
        stack,
        content,
        scheduler,
    };
    let mut first_cancel: Option<gtk::Button> = None;
    for (idx, task) in visible_tasks.iter().enumerate() {
        let has_cancellable_after = visible_tasks[idx + 1..].iter().any(|t| {
            !t.state.is_terminal() && t.state != TaskState::RunningNonInterruptible && t.cancellable
        });
        let candidate = append_task_centre_row(&group, &views, task, has_cancellable_after);
        if first_cancel.is_none() {
            first_cancel = candidate;
        }
    }
    content.append(&group);
    first_cancel
}

/// Maps a [`rpmx_core::scheduler::ConfirmPlan`] action string to a verb label and destructive flag.
#[must_use]
pub fn confirmation_action_style(action: &str) -> (&'static str, bool) {
    match action.trim().to_ascii_lowercase().as_str() {
        "remove" | "sources-remove" | "source-remove" => ("Remove", true),
        "rollback" => ("Roll Back", true),
        "install" => ("Install", false),
        "update" => ("Update", false),
        "upgrade" => ("Upgrade", false),
        "sources-add" | "source-add" => ("Add Source", false),
        "sources-disable" | "source-disable" => ("Disable", false),
        _ => ("Apply", false),
    }
}

fn build_confirm_dialog_chrome() -> (adw::Dialog, adw::ToolbarView, gtk::Box, gtk::Box, gtk::Box) {
    let dialog = adw::Dialog::builder()
        .title("Review Transaction")
        .content_width(500)
        .content_height(460)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
    toolbar.set_bottom_bar_style(adw::ToolbarStyle::Raised);
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .build();
    let header_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(16)
        .margin_bottom(4)
        .margin_start(16)
        .margin_end(16)
        .build();
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(8)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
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

    let scrolled = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&body)
        .build();
    outer.append(&scrolled);
    toolbar.set_content(Some(&outer));
    toolbar.add_bottom_bar(&actions);
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn format_change_action_verb(action: &str) -> String {
    let trimmed = action.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "rollback" => "Roll Back".to_owned(),
        "sources-add" | "source-add" => "Add Source".to_owned(),
        "sources-remove" | "source-remove" => "Remove Source".to_owned(),
        "sources-enable" | "source-enable" => "Enable Source".to_owned(),
        "sources-disable" | "source-disable" => "Disable Source".to_owned(),
        _ => trimmed
            .split(['-', '_', ' '])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut chars = w.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn confirmation_scope_labels(source: &str) -> [&'static str; 2] {
    if source.trim().eq_ignore_ascii_case("flatpak") {
        ["User", "System (Administrator)"]
    } else {
        ["User (~/.local)", "System (/usr/local)"]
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
    if !draft.plan.changes.is_empty() {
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
}

fn append_delta_group(body: &gtk::Box, delta: &PlanDelta) {
    let delta_group = adw::PreferencesGroup::builder()
        .title("Transaction Plan Updated Before Commit")
        .description("System state changed while queued; confirm the updated changes below.")
        .build();
    for ch in &delta.added {
        let row = adw::ActionRow::builder()
            .title(format!(
                "+ {} {}",
                format_change_action_verb(&ch.action),
                ch.name
            ))
            .subtitle(ch.version.as_deref().unwrap_or("latest"))
            .use_markup(false)
            .build();
        row.set_focusable(false);
        delta_group.add(&row);
    }
    for ch in &delta.removed {
        let row = adw::ActionRow::builder()
            .title(format!(
                "- {} {}",
                format_change_action_verb(&ch.action),
                ch.name
            ))
            .use_markup(false)
            .build();
        row.set_focusable(false);
        delta_group.add(&row);
    }
    for (old, new) in &delta.version_changed {
        let row = adw::ActionRow::builder()
            .title(format!("~ {}", new.name))
            .subtitle(format!(
                "{} → {}",
                old.version.as_deref().unwrap_or("?"),
                new.version.as_deref().unwrap_or("?")
            ))
            .use_markup(false)
            .build();
        row.set_focusable(false);
        delta_group.add(&row);
    }
    if delta.elevation_changed {
        let row = adw::ActionRow::builder()
            .title("Privilege Requirement Updated")
            .subtitle("Administrator authorization requirement changed since initial plan.")
            .use_markup(false)
            .build();
        row.set_focusable(false);
        delta_group.add(&row);
    }
    if delta.reboot_changed {
        let row = adw::ActionRow::builder()
            .title("System Restart Requirement Updated")
            .subtitle("Staged reboot requirement changed since initial plan.")
            .use_markup(false)
            .build();
        row.set_focusable(false);
        delta_group.add(&row);
    }
    body.append(&delta_group);
}

fn sync_delete_data_row_state(sw: &adw::SwitchRow, can_delete: bool, source: &str) {
    let active_sub = if source.trim().eq_ignore_ascii_case("flatpak") {
        "Deletes this app’s sandbox under ~/.var/app/. Rollback cannot restore this data."
    } else if source.trim().eq_ignore_ascii_case("appimage") {
        "Deletes app data, cache and portable home and config folders. Rollback cannot restore this data."
    } else {
        "Deletes matching XDG data and cache folders. Rollback cannot restore this data."
    };
    let disabled_sub = "Only available for user installations. System-wide app data is preserved.";
    let msg = if can_delete { active_sub } else { disabled_sub };
    if !can_delete && sw.is_active() {
        sw.set_active(false);
    }
    sw.set_sensitive(can_delete);
    sw.set_subtitle(msg);
    sw.set_tooltip_text(Some(msg));
    sw.upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Description(msg)]);
}

fn build_delete_data_switch(
    draft: &ConfirmationDraft,
    state: &Rc<RefCell<ConfirmationDraft>>,
) -> Option<adw::SwitchRow> {
    if !draft.supports_delete_data() {
        return None;
    }
    let sw = adw::SwitchRow::builder()
        .title("Also remove application data and cache")
        .active(false)
        .use_markup(false)
        .build();
    sw.add_css_class("rpmx-option-row");
    sw.add_css_class("rpmx-switch-row");
    sw.set_widget_name("confirm-delete-data-switch");
    sync_delete_data_row_state(&sw, draft.can_delete_data(), &draft.plan.source);
    let st_ref = Rc::clone(state);
    sw.connect_active_notify(move |row| {
        st_ref.borrow_mut().set_delete_data(row.is_active());
    });
    Some(sw)
}

fn append_confirm_scope_combo(
    opts_group: &adw::PreferencesGroup,
    header: &adw::ActionRow,
    draft: &ConfirmationDraft,
    state: &Rc<RefCell<ConfirmationDraft>>,
    delete_sw: Option<&adw::SwitchRow>,
) {
    if !draft.allow_scope_choice {
        return;
    }
    let scope_labels = confirmation_scope_labels(&draft.plan.source);
    let model = gtk::StringList::new(&scope_labels);
    let combo = adw::ComboRow::builder()
        .title("Transaction Scope")
        .subtitle("Configured to ask per transaction")
        .model(&model)
        .build();
    if draft.selected_scope == Some(ScopeChoice::System) {
        combo.set_selected(1);
    }
    let st_ref = Rc::clone(state);
    let sw_opt = delete_sw.cloned();
    let hdr_ref = header.clone();
    let src_owned = draft.plan.source.clone();
    combo.connect_selected_notify(move |c| {
        let scope = if c.selected() == 1 {
            ScopeChoice::System
        } else {
            ScopeChoice::User
        };
        let (can_del, subtitle) = {
            let mut st = st_ref.borrow_mut();
            st.set_selected_scope(Some(scope));
            (st.can_delete_data(), st.header_subtitle())
        };
        hdr_ref.set_subtitle(&subtitle);
        if let Some(ref sw) = sw_opt {
            sync_delete_data_row_state(sw, can_del, &src_owned);
        }
    });
    opts_group.add(&combo);
}

fn build_sha_error_widgets() -> (gtk::Label, adw::PreferencesRow) {
    let sha_err_lbl = gtk::Label::new(None);
    sha_err_lbl.add_css_class("error");
    sha_err_lbl.set_halign(gtk::Align::Start);
    sha_err_lbl.set_margin_top(6);
    sha_err_lbl.set_margin_bottom(6);
    sha_err_lbl.set_margin_start(12);
    sha_err_lbl.set_margin_end(12);
    sha_err_lbl.set_wrap(true);
    let sha_err_row = adw::PreferencesRow::builder()
        .activatable(false)
        .focusable(false)
        .visible(false)
        .child(&sha_err_lbl)
        .build();
    (sha_err_lbl, sha_err_row)
}

fn maybe_build_sha_row(
    opts_group: &adw::PreferencesGroup,
    draft: &ConfirmationDraft,
    state: &Rc<RefCell<ConfirmationDraft>>,
    sha_err_lbl: &gtk::Label,
    sha_err_row: &adw::PreferencesRow,
) -> Option<adw::EntryRow> {
    if !draft.plan.source.trim().eq_ignore_ascii_case("tarball")
        || !draft.plan.action.trim().eq_ignore_ascii_case("install")
    {
        return None;
    }
    let sha_row = adw::EntryRow::builder()
        .title(if draft.requires_sha256 {
            "SHA256 Checksum (Required)"
        } else {
            "Optional SHA256 Checksum"
        })
        .build();
    link_entry_error_relation(&sha_row, sha_err_lbl);
    let st_ref = Rc::clone(state);
    let err_r = sha_err_row.clone();
    sha_row.connect_changed(move |entry| {
        st_ref.borrow_mut().sha256_hex = entry.text().to_string();
        entry.remove_css_class("error");
        err_r.set_visible(false);
    });
    opts_group.add(&sha_row);
    opts_group.add(sha_err_row);
    Some(sha_row)
}

fn append_confirmation_options(
    body: &gtk::Box,
    header: &adw::ActionRow,
    draft: &ConfirmationDraft,
    state: &Rc<RefCell<ConfirmationDraft>>,
) -> (gtk::Label, adw::PreferencesRow, Option<adw::EntryRow>) {
    let opts_group = adw::PreferencesGroup::new();
    let delete_sw = build_delete_data_switch(draft, state);
    append_confirm_scope_combo(&opts_group, header, draft, state, delete_sw.as_ref());

    let (sha_err_lbl, sha_err_row) = build_sha_error_widgets();
    let sha_row_out = maybe_build_sha_row(&opts_group, draft, state, &sha_err_lbl, &sha_err_row);
    if let Some(ref sw) = delete_sw {
        opts_group.add(sw);
    }
    if draft.allow_scope_choice || sha_row_out.is_some() || delete_sw.is_some() {
        body.append(&opts_group);
    }
    (sha_err_lbl, sha_err_row, sha_row_out)
}

struct ConfirmActionCtx<'a> {
    dialog: &'a adw::Dialog,
    draft: &'a ConfirmationDraft,
    state: &'a Rc<RefCell<ConfirmationDraft>>,
    sha_err_lbl: gtk::Label,
    sha_err_row: adw::PreferencesRow,
    sha_row: Option<&'a adw::EntryRow>,
    scheduler: &'a Arc<ExecutionScheduler>,
    narrow: bool,
}

struct ConfirmCancelTarget<'a> {
    dialog: &'a adw::Dialog,
    cancel_btn: &'a gtk::Button,
    scheduler: &'a Arc<ExecutionScheduler>,
    tid: TaskId,
}

fn wire_confirm_cancel_handlers(
    target: &ConfirmCancelTarget<'_>,
    resolved: &Rc<Cell<bool>>,
    on_done: &Rc<dyn Fn(bool)>,
) {
    let sched = Arc::clone(target.scheduler);
    let tid = target.tid;
    let res = Rc::clone(resolved);
    let done_cb = Rc::clone(on_done);
    target.dialog.connect_closed(move |_| {
        if !res.replace(true) {
            let _ = sched.cancel(tid);
            done_cb(false);
        }
    });

    let sched = Arc::clone(target.scheduler);
    let dlg = target.dialog.clone();
    let res = Rc::clone(resolved);
    let done_cb = Rc::clone(on_done);
    target.cancel_btn.connect_clicked(move |_| {
        if res.replace(true) {
            return;
        }
        let _ = sched.cancel(tid);
        dlg.close();
        done_cb(false);
    });
}

fn build_confirm_action_buttons(
    draft: &ConfirmationDraft,
    narrow: bool,
) -> (adw::WrapBox, gtk::Button, gtk::Button, bool) {
    let actions = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .build();
    let cancel_btn = gtk::Button::with_label("Cancel");
    cancel_btn.add_css_class("rpmx-btn");
    configure_button_wrap(&cancel_btn, narrow);
    set_button_a11y_label(&cancel_btn, "Cancel transaction", None);
    let (confirm_label, is_destructive) = confirmation_action_style(&draft.plan.action);
    let confirm_btn = gtk::Button::with_label(confirm_label);
    confirm_btn.add_css_class(if is_destructive {
        "destructive-action"
    } else {
        "suggested-action"
    });
    confirm_btn.add_css_class("rpmx-btn");
    configure_button_wrap(&confirm_btn, narrow);
    set_button_a11y_label(&confirm_btn, confirm_label, None);
    confirm_btn.update_property(&[gtk::accessible::Property::Description(&draft.plan.summary)]);
    (actions, cancel_btn, confirm_btn, is_destructive)
}

fn build_confirm_submit_handler(
    ctx: &ConfirmActionCtx<'_>,
    resolved: &Rc<Cell<bool>>,
    on_done: &Rc<dyn Fn(bool)>,
) -> impl Fn() + Clone + 'static {
    let sched = Arc::clone(ctx.scheduler);
    let dlg = ctx.dialog.clone();
    let res = Rc::clone(resolved);
    let done_cb = Rc::clone(on_done);
    let st_ref = Rc::clone(ctx.state);
    let sr = ctx.sha_row.cloned();
    let sha_err_lbl = ctx.sha_err_lbl.clone();
    let sha_err_row = ctx.sha_err_row.clone();
    move || {
        let current = st_ref.borrow();
        match current.validate_before_confirm() {
            Ok(overrides) => {
                if !res.replace(true) {
                    let _ = sched.confirm_with_options(
                        current.task_id,
                        &overrides,
                        current.effective_delete_data(),
                    );
                    dlg.close();
                    done_cb(true);
                }
            }
            Err(msg) => {
                sha_err_lbl.set_text(&msg);
                sha_err_row.set_visible(true);
                if let Some(ref row) = sr {
                    row.add_css_class("error");
                    row.grab_focus();
                }
            }
        }
    }
}

fn build_confirmation_actions<F>(ctx: &ConfirmActionCtx<'_>, on_complete: F) -> adw::WrapBox
where
    F: Fn(bool) + 'static,
{
    let (actions, cancel_btn, confirm_btn, is_destructive) =
        build_confirm_action_buttons(ctx.draft, ctx.narrow);
    let resolved = Rc::new(Cell::new(false));
    let on_done: Rc<dyn Fn(bool)> = Rc::new(on_complete);
    wire_confirm_cancel_handlers(
        &ConfirmCancelTarget {
            dialog: ctx.dialog,
            cancel_btn: &cancel_btn,
            scheduler: ctx.scheduler,
            tid: ctx.draft.task_id,
        },
        &resolved,
        &on_done,
    );
    let submit_confirm = build_confirm_submit_handler(ctx, &resolved, &on_done);
    let sub = submit_confirm.clone();
    confirm_btn.connect_clicked(move |_| sub());
    if let Some(row) = ctx.sha_row {
        row.connect_entry_activated(move |_| submit_confirm());
    }
    actions.append(&cancel_btn);
    actions.append(&confirm_btn);
    if !is_destructive {
        ctx.dialog.set_default_widget(Some(&confirm_btn));
    }
    actions
}

const KNOWN_PROVIDERS: [(&str, &str, &str); 9] = [
    (
        "native",
        "System Native Packages",
        "DNF, DNF5, Zypper, or Atomic host backend",
    ),
    (
        "flatpak",
        "Flatpak",
        "Flathub and configured Flatpak remotes",
    ),
    (
        "homebrew",
        "Homebrew (Linuxbrew)",
        "User-scoped Linux CLI formulae on Fedora and openSUSE",
    ),
    (
        "copr",
        "Fedora COPR",
        "Community COPR repositories on Fedora",
    ),
    (
        "obs",
        "openSUSE OBS",
        "Open Build Service repositories on openSUSE",
    ),
    (
        "appimage",
        "AppImage",
        "Standalone desktop AppImage bundles",
    ),
    (
        "tarball",
        "Prebuilt Tarballs",
        "Verified archive binaries installed cleanly",
    ),
    (
        "cargo-binstall",
        "Cargo Binaries (crates.io)",
        "User-scoped Rust CLI tools via cargo-binstall",
    ),
    (
        "github-releases",
        "GitHub Releases",
        "Verified user-scoped Linux release archives and AppImages",
    ),
];

fn show_pref_toast(dialog: &adw::PreferencesDialog, msg: &str) {
    let toast = adw::Toast::new(msg);
    toast.set_use_markup(false);
    dialog.add_toast(toast);
}

struct PrefState {
    cfg: RpmxConfig,
    distro: Option<DistroInfo>,
    config_path: Option<PathBuf>,
    syncing: bool,
    on_saved: Rc<dyn Fn(RpmxConfig)>,
    dialog: adw::PreferencesDialog,
}

impl PrefState {
    fn commit(&mut self, mutate: impl FnOnce(&mut RpmxConfig) -> bool) -> bool {
        if self.syncing {
            return false;
        }
        let mut next = self.cfg.clone();
        if !mutate(&mut next) {
            return false;
        }
        let save_res = match self.config_path {
            Some(ref path) => next.save_to(path),
            None => next.save().map(|_| ()),
        };
        match save_res {
            Ok(()) => {
                self.cfg = next.clone();
                (self.on_saved)(next);
                true
            }
            Err(err) => {
                let msg = format!("Could not save configuration: {err}");
                show_pref_toast(&self.dialog, &msg);
                false
            }
        }
    }
}

type PriorityRowList = Rc<RefCell<Vec<(adw::ActionRow, gtk::Button, gtk::Button)>>>;

#[derive(Clone)]
struct PrefControls {
    provider_switches: Vec<(String, adw::SwitchRow)>,
    priority_group: adw::PreferencesGroup,
    priority_rows: PriorityRowList,
    fp_scope: adw::ComboRow,
    tb_scope: adw::ComboRow,
    startup_tab: adw::ComboRow,
    color_scheme: adw::ComboRow,
    theme: adw::ComboRow,
    surface: adw::ComboRow,
    accent_row: adw::ActionRow,
    accent_btn: gtk::ColorDialogButton,
    accent_reset_btn: gtk::Button,
    density: adw::ComboRow,
    browse_suggestions: adw::SwitchRow,
    ai_dir_row: adw::ActionRow,
    ai_reset_btn: gtk::Button,
    ai_desktop: adw::SwitchRow,
    ai_auto: adw::SwitchRow,
    check_on_startup: adw::SwitchRow,
    interval: adw::SpinRow,
    notif: adw::SwitchRow,
    reboot: adw::SwitchRow,
    ignored_group: adw::PreferencesGroup,
    ignored_rows: Rc<RefCell<Vec<adw::ActionRow>>>,
    offline: adw::SwitchRow,
    parallel: adw::SpinRow,
    accel: adw::ComboRow,
    icons: adw::SwitchRow,
    ttl: adw::SpinRow,
    timeout_secs: adw::SpinRow,
    cache_row: adw::ActionRow,
    clear_cache_btn: gtk::Button,
    req_sha: adw::SwitchRow,
    trust_repos: adw::SwitchRow,
    backup: adw::SwitchRow,
    max_bk: adw::SpinRow,
    log_ret: adw::SpinRow,
    log_verb: adw::SwitchRow,
}

impl PrefControls {
    fn sync_from_config(&self, cfg: &RpmxConfig, state: &Rc<RefCell<PrefState>>) {
        let distro = state.borrow().distro.clone();
        state.borrow_mut().syncing = true;
        for (id, sw) in &self.provider_switches {
            sw.set_active(cfg.is_enabled(id));
        }
        rebuild_priority_rows(&self.priority_group, &self.priority_rows, cfg, state, self);
        self.fp_scope
            .set_selected(scope_to_index(cfg.flatpak_scope_setting));
        self.tb_scope
            .set_selected(scope_to_index(cfg.tarball_scope_setting));
        self.startup_tab
            .set_selected(startup_to_index(cfg.ui.startup_tab));
        self.color_scheme
            .set_selected(scheme_to_index(cfg.ui.color_scheme));
        self.theme.set_selected(theme_to_index(cfg.ui.theme));
        self.surface.set_selected(surface_to_index(cfg.ui.surface));
        sync_accent_controls(
            &self.accent_row,
            &self.accent_btn,
            &self.accent_reset_btn,
            cfg,
            distro.as_ref(),
        );
        self.density.set_selected(density_to_index(cfg.ui.density));
        self.browse_suggestions
            .set_active(cfg.ui.browse_suggestions);
        sync_appimage_dir_subtitle(&self.ai_dir_row, &self.ai_reset_btn, cfg);
        self.ai_desktop.set_active(cfg.appimage.desktop_entry);
        self.ai_auto.set_active(cfg.appimage.auto_update);
        self.check_on_startup
            .set_active(cfg.updates.check_on_startup);
        self.interval
            .set_value(f64::from(cfg.updates.check_interval));
        self.notif.set_active(cfg.updates.notifications);
        self.reboot.set_active(cfg.updates.ask_for_reboot);
        rebuild_ignored_rows(&self.ignored_group, &self.ignored_rows, cfg, state, self);
        self.offline.set_active(cfg.offline);
        self.parallel.set_value(f64::from(cfg.downloads.parallel));
        self.accel.set_selected(match cfg.downloads.accelerator {
            DownloadAccelerator::Auto => 0,
            DownloadAccelerator::Curl => 1,
            DownloadAccelerator::Aria2c => 2,
        });
        self.icons.set_active(cfg.downloads.icons);
        self.ttl.set_value(f64::from(cfg.cache_ttl_minutes));
        self.timeout_secs
            .set_value(f64::from(cfg.network.timeout_secs));
        sync_cache_row(&self.cache_row, &self.clear_cache_btn);
        self.req_sha.set_active(cfg.security.require_sha256);
        self.trust_repos
            .set_active(cfg.security.confirm_third_party_repos);
        self.backup.set_active(cfg.rollback.backup_on_overwrite);
        self.max_bk.set_value(f64::from(cfg.rollback.max_backups));
        self.log_ret.set_value(f64::from(cfg.logs.retention));
        self.log_verb.set_active(cfg.logs.verbose);
        state.borrow_mut().syncing = false;
    }
}

/// Presents the searchable instant-apply 4-page `adw::PreferencesDialog`.
pub fn present_preferences_dialog<F>(
    parent: &adw::ApplicationWindow,
    initial_config: &RpmxConfig,
    distro: Option<&DistroInfo>,
    on_saved: F,
) -> adw::PreferencesDialog
where
    F: Fn(RpmxConfig) + 'static,
{
    present_preferences_dialog_with_path(parent, initial_config, distro, None, on_saved)
}

fn assemble_pref_controls(
    src_parts: &SourcesPageParts,
    app_parts: &AppearancePageParts,
    upd_parts: &UpdatesPageParts,
    adv_parts: &AdvPageParts,
) -> PrefControls {
    PrefControls {
        provider_switches: src_parts.provider_switches.clone(),
        priority_group: src_parts.priority_group.clone(),
        priority_rows: Rc::clone(&src_parts.priority_rows),
        fp_scope: upd_parts.widgets.fp_scope.clone(),
        tb_scope: upd_parts.widgets.tb_scope.clone(),
        startup_tab: app_parts.widgets.startup_tab.clone(),
        color_scheme: app_parts.widgets.color_scheme.clone(),
        theme: app_parts.widgets.theme.clone(),
        surface: app_parts.widgets.surface.clone(),
        accent_row: app_parts.widgets.accent_row.clone(),
        accent_btn: app_parts.widgets.accent_btn.clone(),
        accent_reset_btn: app_parts.widgets.accent_reset_btn.clone(),
        density: app_parts.widgets.density.clone(),
        browse_suggestions: app_parts.widgets.browse_suggestions.clone(),
        ai_dir_row: upd_parts.widgets.ai_dir_row.clone(),
        ai_reset_btn: upd_parts.widgets.ai_reset_btn.clone(),
        ai_desktop: upd_parts.widgets.ai_desktop.clone(),
        ai_auto: upd_parts.widgets.ai_auto.clone(),
        check_on_startup: upd_parts.widgets.check_on_startup.clone(),
        interval: upd_parts.widgets.interval.clone(),
        notif: upd_parts.widgets.notif.clone(),
        reboot: upd_parts.widgets.reboot.clone(),
        ignored_group: upd_parts.widgets.ignored_group.clone(),
        ignored_rows: Rc::clone(&upd_parts.widgets.ignored_rows),
        offline: adv_parts.widgets.offline.clone(),
        parallel: adv_parts.widgets.parallel.clone(),
        accel: adv_parts.widgets.accel.clone(),
        icons: adv_parts.widgets.icons.clone(),
        ttl: adv_parts.widgets.ttl.clone(),
        timeout_secs: adv_parts.widgets.timeout_secs.clone(),
        cache_row: adv_parts.widgets.cache_row.clone(),
        clear_cache_btn: adv_parts.widgets.clear_cache_btn.clone(),
        req_sha: adv_parts.widgets.req_sha.clone(),
        trust_repos: adv_parts.widgets.trust_repos.clone(),
        backup: adv_parts.widgets.backup.clone(),
        max_bk: adv_parts.widgets.max_bk.clone(),
        log_ret: adv_parts.widgets.log_ret.clone(),
        log_verb: adv_parts.widgets.log_verb.clone(),
    }
}

fn wire_preferences_dialog(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
    pages: (
        &SourcesPageParts,
        &AppearancePageParts,
        &UpdatesPageParts,
        &AdvPageParts,
    ),
) {
    let (src_parts, app_parts, upd_parts, adv_parts) = pages;
    wire_all_preferences(
        dialog,
        controls,
        state,
        &PrefWiringExtras {
            ai_choose_btn: &upd_parts.widgets.ai_choose_btn,
            ignored_add_entry: &upd_parts.widgets.ignored_add_entry,
            ignored_add_btn: &upd_parts.widgets.ignored_add_btn,
            ignored_err_lbl: &upd_parts.widgets.ignored_err_lbl,
            ignored_err_row: &upd_parts.widgets.ignored_err_row,
            export_btn: &adv_parts.export_btn,
            import_btn: &adv_parts.import_btn,
            resets: [
                (&src_parts.reset_btn, PreferencesPageId::Sources),
                (&app_parts.reset_btn, PreferencesPageId::Appearance),
                (&upd_parts.reset_btn, PreferencesPageId::UpdatesAndBehavior),
                (&adv_parts.reset_btn, PreferencesPageId::Advanced),
            ],
        },
    );
    for page in [
        &src_parts.page,
        &app_parts.page,
        &upd_parts.page,
        &adv_parts.page,
    ] {
        dialog.add(page);
    }
}

/// Presents the searchable instant-apply 4-page `adw::PreferencesDialog` saving to `config_path` when set.
pub fn present_preferences_dialog_with_path<F>(
    parent: &adw::ApplicationWindow,
    initial_config: &RpmxConfig,
    distro: Option<&DistroInfo>,
    config_path: Option<PathBuf>,
    on_saved: F,
) -> adw::PreferencesDialog
where
    F: Fn(RpmxConfig) + 'static,
{
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .search_enabled(true)
        .build();
    let state = Rc::new(RefCell::new(PrefState {
        cfg: initial_config.clone(),
        distro: distro.cloned(),
        config_path,
        syncing: false,
        on_saved: Rc::new(on_saved),
        dialog: dialog.clone(),
    }));
    let narrow = is_narrow_parent(parent);
    let src_parts = build_sources_page(initial_config, distro, narrow);
    let app_parts = build_appearance_page(initial_config, distro, narrow);
    let upd_parts = build_updates_page(initial_config, narrow);
    let adv_parts = build_advanced_page(initial_config, narrow);
    let controls = assemble_pref_controls(&src_parts, &app_parts, &upd_parts, &adv_parts);

    wire_preferences_dialog(
        &dialog,
        &controls,
        &state,
        (&src_parts, &app_parts, &upd_parts, &adv_parts),
    );
    controls.sync_from_config(initial_config, &state);
    connect_preferences_dark_notify(&dialog, &controls, &state);
    dialog.present(Some(parent));
    dialog
}

fn new_named_preferences_page(
    id: &str,
    name: &str,
    title: &str,
    icon_name: &str,
) -> adw::PreferencesPage {
    let _ = adw::PreferencesPage::static_type();
    let xml = format!(r#"<interface><object class="AdwPreferencesPage" id="{id}"/></interface>"#);
    let page: adw::PreferencesPage = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwPreferencesPage builder XML");
    page.set_name(Some(name));
    page.set_title(title);
    page.set_icon_name(Some(icon_name));
    page
}

fn new_named_preferences_group(
    id: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> adw::PreferencesGroup {
    let _ = adw::PreferencesGroup::static_type();
    let xml = format!(r#"<interface><object class="AdwPreferencesGroup" id="{id}"/></interface>"#);
    let grp: adw::PreferencesGroup = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwPreferencesGroup builder XML");
    if let Some(t) = title {
        grp.set_title(t);
    }
    if let Some(d) = description {
        grp.set_description(Some(d));
    }
    grp
}

fn new_named_combo_row(
    id: &str,
    title: &str,
    subtitle: Option<&str>,
    model: &gtk::StringList,
    selected: u32,
) -> adw::ComboRow {
    let _ = adw::ComboRow::static_type();
    let xml = format!(r#"<interface><object class="AdwComboRow" id="{id}"/></interface>"#);
    let row: adw::ComboRow = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwComboRow builder XML");
    row.set_title(title);
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    row.set_model(Some(model));
    row.set_selected(selected);
    row
}

fn named_spin_row(
    meta: (&str, &str, Option<&str>, &str),
    bounds: (f64, f64, f64),
    value: f64,
) -> adw::SpinRow {
    let (id, title, subtitle, a11y_desc) = meta;
    let (min, max, step) = bounds;
    let _ = adw::SpinRow::static_type();
    let xml = format!(r#"<interface><object class="AdwSpinRow" id="{id}"/></interface>"#);
    let row: adw::SpinRow = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwSpinRow builder XML");
    let adj = gtk::Adjustment::new(value, min, max, step, step * 10.0, 0.0);
    row.set_adjustment(Some(&adj));
    row.set_digits(0);
    row.set_title(title);
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    row.set_value(value);
    set_row_a11y_description(&row, a11y_desc);
    row
}

fn build_page_reset_row(
    row_title: &str,
    btn_label: &str,
    narrow: bool,
) -> (adw::ActionRow, gtk::Button) {
    let reset_btn = gtk::Button::with_label(btn_label);
    reset_btn.add_css_class("rpmx-btn");
    reset_btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&reset_btn, narrow);
    let reset_row = adw::ActionRow::builder()
        .title(row_title)
        .title_lines(2)
        .build();
    reset_row.set_focusable(false);
    bind_row_action_button(&reset_row, &reset_btn, btn_label);
    (reset_row, reset_btn)
}

fn build_page_reset_group(
    group_id: &str,
    row_title: &str,
    btn_label: &str,
    narrow: bool,
) -> (adw::PreferencesGroup, gtk::Button) {
    let (reset_row, reset_btn) = build_page_reset_row(row_title, btn_label, narrow);
    let reset_group = new_named_preferences_group(group_id, None, None);
    reset_group.add(&reset_row);
    (reset_group, reset_btn)
}

fn new_named_entry_row(id: &str, title: &str) -> adw::EntryRow {
    let _ = adw::EntryRow::static_type();
    let xml = format!(r#"<interface><object class="AdwEntryRow" id="{id}"/></interface>"#);
    let row: adw::EntryRow = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwEntryRow builder XML");
    row.set_title(title);
    row
}

fn new_named_expander_row(id: &str, title: &str, subtitle: &str) -> adw::ExpanderRow {
    let _ = adw::ExpanderRow::static_type();
    let xml = format!(r#"<interface><object class="AdwExpanderRow" id="{id}"/></interface>"#);
    let row: adw::ExpanderRow = gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid AdwExpanderRow builder XML");
    row.set_title(title);
    row.set_subtitle(subtitle);
    row
}

fn sync_preferences_accent_from_style_manager(
    state: &Rc<RefCell<PrefState>>,
    row: &adw::ActionRow,
    btn: &gtk::ColorDialogButton,
    reset_btn: &gtk::Button,
) {
    let snapshot = {
        let mut guard = state.borrow_mut();
        if guard.syncing {
            return;
        }
        guard.syncing = true;
        (guard.cfg.clone(), guard.distro.clone())
    };
    sync_accent_controls(row, btn, reset_btn, &snapshot.0, snapshot.1.as_ref());
    state.borrow_mut().syncing = false;
}

fn connect_preferences_dark_notify(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    let mgr = adw::StyleManager::default();
    let st_dark = Rc::clone(state);
    let row_dark = controls.accent_row.clone();
    let btn_dark = controls.accent_btn.clone();
    let rst_dark = controls.accent_reset_btn.clone();
    let dark_handler = mgr.connect_dark_notify(move |_| {
        sync_preferences_accent_from_style_manager(&st_dark, &row_dark, &btn_dark, &rst_dark);
    });

    let st_accent = Rc::clone(state);
    let row_accent = controls.accent_row.clone();
    let btn_accent = controls.accent_btn.clone();
    let rst_accent = controls.accent_reset_btn.clone();
    let accent_handler = mgr.connect_accent_color_rgba_notify(move |_| {
        sync_preferences_accent_from_style_manager(
            &st_accent,
            &row_accent,
            &btn_accent,
            &rst_accent,
        );
    });

    let handlers = Rc::new(RefCell::new(Some((dark_handler, accent_handler))));
    dialog.connect_closed(move |_| {
        if let Some((dark_id, accent_id)) = handlers.borrow_mut().take() {
            let mgr = adw::StyleManager::default();
            mgr.disconnect(dark_id);
            mgr.disconnect(accent_id);
        }
    });
}

struct PrefWiringExtras<'a> {
    ai_choose_btn: &'a gtk::Button,
    ignored_add_entry: &'a adw::EntryRow,
    ignored_add_btn: &'a gtk::Button,
    ignored_err_lbl: &'a gtk::Label,
    ignored_err_row: &'a adw::PreferencesRow,
    export_btn: &'a gtk::Button,
    import_btn: &'a gtk::Button,
    resets: [(&'a gtk::Button, PreferencesPageId); 4],
}

fn wire_all_preferences(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
    extras: &PrefWiringExtras<'_>,
) {
    wire_instant_apply(controls, state);
    wire_accent_buttons(
        &controls.accent_btn,
        &controls.accent_reset_btn,
        &controls.accent_row,
        state,
    );
    wire_appimage_folder_buttons(
        dialog,
        extras.ai_choose_btn,
        &controls.ai_reset_btn,
        &controls.ai_dir_row,
        state,
    );
    wire_ignored_add(
        &IgnoredAddCtx {
            entry: extras.ignored_add_entry,
            add_btn: extras.ignored_add_btn,
            err_lbl: extras.ignored_err_lbl,
            err_row: extras.ignored_err_row,
        },
        controls,
        state,
    );
    wire_import_export(
        dialog,
        extras.export_btn,
        extras.import_btn,
        controls,
        state,
    );
    for (btn, page) in extras.resets {
        wire_section_reset(btn, state, controls, page);
    }
}

struct SourcesPageParts {
    page: adw::PreferencesPage,
    provider_switches: Vec<(String, adw::SwitchRow)>,
    priority_group: adw::PreferencesGroup,
    priority_rows: PriorityRowList,
    reset_btn: gtk::Button,
}

/// Builds the `Enabled Sources` preferences group with provider logo prefixes and switches.
fn build_enabled_sources_group(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
) -> (adw::PreferencesGroup, Vec<(String, adw::SwitchRow)>) {
    let prov_group = new_named_preferences_group(
        "pref-grp-providers",
        Some("Enabled Sources"),
        Some("Toggle native, Flatpak, COPR, OBS, AppImage, and tarball backends."),
    );
    let mut switches = Vec::new();
    for (id, title, subtitle) in KNOWN_PROVIDERS {
        let sw = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .active(cfg.is_enabled(id))
            .build();
        sw.add_prefix(&icon_frame(&source_logo_image(id, distro, false)));
        prov_group.add(&sw);
        switches.push((id.to_owned(), sw));
    }
    (prov_group, switches)
}

/// Builds the `Sources` preferences page with provider switches, priority rows, and reset controls.
fn build_sources_page(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> SourcesPageParts {
    let page = new_named_preferences_page(
        "pref-page-sources",
        "sources",
        "Sources",
        "network-server-symbolic",
    );

    let (prov_group, switches) = build_enabled_sources_group(cfg, distro);
    page.add(&prov_group);

    let priority_group = new_named_preferences_group(
        "pref-grp-priority",
        Some("Source Priority Order"),
        Some("Search and default install precedence when no specific source is chosen."),
    );
    page.add(&priority_group);

    let (reset_group, reset_btn) = build_page_reset_group(
        "pref-grp-sources-reset",
        "Restore Source Defaults",
        "Reset Sources to Defaults",
        narrow,
    );
    page.add(&reset_group);

    SourcesPageParts {
        page,
        provider_switches: switches,
        priority_group,
        priority_rows: Rc::new(RefCell::new(Vec::new())),
        reset_btn,
    }
}

fn priority_focus_target(idx: usize, delta: isize, len: usize, committed: bool) -> (usize, bool) {
    let target_idx = if committed {
        idx.checked_add_signed(delta)
            .filter(|&i| i < len)
            .unwrap_or(idx)
    } else {
        idx
    };
    let prefer_up = if delta < 0 {
        target_idx > 0
    } else {
        target_idx + 1 >= len
    };
    (target_idx, prefer_up)
}

fn move_and_focus_priority(
    idx: usize,
    delta: isize,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
) {
    let committed = state
        .borrow_mut()
        .commit(|c| move_source_priority(c, idx, delta));
    let snap = state.borrow().cfg.clone();
    rebuild_priority_rows(
        &controls.priority_group,
        &controls.priority_rows,
        &snap,
        state,
        controls,
    );
    let (target_idx, prefer_up) = priority_focus_target(idx, delta, snap.priority.len(), committed);
    let focus_btn = controls
        .priority_rows
        .borrow()
        .get(target_idx)
        .map(|(_, u, d)| {
            if prefer_up {
                if u.is_sensitive() {
                    u.clone()
                } else {
                    d.clone()
                }
            } else if d.is_sensitive() {
                d.clone()
            } else {
                u.clone()
            }
        });
    if let Some(btn) = focus_btn
        && btn.is_sensitive()
    {
        let _ = btn.grab_focus();
    }
}

/// Rebuilds the `Source Priority Order` rows inside `Preferences` from `cfg` and `state`.
fn rebuild_priority_rows(
    group: &adw::PreferencesGroup,
    rows_ref: &PriorityRowList,
    cfg: &RpmxConfig,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
) {
    for (old, _, _) in rows_ref.borrow_mut().drain(..) {
        group.remove(&old);
    }
    let distro = state.borrow().distro.clone();
    let len = cfg.priority.len();
    for (idx, src_id) in cfg.priority.iter().enumerate() {
        let (row, up, dn) = build_priority_row_shell(idx, len, src_id, distro.as_ref(), false);
        {
            let st = Rc::clone(state);
            let ctrl = controls.clone();
            up.connect_clicked(move |_| move_and_focus_priority(idx, -1, &st, &ctrl));
        }
        {
            let st = Rc::clone(state);
            let ctrl = controls.clone();
            dn.connect_clicked(move |_| move_and_focus_priority(idx, 1, &st, &ctrl));
        }
        group.add(&row);
        rows_ref.borrow_mut().push((row, up, dn));
    }
}

struct AppearancePageParts {
    page: adw::PreferencesPage,
    widgets: AppearanceGroupParts,
    reset_btn: gtk::Button,
}

fn build_appearance_page(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> AppearancePageParts {
    let page = new_named_preferences_page(
        "pref-page-appearance",
        "appearance",
        "Appearance",
        "applications-graphics-symbolic",
    );

    let appear = build_appearance_group(cfg, distro, narrow);
    let (reset_group, reset_btn) = build_page_reset_group(
        "pref-grp-appearance-reset",
        "Restore Appearance Defaults",
        "Reset Appearance to Defaults",
        narrow,
    );

    page.add(&appear.group);
    page.add(&reset_group);
    AppearancePageParts {
        page,
        widgets: appear,
        reset_btn,
    }
}

struct UpdatesWidgets {
    fp_scope: adw::ComboRow,
    tb_scope: adw::ComboRow,
    ai_dir_row: adw::ActionRow,
    ai_choose_btn: gtk::Button,
    ai_reset_btn: gtk::Button,
    ai_desktop: adw::SwitchRow,
    ai_auto: adw::SwitchRow,
    check_on_startup: adw::SwitchRow,
    interval: adw::SpinRow,
    notif: adw::SwitchRow,
    reboot: adw::SwitchRow,
    ignored_group: adw::PreferencesGroup,
    ignored_rows: Rc<RefCell<Vec<adw::ActionRow>>>,
    ignored_add_entry: adw::EntryRow,
    ignored_add_btn: gtk::Button,
    ignored_err_lbl: gtk::Label,
    ignored_err_row: adw::PreferencesRow,
}

struct UpdatesPageParts {
    page: adw::PreferencesPage,
    widgets: UpdatesWidgets,
    reset_btn: gtk::Button,
}

fn build_updates_page(cfg: &RpmxConfig, narrow: bool) -> UpdatesPageParts {
    let page = new_named_preferences_page(
        "pref-page-updates",
        "updates",
        "Updates",
        "software-update-available-symbolic",
    );
    let scopes = build_scopes_appimage_group(cfg, narrow);
    let (upd_group, check_on_startup, interval, notif, reboot) = build_schedule_group(cfg, narrow);
    let (ignored_group, ignored_add_entry, ignored_add_btn, ignored_err_lbl, ignored_err_row) =
        build_ignored_group();
    let (reset_group, reset_btn) = build_page_reset_group(
        "pref-grp-updates-reset",
        "Restore Updates Defaults",
        "Reset Updates to Defaults",
        narrow,
    );
    for grp in [&scopes.group, &upd_group, &ignored_group, &reset_group] {
        page.add(grp);
    }

    UpdatesPageParts {
        page,
        widgets: UpdatesWidgets {
            fp_scope: scopes.fp_scope,
            tb_scope: scopes.tb_scope,
            ai_dir_row: scopes.ai_dir_row,
            ai_choose_btn: scopes.ai_choose_btn,
            ai_reset_btn: scopes.ai_reset_btn,
            ai_desktop: scopes.ai_desktop,
            ai_auto: scopes.ai_auto,
            check_on_startup,
            interval,
            notif,
            reboot,
            ignored_group,
            ignored_rows: Rc::new(RefCell::new(Vec::new())),
            ignored_add_entry,
            ignored_add_btn,
            ignored_err_lbl,
            ignored_err_row,
        },
        reset_btn,
    }
}

struct AppearanceGroupParts {
    group: adw::PreferencesGroup,
    startup_tab: adw::ComboRow,
    color_scheme: adw::ComboRow,
    theme: adw::ComboRow,
    surface: adw::ComboRow,
    accent_row: adw::ActionRow,
    accent_btn: gtk::ColorDialogButton,
    accent_reset_btn: gtk::Button,
    density: adw::ComboRow,
    browse_suggestions: adw::SwitchRow,
}

fn build_accent_override_row(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> (adw::ActionRow, gtk::ColorDialogButton, gtk::Button) {
    let color_dlg = gtk::ColorDialog::builder()
        .title("Custom Accent Color")
        .with_alpha(false)
        .build();
    let accent_btn = gtk::ColorDialogButton::new(Some(color_dlg));
    accent_btn.set_valign(gtk::Align::Center);
    accent_btn.set_tooltip_text(Some("Pick custom accent color"));
    accent_btn.update_property(&[gtk::accessible::Property::Label("Pick custom accent color")]);
    if let Some(inner) = accent_btn.first_child() {
        inner.set_tooltip_text(Some("Pick custom accent color"));
        inner.update_property(&[gtk::accessible::Property::Label("Pick custom accent color")]);
    }
    let accent_reset_btn = gtk::Button::with_label("Default");
    accent_reset_btn.add_css_class("rpmx-btn");
    accent_reset_btn.set_valign(gtk::Align::Center);
    accent_reset_btn.set_tooltip_text(Some("Reset custom accent color to theme default"));
    let accent_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    configure_row_suffix_button(&accent_reset_btn, narrow);
    accent_box.append(&accent_btn);
    accent_box.append(&accent_reset_btn);
    let accent_row = adw::ActionRow::builder()
        .title("Custom Accent Color")
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    accent_row.set_focusable(false);
    accent_row.add_suffix(&accent_box);
    set_button_a11y_label(
        &accent_reset_btn,
        "Reset custom accent color to theme default",
        Some(accent_row.upcast_ref()),
    );
    sync_accent_controls(&accent_row, &accent_btn, &accent_reset_btn, cfg, distro);
    (accent_row, accent_btn, accent_reset_btn)
}

fn build_palette_and_surface_combos(cfg: &RpmxConfig) -> (adw::ComboRow, adw::ComboRow) {
    let theme = new_named_combo_row(
        "pref-theme",
        "Theme",
        Some("Follow host GTK4/Libadwaita theme by default, or pick a built-in palette"),
        &gtk::StringList::new(&[
            "System (Host Theme)",
            "Distro Auto",
            "Cobalt Blue",
            "openSUSE Sage",
            "Nord Frost",
            "Catppuccin Mauve",
            "Sunset Amber",
            "Graphite Mono",
        ]),
        theme_to_index(cfg.ui.theme),
    );
    set_row_a11y_description(&theme, "Select host system theme or built-in color palette");
    let surface = new_named_combo_row(
        "pref-surface-style",
        "Surface Style",
        Some("Subtle tonal washes or vivid tinted surfaces across sidebars and cards"),
        &gtk::StringList::new(&["Subtle Tonal", "Vivid Tinted"]),
        surface_to_index(cfg.ui.surface),
    );
    set_row_a11y_description(
        &surface,
        "Select subtle tonal or vivid tinted surface style",
    );
    (theme, surface)
}

fn build_appearance_theme_combos(
    cfg: &RpmxConfig,
) -> (adw::ComboRow, adw::ComboRow, adw::ComboRow, adw::ComboRow) {
    let startup_tab = new_named_combo_row(
        "pref-startup-tab",
        "Startup Tab",
        None,
        &gtk::StringList::new(&["Dashboard", "Browse", "Installed", "Updates"]),
        startup_to_index(cfg.ui.startup_tab),
    );
    set_row_a11y_description(
        &startup_tab,
        "Select initial view opened when YAPA launches",
    );
    let color_scheme = new_named_combo_row(
        "pref-color-scheme",
        "Color Scheme",
        None,
        &gtk::StringList::new(&["System", "Light", "Dark"]),
        scheme_to_index(cfg.ui.color_scheme),
    );
    set_row_a11y_description(&color_scheme, "Select system, light, or dark color scheme");
    let (theme, surface) = build_palette_and_surface_combos(cfg);
    (startup_tab, color_scheme, theme, surface)
}

fn build_appearance_group(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> AppearanceGroupParts {
    let group =
        new_named_preferences_group("pref-grp-appearance", Some("Appearance and Startup"), None);
    let (startup_tab, color_scheme, theme, surface) = build_appearance_theme_combos(cfg);
    let (accent_row, accent_btn, accent_reset_btn) = build_accent_override_row(cfg, distro, narrow);
    let density = new_named_combo_row(
        "pref-layout-density",
        "Layout Density",
        None,
        &gtk::StringList::new(&["Comfortable", "Compact"]),
        density_to_index(cfg.ui.density),
    );
    set_row_a11y_description(&density, "Select comfortable or compact list spacing");
    let browse_suggestions = adw::SwitchRow::builder()
        .title("Day-1 Category Suggestions")
        .subtitle("Show local AppStream category chips on Browse before searching")
        .active(cfg.ui.browse_suggestions)
        .build();
    for row in [
        startup_tab.upcast_ref::<gtk::Widget>(),
        color_scheme.upcast_ref(),
        theme.upcast_ref(),
        surface.upcast_ref(),
        accent_row.upcast_ref(),
        density.upcast_ref(),
        browse_suggestions.upcast_ref(),
    ] {
        group.add(row);
    }
    AppearanceGroupParts {
        group,
        startup_tab,
        color_scheme,
        theme,
        surface,
        accent_row,
        accent_btn,
        accent_reset_btn,
        density,
        browse_suggestions,
    }
}

struct ScopeAppImageGroupParts {
    group: adw::PreferencesGroup,
    fp_scope: adw::ComboRow,
    tb_scope: adw::ComboRow,
    ai_dir_row: adw::ActionRow,
    ai_choose_btn: gtk::Button,
    ai_reset_btn: gtk::Button,
    ai_desktop: adw::SwitchRow,
    ai_auto: adw::SwitchRow,
}

fn build_appimage_folder_row(
    cfg: &RpmxConfig,
    narrow: bool,
) -> (adw::ActionRow, gtk::Button, gtk::Button) {
    let ai_dir_row = adw::ActionRow::builder()
        .title("AppImage Folder")
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    ai_dir_row.set_focusable(false);
    let ai_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    let ai_choose_btn = gtk::Button::with_label("Choose Folder…");
    ai_choose_btn.add_css_class("rpmx-btn");
    configure_row_suffix_button(&ai_choose_btn, narrow);
    set_button_a11y_label(
        &ai_choose_btn,
        "Choose AppImage storage folder",
        Some(ai_dir_row.upcast_ref()),
    );
    let ai_reset_btn = gtk::Button::with_label("Default");
    ai_reset_btn.add_css_class("rpmx-btn");
    configure_row_suffix_button(&ai_reset_btn, narrow);
    ai_reset_btn.set_tooltip_text(Some("Reset AppImage folder to default"));
    set_button_a11y_label(
        &ai_reset_btn,
        "Reset AppImage folder to default",
        Some(ai_dir_row.upcast_ref()),
    );
    sync_appimage_dir_subtitle(&ai_dir_row, &ai_reset_btn, cfg);
    ai_box.append(&ai_choose_btn);
    ai_box.append(&ai_reset_btn);
    ai_dir_row.add_suffix(&ai_box);
    (ai_dir_row, ai_choose_btn, ai_reset_btn)
}

fn build_scope_combos(cfg: &RpmxConfig) -> (adw::ComboRow, adw::ComboRow) {
    let fp_scope = new_named_combo_row(
        "pref-flatpak-scope",
        "Flatpak Scope",
        None,
        &gtk::StringList::new(&["User", "System", "Ask Every Time"]),
        scope_to_index(cfg.flatpak_scope_setting),
    );
    set_row_a11y_description(
        &fp_scope,
        "Select user, system, or per-transaction Flatpak scope",
    );
    let tb_scope = new_named_combo_row(
        "pref-tarball-scope",
        "Tarball Scope",
        None,
        &gtk::StringList::new(&["User (~/.local)", "System (/usr/local)", "Ask Every Time"]),
        scope_to_index(cfg.tarball_scope_setting),
    );
    set_row_a11y_description(
        &tb_scope,
        "Select user, system, or per-transaction tarball scope",
    );
    (fp_scope, tb_scope)
}

fn build_scopes_appimage_group(cfg: &RpmxConfig, narrow: bool) -> ScopeAppImageGroupParts {
    let scope_group = new_named_preferences_group(
        "pref-grp-scopes",
        Some("Scopes and AppImage Integration"),
        None,
    );
    let (fp_scope, tb_scope) = build_scope_combos(cfg);
    let (ai_dir_row, ai_choose_btn, ai_reset_btn) = build_appimage_folder_row(cfg, narrow);
    let ai_desktop = adw::SwitchRow::builder()
        .title("Create AppImage Desktop Shortcuts")
        .active(cfg.appimage.desktop_entry)
        .build();
    let ai_auto = adw::SwitchRow::builder()
        .title("Use AppImageUpdate Delta Updates")
        .active(cfg.appimage.auto_update)
        .build();
    for row in [
        fp_scope.upcast_ref::<gtk::Widget>(),
        tb_scope.upcast_ref(),
        ai_dir_row.upcast_ref(),
        ai_desktop.upcast_ref(),
        ai_auto.upcast_ref(),
    ] {
        scope_group.add(row);
    }
    ScopeAppImageGroupParts {
        group: scope_group,
        fp_scope,
        tb_scope,
        ai_dir_row,
        ai_choose_btn,
        ai_reset_btn,
        ai_desktop,
        ai_auto,
    }
}

fn build_schedule_group(
    cfg: &RpmxConfig,
    narrow: bool,
) -> (
    adw::PreferencesGroup,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SwitchRow,
    adw::SwitchRow,
) {
    let upd_group = new_named_preferences_group(
        "pref-grp-schedule",
        Some("Update Schedule and Notifications"),
        None,
    );
    let check_on_startup = adw::SwitchRow::builder()
        .title("Check Updates on Launch")
        .subtitle("Refresh updates automatically on startup when cached results expire")
        .active(cfg.updates.check_on_startup)
        .build();
    let interval = named_spin_row(
        (
            "pref-check-interval",
            "Check Interval (minutes)",
            Some("0 disables background checks; background timers require at least 15 minutes"),
            "Configure background update check interval in minutes",
        ),
        (0.0, 10080.0, 30.0),
        f64::from(cfg.updates.check_interval),
    );
    let notif = adw::SwitchRow::builder()
        .title("Desktop Update Notifications")
        .active(cfg.updates.notifications)
        .build();
    let reboot = adw::SwitchRow::builder()
        .title("Highlight Reboot Prompts")
        .active(cfg.updates.ask_for_reboot)
        .build();
    let systemd_row = build_timer_row_with_wrap(&interval, narrow);
    for row in [
        check_on_startup.upcast_ref::<gtk::Widget>(),
        interval.upcast_ref(),
        notif.upcast_ref(),
        reboot.upcast_ref(),
        systemd_row.upcast_ref(),
    ] {
        upd_group.add(row);
    }
    (upd_group, check_on_startup, interval, notif, reboot)
}

fn build_ignored_group() -> (
    adw::PreferencesGroup,
    adw::EntryRow,
    gtk::Button,
    gtk::Label,
    adw::PreferencesRow,
) {
    let ignored_group = new_named_preferences_group(
        "pref-grp-ignored",
        Some("Ignored Packages"),
        Some("Packages suppressed from pending update prompts."),
    );
    let ignored_add_entry = new_named_entry_row("pref-ignored-entry", "Add Package Name to Ignore");
    let ignored_add_btn = gtk::Button::with_label("Add");
    ignored_add_btn.add_css_class("rpmx-btn");
    ignored_add_btn.set_valign(gtk::Align::Center);
    set_button_a11y_label(
        &ignored_add_btn,
        "Add package to ignored updates",
        Some(ignored_add_entry.upcast_ref()),
    );
    ignored_add_entry.add_suffix(&ignored_add_btn);
    let ignored_err_lbl = gtk::Label::new(None);
    ignored_err_lbl.add_css_class("error");
    ignored_err_lbl.set_halign(gtk::Align::Start);
    ignored_err_lbl.set_margin_top(6);
    ignored_err_lbl.set_margin_bottom(6);
    ignored_err_lbl.set_margin_start(12);
    ignored_err_lbl.set_margin_end(12);
    ignored_err_lbl.set_wrap(true);
    ignored_err_lbl.set_selectable(true);
    let ignored_err_row = adw::PreferencesRow::builder()
        .activatable(false)
        .focusable(false)
        .visible(false)
        .child(&ignored_err_lbl)
        .build();
    link_entry_error_relation(&ignored_add_entry, &ignored_err_lbl);
    ignored_group.add(&ignored_add_entry);
    ignored_group.add(&ignored_err_row);
    (
        ignored_group,
        ignored_add_entry,
        ignored_add_btn,
        ignored_err_lbl,
        ignored_err_row,
    )
}

fn rebuild_ignored_rows(
    group: &adw::PreferencesGroup,
    rows_ref: &Rc<RefCell<Vec<adw::ActionRow>>>,
    cfg: &RpmxConfig,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
) {
    for old in rows_ref.borrow_mut().drain(..) {
        group.remove(&old);
    }
    if cfg.updates.ignored.is_empty() {
        let empty = adw::ActionRow::builder()
            .title("No Ignored Packages")
            .subtitle("Use Ignore on any update or add a package name above.")
            .use_markup(false)
            .build();
        empty.set_focusable(false);
        group.add(&empty);
        rows_ref.borrow_mut().push(empty);
        return;
    }
    for pkg in &cfg.updates.ignored {
        let pkg_owned = pkg.clone();
        let row = adw::ActionRow::builder()
            .title(pkg)
            .use_markup(false)
            .build();
        row.set_focusable(false);
        let unignore_btn = gtk::Button::with_label("Un-ignore");
        unignore_btn.add_css_class("rpmx-btn");
        unignore_btn.set_valign(gtk::Align::Center);
        let st = Rc::clone(state);
        let ctrl = controls.clone();
        unignore_btn.connect_clicked(move |_| {
            st.borrow_mut()
                .commit(|c| unignore_update_package(c, &pkg_owned));
            let snap = st.borrow().cfg.clone();
            rebuild_ignored_rows(&ctrl.ignored_group, &ctrl.ignored_rows, &snap, &st, &ctrl);
        });
        bind_row_action_button(&row, &unignore_btn, &format!("Un-ignore {pkg}"));
        group.add(&row);
        rows_ref.borrow_mut().push(row);
    }
}

fn sync_appimage_dir_subtitle(row: &adw::ActionRow, reset_btn: &gtk::Button, cfg: &RpmxConfig) {
    let custom = cfg.appimage.dir.as_deref().filter(|s| !s.trim().is_empty());
    let sub = custom.map_or_else(
        || "~/.local/share/rpmx/appimages (Default)".to_owned(),
        ToOwned::to_owned,
    );
    row.set_subtitle(&sub);
    reset_btn.set_sensitive(custom.is_some());
}

/// Updates the Preferences `systemd --user` timer row subtitle and button availability.
pub fn apply_timer_ui_status(
    row: &adw::ActionRow,
    install_btn: &gtk::Button,
    disable_btn: &gtk::Button,
    remove_btn: &gtk::Button,
    res: &Result<TimerStatus, String>,
    fallback_status: Option<&TimerStatus>,
) {
    let narrow = install_btn.has_css_class("rpmx-narrow-wrap");
    match res {
        Ok(TimerStatus::Enabled) => {
            row.set_subtitle("Active — checks periodically in the background");
            install_btn.set_label("Update Interval");
            configure_row_suffix_button(install_btn, narrow);
            set_button_a11y_label(
                install_btn,
                "Update background timer interval",
                Some(row.upcast_ref()),
            );
            install_btn.set_sensitive(true);
            disable_btn.set_sensitive(true);
            remove_btn.set_sensitive(true);
        }
        Ok(TimerStatus::Disabled) => {
            row.set_subtitle("Installed but disabled");
            install_btn.set_label("Enable Timer");
            configure_row_suffix_button(install_btn, narrow);
            set_button_a11y_label(
                install_btn,
                "Enable background update timer",
                Some(row.upcast_ref()),
            );
            install_btn.set_sensitive(true);
            disable_btn.set_sensitive(false);
            remove_btn.set_sensitive(true);
        }
        Ok(TimerStatus::NotInstalled) => {
            row.set_subtitle("Not installed (opt-in background timer)");
            install_btn.set_label("Enable Timer");
            configure_row_suffix_button(install_btn, narrow);
            set_button_a11y_label(
                install_btn,
                "Enable background update timer",
                Some(row.upcast_ref()),
            );
            install_btn.set_sensitive(true);
            disable_btn.set_sensitive(false);
            remove_btn.set_sensitive(false);
        }
        Ok(TimerStatus::Unsupported(reason)) => {
            row.set_subtitle(reason);
            install_btn.set_sensitive(false);
            disable_btn.set_sensitive(false);
            remove_btn.set_sensitive(false);
        }
        Err(reason) => {
            if let Some(live) = fallback_status {
                apply_timer_ui_status(
                    row,
                    install_btn,
                    disable_btn,
                    remove_btn,
                    &Ok(live.clone()),
                    None,
                );
            } else {
                install_btn.set_sensitive(true);
                disable_btn.set_sensitive(false);
                remove_btn.set_sensitive(false);
            }
            // Keep explicit systemctl stderr error visible after syncing controls.
            row.set_subtitle(reason);
        }
    }
}

/// Builds the Preferences timer control row (exposed for GTK widget verification).
#[must_use]
pub fn build_timer_row(interval: &adw::SpinRow) -> adw::ActionRow {
    build_timer_row_with_wrap(interval, false)
}

fn build_timer_action_buttons(
    row: &adw::ActionRow,
    narrow: bool,
) -> (gtk::Box, gtk::Button, gtk::Button, gtk::Button) {
    let timer_btns = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    let timer_sub_btns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .build();
    let make_btn = |label: &str, a11y: &str| {
        let btn = gtk::Button::with_label(label);
        configure_row_suffix_button(&btn, narrow);
        set_button_a11y_label(&btn, a11y, Some(row.upcast_ref()));
        btn.add_css_class("rpmx-btn");
        btn.set_sensitive(false);
        btn
    };
    let install_btn = make_btn("Enable Timer", "Enable background update timer");
    let disable_btn = make_btn("Disable", "Disable background update timer");
    let remove_btn = make_btn("Remove", "Remove background update timer");
    remove_btn.add_css_class("destructive-action");
    timer_btns.append(&install_btn);
    timer_sub_btns.append(&disable_btn);
    timer_sub_btns.append(&remove_btn);
    timer_btns.append(&timer_sub_btns);
    (timer_btns, install_btn, disable_btn, remove_btn)
}

fn build_timer_row_with_wrap(interval: &adw::SpinRow, narrow: bool) -> adw::ActionRow {
    let systemd_row = adw::ActionRow::builder()
        .title("Background Update Check Timer")
        .title_lines(2)
        .subtitle("Checking timer availability…")
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    systemd_row.set_focusable(false);
    let (timer_btns, install_btn, disable_btn, remove_btn) =
        build_timer_action_buttons(&systemd_row, narrow);
    systemd_row.add_suffix(&timer_btns);

    let sync_timer_ui = {
        let row_ref = systemd_row.clone();
        let (ib, db, rb) = (install_btn.clone(), disable_btn.clone(), remove_btn.clone());
        move |res: Result<TimerStatus, String>, fallback: Option<TimerStatus>| {
            apply_timer_ui_status(&row_ref, &ib, &db, &rb, &res, fallback.as_ref());
        }
    };
    let sync_init = sync_timer_ui.clone();
    glib::MainContext::default().spawn_local(async move {
        if let Ok(st) = gio::spawn_blocking(query_timer_status).await {
            sync_init(Ok(st), None);
        }
    });
    for (trigger, kind) in [
        (&install_btn, TimerActionKind::Install),
        (&disable_btn, TimerActionKind::Disable),
        (&remove_btn, TimerActionKind::Remove),
    ] {
        wire_timer_action(
            &TimerActionCtx {
                trigger,
                interval,
                row: &systemd_row,
                install_btn: &install_btn,
                disable_btn: &disable_btn,
                remove_btn: &remove_btn,
                kind,
            },
            sync_timer_ui.clone(),
        );
    }
    systemd_row
}

struct AdvWidgets {
    offline: adw::SwitchRow,
    parallel: adw::SpinRow,
    accel: adw::ComboRow,
    icons: adw::SwitchRow,
    ttl: adw::SpinRow,
    timeout_secs: adw::SpinRow,
    cache_row: adw::ActionRow,
    clear_cache_btn: gtk::Button,
    req_sha: adw::SwitchRow,
    trust_repos: adw::SwitchRow,
    backup: adw::SwitchRow,
    max_bk: adw::SpinRow,
    log_ret: adw::SpinRow,
    log_verb: adw::SwitchRow,
}

struct SecurityExpanderWidgets {
    expander: adw::ExpanderRow,
    req_sha: adw::SwitchRow,
    trust_repos: adw::SwitchRow,
    backup: adw::SwitchRow,
    max_bk: adw::SpinRow,
    log_ret: adw::SpinRow,
    log_verb: adw::SwitchRow,
}

struct AdvPageParts {
    page: adw::PreferencesPage,
    widgets: AdvWidgets,
    reset_btn: gtk::Button,
    export_btn: gtk::Button,
    import_btn: gtk::Button,
}

fn build_cache_action_row(narrow: bool) -> (adw::ActionRow, gtk::Button) {
    let cache_row = adw::ActionRow::builder()
        .title("Local Metadata & Icon Cache")
        .subtitle(format_cache_subtitle())
        .use_markup(false)
        .build();
    cache_row.set_focusable(false);
    let clear_btn = gtk::Button::with_label("Clear Cache");
    clear_btn.add_css_class("rpmx-btn");
    clear_btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&clear_btn, narrow);
    sync_cache_row(&cache_row, &clear_btn);
    {
        let cr = cache_row.clone();
        clear_btn.connect_clicked(move |b| match clear_local_caches() {
            Ok(()) => {
                sync_cache_row(&cr, b);
                b.set_label("Cleared");
                set_button_a11y_label(b, "Local cache cleared", Some(cr.upcast_ref()));
                b.set_sensitive(false);
            }
            Err(err) => cr.set_subtitle(&err),
        });
    }
    bind_row_action_button(
        &cache_row,
        &clear_btn,
        "Clear local metadata and icon cache",
    );
    (cache_row, clear_btn)
}

fn build_network_cache_timeout_rows(
    cfg: &RpmxConfig,
) -> (adw::SwitchRow, adw::SpinRow, adw::SpinRow) {
    let icons = adw::SwitchRow::builder()
        .title("Allow Remote HTTPS Icon Downloads")
        .active(cfg.downloads.icons)
        .build();
    let ttl = named_spin_row(
        (
            "pref-cache-ttl",
            "Metadata Cache Lifetime (minutes)",
            None,
            "Configure local metadata cache lifetime in minutes",
        ),
        (0.0, 10080.0, 15.0),
        f64::from(cfg.cache_ttl_minutes),
    );
    let timeout_secs = named_spin_row(
        (
            "pref-command-timeout",
            "Command Timeout (seconds)",
            None,
            "Configure subprocess execution timeout in seconds",
        ),
        (5.0, 3600.0, 5.0),
        f64::from(cfg.network.timeout_secs),
    );
    (icons, ttl, timeout_secs)
}

fn build_network_download_rows(
    cfg: &RpmxConfig,
) -> (
    adw::SwitchRow,
    adw::SpinRow,
    adw::ComboRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SpinRow,
) {
    let offline = adw::SwitchRow::builder()
        .title("Offline Mode")
        .active(cfg.offline)
        .build();
    let parallel = named_spin_row(
        (
            "pref-parallel-downloads",
            "Parallel Downloads",
            None,
            "Configure maximum concurrent package downloads",
        ),
        (1.0, 20.0, 1.0),
        f64::from(cfg.downloads.parallel),
    );
    let accel = new_named_combo_row(
        "pref-download-accel",
        "Download Accelerator",
        None,
        &gtk::StringList::new(&["Automatic", "curl", "aria2c"]),
        match cfg.downloads.accelerator {
            DownloadAccelerator::Auto => 0,
            DownloadAccelerator::Curl => 1,
            DownloadAccelerator::Aria2c => 2,
        },
    );
    set_row_a11y_description(&accel, "Select archive download backend");
    let (icons, ttl, timeout_secs) = build_network_cache_timeout_rows(cfg);
    (offline, parallel, accel, icons, ttl, timeout_secs)
}

fn build_network_cache_group(
    cfg: &RpmxConfig,
    narrow: bool,
) -> (adw::PreferencesGroup, AdvWidgets) {
    let group = new_named_preferences_group(
        "pref-grp-network",
        Some("Network, Parallel Downloads, and Cache"),
        None,
    );
    let (offline, parallel, accel, icons, ttl, timeout_secs) = build_network_download_rows(cfg);
    let sec = build_security_expander(cfg);
    let (cache_row, clear_cache_btn) = build_cache_action_row(narrow);
    for row in [
        offline.upcast_ref::<gtk::Widget>(),
        parallel.upcast_ref(),
        accel.upcast_ref(),
        icons.upcast_ref(),
        ttl.upcast_ref(),
        timeout_secs.upcast_ref(),
        sec.expander.upcast_ref(),
        cache_row.upcast_ref(),
    ] {
        group.add(row);
    }
    let widgets = AdvWidgets {
        offline,
        parallel,
        accel,
        icons,
        ttl,
        timeout_secs,
        cache_row,
        clear_cache_btn,
        req_sha: sec.req_sha,
        trust_repos: sec.trust_repos,
        backup: sec.backup,
        max_bk: sec.max_bk,
        log_ret: sec.log_ret,
        log_verb: sec.log_verb,
    };
    (group, widgets)
}

fn build_advanced_page(cfg: &RpmxConfig, narrow: bool) -> AdvPageParts {
    let page = new_named_preferences_page(
        "pref-page-advanced",
        "advanced",
        "Advanced",
        "preferences-system-symbolic",
    );
    let (group, widgets) = build_network_cache_group(cfg, narrow);
    page.add(&group);

    let (profile_group, export_btn, import_btn, reset_btn) = build_profile_group(narrow);
    page.add(&profile_group);

    AdvPageParts {
        page,
        widgets,
        reset_btn,
        export_btn,
        import_btn,
    }
}

fn sync_cache_row(row: &adw::ActionRow, clear_btn: &gtk::Button) {
    row.set_subtitle(&format_cache_subtitle());
    clear_btn.set_label("Clear Cache");
    let narrow = clear_btn.has_css_class("rpmx-narrow-wrap");
    configure_row_suffix_button(clear_btn, narrow);
    set_button_a11y_label(
        clear_btn,
        "Clear local metadata and icon cache",
        Some(row.upcast_ref()),
    );
    let has_cache = measure_local_cache_bytes() > 0 || read_updates_cache_timestamp().is_some();
    clear_btn.set_sensitive(has_cache);
}

fn build_profile_group(
    narrow: bool,
) -> (adw::PreferencesGroup, gtk::Button, gtk::Button, gtk::Button) {
    let profile_group =
        new_named_preferences_group("pref-grp-profile", Some("Configuration Profile"), None);

    let export_row = adw::ActionRow::builder()
        .title("Export Settings Profile")
        .subtitle("Save preferences to a portable configuration file")
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    export_row.set_focusable(false);
    let export_btn = gtk::Button::with_label("Export Config…");
    export_btn.add_css_class("rpmx-btn");
    export_btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&export_btn, narrow);
    bind_row_action_button(&export_row, &export_btn, "Export configuration profile");
    profile_group.add(&export_row);

    let import_row = adw::ActionRow::builder()
        .title("Import Settings Profile")
        .subtitle("Restore preferences from a saved configuration file")
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    import_row.set_focusable(false);
    let import_btn = gtk::Button::with_label("Import Config…");
    import_btn.add_css_class("rpmx-btn");
    import_btn.set_valign(gtk::Align::Center);
    configure_row_suffix_button(&import_btn, narrow);
    bind_row_action_button(&import_row, &import_btn, "Import configuration profile");
    profile_group.add(&import_row);

    let (reset_row, reset) = build_page_reset_row(
        "Restore Advanced Defaults",
        "Reset Advanced to Defaults",
        narrow,
    );
    profile_group.add(&reset_row);
    (profile_group, export_btn, import_btn, reset)
}

fn build_security_policy_switches(
    cfg: &RpmxConfig,
) -> (
    adw::SwitchRow,
    adw::SwitchRow,
    adw::ActionRow,
    adw::SwitchRow,
) {
    let req_sha = adw::SwitchRow::builder()
        .title("Require SHA256 for Tarballs")
        .active(cfg.security.require_sha256)
        .build();
    let trust_repos = adw::SwitchRow::builder()
        .title("Confirm Third-Party Repos (COPR / OBS)")
        .active(cfg.security.confirm_third_party_repos)
        .build();
    let auto_snap = adw::ActionRow::builder()
        .title("Automatic Snapshots")
        .subtitle("Your distribution controls system snapshots. YAPA does not create additional snapshots.")
        .build();
    let backup = adw::SwitchRow::builder()
        .title("Back Up Before Removal or Replacement")
        .subtitle("Keep user-installed AppImages, tarballs and GitHub releases for rollback. Deleted app data is excluded.")
        .active(cfg.rollback.backup_on_overwrite)
        .build();
    (req_sha, trust_repos, auto_snap, backup)
}

fn build_rollback_and_log_rows(cfg: &RpmxConfig) -> (adw::SpinRow, adw::SpinRow, adw::SwitchRow) {
    let max_bk = named_spin_row(
        (
            "pref-max-backups",
            "Max Rollback Backups",
            None,
            "Configure maximum retained rollback backups",
        ),
        (0.0, 100.0, 1.0),
        f64::from(cfg.rollback.max_backups),
    );
    let log_ret = named_spin_row(
        (
            "pref-log-retention",
            "Diagnostic Log Retention",
            None,
            "Configure maximum retained rotated diagnostic logs",
        ),
        (0.0, 50.0, 1.0),
        f64::from(cfg.logs.retention),
    );
    let log_verb = adw::SwitchRow::builder()
        .title("Verbose Diagnostic Logs")
        .active(cfg.logs.verbose)
        .build();
    (max_bk, log_ret, log_verb)
}

fn build_security_expander(cfg: &RpmxConfig) -> SecurityExpanderWidgets {
    let exp = new_named_expander_row(
        "pref-security-expander",
        "Security, Rollback, and Diagnostics",
        "Trust prompts, SHA256 policy, backup retention, and redacted logs",
    );
    let (req_sha, trust_repos, auto_snap, backup) = build_security_policy_switches(cfg);
    let (max_bk, log_ret, log_verb) = build_rollback_and_log_rows(cfg);
    for row in [
        req_sha.upcast_ref::<gtk::Widget>(),
        trust_repos.upcast_ref(),
        auto_snap.upcast_ref(),
        backup.upcast_ref(),
        max_bk.upcast_ref(),
        log_ret.upcast_ref(),
        log_verb.upcast_ref(),
    ] {
        exp.add_row(row);
    }
    SecurityExpanderWidgets {
        expander: exp,
        req_sha,
        trust_repos,
        backup,
        max_bk,
        log_ret,
        log_verb,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimerActionKind {
    Install,
    Disable,
    Remove,
}

struct TimerActionCtx<'a> {
    trigger: &'a gtk::Button,
    interval: &'a adw::SpinRow,
    row: &'a adw::ActionRow,
    install_btn: &'a gtk::Button,
    disable_btn: &'a gtk::Button,
    remove_btn: &'a gtk::Button,
    kind: TimerActionKind,
}

fn wire_timer_action<F>(ctx: &TimerActionCtx<'_>, sync_cb: F)
where
    F: Fn(Result<TimerStatus, String>, Option<TimerStatus>) + Clone + 'static,
{
    let int_ref = ctx.interval.clone();
    let row_ref = ctx.row.clone();
    let ib = ctx.install_btn.clone();
    let db = ctx.disable_btn.clone();
    let rb = ctx.remove_btn.clone();
    let kind = ctx.kind;
    ctx.trigger.connect_clicked(move |_| {
        let raw_mins = int_ref.value();
        if kind == TimerActionKind::Install && raw_mins < 1.0 {
            row_ref.set_subtitle(
                "Check Interval is 0 (disabled). Set at least 15 minutes to enable the timer.",
            );
            return;
        }
        ib.set_sensitive(false);
        db.set_sensitive(false);
        rb.set_sensitive(false);
        row_ref.set_subtitle("Updating background timer…");
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mins = raw_mins.max(15.0) as u32;
        let op = match kind {
            TimerActionKind::Install => TimerOperation::Install {
                interval_minutes: mins,
            },
            TimerActionKind::Remove => TimerOperation::Remove,
            TimerActionKind::Disable => TimerOperation::Disable,
        };
        let sync = sync_cb.clone();
        glib::MainContext::default().spawn_local(async move {
            let outcome = gio::spawn_blocking(move || {
                let res = apply_timer_operation(op);
                let fallback = res.is_err().then(query_timer_status);
                (res, fallback)
            })
            .await;
            match outcome {
                Ok((res, fallback)) => sync(res, fallback),
                Err(_) => sync(
                    Err("Background worker panicked while updating timer.".to_owned()),
                    None,
                ),
            }
        });
    });
}

fn wire_switch<F>(sw: &adw::SwitchRow, state: &Rc<RefCell<PrefState>>, apply: F)
where
    F: Fn(&mut RpmxConfig, bool) + 'static,
{
    let st = Rc::clone(state);
    sw.connect_active_notify(move |w| {
        let val = w.is_active();
        st.borrow_mut().commit(|cfg| {
            apply(cfg, val);
            true
        });
    });
}

fn wire_combo<F>(combo: &adw::ComboRow, state: &Rc<RefCell<PrefState>>, apply: F)
where
    F: Fn(&mut RpmxConfig, u32) + 'static,
{
    let st = Rc::clone(state);
    combo.connect_selected_notify(move |c| {
        let idx = c.selected();
        st.borrow_mut().commit(|cfg| {
            apply(cfg, idx);
            true
        });
    });
}

fn wire_spin<F>(spin: &adw::SpinRow, state: &Rc<RefCell<PrefState>>, apply: F)
where
    F: Fn(&mut RpmxConfig, f64) + 'static,
{
    let st = Rc::clone(state);
    spin.connect_value_notify(move |s| {
        let val = s.value();
        st.borrow_mut().commit(|cfg| {
            apply(cfg, val);
            true
        });
    });
}

fn wire_instant_apply(c: &PrefControls, st: &Rc<RefCell<PrefState>>) {
    for (id, sw) in &c.provider_switches {
        let prov = id.clone();
        wire_switch(sw, st, move |cfg, active| {
            let _ = toggle_enabled_source(cfg, &prov, active);
        });
    }
    wire_combo(&c.fp_scope, st, |cfg, idx| {
        cfg.flatpak_scope_setting = index_to_scope(idx);
        cfg.flatpak_scope = cfg.flatpak_scope_setting.flatpak_default();
    });
    wire_combo(&c.tb_scope, st, |cfg, idx| {
        cfg.tarball_scope_setting = index_to_scope(idx);
    });
    wire_appearance_controls(c, st);
    wire_switch(&c.ai_desktop, st, |cfg, v| cfg.appimage.desktop_entry = v);
    wire_switch(&c.ai_auto, st, |cfg, v| cfg.appimage.auto_update = v);
    wire_switch(&c.check_on_startup, st, |cfg, v| {
        cfg.updates.check_on_startup = v;
    });
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        wire_spin(&c.interval, st, |cfg, v| {
            cfg.updates.check_interval = v.max(0.0) as u32;
        });
        wire_spin(&c.parallel, st, |cfg, v| {
            cfg.downloads.parallel = (v as u8).clamp(1, 20);
        });
        wire_spin(&c.ttl, st, |cfg, v| {
            cfg.cache_ttl_minutes = v.max(0.0) as u32;
        });
        wire_spin(&c.timeout_secs, st, |cfg, v| {
            cfg.network.timeout_secs = (v as u32).clamp(5, 3600);
        });
        wire_spin(&c.max_bk, st, |cfg, v| {
            cfg.rollback.max_backups = v.max(0.0) as u32;
        });
        wire_spin(&c.log_ret, st, |cfg, v| {
            cfg.logs.retention = v.max(0.0) as u32;
        });
    }
    wire_switch(&c.notif, st, |cfg, v| cfg.updates.notifications = v);
    wire_switch(&c.reboot, st, |cfg, v| cfg.updates.ask_for_reboot = v);
    wire_switch(&c.offline, st, |cfg, v| cfg.offline = v);
    wire_combo(&c.accel, st, |cfg, idx| {
        cfg.downloads.accelerator = match idx {
            1 => DownloadAccelerator::Curl,
            2 => DownloadAccelerator::Aria2c,
            _ => DownloadAccelerator::Auto,
        };
    });
    wire_switch(&c.icons, st, |cfg, v| cfg.downloads.icons = v);
    wire_switch(&c.req_sha, st, |cfg, v| cfg.security.require_sha256 = v);
    wire_switch(&c.trust_repos, st, |cfg, v| {
        cfg.security.confirm_third_party_repos = v;
    });
    wire_switch(&c.backup, st, |cfg, v| cfg.rollback.backup_on_overwrite = v);
    wire_switch(&c.log_verb, st, |cfg, v| cfg.logs.verbose = v);
}

fn update_and_sync_accent(
    state: &Rc<RefCell<PrefState>>,
    row: &adw::ActionRow,
    btn: &gtk::ColorDialogButton,
    reset_btn: &gtk::Button,
    mutate: impl FnOnce(&mut RpmxConfig) -> bool,
) {
    let snapshot = {
        let mut guard = state.borrow_mut();
        if guard.syncing {
            return;
        }
        guard.commit(mutate);
        guard.syncing = true;
        (guard.cfg.clone(), guard.distro.clone())
    };
    sync_accent_controls(row, btn, reset_btn, &snapshot.0, snapshot.1.as_ref());
    state.borrow_mut().syncing = false;
}

fn wire_appearance_controls(c: &PrefControls, st: &Rc<RefCell<PrefState>>) {
    wire_combo(&c.startup_tab, st, |cfg, idx| {
        cfg.ui.startup_tab = index_to_startup(idx);
    });
    {
        let st_cs = Rc::clone(st);
        let row_cs = c.accent_row.clone();
        let btn_cs = c.accent_btn.clone();
        let rst_cs = c.accent_reset_btn.clone();
        c.color_scheme.connect_selected_notify(move |cb| {
            let idx = cb.selected();
            update_and_sync_accent(&st_cs, &row_cs, &btn_cs, &rst_cs, |cfg| {
                cfg.ui.color_scheme = index_to_scheme(idx);
                true
            });
        });
    }
    {
        let st_t = Rc::clone(st);
        let row_t = c.accent_row.clone();
        let btn_t = c.accent_btn.clone();
        let rst_t = c.accent_reset_btn.clone();
        c.theme.connect_selected_notify(move |cb| {
            let idx = cb.selected();
            update_and_sync_accent(&st_t, &row_t, &btn_t, &rst_t, |cfg| {
                cfg.ui.theme = index_to_theme(idx);
                true
            });
        });
    }
    wire_combo(&c.surface, st, |cfg, idx| {
        cfg.ui.surface = index_to_surface(idx);
    });
    wire_combo(&c.density, st, |cfg, idx| {
        cfg.ui.density = index_to_density(idx);
    });
    wire_switch(&c.browse_suggestions, st, |cfg, v| {
        cfg.ui.browse_suggestions = v;
    });
}

fn wire_accent_buttons(
    accent_btn: &gtk::ColorDialogButton,
    reset_btn: &gtk::Button,
    accent_row: &adw::ActionRow,
    state: &Rc<RefCell<PrefState>>,
) {
    let st_pick = Rc::clone(state);
    let row_pick = accent_row.clone();
    let rst_pick = reset_btn.clone();
    accent_btn.connect_rgba_notify(move |btn| {
        let mut guard = st_pick.borrow_mut();
        if guard.syncing {
            return;
        }
        let hex = rgba_to_hex(&btn.rgba());
        let committed = guard.commit(|cfg| {
            cfg.ui.accent_color = Some(hex.clone());
            true
        });
        if committed {
            row_pick.set_subtitle(&format!("Custom override: {hex}"));
            rst_pick.set_sensitive(guard.cfg.ui.accent_color.is_some());
        } else {
            let cfg_snap = guard.cfg.clone();
            let distro_snap = guard.distro.clone();
            guard.syncing = true;
            drop(guard);
            sync_accent_controls(&row_pick, btn, &rst_pick, &cfg_snap, distro_snap.as_ref());
            st_pick.borrow_mut().syncing = false;
        }
    });

    let st_rst = Rc::clone(state);
    let btn_rst = accent_btn.clone();
    let row_rst = accent_row.clone();
    let rst_self = reset_btn.clone();
    reset_btn.connect_clicked(move |_| {
        update_and_sync_accent(&st_rst, &row_rst, &btn_rst, &rst_self, |cfg| {
            if cfg.ui.accent_color.is_some() {
                cfg.ui.accent_color = None;
                true
            } else {
                false
            }
        });
    });
}

fn wire_appimage_folder_buttons(
    dialog: &adw::PreferencesDialog,
    choose_btn: &gtk::Button,
    reset_btn: &gtk::Button,
    ai_row: &adw::ActionRow,
    state: &Rc<RefCell<PrefState>>,
) {
    let st_pick = Rc::clone(state);
    let row_pick = ai_row.clone();
    let rst_pick = reset_btn.clone();
    let dlg_pick = dialog.clone();
    choose_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder()
            .title("Select AppImage Storage Folder")
            .build();
        let win = dlg_pick
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        let st = Rc::clone(&st_pick);
        let r = row_pick.clone();
        let rst = rst_pick.clone();
        fd.select_folder(win.as_ref(), gio::Cancellable::NONE, move |res| {
            if let Ok(folder) = res
                && let Some(path) = folder.path()
            {
                let chosen = path.to_string_lossy().into_owned();
                st.borrow_mut().commit(|cfg| {
                    cfg.appimage.dir = Some(chosen);
                    true
                });
                let snap = st.borrow().cfg.clone();
                sync_appimage_dir_subtitle(&r, &rst, &snap);
            }
        });
    });

    let st_rst = Rc::clone(state);
    let row_rst = ai_row.clone();
    let rst_self = reset_btn.clone();
    reset_btn.connect_clicked(move |_| {
        st_rst.borrow_mut().commit(|cfg| {
            cfg.appimage.dir = None;
            true
        });
        let snap = st_rst.borrow().cfg.clone();
        sync_appimage_dir_subtitle(&row_rst, &rst_self, &snap);
    });
}

struct IgnoredAddCtx<'a> {
    entry: &'a adw::EntryRow,
    add_btn: &'a gtk::Button,
    err_lbl: &'a gtk::Label,
    err_row: &'a adw::PreferencesRow,
}

fn submit_ignored_entry(
    entry: &adw::EntryRow,
    err_lbl: &gtk::Label,
    err_row: &adw::PreferencesRow,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    let name = entry.text().trim().to_owned();
    if name.is_empty() {
        err_lbl.set_text("Enter a package name to ignore.");
        err_row.set_visible(true);
        entry.add_css_class("error");
        let _ = entry.grab_focus();
        return;
    }
    let added = {
        let mut guard = state.borrow_mut();
        let prev_len = guard.cfg.updates.ignored.len();
        guard.commit(|cfg| ignore_update_package(cfg, &name));
        guard.cfg.updates.ignored.len() > prev_len
    };
    if added {
        entry.remove_css_class("error");
        err_row.set_visible(false);
        entry.set_text("");
        let snap = state.borrow().cfg.clone();
        rebuild_ignored_rows(
            &controls.ignored_group,
            &controls.ignored_rows,
            &snap,
            state,
            controls,
        );
    } else if state
        .borrow()
        .cfg
        .updates
        .ignored
        .iter()
        .any(|x| x.eq_ignore_ascii_case(&name))
    {
        err_lbl.set_text(&format!("`{name}` is already ignored."));
        err_row.set_visible(true);
        entry.add_css_class("error");
        let _ = entry.grab_focus();
    }
}

fn wire_ignored_add(
    ctx: &IgnoredAddCtx<'_>,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    let err_r = ctx.err_row.clone();
    ctx.entry.connect_changed(move |e| {
        e.remove_css_class("error");
        err_r.set_visible(false);
    });
    let submit = {
        let (e, err, er) = (ctx.entry.clone(), ctx.err_lbl.clone(), ctx.err_row.clone());
        let (ctrl, st) = (controls.clone(), Rc::clone(state));
        move || submit_ignored_entry(&e, &err, &er, &ctrl, &st)
    };
    let s1 = submit.clone();
    ctx.add_btn.connect_clicked(move |_| s1());
    ctx.entry.connect_entry_activated(move |_| submit());
}

fn import_config_from_path(
    path: &std::path::Path,
    st: &Rc<RefCell<PrefState>>,
    ctrl: &PrefControls,
) {
    let parsed = fs::read_to_string(path)
        .map_err(|e| format!("failed reading {}: {e}", path.display()))
        .and_then(|raw| RpmxConfig::parse(&raw));
    match parsed {
        Ok(loaded) => {
            let saved = st.borrow_mut().commit(|cfg| {
                *cfg = loaded;
                true
            });
            let snap = st.borrow().cfg.clone();
            ctrl.sync_from_config(&snap, st);
            if saved {
                show_pref_toast(
                    &st.borrow().dialog,
                    &format!("Imported config from {}", path.display()),
                );
            }
        }
        Err(err) => {
            show_pref_toast(&st.borrow().dialog, &format!("Import failed: {err}"));
        }
    }
}

fn wire_export_button(
    dialog: &adw::PreferencesDialog,
    export_btn: &gtk::Button,
    state: &Rc<RefCell<PrefState>>,
) {
    let st_exp = Rc::clone(state);
    let dlg_exp = dialog.clone();
    export_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder()
            .title("Export YAPA Configuration")
            .initial_name("rpmx-config.toml")
            .build();
        let win = dlg_exp
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        let st = Rc::clone(&st_exp);
        fd.save(win.as_ref(), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                let guard = st.borrow();
                match guard.cfg.save_to(&path) {
                    Ok(()) => show_pref_toast(
                        &guard.dialog,
                        &format!("Exported config to {}", path.display()),
                    ),
                    Err(err) => show_pref_toast(&guard.dialog, &format!("Export failed: {err}")),
                }
            }
        });
    });
}

fn wire_import_button(
    dialog: &adw::PreferencesDialog,
    import_btn: &gtk::Button,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    let st_imp = Rc::clone(state);
    let ctrl_imp = controls.clone();
    let dlg_imp = dialog.clone();
    import_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder()
            .title("Import YAPA Configuration")
            .build();
        let win = dlg_imp
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        let st = Rc::clone(&st_imp);
        let ctrl = ctrl_imp.clone();
        fd.open(win.as_ref(), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                import_config_from_path(&path, &st, &ctrl);
            }
        });
    });
}

fn wire_import_export(
    dialog: &adw::PreferencesDialog,
    export_btn: &gtk::Button,
    import_btn: &gtk::Button,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    wire_export_button(dialog, export_btn, state);
    wire_import_button(dialog, import_btn, controls, state);
}

const fn reset_toast_title(page: PreferencesPageId) -> &'static str {
    match page {
        PreferencesPageId::Sources => "Sources reset to defaults",
        PreferencesPageId::Appearance => "Appearance reset to defaults",
        PreferencesPageId::UpdatesAndBehavior => "Behavior & Updates reset to defaults",
        PreferencesPageId::Advanced => "Advanced settings reset to defaults",
    }
}

fn wire_section_reset(
    btn: &gtk::Button,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
    page: PreferencesPageId,
) {
    let st = Rc::clone(state);
    let ctrl = controls.clone();
    btn.connect_clicked(move |_| {
        let prev_cfg = st.borrow().cfg.clone();
        let committed = st.borrow_mut().commit(|cfg| {
            reset_preferences_page(cfg, page);
            true
        });
        let snap = st.borrow().cfg.clone();
        ctrl.sync_from_config(&snap, &st);
        if committed {
            let toast = adw::Toast::new(reset_toast_title(page));
            toast.set_use_markup(false);
            toast.set_button_label(Some("Undo"));
            let st_undo = Rc::clone(&st);
            let ctrl_undo = ctrl.clone();
            toast.connect_button_clicked(move |_| {
                let restored = prev_cfg.clone();
                let ok = st_undo.borrow_mut().commit(|cfg| {
                    *cfg = restored;
                    true
                });
                if ok {
                    let undo_snap = st_undo.borrow().cfg.clone();
                    ctrl_undo.sync_from_config(&undo_snap, &st_undo);
                }
            });
            let dlg = st.borrow().dialog.clone();
            dlg.add_toast(toast);
        }
    });
}

fn format_cache_subtitle() -> String {
    let bytes = format_bytes_human(measure_local_cache_bytes());
    let checked = match read_updates_cache_timestamp() {
        Some(ts) => {
            let mins = unix_now_secs().saturating_sub(ts) / 60;
            if mins == 0 {
                "Just now".to_owned()
            } else {
                format!("{mins} min ago")
            }
        }
        None => "Never".to_owned(),
    };
    format!("Cache size: {bytes} • Last updates check: {checked}")
}

struct FeedbackDialogState {
    config: RpmxConfig,
    activity_logs: Vec<String>,
    base_report: DiagnosticReport,
    draft: FeedbackDraft,
    full_report: DiagnosticReport,
    last_issue_url: String,
}

type UriLaunchCallback = Box<dyn FnOnce(Result<(), String>)>;

/// Saves a redacted [`DiagnosticReport`] Markdown bundle to a portal/local [`gio::File`].
///
/// # Errors
/// Returns an error string if writing the file fails.
pub fn save_redacted_report_to_file(
    file: &gio::File,
    report: &DiagnosticReport,
) -> Result<String, String> {
    if let Some(path) = file.path() {
        export_report(&path, report)?;
        return Ok(path.display().to_string());
    }
    let body = report.to_markdown();
    file.replace_contents(
        body.as_bytes(),
        None,
        false,
        gio::FileCreateFlags::PRIVATE,
        gio::Cancellable::NONE,
    )
    .map_err(|e| format!("failed saving diagnostics: {e}"))?;
    Ok(file.uri().to_string())
}

fn launch_uri_via_gtk(dialog: &adw::Dialog, url: &str, done: UriLaunchCallback) {
    let win = dialog.root().and_then(|r| r.downcast::<gtk::Window>().ok());
    gtk::UriLauncher::new(url).launch(win.as_ref(), gio::Cancellable::NONE, move |res| {
        done(res.map_err(|e| e.to_string()));
    });
}

fn sync_feedback_preview_and_url(
    state: &Rc<RefCell<FeedbackDialogState>>,
    preview_tv: &gtk::TextView,
) {
    let md = {
        let mut guard = state.borrow_mut();
        let cfg = guard.config.clone();
        let base = guard.base_report.clone();
        let logs = guard.activity_logs.clone();
        guard.full_report = guard
            .draft
            .build_full_report_with_logs(&cfg, Some(&base), &logs);
        guard.last_issue_url = guard
            .draft
            .build_url_and_report_with_logs(&cfg, Some(&base), &logs)
            .0;
        guard.full_report.to_markdown()
    };
    preview_tv.buffer().set_text(&md);
}

/// Shows the `"Report Issue / Send Feedback"` dialog with opt-in redacted log export.
pub fn present_feedback_dialog(parent: &adw::ApplicationWindow, config: &RpmxConfig) {
    present_feedback_dialog_with_context(parent, config, &CliBridge::MissingHostCli, None, &[]);
}

/// Shows the `"Report Issue / Send Feedback"` dialog using session bridge, distro, and activity log context.
pub fn present_feedback_dialog_with_context(
    parent: &adw::ApplicationWindow,
    config: &RpmxConfig,
    bridge: &CliBridge,
    distro: Option<&DistroInfo>,
    activity_logs: &[String],
) {
    present_feedback_dialog_with_launcher(
        parent,
        config,
        bridge,
        distro,
        activity_logs,
        launch_uri_via_gtk,
    );
}

fn build_initial_feedback_state(
    config: &RpmxConfig,
    distro: Option<&DistroInfo>,
    activity_logs: &[String],
) -> FeedbackDialogState {
    let draft = FeedbackDraft::for_template(IssueTemplate::BugReport);
    let mut initial_base = draft.build_full_report_with_logs(config, None, &[]);
    if let Some(d) = distro
        && initial_base.package_manager == "unknown"
    {
        let ctx = RedactionContext::from_env();
        initial_base.distro = redact_text(&d.pretty_name, &ctx);
        d.package_manager
            .as_str()
            .clone_into(&mut initial_base.package_manager);
        d.upgrade_mode
            .as_str()
            .clone_into(&mut initial_base.upgrade_mode);
        initial_base.is_immutable = d.is_immutable;
    }
    let full_report = draft.build_full_report_with_logs(config, Some(&initial_base), activity_logs);
    let last_issue_url = draft
        .build_url_and_report_with_logs(config, Some(&initial_base), activity_logs)
        .0;
    FeedbackDialogState {
        config: config.clone(),
        activity_logs: activity_logs.to_vec(),
        base_report: initial_base,
        draft,
        full_report,
        last_issue_url,
    }
}

fn build_preview_expander(markdown: &str) -> (gtk::Expander, gtk::TextView) {
    let preview_tv = gtk::TextView::builder()
        .editable(false)
        .accepts_tab(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    preview_tv.add_css_class("rpmx-terminal-text");
    preview_tv.update_property(&[gtk::accessible::Property::Label(
        "Redacted diagnostics bundle preview",
    )]);
    preview_tv.buffer().set_text(markdown);
    let preview_sw = gtk::ScrolledWindow::builder()
        .min_content_height(180)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&preview_tv)
        .build();
    let preview_card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .css_classes(["rpmx-terminal-card", "card"])
        .margin_top(6)
        .build();
    preview_card.append(&preview_sw);
    let exp_lbl = gtk::Label::builder()
        .label("Preview Redacted Bundle")
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .build();
    let expander = gtk::Expander::builder()
        .label_widget(&exp_lbl)
        .expanded(false)
        .child(&preview_card)
        .build();
    (expander, preview_tv)
}

fn spawn_host_diagnostics_refresh(
    bridge: &CliBridge,
    dialog: &adw::Dialog,
    state: &Rc<RefCell<FeedbackDialogState>>,
    preview_tv: &gtk::TextView,
    export_status: &gtk::Label,
) {
    if !matches!(bridge, CliBridge::FlatpakHost) {
        return;
    }
    let bridge_clone = bridge.clone();
    let dlg_weak = dialog.downgrade();
    let state_weak = Rc::downgrade(state);
    let tv_weak = preview_tv.downgrade();
    let status_weak = export_status.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let res =
            gio::spawn_blocking(move || fetch_host_diagnostics_via_bridge(&bridge_clone, 80)).await;
        let (Some(_dlg), Some(st), Some(tv), Some(status_lbl)) = (
            dlg_weak.upgrade(),
            state_weak.upgrade(),
            tv_weak.upgrade(),
            status_weak.upgrade(),
        ) else {
            return;
        };
        if let Ok(Ok(host_report)) = res {
            st.borrow_mut().base_report = host_report;
            sync_feedback_preview_and_url(&st, &tv);
            status_lbl.set_text("Loaded redacted diagnostics from host rpmx.");
            status_lbl.set_visible(true);
        }
    });
}

/// Shows the `"Report Issue / Send Feedback"` dialog with a custom URI launcher callback (used by tests).
pub fn present_feedback_dialog_with_launcher<F>(
    parent: &adw::ApplicationWindow,
    config: &RpmxConfig,
    bridge: &CliBridge,
    distro: Option<&DistroInfo>,
    activity_logs: &[String],
    launcher: F,
) where
    F: Fn(&adw::Dialog, &str, UriLaunchCallback) + 'static,
{
    let dialog = adw::Dialog::builder()
        .title("Report Issue / Send Feedback")
        .content_width(540)
        .content_height(460)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
    toolbar.set_bottom_bar_style(adw::ToolbarStyle::Raised);
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let box_ui = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();

    let state = Rc::new(RefCell::new(build_initial_feedback_state(
        config,
        distro,
        activity_logs,
    )));
    let group = adw::PreferencesGroup::builder()
        .title("GitHub Support and Feedback")
        .description("Zero silent telemetry: logs are only included if opted in below.")
        .build();
    let tmpl_model = gtk::StringList::new(&["Bug Report", "Feature Request", "General Feedback"]);
    let tmpl_combo = adw::ComboRow::builder()
        .title("Category")
        .model(&tmpl_model)
        .build();
    let attach_sw = adw::SwitchRow::builder()
        .title("Attach Redacted System Info and Logs")
        .subtitle("Scrubs $USER, $HOME, credentials, and tokens automatically")
        .active(true)
        .build();
    group.add(&tmpl_combo);
    group.add(&attach_sw);
    box_ui.append(&group);

    let (expander, preview_tv) = build_preview_expander(&state.borrow().full_report.to_markdown());
    box_ui.append(&expander);

    let export_status = gtk::Label::new(None);
    export_status.set_wrap(true);
    export_status.set_xalign(0.0);
    export_status.set_visible(false);
    export_status.add_css_class("dim-label");
    box_ui.append(&export_status);

    wire_feedback_controls(&tmpl_combo, &attach_sw, &preview_tv, &state);
    let btns = build_feedback_buttons(
        &dialog,
        &state,
        &export_status,
        is_narrow_parent(parent),
        launcher,
    );
    spawn_host_diagnostics_refresh(bridge, &dialog, &state, &preview_tv, &export_status);

    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&box_ui)
            .build(),
    ));
    toolbar.add_bottom_bar(&btns);
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn wire_feedback_controls(
    tmpl_combo: &adw::ComboRow,
    attach_sw: &adw::SwitchRow,
    preview_tv: &gtk::TextView,
    state: &Rc<RefCell<FeedbackDialogState>>,
) {
    let st1 = Rc::clone(state);
    let sw = attach_sw.clone();
    let tv1 = preview_tv.clone();
    tmpl_combo.connect_selected_notify(move |c| {
        let tmpl = match c.selected() {
            1 => IssueTemplate::FeatureRequest,
            2 => IssueTemplate::Feedback,
            _ => IssueTemplate::BugReport,
        };
        let next = FeedbackDraft::for_template(tmpl);
        if matches!(tmpl, IssueTemplate::BugReport) {
            sw.set_sensitive(true);
            sw.set_active(next.attach_diagnostics);
            sw.set_subtitle("Scrubs $USER, $HOME, credentials, and tokens automatically");
        } else {
            sw.set_active(false);
            sw.set_sensitive(false);
            sw.set_subtitle(
                "Bug Report URL only — Copy or Save below still exports the full redacted bundle.",
            );
        }
        st1.borrow_mut().draft = next;
        sync_feedback_preview_and_url(&st1, &tv1);
    });
    let st2 = Rc::clone(state);
    let tv2 = preview_tv.clone();
    attach_sw.connect_active_notify(move |switch_row| {
        st2.borrow_mut().draft.attach_diagnostics = switch_row.is_active();
        sync_feedback_preview_and_url(&st2, &tv2);
    });
}

fn wire_save_bundle_button(
    save_btn: &gtk::Button,
    dialog: &adw::Dialog,
    state: &Rc<RefCell<FeedbackDialogState>>,
    export_status: &gtk::Label,
) {
    let st_save = Rc::clone(state);
    let dlg_save = dialog.clone();
    let status_save = export_status.clone();
    save_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder()
            .title("Save Redacted Diagnostics Bundle")
            .initial_name("rpmx-diagnostics.md")
            .build();
        let win = dlg_save.root().and_then(|r| r.downcast::<gtk::Window>().ok());
        let st = Rc::clone(&st_save);
        let status_lbl = status_save.clone();
        fd.save(win.as_ref(), gio::Cancellable::NONE, move |res| match res {
            Ok(file) => {
                let report = st.borrow().full_report.clone();
                match save_redacted_report_to_file(&file, &report) {
                    Ok(dest) => {
                        status_lbl.set_text(&format!(
                            "Saved redacted bundle to {dest} — attach or paste into the GitHub issue."
                        ));
                        status_lbl.set_visible(true);
                    }
                    Err(err) => {
                        status_lbl.set_text(&format!("Failed saving diagnostics: {err}"));
                        status_lbl.set_visible(true);
                    }
                }
            }
            Err(err) => {
                let is_cancelled = matches!(
                    err.kind::<gtk::DialogError>(),
                    Some(gtk::DialogError::Dismissed | gtk::DialogError::Cancelled)
                );
                if !is_cancelled {
                    status_lbl.set_text(&format!("Failed opening save dialog: {err}"));
                    status_lbl.set_visible(true);
                }
            }
        });
    });
}

struct OpenGithubCtx<'a> {
    open_btn: &'a gtk::Button,
    copy_url_btn: &'a gtk::Button,
    dialog: &'a adw::Dialog,
    state: &'a Rc<RefCell<FeedbackDialogState>>,
    export_status: &'a gtk::Label,
}

fn wire_open_github_button<F>(ctx: &OpenGithubCtx<'_>, launcher: F)
where
    F: Fn(&adw::Dialog, &str, UriLaunchCallback) + 'static,
{
    let st_open = Rc::clone(ctx.state);
    let dlg_open = ctx.dialog.clone();
    let status_open = ctx.export_status.clone();
    let copy_url_for_open = ctx.copy_url_btn.clone();
    let launch_fn = Rc::new(launcher);
    ctx.open_btn.connect_clicked(move |_| {
        let url = {
            let mut guard = st_open.borrow_mut();
            let cfg_snap = guard.config.clone();
            let base_snap = guard.base_report.clone();
            let logs_snap = guard.activity_logs.clone();
            let (u, _, _) =
                guard
                    .draft
                    .build_url_and_report_with_logs(&cfg_snap, Some(&base_snap), &logs_snap);
            guard.last_issue_url.clone_from(&u);
            u
        };
        let dlg_weak = dlg_open.downgrade();
        let status_weak = status_open.downgrade();
        let copy_url_weak = copy_url_for_open.downgrade();
        launch_fn(
            &dlg_open,
            &url,
            Box::new(move |res| match res {
                Ok(()) => {
                    if let Some(d) = dlg_weak.upgrade() {
                        d.close();
                    }
                }
                Err(err) => {
                    if let Some(lbl) = status_weak.upgrade() {
                        lbl.set_text(&format!(
                            "Could not open browser ({err}). Use Copy Issue URL or Copy/Save Redacted Bundle below."
                        ));
                        lbl.set_visible(true);
                    }
                    if let Some(btn) = copy_url_weak.upgrade() {
                        btn.set_visible(true);
                    }
                }
            }),
        );
    });
}

fn wire_clipboard_copy_button(
    btn: &gtk::Button,
    target: (&adw::Dialog, &Rc<RefCell<FeedbackDialogState>>, &gtk::Label),
    status_msg: &'static str,
    extract_text: fn(&FeedbackDialogState) -> String,
) {
    let (dialog, state, export_status) = target;
    let st = Rc::clone(state);
    let dlg = dialog.clone();
    let status = export_status.clone();
    btn.connect_clicked(move |_| {
        let text = extract_text(&st.borrow());
        gtk::prelude::WidgetExt::clipboard(&dlg).set_text(&text);
        status.set_text(status_msg);
        status.set_visible(true);
    });
}

fn create_feedback_button_group(
    narrow: bool,
) -> (
    adw::WrapBox,
    gtk::Button,
    gtk::Button,
    gtk::Button,
    gtk::Button,
) {
    let btns = adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .build();
    let mk = |label: &str| {
        let b = gtk::Button::with_label(label);
        b.add_css_class("rpmx-btn");
        configure_button_wrap(&b, narrow);
        btns.append(&b);
        b
    };
    let copy_btn = mk("Copy Redacted Bundle");
    let save_btn = mk("Save Redacted Bundle…");
    let copy_url_btn = mk("Copy Issue URL");
    copy_url_btn.set_visible(false);
    let open_btn = mk("Open on GitHub");
    open_btn.add_css_class("suggested-action");
    (btns, copy_btn, save_btn, copy_url_btn, open_btn)
}

fn build_feedback_buttons<F>(
    dialog: &adw::Dialog,
    state: &Rc<RefCell<FeedbackDialogState>>,
    export_status: &gtk::Label,
    narrow: bool,
    launcher: F,
) -> adw::WrapBox
where
    F: Fn(&adw::Dialog, &str, UriLaunchCallback) + 'static,
{
    let (btns, copy_btn, save_btn, copy_url_btn, open_btn) = create_feedback_button_group(narrow);
    let copy_target = (dialog, state, export_status);
    wire_clipboard_copy_button(
        &copy_btn,
        copy_target,
        "Copied redacted Markdown bundle to clipboard — paste it into the GitHub issue.",
        |s| s.full_report.to_markdown(),
    );
    wire_save_bundle_button(&save_btn, dialog, state, export_status);
    wire_clipboard_copy_button(
        &copy_url_btn,
        copy_target,
        "Copied pre-filled GitHub issue URL to clipboard.",
        |s| s.last_issue_url.clone(),
    );
    wire_open_github_button(
        &OpenGithubCtx {
            open_btn: &open_btn,
            copy_url_btn: &copy_url_btn,
            dialog,
            state,
            export_status,
        },
        launcher,
    );
    btns
}

fn select_about_icon_name(has_icon: impl Fn(&str) -> bool) -> &'static str {
    [
        APP_ID,
        "system-software-install-symbolic",
        "application-x-executable-symbolic",
        "package-x-generic-symbolic",
    ]
    .into_iter()
    .find(|name| has_icon(name))
    .unwrap_or("package-x-generic-symbolic")
}

/// Presents the Libadwaita `AboutDialog`.
pub fn present_about_dialog(parent: &adw::ApplicationWindow) {
    let display = gtk::prelude::WidgetExt::display(parent);
    let theme = gtk::IconTheme::for_display(&display);
    super::desktop_icon::ensure_bundled_app_icon(&display);
    let icon_name = select_about_icon_name(|name| theme.has_icon(name));
    let about = adw::AboutDialog::builder()
        .application_name("YAPA")
        .application_icon(icon_name)
        .developer_name("aka-0x4C3DD")
        .version(env!("CARGO_PKG_VERSION"))
        .website("https://github.com/aka-0x4C3DD/rpmx")
        .issue_url("https://github.com/aka-0x4C3DD/rpmx/issues/new/choose")
        .license_type(gtk::License::Custom)
        .license("MIT OR Apache-2.0\nSee LICENSE-MIT and LICENSE-APACHE.")
        .comments("Yet Another Package management Application — Fedora and openSUSE software manager driving the headless rpmx CLI.")
        .build();
    for cls in ["rpmx-distro-theme", "rpmx-custom-accent"] {
        if parent.has_css_class(cls) {
            about.add_css_class(cls);
        }
    }
    about.present(Some(parent));
}

/// Presents a Libadwaita `adw::Dialog` listing all keyboard shortcuts.
pub fn present_shortcuts_dialog(parent: &adw::ApplicationWindow) {
    let dialog = adw::Dialog::builder()
        .title("Keyboard Shortcuts")
        .content_width(480)
        .content_height(520)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();

    let nav_group = adw::PreferencesGroup::builder()
        .title("Navigation and Search")
        .build();
    for (keys, title) in [
        ("Ctrl+F", "Search Packages or Filter Active List"),
        ("Alt+1 – 6", "Switch Section Tab"),
        ("Ctrl+O", "Install Local File…"),
        ("F5 / Ctrl+R", "Refresh Active View"),
    ] {
        nav_group.add(&shortcut_row(keys, title));
    }

    let app_group = adw::PreferencesGroup::builder()
        .title("Application")
        .build();
    for (keys, title) in [
        ("Ctrl+,", "Open Preferences"),
        ("Ctrl+? / Ctrl+Shift+/", "Keyboard Shortcuts"),
        ("Esc", "Dismiss Dialog"),
        ("Ctrl+Q", "Quit"),
    ] {
        app_group.add(&shortcut_row(keys, title));
    }

    body.append(&nav_group);
    body.append(&app_group);
    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build(),
    ));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn shortcut_row(keys: &str, title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .title_lines(2)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    let keycap = gtk::Label::builder()
        .label(keys)
        .css_classes(["rpmx-keycap", "numeric"])
        .valign(gtk::Align::Center)
        .justify(gtk::Justification::Right)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .use_markup(false)
        .build();
    row.add_suffix(&keycap);
    row
}

const fn scope_to_index(s: ScopeSetting) -> u32 {
    match s {
        ScopeSetting::User => 0,
        ScopeSetting::System => 1,
        ScopeSetting::Ask => 2,
    }
}

const fn index_to_scope(idx: u32) -> ScopeSetting {
    match idx {
        1 => ScopeSetting::System,
        2 => ScopeSetting::Ask,
        _ => ScopeSetting::User,
    }
}

const fn startup_to_index(t: StartupTab) -> u32 {
    match t {
        StartupTab::Dashboard => 0,
        StartupTab::Browse => 1,
        StartupTab::Installed => 2,
        StartupTab::Updates => 3,
    }
}

const fn index_to_startup(idx: u32) -> StartupTab {
    match idx {
        1 => StartupTab::Browse,
        2 => StartupTab::Installed,
        3 => StartupTab::Updates,
        _ => StartupTab::Dashboard,
    }
}

const fn scheme_to_index(s: UiColorScheme) -> u32 {
    match s {
        UiColorScheme::System => 0,
        UiColorScheme::Light => 1,
        UiColorScheme::Dark => 2,
    }
}

const fn index_to_scheme(idx: u32) -> UiColorScheme {
    match idx {
        1 => UiColorScheme::Light,
        2 => UiColorScheme::Dark,
        _ => UiColorScheme::System,
    }
}

const fn density_to_index(d: UiDensity) -> u32 {
    match d {
        UiDensity::Comfortable => 0,
        UiDensity::Compact => 1,
    }
}

const fn index_to_density(idx: u32) -> UiDensity {
    match idx {
        1 => UiDensity::Compact,
        _ => UiDensity::Comfortable,
    }
}

fn theme_to_index(t: UiTheme) -> u32 {
    UiTheme::ALL
        .iter()
        .position(|x| *x == t)
        .and_then(|i| u32::try_from(i).ok())
        .unwrap_or(0)
}

fn index_to_theme(idx: u32) -> UiTheme {
    usize::try_from(idx)
        .ok()
        .and_then(|i| UiTheme::ALL.get(i).copied())
        .unwrap_or(UiTheme::System)
}

const fn surface_to_index(s: UiSurfaceStyle) -> u32 {
    match s {
        UiSurfaceStyle::Subtle => 0,
        UiSurfaceStyle::Vivid => 1,
    }
}

const fn index_to_surface(idx: u32) -> UiSurfaceStyle {
    match idx {
        1 => UiSurfaceStyle::Vivid,
        _ => UiSurfaceStyle::Subtle,
    }
}

/// Resolves the Preferences accent swatch RGBA, reading live host accent in `UiTheme::System`
/// when no explicit override is configured and falling back to `preview_accent_rgb`.
fn resolve_accent_swatch_rgba_with(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    dark: bool,
    read_system_accent: impl FnOnce() -> Option<gdk::RGBA>,
) -> gdk::RGBA {
    if matches!(cfg.ui.theme, UiTheme::System)
        && cfg.ui.accent_color.is_none()
        && let Some(live) = read_system_accent()
    {
        return live;
    }
    let (r, g, b) = preview_accent_rgb(cfg.ui.theme, distro, cfg.ui.accent_color.as_deref(), dark);
    gdk::RGBA::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        1.0,
    )
}

fn sync_accent_controls(
    row: &adw::ActionRow,
    btn: &gtk::ColorDialogButton,
    reset_btn: &gtk::Button,
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
) {
    let dark = match cfg.ui.color_scheme {
        UiColorScheme::Light => false,
        UiColorScheme::Dark => true,
        UiColorScheme::System => adw::StyleManager::default().is_dark(),
    };
    let rgba = resolve_accent_swatch_rgba_with(cfg, distro, dark, || {
        let mgr = adw::StyleManager::default();
        let live = mgr.accent_color_rgba();
        let supported_or_non_blue = mgr.is_system_supports_accent_colors()
            || !matches!(mgr.accent_color(), adw::AccentColor::Blue);
        (supported_or_non_blue && live.alpha() > 0.0)
            .then(|| gdk::RGBA::new(live.red(), live.green(), live.blue(), 1.0))
    });
    btn.set_rgba(&rgba);
    reset_btn.set_sensitive(cfg.ui.accent_color.is_some());
    if let Some(ref hex) = cfg.ui.accent_color {
        row.set_subtitle(&format!("Custom override: {hex}"));
    } else {
        row.set_subtitle("Theme default (click swatch to override)");
    }
}

fn rgba_to_hex(rgba: &gdk::RGBA) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        chan(rgba.red()),
        chan(rgba.green()),
        chan(rgba.blue())
    )
}

#[cfg(test)]
mod tests {
    use rpmx_core::APP_ID;
    use rpmx_core::config::{RpmxConfig, UiTheme};

    use crate::model::PreferencesPageId;

    use super::{
        confirmation_scope_labels, format_change_action_verb, gdk, priority_focus_target,
        reset_toast_title, resolve_accent_swatch_rgba_with, select_about_icon_name,
    };

    #[test]
    fn about_icon_probes_standard_fallbacks_in_order() {
        assert_eq!(select_about_icon_name(|n| n == APP_ID), APP_ID);
        assert_eq!(
            select_about_icon_name(|n| n == "system-software-install-symbolic"
                || n == "application-x-executable-symbolic"),
            "system-software-install-symbolic"
        );
        assert_eq!(
            select_about_icon_name(|n| n == "application-x-executable-symbolic"),
            "application-x-executable-symbolic"
        );
        assert_eq!(
            select_about_icon_name(|n| n == "package-x-generic-symbolic"),
            "package-x-generic-symbolic"
        );
    }

    #[test]
    fn confirmation_scope_labels_and_verbs_follow_hig() {
        assert_eq!(
            confirmation_scope_labels("flatpak"),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels("Flatpak"),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels(" Flatpak "),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels("tarball"),
            ["User (~/.local)", "System (/usr/local)"]
        );
        assert_eq!(format_change_action_verb("install"), "Install");
        assert_eq!(format_change_action_verb("remove"), "Remove");
        assert_eq!(format_change_action_verb("rollback"), "Roll Back");
        assert_eq!(format_change_action_verb("sources-add"), "Add Source");
        assert_eq!(
            reset_toast_title(PreferencesPageId::UpdatesAndBehavior),
            "Behavior & Updates reset to defaults"
        );
    }

    #[test]
    fn priority_focus_target_tracks_moved_row_and_edge_buttons() {
        // Moving row 0 down -> lands at row 1 (middle of 3), keeps Down button focused
        assert_eq!(priority_focus_target(0, 1, 3, true), (1, false));
        // Moving row 1 down -> lands at row 2 (bottom of 3), switches to Up button
        assert_eq!(priority_focus_target(1, 1, 3, true), (2, true));
        // Moving row 1 up -> lands at row 0 (top of 3), switches to Down button
        assert_eq!(priority_focus_target(1, -1, 3, true), (0, false));
        // Moving row 2 up -> lands at row 1 (middle of 3), keeps Up button focused
        assert_eq!(priority_focus_target(2, -1, 3, true), (1, true));
        // Save failure (!committed) stays on original row
        assert_eq!(priority_focus_target(0, 1, 3, false), (0, false));
    }

    #[test]
    fn sync_accent_controls_uses_live_system_accent_and_falls_back_cleanly() {
        let mut sys = RpmxConfig::default();
        sys.ui.theme = UiTheme::System;
        sys.ui.accent_color = None;

        // Live non-blue host accent (GNOME Green #3a944a) overrides default Cobalt fallback.
        let green = gdk::RGBA::new(58.0 / 255.0, 148.0 / 255.0, 74.0 / 255.0, 1.0);
        let live_rgba = resolve_accent_swatch_rgba_with(&sys, None, false, || Some(green));
        assert!((live_rgba.green() - green.green()).abs() < 1e-5);
        assert!(live_rgba.green() > live_rgba.blue());

        // Unsupported host accent falls back to preview_accent_rgb cleanly.
        let fallback_light = resolve_accent_swatch_rgba_with(&sys, None, false, || None);
        assert!((fallback_light.red() - 28.0 / 255.0).abs() < 1e-5);
        assert!((fallback_light.blue() - 216.0 / 255.0).abs() < 1e-5);

        // Explicit custom hex and non-System presets bypass live system accent reader.
        sys.ui.accent_color = Some("#f5c211".to_owned());
        let custom_rgba = resolve_accent_swatch_rgba_with(&sys, None, false, || {
            panic!("custom hex should not read system accent")
        });
        assert!((custom_rgba.red() - 245.0 / 255.0).abs() < 1e-5);

        sys.ui.accent_color = None;
        sys.ui.theme = UiTheme::Sage;
        let sage_rgba = resolve_accent_swatch_rgba_with(&sys, None, true, || {
            panic!("explicit preset should not read system accent")
        });
        assert!((sage_rgba.green() - 227.0 / 255.0).abs() < 1e-5);
    }
}
