//! Libadwaita dialogs: Task Centre, Confirmation Sheet, 3-page Preferences, Feedback, and About.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::{gio, glib};
use rpmx_core::APP_ID;
use rpmx_core::config::{DownloadAccelerator, RpmxConfig, ScopeSetting};
use rpmx_core::diagnostics::IssueTemplate;
use rpmx_core::scheduler::{ExecutionScheduler, PlanDelta, ScopeChoice, TaskState};

use crate::model::{
    ConfirmationDraft, FeedbackDraft, PreferencesPageId, format_task_state_label,
    reset_preferences_page, updates_cache_marker_path,
};
use crate::systemd::{TimerOperation, TimerStatus, apply_timer_operation, query_timer_status};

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
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();

    let snap = scheduler.snapshot();
    if snap.tasks.is_empty() {
        content.append(
            &adw::StatusPage::builder()
                .icon_name("object-select-symbolic")
                .title("No Active Tasks")
                .description("Queued, awaiting, and completed package tasks appear here.")
                .build(),
        );
    } else {
        let group = adw::PreferencesGroup::builder()
            .title("Scheduled and Active Operations")
            .build();
        for task in snap.tasks.iter().rev().take(20) {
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
            if let Some(pct) = task.progress_percent {
                let pct_lbl = gtk::Label::new(Some(&format!("{pct:.0}%")));
                pct_lbl.add_css_class("dim-label");
                row.add_suffix(&pct_lbl);
            }
            if !task.state.is_terminal() {
                let btn = gtk::Button::with_label("Cancel");
                btn.add_css_class("rpmx-btn");
                if task.state == TaskState::RunningNonInterruptible || !task.cancellable {
                    btn.set_sensitive(false);
                    btn.set_tooltip_text(Some(
                        "Transaction is committing cleanly and cannot be interrupted safely.",
                    ));
                } else {
                    let sched = Arc::clone(scheduler);
                    let id = task.id;
                    let dlg = dialog.clone();
                    btn.connect_clicked(move |_| {
                        let _ = sched.cancel(id);
                        dlg.close();
                    });
                }
                row.add_suffix(&btn);
            }
            group.add(&row);
        }
        content.append(&group);
    }

    toolbar.set_content(Some(
        &gtk::ScrolledWindow::builder().child(&content).build(),
    ));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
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
    let dialog = adw::Dialog::builder()
        .title("Review Transaction")
        .content_width(500)
        .content_height(460)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();

    append_confirmation_summary(&body, draft);
    if let Some(ref delta) = draft.delta {
        append_delta_group(&body, delta);
    }

    let state = Rc::new(RefCell::new(draft.clone()));
    let sha_err_lbl = append_confirmation_options(&body, draft, &state);
    let actions = build_confirmation_actions(
        &dialog,
        draft.task_id,
        &state,
        sha_err_lbl,
        scheduler,
        on_complete,
    );

    toolbar.set_content(Some(&gtk::ScrolledWindow::builder().child(&body).build()));
    toolbar.add_bottom_bar(&actions);
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn append_confirmation_summary(body: &gtk::Box, draft: &ConfirmationDraft) {
    let header = adw::ActionRow::builder()
        .title(&draft.plan.summary)
        .subtitle(format!(
            "Source: {} • Elevation: {}",
            draft.plan.source,
            if draft.plan.requires_elevation {
                "Administrator (Polkit)"
            } else {
                "Unprivileged"
            }
        ))
        .use_markup(false)
        .build();
    let header_group = adw::PreferencesGroup::new();
    header_group.add(&header);
    body.append(&header_group);

    if !draft.plan.changes.is_empty() {
        let ch_group = adw::PreferencesGroup::builder()
            .title("Planned Changes")
            .build();
        for ch in draft.plan.changes.iter().take(15) {
            ch_group.add(
                &adw::ActionRow::builder()
                    .title(format!("{} {}", ch.action, ch.name))
                    .subtitle(ch.version.as_deref().unwrap_or(&ch.source))
                    .use_markup(false)
                    .build(),
            );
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
        delta_group.add(
            &adw::ActionRow::builder()
                .title(format!("+ {} {}", ch.action, ch.name))
                .subtitle(ch.version.as_deref().unwrap_or("latest"))
                .use_markup(false)
                .build(),
        );
    }
    for ch in &delta.removed {
        delta_group.add(
            &adw::ActionRow::builder()
                .title(format!("- {} {}", ch.action, ch.name))
                .use_markup(false)
                .build(),
        );
    }
    for (old, new) in &delta.version_changed {
        delta_group.add(
            &adw::ActionRow::builder()
                .title(format!("~ {}", new.name))
                .subtitle(format!(
                    "{} -> {}",
                    old.version.as_deref().unwrap_or("?"),
                    new.version.as_deref().unwrap_or("?")
                ))
                .use_markup(false)
                .build(),
        );
    }
    body.append(&delta_group);
}

fn append_confirmation_options(
    body: &gtk::Box,
    draft: &ConfirmationDraft,
    state: &Rc<RefCell<ConfirmationDraft>>,
) -> gtk::Label {
    let opts_group = adw::PreferencesGroup::new();
    if draft.allow_scope_choice {
        let model = gtk::StringList::new(&["User (~/.local)", "System (/usr/local)"]);
        let combo = adw::ComboRow::builder()
            .title("Installation Scope")
            .subtitle("Configured to ask per transaction")
            .model(&model)
            .build();
        if draft.selected_scope == Some(ScopeChoice::System) {
            combo.set_selected(1);
        }
        let st_ref = Rc::clone(state);
        combo.connect_selected_notify(move |c| {
            st_ref.borrow_mut().selected_scope = Some(if c.selected() == 1 {
                ScopeChoice::System
            } else {
                ScopeChoice::User
            });
        });
        opts_group.add(&combo);
    }

    let sha_err_lbl = gtk::Label::new(None);
    sha_err_lbl.add_css_class("error");
    sha_err_lbl.set_halign(gtk::Align::Start);
    sha_err_lbl.set_visible(false);

    if draft.plan.source == "tarball" && draft.plan.action == "install" {
        let sha_row = adw::EntryRow::builder()
            .title(if draft.requires_sha256 {
                "SHA256 Checksum (Required)"
            } else {
                "Optional SHA256 Checksum"
            })
            .build();
        let st_ref = Rc::clone(state);
        sha_row.connect_changed(move |entry| {
            st_ref.borrow_mut().sha256_hex = entry.text().to_string();
        });
        opts_group.add(&sha_row);
    }
    if draft.allow_scope_choice || draft.plan.source == "tarball" {
        body.append(&opts_group);
        body.append(&sha_err_lbl);
    }
    sha_err_lbl
}

fn build_confirmation_actions<F>(
    dialog: &adw::Dialog,
    tid: rpmx_core::scheduler::TaskId,
    state: &Rc<RefCell<ConfirmationDraft>>,
    sha_err_lbl: gtk::Label,
    scheduler: &Arc<ExecutionScheduler>,
    on_complete: F,
) -> gtk::Box
where
    F: Fn(bool) + 'static,
{
    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(16)
        .margin_end(16)
        .halign(gtk::Align::End)
        .build();
    let cancel_btn = gtk::Button::with_label("Cancel");
    cancel_btn.add_css_class("rpmx-btn");
    let confirm_btn = gtk::Button::with_label("Apply");
    confirm_btn.add_css_class("suggested-action");
    confirm_btn.add_css_class("rpmx-btn");

    let on_done: Rc<dyn Fn(bool)> = Rc::new(on_complete);
    {
        let sched = Arc::clone(scheduler);
        let dlg = dialog.clone();
        let done_cb = Rc::clone(&on_done);
        cancel_btn.connect_clicked(move |_| {
            let _ = sched.cancel(tid);
            dlg.close();
            done_cb(false);
        });
    }
    {
        let sched = Arc::clone(scheduler);
        let dlg = dialog.clone();
        let done_cb = Rc::clone(&on_done);
        let st_ref = Rc::clone(state);
        confirm_btn.connect_clicked(move |_| {
            let current = st_ref.borrow();
            match current.validate_before_confirm() {
                Ok(overrides) => {
                    let _ = sched.confirm(current.task_id, &overrides);
                    dlg.close();
                    done_cb(true);
                }
                Err(msg) => {
                    sha_err_lbl.set_text(&msg);
                    sha_err_lbl.set_visible(true);
                }
            }
        });
    }
    actions.append(&cancel_btn);
    actions.append(&confirm_btn);
    actions
}

#[derive(Clone)]
struct PrefInputs {
    enabled: adw::EntryRow,
    priority: adw::EntryRow,
    fp_scope: adw::ComboRow,
    tb_scope: adw::ComboRow,
    interval: adw::SpinRow,
    notif: adw::SwitchRow,
    reboot: adw::SwitchRow,
    ignored: adw::EntryRow,
    ai_desktop: adw::SwitchRow,
    ai_auto: adw::SwitchRow,
    offline: adw::SwitchRow,
    parallel: adw::SpinRow,
    accel: adw::ComboRow,
    icons: adw::SwitchRow,
    ttl: adw::SpinRow,
    req_sha: adw::SwitchRow,
    trust_repos: adw::SwitchRow,
    backup: adw::SwitchRow,
    max_bk: adw::SpinRow,
    log_ret: adw::SpinRow,
    log_verb: adw::SwitchRow,
}

impl PrefInputs {
    fn read_into_config(&self, mut cfg: RpmxConfig) -> RpmxConfig {
        cfg.enabled = split_csv(&self.enabled.text());
        cfg.priority = split_csv(&self.priority.text());
        cfg.flatpak_scope_setting = index_to_scope(self.fp_scope.selected());
        cfg.flatpak_scope = cfg.flatpak_scope_setting.flatpak_default();
        cfg.tarball_scope_setting = index_to_scope(self.tb_scope.selected());
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            cfg.updates.check_interval = self.interval.value() as u32;
            cfg.downloads.parallel = (self.parallel.value() as u8).clamp(1, 20);
            cfg.cache_ttl_minutes = self.ttl.value() as u32;
            cfg.rollback.max_backups = self.max_bk.value() as u32;
            cfg.logs.retention = self.log_ret.value() as u32;
        }
        cfg.updates.notifications = self.notif.is_active();
        cfg.updates.ask_for_reboot = self.reboot.is_active();
        cfg.updates.ignored = split_csv(&self.ignored.text());
        cfg.appimage.desktop_entry = self.ai_desktop.is_active();
        cfg.appimage.auto_update = self.ai_auto.is_active();
        cfg.offline = self.offline.is_active();
        cfg.downloads.accelerator = match self.accel.selected() {
            1 => DownloadAccelerator::Curl,
            2 => DownloadAccelerator::Aria2c,
            _ => DownloadAccelerator::Auto,
        };
        cfg.downloads.icons = self.icons.is_active();
        cfg.security.require_sha256 = self.req_sha.is_active();
        cfg.security.confirm_third_party_repos = self.trust_repos.is_active();
        cfg.rollback.backup_on_overwrite = self.backup.is_active();
        cfg.logs.verbose = self.log_verb.is_active();
        cfg
    }

    fn sync_from_config(&self, cfg: &RpmxConfig) {
        self.enabled.set_text(&cfg.enabled.join(","));
        self.priority.set_text(&cfg.priority.join(","));
        self.fp_scope
            .set_selected(scope_to_index(cfg.flatpak_scope_setting));
        self.tb_scope
            .set_selected(scope_to_index(cfg.tarball_scope_setting));
        self.interval
            .set_value(f64::from(cfg.updates.check_interval));
        self.notif.set_active(cfg.updates.notifications);
        self.reboot.set_active(cfg.updates.ask_for_reboot);
        self.ignored.set_text(&cfg.updates.ignored.join(","));
        self.ai_desktop.set_active(cfg.appimage.desktop_entry);
        self.ai_auto.set_active(cfg.appimage.auto_update);
        self.offline.set_active(cfg.offline);
        self.parallel.set_value(f64::from(cfg.downloads.parallel));
        self.accel.set_selected(match cfg.downloads.accelerator {
            DownloadAccelerator::Auto => 0,
            DownloadAccelerator::Curl => 1,
            DownloadAccelerator::Aria2c => 2,
        });
        self.icons.set_active(cfg.downloads.icons);
        self.ttl.set_value(f64::from(cfg.cache_ttl_minutes));
        self.req_sha.set_active(cfg.security.require_sha256);
        self.trust_repos
            .set_active(cfg.security.confirm_third_party_repos);
        self.backup.set_active(cfg.rollback.backup_on_overwrite);
        self.max_bk.set_value(f64::from(cfg.rollback.max_backups));
        self.log_ret.set_value(f64::from(cfg.logs.retention));
        self.log_verb.set_active(cfg.logs.verbose);
    }
}

/// Presents the searchable 3-page `adw::PreferencesDialog` backed by `RpmxConfig::save()`.
pub fn present_preferences_dialog<F>(
    parent: &adw::ApplicationWindow,
    initial_config: &RpmxConfig,
    on_saved: F,
) where
    F: Fn(RpmxConfig) + 'static,
{
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .search_enabled(true)
        .build();
    let state = Rc::new(RefCell::new(initial_config.clone()));
    let on_saved: Rc<dyn Fn(RpmxConfig)> = Rc::new(on_saved);

    let (p_sources, enabled, priority, reset_src) = build_sources_page(initial_config);
    let (
        p_updates,
        fp_scope,
        tb_scope,
        ai_desktop,
        ai_auto,
        interval,
        notif,
        reboot,
        ignored,
        reset_upd,
    ) = build_updates_page(initial_config);
    let (
        p_adv,
        offline,
        parallel,
        accel,
        icons,
        ttl,
        req_sha,
        trust_repos,
        backup,
        max_bk,
        log_ret,
        log_verb,
        save_btn,
        reset_adv,
    ) = build_advanced_page(initial_config);

    dialog.add(&p_sources);
    dialog.add(&p_updates);
    dialog.add(&p_adv);

    let inputs = PrefInputs {
        enabled,
        priority,
        fp_scope,
        tb_scope,
        interval,
        notif,
        reboot,
        ignored,
        ai_desktop,
        ai_auto,
        offline,
        parallel,
        accel,
        icons,
        ttl,
        req_sha,
        trust_repos,
        backup,
        max_bk,
        log_ret,
        log_verb,
    };

    let dlg = dialog.clone();
    let cb = Rc::clone(&on_saved);
    let st = Rc::clone(&state);
    let save_inputs = inputs.clone();
    save_btn.connect_clicked(move |_| {
        let cfg = save_inputs.read_into_config(st.borrow().clone());
        if cfg.save().is_ok() {
            *st.borrow_mut() = cfg.clone();
            cb(cfg);
            dlg.close();
        }
    });

    wire_section_reset(
        &reset_src,
        &state,
        &on_saved,
        &inputs,
        PreferencesPageId::Sources,
    );
    wire_section_reset(
        &reset_upd,
        &state,
        &on_saved,
        &inputs,
        PreferencesPageId::UpdatesAndBehavior,
    );
    wire_section_reset(
        &reset_adv,
        &state,
        &on_saved,
        &inputs,
        PreferencesPageId::Advanced,
    );
    dialog.present(Some(parent));
}

fn build_sources_page(
    cfg: &RpmxConfig,
) -> (
    adw::PreferencesPage,
    adw::EntryRow,
    adw::EntryRow,
    gtk::Button,
) {
    let page = adw::PreferencesPage::builder()
        .title("Sources")
        .icon_name("network-server-symbolic")
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("Source Routing and Priority")
        .description("Configure active sources and search/install fallback order.")
        .build();
    let enabled = adw::EntryRow::builder()
        .title("Enabled Sources (comma-separated)")
        .text(cfg.enabled.join(","))
        .build();
    let priority = adw::EntryRow::builder()
        .title("Source Priority Order")
        .text(cfg.priority.join(","))
        .build();
    let reset = gtk::Button::with_label("Reset Sources to Defaults");
    reset.add_css_class("rpmx-btn");
    group.add(&enabled);
    group.add(&priority);
    group.add(&reset);
    page.add(&group);
    (page, enabled, priority, reset)
}

#[allow(clippy::type_complexity)]
fn build_updates_page(
    cfg: &RpmxConfig,
) -> (
    adw::PreferencesPage,
    adw::ComboRow,
    adw::ComboRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::EntryRow,
    gtk::Button,
) {
    let page = adw::PreferencesPage::builder()
        .title("Updates")
        .icon_name("software-update-available-symbolic")
        .build();
    let scope_group = adw::PreferencesGroup::builder()
        .title("Scopes and AppImage Integration")
        .build();
    let scope_model = gtk::StringList::new(&["user", "system", "ask"]);
    let fp_scope = adw::ComboRow::builder()
        .title("Flatpak Scope")
        .model(&scope_model)
        .selected(scope_to_index(cfg.flatpak_scope_setting))
        .build();
    let tb_scope = adw::ComboRow::builder()
        .title("Tarball Scope")
        .model(&scope_model)
        .selected(scope_to_index(cfg.tarball_scope_setting))
        .build();
    let ai_desktop = adw::SwitchRow::builder()
        .title("Create AppImage Desktop Shortcuts")
        .active(cfg.appimage.desktop_entry)
        .build();
    let ai_auto = adw::SwitchRow::builder()
        .title("Use AppImageUpdate Delta Updates")
        .active(cfg.appimage.auto_update)
        .build();
    scope_group.add(&fp_scope);
    scope_group.add(&tb_scope);
    scope_group.add(&ai_desktop);
    scope_group.add(&ai_auto);
    page.add(&scope_group);

    let upd_group = adw::PreferencesGroup::builder()
        .title("Update Polling, Notifications, and Ignored Packages")
        .build();
    let interval = adw::SpinRow::with_range(0.0, 10080.0, 30.0);
    interval.set_title("Check Interval (minutes)");
    interval.set_value(f64::from(cfg.updates.check_interval));
    let notif = adw::SwitchRow::builder()
        .title("Desktop Update Notifications")
        .active(cfg.updates.notifications)
        .build();
    let reboot = adw::SwitchRow::builder()
        .title("Highlight Reboot Prompts")
        .active(cfg.updates.ask_for_reboot)
        .build();
    let ignored = adw::EntryRow::builder()
        .title("Ignored Packages")
        .text(cfg.updates.ignored.join(","))
        .build();
    let systemd_row = build_timer_row(&interval);
    let reset = gtk::Button::with_label("Reset Behavior to Defaults");
    reset.add_css_class("rpmx-btn");
    upd_group.add(&interval);
    upd_group.add(&notif);
    upd_group.add(&reboot);
    upd_group.add(&ignored);
    upd_group.add(&systemd_row);
    upd_group.add(&reset);
    page.add(&upd_group);

    (
        page, fp_scope, tb_scope, ai_desktop, ai_auto, interval, notif, reboot, ignored, reset,
    )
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
    match res {
        Ok(TimerStatus::Enabled) => {
            row.set_subtitle("Active — checks periodically in the background");
            install_btn.set_label("Update Interval");
            install_btn.set_sensitive(true);
            disable_btn.set_sensitive(true);
            remove_btn.set_sensitive(true);
        }
        Ok(TimerStatus::Disabled) => {
            row.set_subtitle("Installed but disabled");
            install_btn.set_label("Enable Timer");
            install_btn.set_sensitive(true);
            disable_btn.set_sensitive(false);
            remove_btn.set_sensitive(true);
        }
        Ok(TimerStatus::NotInstalled) => {
            row.set_subtitle("Not installed (opt-in background timer)");
            install_btn.set_label("Enable Timer");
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
    let systemd_row = adw::ActionRow::builder()
        .title("Background Update Check Timer (systemd --user)")
        .subtitle("Checking timer availability…")
        .use_markup(false)
        .build();
    let timer_btns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk::Align::Center)
        .build();
    let install_btn = gtk::Button::with_label("Enable Timer");
    let disable_btn = gtk::Button::with_label("Disable");
    let remove_btn = gtk::Button::with_label("Remove");
    remove_btn.add_css_class("destructive-action");
    for b in [&install_btn, &disable_btn, &remove_btn] {
        b.add_css_class("rpmx-btn");
        b.set_sensitive(false);
        timer_btns.append(b);
    }
    systemd_row.add_suffix(&timer_btns);

    let sync_timer_ui = {
        let row_ref = systemd_row.clone();
        let ib = install_btn.clone();
        let db = disable_btn.clone();
        let rb = remove_btn.clone();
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

    for (trigger, is_install, is_remove) in [
        (&install_btn, true, false),
        (&disable_btn, false, false),
        (&remove_btn, false, true),
    ] {
        wire_timer_action(
            trigger,
            interval,
            &systemd_row,
            &install_btn,
            &disable_btn,
            &remove_btn,
            sync_timer_ui.clone(),
            is_install,
            is_remove,
        );
    }
    systemd_row
}

#[allow(clippy::type_complexity)]
fn build_advanced_page(
    cfg: &RpmxConfig,
) -> (
    adw::PreferencesPage,
    adw::SwitchRow,
    adw::SpinRow,
    adw::ComboRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SpinRow,
    adw::SwitchRow,
    gtk::Button,
    gtk::Button,
) {
    let page = adw::PreferencesPage::builder()
        .title("Advanced")
        .icon_name("preferences-system-symbolic")
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("Network, Parallel Downloads, and Cache")
        .build();
    let offline = adw::SwitchRow::builder()
        .title("Offline Mode")
        .active(cfg.offline)
        .build();
    let parallel = adw::SpinRow::with_range(1.0, 20.0, 1.0);
    parallel.set_title("Parallel Downloads");
    parallel.set_value(f64::from(cfg.downloads.parallel));
    let accel_model = gtk::StringList::new(&["auto", "curl", "aria2c"]);
    let accel = adw::ComboRow::builder()
        .title("Download Accelerator")
        .model(&accel_model)
        .selected(match cfg.downloads.accelerator {
            DownloadAccelerator::Auto => 0,
            DownloadAccelerator::Curl => 1,
            DownloadAccelerator::Aria2c => 2,
        })
        .build();
    let icons = adw::SwitchRow::builder()
        .title("Allow Remote HTTPS Icon Downloads")
        .active(cfg.downloads.icons)
        .build();
    let ttl = adw::SpinRow::with_range(0.0, 10080.0, 15.0);
    ttl.set_title("Metadata Cache TTL (minutes)");
    ttl.set_value(f64::from(cfg.cache_ttl_minutes));

    let (exp, req_sha, trust_repos, backup, max_bk, log_ret, log_verb) =
        build_security_expander(cfg);

    let cache_row = adw::ActionRow::builder()
        .title("Clear GUI Updates Cache")
        .build();
    let clear_btn = gtk::Button::with_label("Clear Cache");
    clear_btn.add_css_class("rpmx-btn");
    clear_btn.connect_clicked(|b| {
        let _ = std::fs::remove_file(updates_cache_marker_path());
        b.set_label("Cleared");
        b.set_sensitive(false);
    });
    cache_row.add_suffix(&clear_btn);

    let save_btn = gtk::Button::with_label("Save Configuration");
    save_btn.add_css_class("suggested-action");
    save_btn.add_css_class("rpmx-btn");
    let reset = gtk::Button::with_label("Reset Advanced to Defaults");
    reset.add_css_class("rpmx-btn");

    group.add(&offline);
    group.add(&parallel);
    group.add(&accel);
    group.add(&icons);
    group.add(&ttl);
    group.add(&exp);
    group.add(&cache_row);
    group.add(&save_btn);
    group.add(&reset);
    page.add(&group);

    (
        page,
        offline,
        parallel,
        accel,
        icons,
        ttl,
        req_sha,
        trust_repos,
        backup,
        max_bk,
        log_ret,
        log_verb,
        save_btn,
        reset,
    )
}

fn build_security_expander(
    cfg: &RpmxConfig,
) -> (
    adw::ExpanderRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::SwitchRow,
    adw::SpinRow,
    adw::SpinRow,
    adw::SwitchRow,
) {
    let exp = adw::ExpanderRow::builder()
        .title("Security, Rollback, and Diagnostics")
        .subtitle("Trust prompts, SHA256 policy, backup retention, and redacted logs")
        .build();
    let req_sha = adw::SwitchRow::builder()
        .title("Require SHA256 for Tarballs")
        .active(cfg.security.require_sha256)
        .build();
    let trust_repos = adw::SwitchRow::builder()
        .title("Confirm Third-Party Repos (COPR / OBS)")
        .active(cfg.security.confirm_third_party_repos)
        .build();
    let backup = adw::SwitchRow::builder()
        .title("Backup on Overwrite")
        .active(cfg.rollback.backup_on_overwrite)
        .build();
    let max_bk = adw::SpinRow::with_range(0.0, 100.0, 1.0);
    max_bk.set_title("Max Rollback Backups");
    max_bk.set_value(f64::from(cfg.rollback.max_backups));
    let log_ret = adw::SpinRow::with_range(0.0, 50.0, 1.0);
    log_ret.set_title("Diagnostic Log Retention");
    log_ret.set_value(f64::from(cfg.logs.retention));
    let log_verb = adw::SwitchRow::builder()
        .title("Verbose Diagnostic Logs")
        .active(cfg.logs.verbose)
        .build();
    exp.add_row(&req_sha);
    exp.add_row(&trust_repos);
    exp.add_row(&backup);
    exp.add_row(&max_bk);
    exp.add_row(&log_ret);
    exp.add_row(&log_verb);
    (exp, req_sha, trust_repos, backup, max_bk, log_ret, log_verb)
}

#[allow(clippy::too_many_arguments)]
fn wire_timer_action<F>(
    trigger: &gtk::Button,
    interval: &adw::SpinRow,
    row: &adw::ActionRow,
    install_btn: &gtk::Button,
    disable_btn: &gtk::Button,
    remove_btn: &gtk::Button,
    sync_cb: F,
    is_install: bool,
    is_remove: bool,
) where
    F: Fn(Result<TimerStatus, String>, Option<TimerStatus>) + Clone + 'static,
{
    let int_ref = interval.clone();
    let row_ref = row.clone();
    let ib = install_btn.clone();
    let db = disable_btn.clone();
    let rb = remove_btn.clone();
    trigger.connect_clicked(move |_| {
        ib.set_sensitive(false);
        db.set_sensitive(false);
        rb.set_sensitive(false);
        row_ref.set_subtitle("Updating background timer…");
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mins = int_ref.value().max(15.0) as u32;
        let op = if is_install {
            TimerOperation::Install {
                interval_minutes: mins,
            }
        } else if is_remove {
            TimerOperation::Remove
        } else {
            TimerOperation::Disable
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

fn wire_section_reset(
    btn: &gtk::Button,
    state: &Rc<RefCell<RpmxConfig>>,
    on_saved: &Rc<dyn Fn(RpmxConfig)>,
    inputs: &PrefInputs,
    page: PreferencesPageId,
) {
    let st = Rc::clone(state);
    let cb = Rc::clone(on_saved);
    let inp = inputs.clone();
    btn.connect_clicked(move |_| {
        let mut cfg = st.borrow().clone();
        reset_preferences_page(&mut cfg, page);
        if cfg.save().is_ok() {
            *st.borrow_mut() = cfg.clone();
            inp.sync_from_config(&cfg);
            cb(cfg);
        }
    });
}

/// Shows the `"Report Issue / Send Feedback"` dialog with opt-in redacted log export.
pub fn present_feedback_dialog(parent: &adw::ApplicationWindow, config: &RpmxConfig) {
    let dialog = adw::Dialog::builder()
        .title("Report Issue / Send Feedback")
        .content_width(480)
        .content_height(380)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let box_ui = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();

    let draft = Rc::new(RefCell::new(FeedbackDraft::for_template(
        IssueTemplate::BugReport,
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
        .title("Attach redacted system info and logs")
        .subtitle("Scrubs $USER, $HOME, credentials, and tokens automatically")
        .active(true)
        .build();
    group.add(&tmpl_combo);
    group.add(&attach_sw);
    box_ui.append(&group);

    let export_status = gtk::Label::new(None);
    export_status.set_wrap(true);
    export_status.add_css_class("dim-label");
    box_ui.append(&export_status);

    wire_feedback_controls(&tmpl_combo, &attach_sw, &draft);
    append_feedback_buttons(&box_ui, &dialog, config, &draft, export_status);

    toolbar.set_content(Some(&box_ui));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn wire_feedback_controls(
    tmpl_combo: &adw::ComboRow,
    attach_sw: &adw::SwitchRow,
    draft: &Rc<RefCell<FeedbackDraft>>,
) {
    let dr = Rc::clone(draft);
    let sw = attach_sw.clone();
    tmpl_combo.connect_selected_notify(move |c| {
        let tmpl = match c.selected() {
            1 => IssueTemplate::FeatureRequest,
            2 => IssueTemplate::Feedback,
            _ => IssueTemplate::BugReport,
        };
        let next = FeedbackDraft::for_template(tmpl);
        sw.set_active(next.attach_diagnostics);
        *dr.borrow_mut() = next;
    });
    let dr2 = Rc::clone(draft);
    attach_sw.connect_active_notify(move |switch_row| {
        dr2.borrow_mut().attach_diagnostics = switch_row.is_active();
    });
}

fn append_feedback_buttons(
    box_ui: &gtk::Box,
    dialog: &adw::Dialog,
    config: &RpmxConfig,
    draft: &Rc<RefCell<FeedbackDraft>>,
    export_status: gtk::Label,
) {
    let btns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .build();
    let export_btn = gtk::Button::with_label("Export Redacted Logs");
    export_btn.add_css_class("rpmx-btn");
    let open_btn = gtk::Button::with_label("Open on GitHub");
    open_btn.add_css_class("suggested-action");
    open_btn.add_css_class("rpmx-btn");

    let cfg1 = config.clone();
    let dr1 = Rc::clone(draft);
    export_btn.connect_clicked(move |_| match dr1.borrow().export_bundle(&cfg1) {
        Ok(path) => {
            export_status.set_text(&format!(
                "Saved redacted bundle to {} — attach or paste into the GitHub issue.",
                path.display()
            ));
            if let Some(parent_dir) = path.parent() {
                let uri = gio::File::for_path(parent_dir).uri();
                let _ = gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE);
            }
        }
        Err(err) => export_status.set_text(&err),
    });

    let cfg2 = config.clone();
    let dr2 = Rc::clone(draft);
    let dlg = dialog.clone();
    open_btn.connect_clicked(move |_| {
        let (url, _, _) = dr2.borrow().build_url_and_report(&cfg2);
        let _ = gio::AppInfo::launch_default_for_uri(&url, gio::AppLaunchContext::NONE);
        dlg.close();
    });

    btns.append(&export_btn);
    btns.append(&open_btn);
    box_ui.append(&btns);
}

/// Presents the Libadwaita `AboutDialog`.
pub fn present_about_dialog(parent: &adw::ApplicationWindow) {
    let about = adw::AboutDialog::builder()
        .application_name("rpmX")
        .application_icon(APP_ID)
        .developer_name("aka-0x4C3DD")
        .version(env!("CARGO_PKG_VERSION"))
        .website("https://github.com/aka-0x4C3DD/rpmx")
        .issue_url("https://github.com/aka-0x4C3DD/rpmx/issues/new/choose")
        .license_type(gtk::License::MitX11)
        .comments("Universal Fedora and openSUSE software manager driving the headless rpmx CLI.")
        .build();
    about.present(Some(parent));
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

fn split_csv(text: &glib::GString) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}
