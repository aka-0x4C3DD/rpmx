//! Updates, Scopes, `AppImage` integration, ignored packages placeholder, and systemd timer row.

use std::cell::RefCell;
use std::rc::Rc;

use relm4::{adw, adw::prelude::*, gtk, gtk::gio, gtk::glib};
use rpmx_core::config::RpmxConfig;

use super::super::pages::set_button_a11y_label;
use super::preferences::scope_to_index;
use super::preferences_actions::build_ignored_group;
use super::preferences_wiring::{TimerActionCtx, TimerActionKind, wire_timer_action};
use super::{
    build_page_reset_group, configure_row_suffix_button, named_spin_row, new_named_combo_row,
    new_named_preferences_group, new_named_preferences_page, set_row_a11y_description,
};
use crate::systemd::{TimerStatus, query_timer_status};

pub(super) struct UpdatesWidgets {
    pub(super) fp_scope: adw::ComboRow,
    pub(super) tb_scope: adw::ComboRow,
    pub(super) ai_dir_row: adw::ActionRow,
    pub(super) ai_choose_btn: gtk::Button,
    pub(super) ai_reset_btn: gtk::Button,
    pub(super) ai_desktop: adw::SwitchRow,
    pub(super) ai_auto: adw::SwitchRow,
    pub(super) check_on_startup: adw::SwitchRow,
    pub(super) interval: adw::SpinRow,
    pub(super) notif: adw::SwitchRow,
    pub(super) reboot: adw::SwitchRow,
    pub(super) ignored_group: adw::PreferencesGroup,
    pub(super) ignored_rows: Rc<RefCell<Vec<adw::ActionRow>>>,
    pub(super) ignored_add_entry: adw::EntryRow,
    pub(super) ignored_add_btn: gtk::Button,
    pub(super) ignored_err_lbl: gtk::Label,
    pub(super) ignored_err_row: adw::PreferencesRow,
}

pub(super) struct UpdatesPageParts {
    pub(super) page: adw::PreferencesPage,
    pub(super) widgets: UpdatesWidgets,
    pub(super) reset_btn: gtk::Button,
}

pub(super) fn build_updates_page(cfg: &RpmxConfig, narrow: bool) -> UpdatesPageParts {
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

pub(super) fn sync_appimage_dir_subtitle(
    row: &adw::ActionRow,
    reset_btn: &gtk::Button,
    cfg: &RpmxConfig,
) {
    let custom = cfg.appimage.dir.as_deref().filter(|s| !s.trim().is_empty());
    let sub = custom.map_or_else(
        || "~/.local/share/rpmx/appimages (Default)".to_owned(),
        ToOwned::to_owned,
    );
    row.set_subtitle(&sub);
    reset_btn.set_sensitive(custom.is_some());
}

/// Widget handles for the Preferences background timer status row.
pub struct TimerUiWidgets<'a> {
    /// Parent row displaying timer status in its subtitle.
    pub row: &'a adw::ActionRow,
    /// Action button that installs or updates the user timer interval.
    pub install_btn: &'a gtk::Button,
    /// Action button that disables the active timer.
    pub disable_btn: &'a gtk::Button,
    /// Action button that removes the user timer unit files.
    pub remove_btn: &'a gtk::Button,
}

fn set_timer_buttons_sensitive(w: &TimerUiWidgets<'_>, install: bool, disable: bool, remove: bool) {
    w.install_btn.set_sensitive(install);
    w.disable_btn.set_sensitive(disable);
    w.remove_btn.set_sensitive(remove);
}

fn apply_timer_known_status(
    w: &TimerUiWidgets<'_>,
    subtitle: &str,
    install_label: &str,
    a11y_label: &str,
    sens: (bool, bool, bool),
) {
    let narrow = w.install_btn.has_css_class("rpmx-narrow-wrap");
    w.row.set_subtitle(subtitle);
    w.install_btn.set_label(install_label);
    configure_row_suffix_button(w.install_btn, narrow);
    set_button_a11y_label(w.install_btn, a11y_label, Some(w.row.upcast_ref()));
    set_timer_buttons_sensitive(w, sens.0, sens.1, sens.2);
}

/// Updates the Preferences `systemd --user` timer row subtitle and button availability.
pub fn apply_timer_ui_status(
    widgets: &TimerUiWidgets<'_>,
    res: &Result<TimerStatus, String>,
    fallback_status: Option<&TimerStatus>,
) {
    match res {
        Ok(TimerStatus::Enabled) => apply_timer_known_status(
            widgets,
            "Active — checks periodically in the background",
            "Update Interval",
            "Update background timer interval",
            (true, true, true),
        ),
        Ok(TimerStatus::Disabled) => apply_timer_known_status(
            widgets,
            "Installed but disabled",
            "Enable Timer",
            "Enable background update timer",
            (true, false, true),
        ),
        Ok(TimerStatus::NotInstalled) => apply_timer_known_status(
            widgets,
            "Not installed (opt-in background timer)",
            "Enable Timer",
            "Enable background update timer",
            (true, false, false),
        ),
        Ok(TimerStatus::Unsupported(reason)) => {
            widgets.row.set_subtitle(reason);
            set_timer_buttons_sensitive(widgets, false, false, false);
        }
        Err(reason) => {
            if let Some(live) = fallback_status {
                apply_timer_ui_status(widgets, &Ok(live.clone()), None);
            } else {
                set_timer_buttons_sensitive(widgets, true, false, false);
            }
            // Keep explicit systemctl stderr error visible after syncing controls.
            widgets.row.set_subtitle(reason);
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

fn wire_timer_controls<F>(
    row: &adw::ActionRow,
    interval: &adw::SpinRow,
    buttons: (&gtk::Button, &gtk::Button, &gtk::Button),
    sync_cb: F,
) where
    F: Fn(Result<TimerStatus, String>, Option<TimerStatus>) + Clone + 'static,
{
    let (install_btn, disable_btn, remove_btn) = buttons;
    for (trigger, kind) in [
        (install_btn, TimerActionKind::Install),
        (disable_btn, TimerActionKind::Disable),
        (remove_btn, TimerActionKind::Remove),
    ] {
        wire_timer_action(
            &TimerActionCtx {
                trigger,
                interval,
                row,
                install_btn,
                disable_btn,
                remove_btn,
                kind,
            },
            sync_cb.clone(),
        );
    }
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
            let widgets = TimerUiWidgets {
                row: &row_ref,
                install_btn: &ib,
                disable_btn: &db,
                remove_btn: &rb,
            };
            apply_timer_ui_status(&widgets, &res, fallback.as_ref());
        }
    };
    let sync_init = sync_timer_ui.clone();
    glib::MainContext::default().spawn_local(async move {
        if let Ok(st) = gio::spawn_blocking(query_timer_status).await {
            sync_init(Ok(st), None);
        }
    });
    wire_timer_controls(
        &systemd_row,
        interval,
        (&install_btn, &disable_btn, &remove_btn),
        sync_timer_ui,
    );
    systemd_row
}
