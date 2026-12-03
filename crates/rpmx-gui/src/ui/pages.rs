//! View builders for Dashboard, Browse/Search, Installed, Updates, Sources, and Activity.

use std::path::PathBuf;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::pango;
use rpmx_core::scheduler::{ResourceLock, SchedulerSnapshot};

use crate::bridge::infer_locks_for_action;
use crate::catalog::{AppStreamComponent, IconResolution, resolve_cached_or_policy};
use crate::model::{
    ActionAvailability, GuiModel, PackageSortOrder, action_availability_for_locks,
    source_provider_id, source_supports_toggle,
};

/// UI callbacks emitted from content pages back into the main Relm4 controller.
pub trait PageCallbacks: Clone + 'static {
    fn on_check_updates(&self);
    fn on_upgrade(&self);
    fn on_open_local_file(&self);
    fn on_open_task_centre(&self);
    fn on_open_preferences(&self);
    fn on_browse_tab(&self);
    fn on_refresh_installed(&self);
    fn on_refresh_history(&self);
    fn on_search(&self, query: String, provides: bool, source: Option<String>);
    fn on_select_category(&self, category: String);
    fn on_clear_search(&self);
    fn on_browse_page(&self, page: usize);
    fn on_installed_page(&self, page: usize);
    fn on_updates_page(&self, page: usize);
    fn on_installed_filter(&self, query: String);
    fn on_installed_sort(&self, sort: PackageSortOrder);
    fn on_updates_filter(&self, query: String);
    fn on_updates_sort(&self, sort: PackageSortOrder);
    fn on_install(&self, source: String, pkg: String, repo: Option<String>);
    fn on_remove(&self, source: String, pkg: String);
    fn on_update_pkg(&self, source: String, pkg: String);
    fn on_update_all(&self);
    fn on_ignore_update(&self, pkg: String);
    fn on_source_add(&self, from: String, name: String, uri: Option<String>);
    fn on_source_enable(&self, from: String, id: String);
    fn on_source_toggle(&self, from: String, id: String, remove: bool);
    fn on_move_priority(&self, index: usize, delta: isize);
    fn on_export_diagnostics(&self);
}

/// Rebuilds the Dashboard view with system status, mirror governance, and wrapping quick actions.
pub fn populate_dashboard<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    let sys_group = adw::PreferencesGroup::builder()
        .title("System Overview")
        .description("Detected host OS, immutability, and mirror control")
        .build();
    if let Some(info) = model.distro() {
        let sub = format!(
            "Backend: {} • Upgrade: {} • Immutable: {}",
            info.package_manager.as_str(),
            info.upgrade_mode.as_str(),
            if info.is_immutable { "Yes" } else { "No" }
        );
        sys_group.add(&plain_row(&info.pretty_name, Some(&sub)));
    } else {
        sys_group.add(&plain_row(
            "Detecting Host System…",
            Some("Checking OS and available package backends"),
        ));
    }
    sys_group.add(&plain_row(
        "Mirror Policy",
        Some("System-controlled (dnf and zypper mirror rankings preserved)"),
    ));
    let upd_sub = format!("{} package update(s) ready", model.updates_items().len());
    sys_group.add(&plain_row("Updates Available", Some(&upd_sub)));
    container.append(&sys_group);

    let act_group = adw::PreferencesGroup::builder()
        .title("Quick Actions")
        .build();
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .row_spacing(8)
        .column_spacing(8)
        .min_children_per_line(1)
        .max_children_per_line(4)
        .homogeneous(false)
        .build();

    let refresh_btn = styled_button("Check Updates");
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_check_updates());
    }

    let upg_btn = styled_button("System Upgrade");
    upg_btn.add_css_class("suggested-action");
    apply_lock_state(
        &upg_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    {
        let c = cb.clone();
        upg_btn.connect_clicked(move |_| c.on_upgrade());
    }

    let open_btn = styled_button("Install Local File…");
    {
        let c = cb.clone();
        open_btn.connect_clicked(move |_| c.on_open_local_file());
    }

    let tasks_btn = styled_button("Task Centre");
    {
        let c = cb.clone();
        tasks_btn.connect_clicked(move |_| c.on_open_task_centre());
    }

    flow.insert(&refresh_btn, -1);
    flow.insert(&upg_btn, -1);
    flow.insert(&open_btn, -1);
    flow.insert(&tasks_btn, -1);
    act_group.add(&flow);
    container.append(&act_group);
}

/// Rebuilds the paginated Browse & Search list (`--provides`, `AppStream` icons, Day-1 suggestions, lock checks).
pub fn populate_browse<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    clear_children(container);

    if model.is_browse_loading() {
        container.append(&loading_status_page(
            "Searching Packages…",
            "Querying enabled sources in the background.",
        ));
        return;
    }

    let visible = model.browse_visible_page();
    if visible.is_empty() {
        container.append(&build_browse_empty_view(model, cb));
        return;
    }

    let group = adw::PreferencesGroup::builder()
        .title(format!("{} Result(s)", model.browse_total_items()))
        .build();
    for pkg in visible {
        let comp = model.catalog().find_for_package(&pkg.name);
        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let suffix: gtk::Widget = if pkg.installed {
            gtk::Label::builder()
                .label("Installed")
                .css_classes(["rpmx-installed-badge"])
                .valign(gtk::Align::Center)
                .build()
                .upcast()
        } else {
            let btn = styled_button("Install");
            btn.add_css_class("suggested-action");
            btn.set_valign(gtk::Align::Center);
            apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
            let c = cb.clone();
            let src = pkg.source.clone();
            let name = pkg.name.clone();
            let repo_opt = pkg.summary.clone();
            btn.connect_clicked(move |_| c.on_install(src.clone(), name.clone(), repo_opt.clone()));
            btn.upcast()
        };
        let row = build_package_expander_row(pkg, comp, icon_dirs, model, &suffix);
        group.add(&row);
    }
    container.append(&group);

    let c = cb.clone();
    append_pagination(
        container,
        model.browse_page(),
        model.browse_total_pages(),
        move |p| c.on_browse_page(p),
    );
}

/// Rebuilds the paginated Installed packages view with `AppStream` icons, filter state, and details.
pub fn populate_installed<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    clear_children(container);

    if model.is_installed_loading() && model.installed_total_raw_items() == 0 {
        container.append(&loading_status_page(
            "Loading Installed Packages…",
            "Reading native packages, Flatpaks, AppImages, and tarballs.",
        ));
        return;
    }

    let items = model.installed_items();
    if items.is_empty() {
        if model.installed_total_raw_items() > 0 && !model.installed_filter().trim().is_empty() {
            let clear_btn = styled_button("Clear Filter");
            let c = cb.clone();
            clear_btn.connect_clicked(move |_| c.on_installed_filter(String::new()));
            container.append(
                &adw::StatusPage::builder()
                    .icon_name("edit-find-symbolic")
                    .title("No Matching Installed Packages")
                    .description(format!(
                        "No installed packages matched \"{}\".",
                        model.installed_filter().trim()
                    ))
                    .child(&clear_btn)
                    .build(),
            );
            return;
        }
        let actions = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        let refresh_btn = styled_button("Refresh List");
        let browse_btn = styled_button("Browse Packages");
        browse_btn.add_css_class("suggested-action");
        {
            let c = cb.clone();
            refresh_btn.connect_clicked(move |_| c.on_refresh_installed());
        }
        {
            let c = cb.clone();
            browse_btn.connect_clicked(move |_| c.on_browse_tab());
        }
        actions.append(&refresh_btn);
        actions.append(&browse_btn);
        container.append(
            &adw::StatusPage::builder()
                .icon_name("application-x-executable-symbolic")
                .title("No Installed Packages Loaded")
                .description("Refresh to inspect installed software or switch to Browse.")
                .child(&actions)
                .build(),
        );
        return;
    }

    let group = adw::PreferencesGroup::builder()
        .title(format!("{} Installed Package(s)", items.len()))
        .build();
    for pkg in model.installed_visible_page() {
        let comp = model.catalog().find_for_package(&pkg.name);
        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let btn = styled_button("Remove");
        btn.add_css_class("destructive-action");
        btn.set_valign(gtk::Align::Center);
        apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
        let c = cb.clone();
        let src = pkg.source.clone();
        let name = pkg.name.clone();
        btn.connect_clicked(move |_| c.on_remove(src.clone(), name.clone()));
        let row = build_package_expander_row(pkg, comp, icon_dirs, model, btn.upcast_ref());
        group.add(&row);
    }
    container.append(&group);

    let c = cb.clone();
    append_pagination(
        container,
        model.installed_page(),
        model.installed_total_pages(),
        move |p| c.on_installed_page(p),
    );
}

/// Rebuilds the Updates view (`updates.ignored` filtered, hidden-count notice, icons, and details).
pub fn populate_updates<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) {
    clear_children(container);

    if model.is_updates_loading() && model.updates_items().is_empty() {
        container.append(&loading_status_page(
            "Checking for Updates…",
            "Querying available updates across configured sources.",
        ));
        return;
    }

    let updates = model.updates_items();
    let hidden_ignored = model.hidden_ignored_updates_count();
    if updates.is_empty() {
        container.append(&build_updates_empty_view(model, hidden_ignored, cb));
        return;
    }

    let top_actions = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .row_spacing(8)
        .column_spacing(8)
        .build();
    let update_all_btn = styled_button("Update All");
    update_all_btn.add_css_class("suggested-action");
    apply_lock_state(
        &update_all_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    {
        let c = cb.clone();
        update_all_btn.connect_clicked(move |_| c.on_update_all());
    }
    let check_btn = styled_button("Check Again");
    {
        let c = cb.clone();
        check_btn.connect_clicked(move |_| c.on_check_updates());
    }
    top_actions.insert(&update_all_btn, -1);
    top_actions.insert(&check_btn, -1);
    container.append(&top_actions);

    if hidden_ignored > 0 {
        container.append(&build_ignored_notice_group(hidden_ignored, cb));
    }

    let group = build_updates_group(
        updates.len(),
        model.updates_visible_page(),
        model,
        snap,
        icon_dirs,
        cb,
    );
    container.append(&group);

    let c = cb.clone();
    append_pagination(
        container,
        model.updates_page(),
        model.updates_total_pages(),
        move |p| c.on_updates_page(p),
    );
}

fn build_browse_empty_view<C: PageCallbacks>(model: &GuiModel, cb: &C) -> adw::StatusPage {
    if model.browse_has_searched() {
        let clear_btn = styled_button("Clear Search");
        let c = cb.clone();
        clear_btn.connect_clicked(move |_| c.on_clear_search());
        let q = model.last_browse_query().unwrap_or("");
        return adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Packages Matched")
            .description(format!(
                "No packages matched \"{q}\" across the active source filters."
            ))
            .child(&clear_btn)
            .build();
    }
    let chips = if model.config().ui.browse_suggestions {
        model.catalog().category_chips()
    } else {
        Vec::new()
    };
    let mut builder = adw::StatusPage::builder()
        .icon_name("system-search-symbolic")
        .title("Browse and Search Packages")
        .description(
            "Type a package or binary name above, or toggle Match Files to search provided capabilities.",
        );
    if !chips.is_empty() {
        let flow = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .row_spacing(8)
            .column_spacing(8)
            .max_children_per_line(4)
            .halign(gtk::Align::Center)
            .build();
        for (cat, count) in chips.into_iter().take(8) {
            let chip = styled_button(&cat);
            chip.set_tooltip_text(Some(&format!(
                "Browse {count} local AppStream package(s) in {cat}"
            )));
            let c = cb.clone();
            let chosen = cat.clone();
            chip.connect_clicked(move |_| c.on_select_category(chosen.clone()));
            flow.insert(&chip, -1);
        }
        builder = builder.child(&flow);
    }
    builder.build()
}

fn build_updates_empty_view<C: PageCallbacks>(
    model: &GuiModel,
    hidden_ignored: usize,
    cb: &C,
) -> adw::StatusPage {
    if !model.updates_filter().trim().is_empty() {
        let clear_btn = styled_button("Clear Filter");
        let c = cb.clone();
        clear_btn.connect_clicked(move |_| c.on_updates_filter(String::new()));
        return adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Matching Updates")
            .description(format!(
                "No pending updates matched \"{}\".",
                model.updates_filter().trim()
            ))
            .child(&clear_btn)
            .build();
    }

    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .build();
    let check_btn = styled_button("Check Again");
    {
        let c = cb.clone();
        check_btn.connect_clicked(move |_| c.on_check_updates());
    }
    actions.append(&check_btn);
    let desc = if hidden_ignored > 0 {
        let manage_btn = styled_button("Manage Ignored");
        let c = cb.clone();
        manage_btn.connect_clicked(move |_| c.on_open_preferences());
        actions.append(&manage_btn);
        format!(
            "No pending updates shown ({hidden_ignored} ignored update(s) hidden by your preferences)."
        )
    } else {
        "No pending updates across enabled sources.".to_owned()
    };
    adw::StatusPage::builder()
        .icon_name("object-select-symbolic")
        .title("System Is Up to Date")
        .description(desc)
        .child(&actions)
        .build()
}

fn build_ignored_notice_group<C: PageCallbacks>(
    hidden_ignored: usize,
    cb: &C,
) -> adw::PreferencesGroup {
    let ign_group = adw::PreferencesGroup::new();
    let hint_row = adw::ActionRow::builder()
        .title(format!(
            "{hidden_ignored} ignored {} hidden",
            if hidden_ignored == 1 {
                "update is"
            } else {
                "updates are"
            }
        ))
        .subtitle("Open Preferences -> Updates to un-ignore suppressed packages.")
        .use_markup(false)
        .build();
    let manage_btn = styled_button("Manage Ignored");
    manage_btn.set_valign(gtk::Align::Center);
    let c = cb.clone();
    manage_btn.connect_clicked(move |_| c.on_open_preferences());
    hint_row.add_suffix(&manage_btn);
    ign_group.add(&hint_row);
    ign_group
}

fn build_updates_group<C: PageCallbacks>(
    total_count: usize,
    visible: &[rpmx_core::adapter::PackageSummary],
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    icon_dirs: &[PathBuf],
    cb: &C,
) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(format!("{total_count} Available Update(s)"))
        .build();
    for pkg in visible {
        let comp = model.catalog().find_for_package(&pkg.name);
        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let btn_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();

        let ignore_btn = styled_button("Ignore");
        ignore_btn.update_property(&[gtk::accessible::Property::Label(&format!(
            "Ignore updates for {}",
            pkg.name
        ))]);
        {
            let c = cb.clone();
            let name = pkg.name.clone();
            ignore_btn.connect_clicked(move |_| c.on_ignore_update(name.clone()));
        }

        let btn = styled_button("Update");
        btn.add_css_class("suggested-action");
        apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
        {
            let c = cb.clone();
            let src = pkg.source.clone();
            let name = pkg.name.clone();
            btn.connect_clicked(move |_| c.on_update_pkg(src.clone(), name.clone()));
        }
        btn_box.append(&ignore_btn);
        btn_box.append(&btn);
        let row = build_package_expander_row(pkg, comp, icon_dirs, model, btn_box.upcast_ref());
        group.add(&row);
    }
    group
}

/// Rebuilds the Sources view with priority ordering, add repository form, and provider-routed rows.
pub fn populate_sources<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);
    container.append(&build_priority_group(model, cb));
    container.append(&build_add_source_group(snap, cb));

    if model.is_sources_loading() && model.sources_items().is_empty() {
        container.append(&loading_status_page(
            "Loading Configured Sources…",
            "Querying active repositories and remotes.",
        ));
        return;
    }
    container.append(&build_configured_sources_group(model, snap, cb));
}

fn build_priority_group<C: PageCallbacks>(model: &GuiModel, cb: &C) -> adw::PreferencesGroup {
    let prio_group = adw::PreferencesGroup::builder()
        .title("Source Resolution Priority")
        .description("Top-to-bottom search and default install resolution order.")
        .build();
    let prio_len = model.config().priority.len();
    for (idx, src_id) in model.config().priority.iter().enumerate() {
        let rank_sub = format!("Priority position {}", idx + 1);
        let row = plain_row(src_id, Some(&rank_sub));
        let ctrl_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .valign(gtk::Align::Center)
            .build();
        let up_btn = gtk::Button::from_icon_name("go-up-symbolic");
        up_btn.add_css_class("rpmx-btn");
        up_btn.set_valign(gtk::Align::Center);
        up_btn.update_property(&[gtk::accessible::Property::Label(&format!(
            "Move {src_id} up"
        ))]);
        up_btn.set_sensitive(idx > 0);
        {
            let c = cb.clone();
            up_btn.connect_clicked(move |_| c.on_move_priority(idx, -1));
        }

        let dn_btn = gtk::Button::from_icon_name("go-down-symbolic");
        dn_btn.add_css_class("rpmx-btn");
        dn_btn.set_valign(gtk::Align::Center);
        dn_btn.update_property(&[gtk::accessible::Property::Label(&format!(
            "Move {src_id} down"
        ))]);
        dn_btn.set_sensitive(idx + 1 < prio_len);
        {
            let c = cb.clone();
            dn_btn.connect_clicked(move |_| c.on_move_priority(idx, 1));
        }

        ctrl_box.append(&up_btn);
        ctrl_box.append(&dn_btn);
        row.add_suffix(&ctrl_box);
        prio_group.add(&row);
    }
    prio_group
}

fn build_add_source_group<C: PageCallbacks>(
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::PreferencesGroup {
    let add_group = adw::PreferencesGroup::builder()
        .title("Add Repository or Remote")
        .description(
            "Add COPR (owner/project), OBS (project:sub), Flatpak remote, or native .repo.",
        )
        .build();
    let src_model = gtk::StringList::new(&["copr", "obs", "flatpak", "native"]);
    let src_combo = adw::ComboRow::builder()
        .title("Source Provider")
        .model(&src_model)
        .build();
    let name_entry = adw::EntryRow::builder()
        .title("Repository / Shorthand / Link")
        .build();
    let uri_entry = adw::EntryRow::builder()
        .title("Optional URL (Flatpak remote / .repo)")
        .build();
    let add_btn = styled_button("Add Source");
    add_btn.add_css_class("suggested-action");
    add_btn.set_valign(gtk::Align::Center);
    apply_lock_state(
        &add_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    let err_lbl = gtk::Label::new(None);
    err_lbl.add_css_class("error");
    err_lbl.set_halign(gtk::Align::Start);
    err_lbl.set_visible(false);
    {
        let c = cb.clone();
        let sc = src_combo.clone();
        let ne = name_entry.clone();
        let ue = uri_entry.clone();
        let err = err_lbl.clone();
        add_btn.connect_clicked(move |_| {
            let from = match sc.selected() {
                1 => "obs",
                2 => "flatpak",
                3 => "native",
                _ => "copr",
            }
            .to_owned();
            let name = ne.text().trim().to_owned();
            if name.is_empty() {
                err.set_text("Enter a repository name or URL before adding a source.");
                err.set_visible(true);
                ne.grab_focus();
                return;
            }
            err.set_visible(false);
            let u_raw = ue.text().trim().to_owned();
            let uri = if u_raw.is_empty() { None } else { Some(u_raw) };
            c.on_source_add(from, name, uri);
        });
    }
    let submit_row = adw::ActionRow::builder()
        .title("Verify and Add Repository")
        .subtitle("COPR/OBS repos prompt two-step confirmation when enabled")
        .build();
    submit_row.add_suffix(&add_btn);
    add_group.add(&src_combo);
    add_group.add(&name_entry);
    add_group.add(&uri_entry);
    add_group.add(&submit_row);
    add_group.add(&err_lbl);
    add_group
}

fn build_configured_sources_group<C: PageCallbacks>(
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) -> adw::PreferencesGroup {
    let list_group = adw::PreferencesGroup::builder()
        .title("Configured Repositories")
        .build();
    for src in model.sources_items() {
        let provider = source_provider_id(src);
        let state_word = if src.enabled { "Enabled" } else { "Disabled" };
        let sub = format!(
            "{provider} • {state_word} • {}",
            src.uri.as_deref().unwrap_or(&src.id)
        );
        let row = plain_row(&src.name, Some(&sub));
        if source_supports_toggle(src) {
            let act_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(6)
                .valign(gtk::Align::Center)
                .build();
            let lock_slice = if provider == "flatpak" {
                infer_locks_for_action(
                    "flatpak",
                    model.config().flatpak_scope_setting,
                    model.config().tarball_scope_setting,
                    &src.id,
                )
            } else {
                vec![ResourceLock::NativeSystem]
            };
            let state_btn = if src.enabled {
                let b = styled_button("Disable");
                apply_lock_state(&b, action_availability_for_locks(snap, &lock_slice));
                let c = cb.clone();
                let id = src.id.clone();
                let prov = provider.to_owned();
                b.connect_clicked(move |_| c.on_source_toggle(prov.clone(), id.clone(), false));
                b
            } else {
                let b = styled_button("Enable");
                b.add_css_class("suggested-action");
                apply_lock_state(&b, action_availability_for_locks(snap, &lock_slice));
                let c = cb.clone();
                let id = src.id.clone();
                let prov = provider.to_owned();
                b.connect_clicked(move |_| c.on_source_enable(prov.clone(), id.clone()));
                b
            };
            let rm_btn = styled_button("Remove");
            rm_btn.add_css_class("destructive-action");
            apply_lock_state(&rm_btn, action_availability_for_locks(snap, &lock_slice));
            {
                let c = cb.clone();
                let id = src.id.clone();
                let prov = provider.to_owned();
                rm_btn.connect_clicked(move |_| c.on_source_toggle(prov.clone(), id.clone(), true));
            }
            act_box.append(&state_btn);
            act_box.append(&rm_btn);
            row.add_suffix(&act_box);
        }
        list_group.add(&row);
    }
    list_group
}

/// Rebuilds the Activity & History view with redacted streaming logs and export trigger.
pub fn populate_activity<C: PageCallbacks>(container: &gtk::Box, model: &GuiModel, cb: &C) {
    clear_children(container);

    let bar = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .row_spacing(8)
        .column_spacing(8)
        .build();
    let export_btn = styled_button("Export Redacted Diagnostics");
    {
        let c = cb.clone();
        export_btn.connect_clicked(move |_| c.on_export_diagnostics());
    }
    let refresh_btn = styled_button("Refresh History");
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_refresh_history());
    }
    bar.insert(&export_btn, -1);
    bar.insert(&refresh_btn, -1);
    container.append(&bar);

    let logs_group = adw::PreferencesGroup::builder()
        .title("Recent Activity Stream")
        .build();
    let tv = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    tv.update_property(&[gtk::accessible::Property::Label("Recent activity log")]);
    let combined: String = model
        .activity_logs()
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    tv.buffer().set_text(&combined);
    let sw = gtk::ScrolledWindow::builder()
        .min_content_height(200)
        .child(&tv)
        .build();
    logs_group.add(&sw);
    container.append(&logs_group);

    if model.is_history_loading() && model.history_items().is_empty() {
        container.append(&loading_status_page(
            "Loading Activity History…",
            "Merging system and user transaction records.",
        ));
        return;
    }

    let hist_group = adw::PreferencesGroup::builder()
        .title("Package and Tarball History")
        .build();
    if model.history_items().is_empty() {
        hist_group.add(&plain_row(
            "No History Recorded Yet",
            Some("Installed transactions will appear here."),
        ));
    } else {
        for h in model.history_items().iter().take(40) {
            let sub = format!(
                "{}{}",
                h.timestamp.as_deref().unwrap_or("Recent"),
                h.summary
                    .as_deref()
                    .map_or_else(String::new, |s| format!(" • {s}"))
            );
            hist_group.add(&plain_row(&h.command, Some(&sub)));
        }
    }
    container.append(&hist_group);
}

fn loading_status_page(title: &str, description: &str) -> adw::StatusPage {
    let spinner = adw::Spinner::new();
    spinner.set_width_request(32);
    spinner.set_height_request(32);
    spinner.set_halign(gtk::Align::Center);
    adw::StatusPage::builder()
        .title(title)
        .description(description)
        .child(&spinner)
        .build()
}

fn build_package_expander_row(
    pkg: &rpmx_core::adapter::PackageSummary,
    comp: Option<&AppStreamComponent>,
    icon_dirs: &[PathBuf],
    model: &GuiModel,
    suffix: &gtk::Widget,
) -> adw::ExpanderRow {
    let display_name = comp.map_or(pkg.name.as_str(), |c| c.name.as_str());
    let desc_text = pkg
        .summary
        .as_deref()
        .or_else(|| comp.and_then(|c| c.summary.as_deref()))
        .unwrap_or("No summary available");
    let subtitle = format!(
        "{} • {} • {}",
        pkg.source,
        pkg.version.as_deref().unwrap_or("latest"),
        desc_text
    );
    let row = adw::ExpanderRow::builder()
        .use_markup(false)
        .title_lines(2)
        .build();
    row.set_title(display_name);
    row.set_subtitle(&subtitle);
    row.add_prefix(&package_icon_widget(comp, icon_dirs, model));
    row.add_suffix(suffix);

    row.add_row(&plain_row(
        "Identifier & Source",
        Some(&format!("{} ({})", pkg.name, pkg.source)),
    ));
    row.add_row(&plain_row("Description", Some(desc_text)));
    if let Some(c) = comp {
        if let Some(ref lic) = c.license {
            row.add_row(&plain_row("License", Some(lic)));
        }
        if !c.categories.is_empty() {
            row.add_row(&plain_row("Categories", Some(&c.categories.join(", "))));
        }
        if let Some(ref url) = c.homepage {
            let link_row = plain_row("Homepage", Some(url));
            if url.starts_with("https://") {
                let link_btn = gtk::LinkButton::with_label(url, "Website");
                link_btn.set_valign(gtk::Align::Center);
                link_row.add_suffix(&link_btn);
            }
            row.add_row(&link_row);
        }
    }
    row
}

fn package_icon_widget(
    comp: Option<&crate::catalog::AppStreamComponent>,
    icon_dirs: &[PathBuf],
    model: &GuiModel,
) -> gtk::Image {
    let resolved = comp.map_or_else(
        || IconResolution::FallbackIcon("package-x-generic".to_owned()),
        |c| resolve_cached_or_policy(c, icon_dirs, model.config()),
    );
    let img = match resolved {
        IconResolution::CachedFile(path) => gtk::Image::from_file(path),
        IconResolution::ThemeIcon(name) | IconResolution::FallbackIcon(name) => {
            gtk::Image::from_icon_name(&name)
        }
        IconResolution::RemoteDownload(_) => gtk::Image::from_icon_name("package-x-generic"),
    };
    img.set_pixel_size(32);
    img.set_valign(gtk::Align::Center);
    img
}

fn append_pagination<F>(container: &gtk::Box, current_page: usize, total_pages: usize, on_page: F)
where
    F: Fn(usize) + Clone + 'static,
{
    if total_pages <= 1 {
        return;
    }
    let nav = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .build();
    let prev_btn = styled_button("Previous");
    prev_btn.set_sensitive(current_page > 0);
    {
        let cb = on_page.clone();
        prev_btn.connect_clicked(move |_| cb(current_page.saturating_sub(1)));
    }
    let lbl = gtk::Label::builder()
        .label(format!("Page {} of {}", current_page + 1, total_pages))
        .css_classes(["dim-label"])
        .build();
    let next_btn = styled_button("Next");
    next_btn.set_sensitive(current_page + 1 < total_pages);
    next_btn.connect_clicked(move |_| on_page(current_page + 1));
    nav.append(&prev_btn);
    nav.append(&lbl);
    nav.append(&next_btn);
    container.append(&nav);
}

fn styled_button(label: &str) -> gtk::Button {
    let btn = gtk::Button::with_label(label);
    btn.add_css_class("rpmx-btn");
    btn
}

fn plain_row(title: &str, subtitle: Option<&str>) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .use_markup(false)
        .title_lines(2)
        .build();
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    let _ = pango::EllipsizeMode::End;
    row
}

fn apply_lock_state(btn: &gtk::Button, availability: ActionAvailability) {
    match availability {
        ActionAvailability::Available => {
            btn.set_sensitive(true);
            btn.set_tooltip_text(None);
        }
        ActionAvailability::Busy(reason) => {
            btn.set_sensitive(false);
            btn.set_tooltip_text(Some(reason));
        }
    }
}

fn clear_children(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}
