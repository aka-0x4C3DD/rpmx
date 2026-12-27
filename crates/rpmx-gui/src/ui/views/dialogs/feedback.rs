//! Feedback and Diagnostics export dialog with opt-in redacted bundle preview and GitHub issue launcher.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use relm4::{adw, gtk};
use rpmx_core::config::RpmxConfig;
use rpmx_core::diagnostics::{DiagnosticReport, IssueTemplate, RedactionContext, redact_text};
use rpmx_core::distro::DistroInfo;

use super::{
    UriLaunchCallback, build_dialog_body_box, build_dialog_toolbar_chrome, build_dialog_wrap_box,
    build_scrolled_never, configure_button_wrap, is_narrow_parent, launch_uri_via_gtk,
    save_redacted_report_to_file, set_export_status, widget_parent_window,
};
use crate::bridge::CliBridge;
use crate::model::{FeedbackDraft, fetch_host_diagnostics_via_bridge};

/// Host and session context rendered into the Feedback & Diagnostics dialog.
pub struct FeedbackDialogContext<'a> {
    /// Active GUI configuration snapshot included in exported diagnostics.
    pub config: &'a RpmxConfig,
    /// CLI bridge used to fetch live host diagnostics when available.
    pub bridge: &'a CliBridge,
    /// Detected distribution metadata for initial fallback reporting.
    pub distro: Option<&'a DistroInfo>,
    /// Recent redacted Activity pane log lines attached on opt-in.
    pub activity_logs: &'a [String],
}

struct FeedbackDialogState {
    config: RpmxConfig,
    activity_logs: Vec<String>,
    base_report: DiagnosticReport,
    draft: FeedbackDraft,
    full_report: DiagnosticReport,
    last_issue_url: String,
}

impl FeedbackDialogState {
    fn rebuild_report_and_url(&mut self) -> String {
        self.full_report = self.draft.build_full_report_with_logs(
            &self.config,
            Some(&self.base_report),
            &self.activity_logs,
        );
        self.last_issue_url = self
            .draft
            .build_url_and_report_with_logs(
                &self.config,
                Some(&self.base_report),
                &self.activity_logs,
            )
            .0;
        self.full_report.to_markdown()
    }
}

fn sync_feedback_preview_and_url(
    state: &Rc<RefCell<FeedbackDialogState>>,
    preview_tv: &gtk::TextView,
) {
    let md = state.borrow_mut().rebuild_report_and_url();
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
    let ctx = FeedbackDialogContext {
        config,
        bridge,
        distro,
        activity_logs,
    };
    present_feedback_dialog_with_launcher(parent, &ctx, launch_uri_via_gtk);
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
    let mut st = FeedbackDialogState {
        config: config.clone(),
        activity_logs: activity_logs.to_vec(),
        full_report: initial_base.clone(),
        base_report: initial_base,
        draft,
        last_issue_url: String::new(),
    };
    let _ = st.rebuild_report_and_url();
    st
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
    let preview_sw = build_scrolled_never(&preview_tv);
    preview_sw.set_min_content_height(180);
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
    let (dlg_weak, state_weak, tv_weak, status_weak) = (
        dialog.downgrade(),
        Rc::downgrade(state),
        preview_tv.downgrade(),
        export_status.downgrade(),
    );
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
            set_export_status(&status_lbl, "Loaded redacted diagnostics from host rpmx.");
        }
    });
}

fn build_feedback_options_group() -> (adw::PreferencesGroup, adw::ComboRow, adw::SwitchRow) {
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
    (group, tmpl_combo, attach_sw)
}

/// Shows the `"Report Issue / Send Feedback"` dialog with a custom URI launcher callback (used by tests).
pub fn present_feedback_dialog_with_launcher<F>(
    parent: &adw::ApplicationWindow,
    ctx: &FeedbackDialogContext<'_>,
    launcher: F,
) where
    F: Fn(&adw::Dialog, &str, UriLaunchCallback) + 'static,
{
    let (dialog, toolbar) =
        build_dialog_toolbar_chrome("Report Issue / Send Feedback", 540, 460, true);
    let box_ui = build_dialog_body_box();
    let st = Rc::new(RefCell::new(build_initial_feedback_state(
        ctx.config,
        ctx.distro,
        ctx.activity_logs,
    )));
    let (group, tmpl_combo, attach_sw) = build_feedback_options_group();
    box_ui.append(&group);

    let (expander, preview_tv) = build_preview_expander(&st.borrow().full_report.to_markdown());
    box_ui.append(&expander);

    let export_status = gtk::Label::builder()
        .wrap(true)
        .xalign(0.0)
        .visible(false)
        .css_classes(["dim-label"])
        .build();
    box_ui.append(&export_status);

    wire_feedback_controls(&tmpl_combo, &attach_sw, &preview_tv, &st);
    let btns = build_feedback_buttons(
        &dialog,
        &st,
        &export_status,
        is_narrow_parent(parent),
        launcher,
    );
    spawn_host_diagnostics_refresh(ctx.bridge, &dialog, &st, &preview_tv, &export_status);

    toolbar.set_content(Some(&build_scrolled_never(&box_ui)));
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
    let (st1, sw, tv1) = (Rc::clone(state), attach_sw.clone(), preview_tv.clone());
    tmpl_combo.connect_selected_notify(move |c| {
        let tmpl = match c.selected() {
            1 => IssueTemplate::FeatureRequest,
            2 => IssueTemplate::Feedback,
            _ => IssueTemplate::BugReport,
        };
        let next = FeedbackDraft::for_template(tmpl);
        let is_bug = matches!(tmpl, IssueTemplate::BugReport);
        let sub = if is_bug {
            "Scrubs $USER, $HOME, credentials, and tokens automatically"
        } else {
            "Bug Report URL only — Copy or Save below still exports the full redacted bundle."
        };
        sw.set_sensitive(is_bug);
        sw.set_active(is_bug && next.attach_diagnostics);
        sw.set_subtitle(sub);
        st1.borrow_mut().draft = next;
        sync_feedback_preview_and_url(&st1, &tv1);
    });
    let (st2, tv2) = (Rc::clone(state), preview_tv.clone());
    attach_sw.connect_active_notify(move |switch_row| {
        st2.borrow_mut().draft.attach_diagnostics = switch_row.is_active();
        sync_feedback_preview_and_url(&st2, &tv2);
    });
}

fn handle_save_dialog_result(
    res: Result<gio::File, glib::Error>,
    st: &Rc<RefCell<FeedbackDialogState>>,
    status_lbl: &gtk::Label,
) {
    match res {
        Ok(file) => {
            let report = st.borrow().full_report.clone();
            let msg = match save_redacted_report_to_file(&file, &report) {
                Ok(dest) => format!(
                    "Saved redacted bundle to {dest} — attach or paste into the GitHub issue."
                ),
                Err(err) => format!("Failed saving diagnostics: {err}"),
            };
            set_export_status(status_lbl, &msg);
        }
        Err(err) => {
            let dismissed = matches!(
                err.kind::<gtk::DialogError>(),
                Some(gtk::DialogError::Dismissed | gtk::DialogError::Cancelled)
            );
            if !dismissed {
                set_export_status(status_lbl, &format!("Failed opening save dialog: {err}"));
            }
        }
    }
}

fn wire_save_bundle_button(
    save_btn: &gtk::Button,
    target: (&adw::Dialog, &Rc<RefCell<FeedbackDialogState>>, &gtk::Label),
) {
    let (dialog, state, export_status) = target;
    let (st_save, dlg_save, status_save) =
        (Rc::clone(state), dialog.clone(), export_status.clone());
    save_btn.connect_clicked(move |_| {
        let fd = gtk::FileDialog::builder()
            .title("Save Redacted Diagnostics Bundle")
            .initial_name("rpmx-diagnostics.md")
            .build();
        let win = widget_parent_window(&dlg_save);
        let (st, status_lbl) = (Rc::clone(&st_save), status_save.clone());
        fd.save(win.as_ref(), gio::Cancellable::NONE, move |res| {
            handle_save_dialog_result(res, &st, &status_lbl);
        });
    });
}

fn handle_github_launch_result(
    res: Result<(), String>,
    dlg_weak: &glib::WeakRef<adw::Dialog>,
    status_weak: &glib::WeakRef<gtk::Label>,
    copy_url_weak: &glib::WeakRef<gtk::Button>,
) {
    match res {
        Ok(()) => {
            if let Some(d) = dlg_weak.upgrade() {
                d.close();
            }
        }
        Err(err) => {
            if let Some(lbl) = status_weak.upgrade() {
                let msg = format!(
                    "Could not open browser ({err}). Use Copy Issue URL or Copy/Save Redacted Bundle below."
                );
                set_export_status(&lbl, &msg);
            }
            if let Some(btn) = copy_url_weak.upgrade() {
                btn.set_visible(true);
            }
        }
    }
}

fn wire_open_github_button<F>(
    buttons: (&gtk::Button, &gtk::Button),
    target: (&adw::Dialog, &Rc<RefCell<FeedbackDialogState>>, &gtk::Label),
    launcher: F,
) where
    F: Fn(&adw::Dialog, &str, UriLaunchCallback) + 'static,
{
    let (open_btn, copy_url_btn) = buttons;
    let (dialog, state, export_status) = target;
    let (st_open, dlg_open, status_open, copy_url_for_open) = (
        Rc::clone(state),
        dialog.clone(),
        export_status.clone(),
        copy_url_btn.clone(),
    );
    let launch_fn = Rc::new(launcher);
    open_btn.connect_clicked(move |_| {
        let url = {
            let mut guard = st_open.borrow_mut();
            let _ = guard.rebuild_report_and_url();
            guard.last_issue_url.clone()
        };
        let (dw, sw, cw) = (
            dlg_open.downgrade(),
            status_open.downgrade(),
            copy_url_for_open.downgrade(),
        );
        launch_fn(
            &dlg_open,
            &url,
            Box::new(move |res| handle_github_launch_result(res, &dw, &sw, &cw)),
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
    let (st, dlg, status) = (Rc::clone(state), dialog.clone(), export_status.clone());
    btn.connect_clicked(move |_| {
        let text = extract_text(&st.borrow());
        gtk::prelude::WidgetExt::clipboard(&dlg).set_text(&text);
        set_export_status(&status, status_msg);
    });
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
    let btns = build_dialog_wrap_box();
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
    let open_btn = mk("Open on GitHub");
    copy_url_btn.set_visible(false);
    open_btn.add_css_class("suggested-action");

    let target = (dialog, state, export_status);
    wire_clipboard_copy_button(
        &copy_btn,
        target,
        "Copied redacted Markdown bundle to clipboard — paste it into the GitHub issue.",
        |s| s.full_report.to_markdown(),
    );
    wire_clipboard_copy_button(
        &copy_url_btn,
        target,
        "Copied pre-filled GitHub issue URL to clipboard.",
        |s| s.last_issue_url.clone(),
    );
    wire_save_bundle_button(&save_btn, target);
    wire_open_github_button((&open_btn, &copy_url_btn), target, launcher);
    btns
}
