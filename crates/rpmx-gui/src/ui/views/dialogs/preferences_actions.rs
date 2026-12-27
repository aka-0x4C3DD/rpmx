//! Preferences file-chooser, ignored-package rows/validation, profile import/export, and reset handlers.

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::gio;
use rpmx_core::config::RpmxConfig;

use super::super::pages::{
    bind_row_action_button, link_entry_error_relation, set_button_a11y_label,
};
use super::preferences::{PrefControls, PrefState, show_pref_toast};
use super::preferences_updates::sync_appimage_dir_subtitle;
use super::{new_named_entry_row, new_named_preferences_group, widget_parent_window};
use crate::model::{
    PreferencesPageId, ignore_update_package, reset_preferences_page, unignore_update_package,
};

pub(super) fn build_ignored_group() -> (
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

pub(super) fn rebuild_ignored_rows(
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

pub(super) fn wire_appimage_folder_buttons(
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
        let win = widget_parent_window(&dlg_pick);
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

pub(super) struct IgnoredAddCtx<'a> {
    pub(super) entry: &'a adw::EntryRow,
    pub(super) add_btn: &'a gtk::Button,
    pub(super) err_lbl: &'a gtk::Label,
    pub(super) err_row: &'a adw::PreferencesRow,
}

fn show_ignored_entry_error(
    entry: &adw::EntryRow,
    err_lbl: &gtk::Label,
    err_row: &adw::PreferencesRow,
    msg: &str,
) {
    err_lbl.set_text(msg);
    err_row.set_visible(true);
    entry.add_css_class("error");
    let _ = entry.grab_focus();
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
        show_ignored_entry_error(entry, err_lbl, err_row, "Enter a package name to ignore.");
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
        show_ignored_entry_error(
            entry,
            err_lbl,
            err_row,
            &format!("`{name}` is already ignored."),
        );
    }
}

pub(super) fn wire_ignored_add(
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
        let win = widget_parent_window(&dlg_exp);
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
        let win = widget_parent_window(&dlg_imp);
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

pub(super) fn wire_import_export(
    dialog: &adw::PreferencesDialog,
    export_btn: &gtk::Button,
    import_btn: &gtk::Button,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
) {
    wire_export_button(dialog, export_btn, state);
    wire_import_button(dialog, import_btn, controls, state);
}

pub(super) const fn reset_toast_title(page: PreferencesPageId) -> &'static str {
    match page {
        PreferencesPageId::Sources => "Sources reset to defaults",
        PreferencesPageId::Appearance => "Appearance reset to defaults",
        PreferencesPageId::UpdatesAndBehavior => "Behavior & Updates reset to defaults",
        PreferencesPageId::Advanced => "Advanced settings reset to defaults",
    }
}

pub(super) fn wire_section_reset(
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
