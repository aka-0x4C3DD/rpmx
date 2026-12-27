//! Libadwaita dialogs: Task Centre, Confirmation Sheet, 4-page Preferences, Feedback, About, and Shortcuts.

mod about_shortcuts;
mod confirmation;
mod confirmation_options;
mod feedback;
mod preferences;
mod preferences_actions;
mod preferences_advanced;
mod preferences_sources_appearance;
mod preferences_updates;
mod preferences_wiring;

use std::sync::Arc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::glib;
use rpmx_core::diagnostics::{DiagnosticReport, export_report};
use rpmx_core::scheduler::{ExecutionScheduler, TaskSnapshot, TaskState};

use super::pages::{bind_row_action_button, set_button_a11y_label};
use crate::model::format_task_state_label;

pub use about_shortcuts::{present_about_dialog, present_shortcuts_dialog};
pub use confirmation::{confirmation_action_style, present_confirmation_dialog};
pub use feedback::{
    FeedbackDialogContext, present_feedback_dialog, present_feedback_dialog_with_context,
    present_feedback_dialog_with_launcher,
};
pub use preferences::{present_preferences_dialog, present_preferences_dialog_with_path};
pub use preferences_updates::{TimerUiWidgets, apply_timer_ui_status, build_timer_row};

pub(super) fn is_narrow_parent(parent: &adw::ApplicationWindow) -> bool {
    parent.width() > 0 && parent.width() < 520
}

fn apply_button_wrap(btn: &gtk::Button, narrow: bool, wrap_mode: gtk::pango::WrapMode) {
    if narrow {
        btn.add_css_class("rpmx-narrow-wrap");
    } else {
        btn.remove_css_class("rpmx-narrow-wrap");
    }
    if let Some(lbl) = btn.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
        lbl.set_wrap(narrow);
        if narrow {
            lbl.set_wrap_mode(wrap_mode);
            lbl.set_justify(gtk::Justification::Center);
        }
    }
}

pub(super) fn configure_button_wrap(btn: &gtk::Button, narrow: bool) {
    apply_button_wrap(btn, narrow, gtk::pango::WrapMode::Word);
}

pub(super) fn configure_row_suffix_button(btn: &gtk::Button, narrow: bool) {
    // shortcut: WordChar min-width in ActionRow suffixes at <=520px, replace if GTK adds flex-wrapping ActionRow suffixes
    apply_button_wrap(btn, narrow, gtk::pango::WrapMode::WordChar);
}

pub(super) fn set_row_a11y_description(row: &impl IsA<gtk::Widget>, description: &str) {
    let w = row.as_ref();
    w.set_tooltip_text(Some(description));
    w.update_property(&[gtk::accessible::Property::Description(description)]);
}

pub(super) fn build_dialog_toolbar_chrome(
    title: &str,
    content_width: i32,
    content_height: i32,
    has_bottom_bar: bool,
) -> (adw::Dialog, adw::ToolbarView) {
    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(content_width)
        .content_height(content_height)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Raised);
    if has_bottom_bar {
        toolbar.set_bottom_bar_style(adw::ToolbarStyle::Raised);
    }
    toolbar.add_top_bar(&adw::HeaderBar::new());
    (dialog, toolbar)
}

pub(super) fn build_padded_vbox(spacing: i32, top: i32, bottom: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(top)
        .margin_bottom(bottom)
        .margin_start(16)
        .margin_end(16)
        .build()
}

pub(super) fn build_dialog_body_box() -> gtk::Box {
    build_padded_vbox(12, 16, 16)
}

pub(super) fn build_dialog_wrap_box() -> adw::WrapBox {
    adw::WrapBox::builder()
        .child_spacing(8)
        .line_spacing(8)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .build()
}

pub(super) fn build_scrolled_never(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(child)
        .build()
}

pub(super) fn widget_parent_window(widget: &impl IsA<gtk::Widget>) -> Option<gtk::Window> {
    widget
        .as_ref()
        .root()
        .and_then(|r| r.downcast::<gtk::Window>().ok())
}

pub(super) type UriLaunchCallback = Box<dyn FnOnce(Result<(), String>)>;

/// Saves a redacted [`DiagnosticReport`] Markdown bundle to a portal/local [`gtk::gio::File`].
///
/// # Errors
/// Returns an error string if writing the file fails.
pub fn save_redacted_report_to_file(
    file: &gtk::gio::File,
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
        gtk::gio::FileCreateFlags::PRIVATE,
        gtk::gio::Cancellable::NONE,
    )
    .map_err(|e| format!("failed saving diagnostics: {e}"))?;
    Ok(file.uri().to_string())
}

pub(super) fn launch_uri_via_gtk(dialog: &adw::Dialog, url: &str, done: UriLaunchCallback) {
    let win = widget_parent_window(dialog);
    gtk::UriLauncher::new(url).launch(win.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
        done(res.map_err(|e| e.to_string()));
    });
}

pub(super) fn set_export_status(lbl: &gtk::Label, msg: &str) {
    lbl.set_text(msg);
    lbl.set_visible(true);
}

fn build_named_widget<T: glib::object::IsA<glib::Object> + StaticType>(class: &str, id: &str) -> T {
    let _ = T::static_type();
    let xml = format!(r#"<interface><object class="{class}" id="{id}"/></interface>"#);
    gtk::Builder::from_string(&xml)
        .object(id)
        .expect("valid builder XML")
}

pub(super) fn new_named_preferences_page(
    id: &str,
    name: &str,
    title: &str,
    icon_name: &str,
) -> adw::PreferencesPage {
    let page: adw::PreferencesPage = build_named_widget("AdwPreferencesPage", id);
    page.set_name(Some(name));
    page.set_title(title);
    page.set_icon_name(Some(icon_name));
    page
}

pub(super) fn new_named_preferences_group(
    id: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> adw::PreferencesGroup {
    let grp: adw::PreferencesGroup = build_named_widget("AdwPreferencesGroup", id);
    if let Some(t) = title {
        grp.set_title(t);
    }
    if let Some(d) = description {
        grp.set_description(Some(d));
    }
    grp
}

pub(super) fn new_named_combo_row(
    id: &str,
    title: &str,
    subtitle: Option<&str>,
    model: &gtk::StringList,
    selected: u32,
) -> adw::ComboRow {
    let row: adw::ComboRow = build_named_widget("AdwComboRow", id);
    row.set_title(title);
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    row.set_model(Some(model));
    row.set_selected(selected);
    row
}

pub(super) fn named_spin_row(
    meta: (&str, &str, Option<&str>, &str),
    bounds: (f64, f64, f64),
    value: f64,
) -> adw::SpinRow {
    let (id, title, subtitle, a11y_desc) = meta;
    let (min, max, step) = bounds;
    let row: adw::SpinRow = build_named_widget("AdwSpinRow", id);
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

pub(super) fn build_page_reset_row(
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

pub(super) fn build_page_reset_group(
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

pub(super) fn new_named_entry_row(id: &str, title: &str) -> adw::EntryRow {
    let row: adw::EntryRow = build_named_widget("AdwEntryRow", id);
    row.set_title(title);
    row
}

pub(super) fn new_named_expander_row(id: &str, title: &str, subtitle: &str) -> adw::ExpanderRow {
    let row: adw::ExpanderRow = build_named_widget("AdwExpanderRow", id);
    row.set_title(title);
    row.set_subtitle(subtitle);
    row
}

/// Shows the multi-row Task Centre dialog listing queued, active, and recent tasks.
pub fn present_task_centre_dialog(
    parent: &adw::ApplicationWindow,
    scheduler: &Arc<ExecutionScheduler>,
) {
    let (dialog, toolbar) = build_dialog_toolbar_chrome("Task Centre", 520, 420, false);

    let stack = gtk::Stack::new();
    let empty_status = adw::StatusPage::builder()
        .icon_name("object-select-symbolic")
        .title("No Active Tasks")
        .description("Queued, awaiting, and completed package tasks appear here.")
        .build();
    stack.add_named(&empty_status, Some("empty"));

    let content = build_dialog_body_box();
    let scrolled = build_scrolled_never(&content);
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
