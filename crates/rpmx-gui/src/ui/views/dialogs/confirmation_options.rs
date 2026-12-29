//! Confirmation sheet options (scope, delete-data, SHA256 input) and confirm/cancel actions.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::scheduler::{ExecutionScheduler, ScopeChoice, TaskId};

use super::super::pages::{link_entry_error_relation, set_button_a11y_label};
use super::confirmation::confirmation_action_style;
use super::{build_dialog_wrap_box, configure_button_wrap};
use crate::model::ConfirmationDraft;

pub(super) fn confirmation_scope_labels(source: &str) -> [&'static str; 2] {
    if source.trim().eq_ignore_ascii_case("flatpak") {
        ["User", "System (Administrator)"]
    } else {
        ["User (~/.local)", "System (/usr/local)"]
    }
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

fn build_confirm_scope_combo(draft: &ConfirmationDraft) -> adw::ComboRow {
    let is_cleanup = draft.plan.action.trim().eq_ignore_ascii_case("cleanup");
    let scope_labels = if is_cleanup {
        confirmation_scope_labels("flatpak")
    } else {
        confirmation_scope_labels(&draft.plan.source)
    };
    let model = gtk::StringList::new(&scope_labels);
    let title = if is_cleanup {
        "Flatpak Scope"
    } else {
        "Transaction Scope"
    };
    let combo = adw::ComboRow::builder()
        .title(title)
        .subtitle("Configured to ask per transaction")
        .model(&model)
        .build();
    if draft.selected_scope == Some(ScopeChoice::System) {
        combo.set_selected(1);
    }
    combo
}

fn connect_scope_combo_notify(
    combo: &adw::ComboRow,
    header: &adw::ActionRow,
    state: &Rc<RefCell<ConfirmationDraft>>,
    delete_sw: Option<&adw::SwitchRow>,
    source: &str,
) {
    let st_ref = Rc::clone(state);
    let sw_opt = delete_sw.cloned();
    let hdr_ref = header.clone();
    let src_owned = source.to_owned();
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
    let combo = build_confirm_scope_combo(draft);
    connect_scope_combo_notify(&combo, header, state, delete_sw, &draft.plan.source);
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

pub(super) fn append_confirmation_options(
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

pub(super) struct ConfirmActionCtx<'a> {
    pub(super) dialog: &'a adw::Dialog,
    pub(super) draft: &'a ConfirmationDraft,
    pub(super) state: &'a Rc<RefCell<ConfirmationDraft>>,
    pub(super) sha_err_lbl: gtk::Label,
    pub(super) sha_err_row: adw::PreferencesRow,
    pub(super) sha_row: Option<&'a adw::EntryRow>,
    pub(super) scheduler: &'a Arc<ExecutionScheduler>,
    pub(super) narrow: bool,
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
    let actions = build_dialog_wrap_box();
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

pub(super) fn build_confirmation_actions<F>(
    ctx: &ConfirmActionCtx<'_>,
    on_complete: F,
) -> adw::WrapBox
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
