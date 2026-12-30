//! Scheduler batch summary, navigation/drag-drop/search event wiring, and keyboard shortcuts.

use std::cell::Cell;
use std::rc::Rc;

use super::{AppMsg, MsgFactory, PackageSortOrder, TABS, TaskId, ViewTab, selected_source_filter};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{gdk, gio, glib};
use relm4::{Sender, gtk};

#[derive(Default)]
pub(super) struct SchedulerBatchSummary {
    pub(super) completed_mutations: Vec<TaskId>,
    pub(super) mutation_toast: Option<String>,
    pub(super) finished_list_tab: bool,
    pub(super) saw_structural_change: bool,
    pub(super) saw_distro: bool,
}

pub(super) struct ShellFilterWidgets<'a> {
    pub(super) search_entry: &'a gtk::SearchEntry,
    pub(super) syncing_search_entry: &'a Rc<Cell<bool>>,
    pub(super) provides_toggle: &'a gtk::ToggleButton,
    pub(super) source_dropdown: &'a gtk::DropDown,
    pub(super) list_filter_entry: &'a gtk::SearchEntry,
    pub(super) list_sort_dropdown: &'a gtk::DropDown,
    pub(super) syncing_list_bar: &'a Rc<Cell<bool>>,
}

pub(super) struct ShellEventBindings<'a> {
    pub(super) root: &'a adw::ApplicationWindow,
    pub(super) split_view: &'a adw::NavigationSplitView,
    pub(super) nav_list: &'a gtk::ListBox,
    pub(super) syncing_nav_list: &'a Rc<Cell<bool>>,
    pub(super) filters: ShellFilterWidgets<'a>,
    pub(super) banner: &'a adw::Banner,
    pub(super) pill_btn: &'a gtk::Button,
    pub(super) tx: &'a Sender<AppMsg>,
}

pub(super) fn wire_nav_selection_events(bindings: &ShellEventBindings<'_>) {
    let nav_tx = bindings.tx.clone();
    let sv_sel = bindings.split_view.clone();
    let nav_sync = Rc::clone(bindings.syncing_nav_list);
    bindings.nav_list.connect_row_selected(move |_, row| {
        if nav_sync.get() || sv_sel.is_collapsed() {
            return;
        }
        if let Some(r) = row
            && let Ok(idx) = usize::try_from(r.index())
            && let Some((_, _, tab)) = TABS.get(idx)
        {
            let _ = nav_tx.send(AppMsg::SelectTab(*tab));
        }
    });

    let act_tx = bindings.tx.clone();
    let sv_act = bindings.split_view.clone();
    bindings.nav_list.connect_row_activated(move |_, row| {
        sv_act.set_show_content(true);
        if let Ok(idx) = usize::try_from(row.index())
            && let Some((_, _, tab)) = TABS.get(idx)
        {
            let _ = act_tx.send(AppMsg::SelectTab(*tab));
        }
    });
}

pub(super) fn wire_shell_drop_target(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    let drop_target = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
    let d_tx = tx.clone();
    drop_target.connect_drop(move |_, value, _, _| {
        if let Ok(file) = value.get::<gio::File>()
            && let Some(path) = file.path()
        {
            let _ = d_tx.send(AppMsg::DropLocalFile(path));
            return true;
        }
        false
    });
    root.add_controller(drop_target);
}

pub(super) fn wire_shell_events(bindings: &ShellEventBindings<'_>) {
    wire_nav_selection_events(bindings);

    let dlg_tx = bindings.tx.clone();
    bindings.root.connect_visible_dialog_notify(move |win| {
        if win.visible_dialog().is_none() {
            let _ = dlg_tx.send(AppMsg::RefreshAfterConfirm);
        }
    });

    wire_search_and_filter_events(&bindings.filters, bindings.tx);

    let b_tx = bindings.tx.clone();
    bindings.banner.connect_button_clicked(move |_| {
        let _ = b_tx.send(AppMsg::BannerAction);
    });

    let p_tx = bindings.tx.clone();
    bindings.pill_btn.connect_clicked(move |_| {
        let _ = p_tx.send(AppMsg::OpenTaskCentre);
    });

    wire_shell_drop_target(bindings.root, bindings.tx);
}

pub(super) fn wire_browse_search_widgets(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    let search_tx = tx.clone();
    let pt = filters.provides_toggle.clone();
    let sd = filters.source_dropdown.clone();
    filters.search_entry.connect_activate(move |entry| {
        let _ = search_tx.send(AppMsg::Search {
            query: entry.text().to_string(),
            provides: pt.is_active(),
            source: selected_source_filter(&sd),
        });
    });

    let toggle_tx = tx.clone();
    let entry_ref = filters.search_entry.clone();
    let dropdown_ref = filters.source_dropdown.clone();
    let sync_toggle = Rc::clone(filters.syncing_search_entry);
    filters.provides_toggle.connect_toggled(move |btn| {
        let query = entry_ref.text().trim().to_owned();
        if !sync_toggle.get() && !query.is_empty() {
            let _ = toggle_tx.send(AppMsg::Search {
                query,
                provides: btn.is_active(),
                source: selected_source_filter(&dropdown_ref),
            });
        }
    });

    let drop_tx = tx.clone();
    let entry_ref2 = filters.search_entry.clone();
    let toggle_ref = filters.provides_toggle.clone();
    let sync_drop = Rc::clone(filters.syncing_search_entry);
    filters.source_dropdown.connect_selected_notify(move |dd| {
        let query = entry_ref2.text().trim().to_owned();
        if !sync_drop.get() && !query.is_empty() {
            let _ = drop_tx.send(AppMsg::Search {
                query,
                provides: toggle_ref.is_active(),
                source: selected_source_filter(dd),
            });
        }
    });
}

pub(super) fn wire_list_bar_widgets(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    let sc_tx = tx.clone();
    let sc_sync = Rc::clone(filters.syncing_search_entry);
    filters.search_entry.connect_search_changed(move |entry| {
        if !sc_sync.get() && entry.text().trim().is_empty() {
            let _ = sc_tx.send(AppMsg::ClearSearchIfSearched);
        }
    });

    let stop_search_tx = tx.clone();
    filters.search_entry.connect_stop_search(move |entry| {
        if !entry.text().is_empty() {
            entry.set_text("");
        }
        let _ = stop_search_tx.send(AppMsg::ClearSearchIfSearched);
    });
    install_escape_stop_search_guard(filters.search_entry);

    let lf_tx = tx.clone();
    let filter_sync = Rc::clone(filters.syncing_list_bar);
    filters
        .list_filter_entry
        .connect_search_changed(move |entry| {
            if !filter_sync.get() {
                let _ = lf_tx.send(AppMsg::ListFilterInput(entry.text().to_string()));
            }
        });
    filters.list_filter_entry.connect_stop_search(|entry| {
        if !entry.text().is_empty() {
            entry.set_text("");
        }
    });
    install_escape_stop_search_guard(filters.list_filter_entry);

    let ls_tx = tx.clone();
    let sort_sync = Rc::clone(filters.syncing_list_bar);
    filters
        .list_sort_dropdown
        .connect_selected_notify(move |dd| {
            if !sort_sync.get() {
                let order = if dd.selected() == 1 {
                    PackageSortOrder::SourceThenName
                } else {
                    PackageSortOrder::NameAsc
                };
                let _ = ls_tx.send(AppMsg::ListSortInput(order));
            }
        });
}

pub(super) fn wire_search_and_filter_events(filters: &ShellFilterWidgets<'_>, tx: &Sender<AppMsg>) {
    wire_browse_search_widgets(filters, tx);
    wire_list_bar_widgets(filters, tx);
}

pub(super) fn install_escape_stop_search_guard(entry: &gtk::SearchEntry) {
    let key_ctrl = gtk::EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    let entry_ref = entry.clone();
    key_ctrl.connect_key_pressed(move |_, key, _, mods| {
        let active_mods = mods
            & (gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SHIFT_MASK
                | gdk::ModifierType::SUPER_MASK);
        if key == gdk::Key::Escape && active_mods.is_empty() {
            entry_ref.emit_by_name::<()>("stop-search", &[]);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    entry.add_controller(key_ctrl);
}

pub(super) const SHORTCUT_ACTIONS: [(&str, MsgFactory); 14] = [
    ("<Primary>f", || AppMsg::FocusSearch),
    ("<Primary>comma", || AppMsg::OpenPreferences),
    ("F5", || AppMsg::RefreshActiveTab),
    ("<Primary>r", || AppMsg::RefreshActiveTab),
    ("<Primary>o", || AppMsg::OpenLocalFileChooser),
    ("<Primary>question", || AppMsg::OpenShortcuts),
    ("<Primary><Shift>slash", || AppMsg::OpenShortcuts),
    ("<Primary>q", || AppMsg::QuitApp),
    ("<Alt>1", || AppMsg::SelectTab(ViewTab::Dashboard)),
    ("<Alt>2", || AppMsg::SelectTab(ViewTab::Browse)),
    ("<Alt>3", || AppMsg::SelectTab(ViewTab::Installed)),
    ("<Alt>4", || AppMsg::SelectTab(ViewTab::Updates)),
    ("<Alt>5", || AppMsg::SelectTab(ViewTab::Sources)),
    ("<Alt>6", || AppMsg::SelectTab(ViewTab::Activity)),
];

pub(super) fn install_shortcuts(root: &adw::ApplicationWindow, tx: &Sender<AppMsg>) {
    let ctrl = gtk::ShortcutController::new();
    ctrl.set_scope(gtk::ShortcutScope::Global);
    for (accel, build_msg) in SHORTCUT_ACTIONS {
        let t = tx.clone();
        let action = gtk::CallbackAction::new(move |_, _| {
            let _ = t.send(build_msg());
            glib::Propagation::Stop
        });
        if let Some(trigger) = gtk::ShortcutTrigger::parse_string(accel) {
            ctrl.add_shortcut(gtk::Shortcut::new(Some(trigger), Some(action)));
        }
    }
    root.add_controller(ctrl);
}
