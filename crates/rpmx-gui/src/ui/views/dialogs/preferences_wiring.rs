//! Signal wiring for Preferences switches, sliders, combos, accent picker, and systemd timer.

use adw::prelude::*;
use gtk::{gio, glib};
use relm4::{adw, gtk};
use rpmx_core::config::{DownloadAccelerator, RpmxConfig};
use std::{cell::RefCell, rc::Rc};

use super::preferences::{
    PrefControls, PrefState, index_to_density, index_to_scheme, index_to_scope, index_to_startup,
    index_to_surface, index_to_theme, rgba_to_hex, sync_accent_controls,
};
use super::preferences_actions::{
    IgnoredAddCtx, wire_appimage_folder_buttons, wire_ignored_add, wire_import_export,
    wire_section_reset,
};
use crate::model::{PreferencesPageId, toggle_enabled_source};
use crate::systemd::{TimerOperation, TimerStatus, apply_timer_operation, query_timer_status};

pub(super) struct PrefWiringExtras<'a> {
    pub(super) ai_choose_btn: &'a gtk::Button,
    pub(super) ignored_add_entry: &'a adw::EntryRow,
    pub(super) ignored_add_btn: &'a gtk::Button,
    pub(super) ignored_err_lbl: &'a gtk::Label,
    pub(super) ignored_err_row: &'a adw::PreferencesRow,
    pub(super) export_btn: &'a gtk::Button,
    pub(super) import_btn: &'a gtk::Button,
    pub(super) resets: [(&'a gtk::Button, PreferencesPageId); 4],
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

pub(super) fn connect_preferences_dark_notify(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    let mgr = adw::StyleManager::default();
    let st_dark = Rc::clone(state);
    let (row_dark, btn_dark, rst_dark) = (
        controls.app.accent_row.clone(),
        controls.app.accent_btn.clone(),
        controls.app.accent_reset_btn.clone(),
    );
    let dark_handler = mgr.connect_dark_notify(move |_| {
        sync_preferences_accent_from_style_manager(&st_dark, &row_dark, &btn_dark, &rst_dark);
    });

    let st_accent = Rc::clone(state);
    let (row_accent, btn_accent, rst_accent) = (
        controls.app.accent_row.clone(),
        controls.app.accent_btn.clone(),
        controls.app.accent_reset_btn.clone(),
    );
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

pub(super) fn wire_all_preferences(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
    extras: &PrefWiringExtras<'_>,
) {
    wire_instant_apply(controls, state);
    wire_accent_buttons(
        &controls.app.accent_btn,
        &controls.app.accent_reset_btn,
        &controls.app.accent_row,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TimerActionKind {
    Install,
    Disable,
    Remove,
}

pub(super) struct TimerActionCtx<'a> {
    pub(super) trigger: &'a gtk::Button,
    pub(super) interval: &'a adw::SpinRow,
    pub(super) row: &'a adw::ActionRow,
    pub(super) install_btn: &'a gtk::Button,
    pub(super) disable_btn: &'a gtk::Button,
    pub(super) remove_btn: &'a gtk::Button,
    pub(super) kind: TimerActionKind,
}

pub(super) fn wire_timer_action<F>(ctx: &TimerActionCtx<'_>, sync_cb: F)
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

fn wire_sources_and_updates_controls(c: &PrefControls, st: &Rc<RefCell<PrefState>>) {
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
    wire_switch(&c.ai_desktop, st, |cfg, v| cfg.appimage.desktop_entry = v);
    wire_switch(&c.ai_auto, st, |cfg, v| cfg.appimage.auto_update = v);
    wire_switch(&c.check_on_startup, st, |cfg, v| {
        cfg.updates.check_on_startup = v;
    });
    wire_switch(&c.notif, st, |cfg, v| cfg.updates.notifications = v);
    wire_switch(&c.reboot, st, |cfg, v| cfg.updates.ask_for_reboot = v);
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn wire_advanced_controls(c: &PrefControls, st: &Rc<RefCell<PrefState>>) {
    wire_spin(&c.interval, st, |cfg, v| {
        cfg.updates.check_interval = v.max(0.0) as u32;
    });
    wire_spin(&c.adv.parallel, st, |cfg, v| {
        cfg.downloads.parallel = (v as u8).clamp(1, 20);
    });
    wire_spin(&c.adv.ttl, st, |cfg, v| {
        cfg.cache_ttl_minutes = v.max(0.0) as u32;
    });
    wire_spin(&c.adv.timeout_secs, st, |cfg, v| {
        cfg.network.timeout_secs = (v as u32).clamp(5, 3600);
    });
    wire_spin(&c.adv.max_bk, st, |cfg, v| {
        cfg.rollback.max_backups = v.max(0.0) as u32;
    });
    wire_spin(&c.adv.log_ret, st, |cfg, v| {
        cfg.logs.retention = v.max(0.0) as u32;
    });
    wire_switch(&c.adv.offline, st, |cfg, v| cfg.offline = v);
    wire_combo(&c.adv.accel, st, |cfg, idx| {
        cfg.downloads.accelerator = match idx {
            1 => DownloadAccelerator::Curl,
            2 => DownloadAccelerator::Aria2c,
            _ => DownloadAccelerator::Auto,
        };
    });
    wire_switch(&c.adv.icons, st, |cfg, v| cfg.downloads.icons = v);
    wire_switch(&c.adv.req_sha, st, |cfg, v| cfg.security.require_sha256 = v);
    wire_switch(&c.adv.trust_repos, st, |cfg, v| {
        cfg.security.confirm_third_party_repos = v;
    });
    wire_switch(&c.adv.backup, st, |cfg, v| {
        cfg.rollback.backup_on_overwrite = v;
    });
    wire_switch(&c.adv.log_verb, st, |cfg, v| cfg.logs.verbose = v);
}

fn wire_instant_apply(c: &PrefControls, st: &Rc<RefCell<PrefState>>) {
    wire_sources_and_updates_controls(c, st);
    wire_appearance_controls(c, st);
    wire_advanced_controls(c, st);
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
    wire_combo(&c.app.startup_tab, st, |cfg, idx| {
        cfg.ui.startup_tab = index_to_startup(idx);
    });
    {
        let st_cs = Rc::clone(st);
        let (row_cs, btn_cs, rst_cs) = (
            c.app.accent_row.clone(),
            c.app.accent_btn.clone(),
            c.app.accent_reset_btn.clone(),
        );
        c.app.color_scheme.connect_selected_notify(move |cb| {
            let idx = cb.selected();
            update_and_sync_accent(&st_cs, &row_cs, &btn_cs, &rst_cs, |cfg| {
                cfg.ui.color_scheme = index_to_scheme(idx);
                true
            });
        });
    }
    {
        let st_t = Rc::clone(st);
        let (row_t, btn_t, rst_t) = (
            c.app.accent_row.clone(),
            c.app.accent_btn.clone(),
            c.app.accent_reset_btn.clone(),
        );
        c.app.theme.connect_selected_notify(move |cb| {
            let idx = cb.selected();
            update_and_sync_accent(&st_t, &row_t, &btn_t, &rst_t, |cfg| {
                cfg.ui.theme = index_to_theme(idx);
                true
            });
        });
    }
    wire_combo(&c.app.surface, st, |cfg, idx| {
        cfg.ui.surface = index_to_surface(idx);
    });
    wire_combo(&c.app.density, st, |cfg, idx| {
        cfg.ui.density = index_to_density(idx);
    });
    wire_switch(&c.app.browse_suggestions, st, |cfg, v| {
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
    let (row_pick, rst_pick) = (accent_row.clone(), reset_btn.clone());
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
            let (cfg_snap, distro_snap) = (guard.cfg.clone(), guard.distro.clone());
            guard.syncing = true;
            drop(guard);
            sync_accent_controls(&row_pick, btn, &rst_pick, &cfg_snap, distro_snap.as_ref());
            st_pick.borrow_mut().syncing = false;
        }
    });

    let st_rst = Rc::clone(state);
    let (btn_rst, row_rst, rst_self) = (accent_btn.clone(), accent_row.clone(), reset_btn.clone());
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
