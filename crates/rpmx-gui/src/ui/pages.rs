//! View builders for Dashboard, Browse/Search, Installed, Updates, Sources, and Activity.

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::scheduler::{ResourceLock, SchedulerSnapshot};

use crate::bridge::infer_locks_for_action;
use crate::catalog::IconResolution;
use crate::catalog::resolve_icon_policy;
use crate::model::{ActionAvailability, BROWSE_PAGE_SIZE, GuiModel, action_availability_for_locks};

/// UI callbacks emitted from content pages back into the main application controller.
pub trait PageCallbacks: Clone + 'static {
    fn on_check_updates(&self);
    fn on_upgrade(&self);
    fn on_open_local_file(&self);
    fn on_search(&self, query: String, provides: bool, source: Option<String>);
    fn on_browse_page(&self, page: usize);
    fn on_install(&self, source: String, pkg: String, repo: Option<String>);
    fn on_remove(&self, source: String, pkg: String);
    fn on_update_pkg(&self, source: String, pkg: String);
    fn on_source_add(&self, from: String, name: String, uri: Option<String>);
    fn on_source_toggle(&self, from: String, id: String, remove: bool);
    fn on_export_diagnostics(&self);
}

/// Rebuilds the Dashboard view with system status, mirror readout, and quick actions.
pub fn populate_dashboard<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    let sys_group = adw::PreferencesGroup::builder()
        .title("System Overview")
        .description("Detected host distro, immutable capability, and mirror governance")
        .build();
    if let Some(info) = model.distro() {
        sys_group.add(
            &adw::ActionRow::builder()
                .title(&info.pretty_name)
                .subtitle(format!(
                    "Backend: {} • Upgrade: {} • Immutable: {}",
                    info.package_manager.as_str(),
                    info.upgrade_mode.as_str(),
                    if info.is_immutable { "Yes" } else { "No" }
                ))
                .build(),
        );
    } else {
        sys_group.add(
            &adw::ActionRow::builder()
                .title("Detecting Host System…")
                .subtitle("Spawning `rpmx --output json detect`")
                .build(),
        );
    }
    sys_group.add(
        &adw::ActionRow::builder()
            .title("Mirror Policy")
            .subtitle("System-controlled (dnf/zypper native mirror ranking preserved)")
            .build(),
    );
    sys_group.add(
        &adw::ActionRow::builder()
            .title("Updates Available")
            .subtitle(format!("{} package update(s)", model.updates_items().len()))
            .build(),
    );
    container.append(&sys_group);

    let act_group = adw::PreferencesGroup::builder()
        .title("Quick Actions")
        .build();
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(6)
        .build();

    let refresh_btn = gtk::Button::with_label("Check Updates");
    refresh_btn.add_css_class("rpmx-btn");
    {
        let c = cb.clone();
        refresh_btn.connect_clicked(move |_| c.on_check_updates());
    }

    let upg_btn = gtk::Button::with_label("System Upgrade");
    upg_btn.add_css_class("suggested-action");
    upg_btn.add_css_class("rpmx-btn");
    apply_lock_state(
        &upg_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    {
        let c = cb.clone();
        upg_btn.connect_clicked(move |_| c.on_upgrade());
    }

    let open_btn = gtk::Button::with_label("Install Local File…");
    open_btn.add_css_class("rpmx-btn");
    {
        let c = cb.clone();
        open_btn.connect_clicked(move |_| c.on_open_local_file());
    }

    row.append(&refresh_btn);
    row.append(&upg_btn);
    row.append(&open_btn);
    act_group.add(&row);
    container.append(&act_group);
}

/// Rebuilds the paginated Browse & Search list (`--provides` chip, `AppStream` icons, lock checks).
pub fn populate_browse<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    if model.is_loading() && model.browse_total_items() == 0 {
        container.append(
            &adw::StatusPage::builder()
                .icon_name("system-search-symbolic")
                .title("Searching Sources…")
                .description("Querying enabled repositories cleanly without blocking the UI.")
                .build(),
        );
        return;
    }

    let visible = model.browse_visible_page();
    if visible.is_empty() {
        container.append(
            &adw::StatusPage::builder()
                .icon_name("system-search-symbolic")
                .title("Browse & Search Packages")
                .description("Enter a package name above or toggle `--provides` to search file capabilities.")
                .build(),
        );
        return;
    }

    let group = adw::PreferencesGroup::builder()
        .title(format!("{} Result(s)", model.browse_total_items()))
        .build();
    for pkg in visible {
        let comp = model.catalog().find_for_package(&pkg.name);
        let icon_name = comp.map_or_else(
            || "package-x-generic".to_owned(),
            |c| match resolve_icon_policy(c, &[], model.config()) {
                IconResolution::ThemeIcon(n) | IconResolution::FallbackIcon(n) => n,
                _ => "package-x-generic".to_owned(),
            },
        );
        let subtitle = format!(
            "{} • {} • {}",
            pkg.source,
            pkg.version.as_deref().unwrap_or("latest"),
            pkg.summary
                .as_deref()
                .or_else(|| comp.and_then(|c| c.summary.as_deref()))
                .unwrap_or("No summary available")
        );

        let row = adw::ActionRow::builder()
            .title(comp.map_or(pkg.name.as_str(), |c| c.name.as_str()))
            .subtitle(&subtitle)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(&icon_name));

        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let btn = gtk::Button::with_label(if pkg.installed {
            "Installed"
        } else {
            "Install"
        });
        btn.add_css_class("rpmx-btn");
        if pkg.installed {
            btn.set_sensitive(false);
        } else {
            btn.add_css_class("suggested-action");
            apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
            let c = cb.clone();
            let src = pkg.source.clone();
            let name = pkg.name.clone();
            let repo_opt = pkg.summary.clone();
            btn.connect_clicked(move |_| c.on_install(src.clone(), name.clone(), repo_opt.clone()));
        }
        row.add_suffix(&btn);
        group.add(&row);
    }
    container.append(&group);

    if model.browse_total_items() > BROWSE_PAGE_SIZE {
        let nav = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        let next_btn = gtk::Button::with_label("Next 100 Results");
        next_btn.add_css_class("rpmx-btn");
        let c = cb.clone();
        next_btn.connect_clicked(move |_| c.on_browse_page(1));
        nav.append(&next_btn);
        container.append(&nav);
    }
}

/// Rebuilds the Installed packages view.
pub fn populate_installed<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    let items = model.installed_items();
    if items.is_empty() {
        container.append(
            &adw::StatusPage::builder()
                .icon_name("application-x-executable-symbolic")
                .title("No Installed Packages Loaded")
                .description("Packages installed via native RPM, Flatpak, AppImage, and tarballs will appear here.")
                .build(),
        );
        return;
    }

    let group = adw::PreferencesGroup::builder()
        .title(format!("{} Installed Package(s)", items.len()))
        .build();
    for pkg in items.iter().take(BROWSE_PAGE_SIZE) {
        let row = adw::ActionRow::builder()
            .title(&pkg.name)
            .subtitle(format!(
                "{} • {}",
                pkg.source,
                pkg.version.as_deref().unwrap_or("installed")
            ))
            .build();
        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let btn = gtk::Button::with_label("Remove");
        btn.add_css_class("destructive-action");
        btn.add_css_class("rpmx-btn");
        apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
        let c = cb.clone();
        let src = pkg.source.clone();
        let name = pkg.name.clone();
        btn.connect_clicked(move |_| c.on_remove(src.clone(), name.clone()));
        row.add_suffix(&btn);
        group.add(&row);
    }
    container.append(&group);
}

/// Rebuilds the Updates view (`updates.ignored` already filtered by [`GuiModel`]).
pub fn populate_updates<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);
    let updates = model.updates_items();
    if updates.is_empty() {
        let st = adw::StatusPage::builder()
            .icon_name("object-select-symbolic")
            .title("System Is Up to Date")
            .description("No pending updates across enabled sources.")
            .build();
        container.append(&st);
        return;
    }

    let group = adw::PreferencesGroup::builder()
        .title(format!("{} Available Update(s)", updates.len()))
        .build();
    for pkg in updates.iter().take(BROWSE_PAGE_SIZE) {
        let row = adw::ActionRow::builder()
            .title(&pkg.name)
            .subtitle(format!(
                "{} • {}",
                pkg.source,
                pkg.version.as_deref().unwrap_or("update")
            ))
            .build();
        let locks = infer_locks_for_action(
            &pkg.source,
            model.config().flatpak_scope_setting,
            model.config().tarball_scope_setting,
            &pkg.name,
        );
        let btn = gtk::Button::with_label("Update");
        btn.add_css_class("suggested-action");
        btn.add_css_class("rpmx-btn");
        apply_lock_state(&btn, action_availability_for_locks(snap, &locks));
        let c = cb.clone();
        let src = pkg.source.clone();
        let name = pkg.name.clone();
        btn.connect_clicked(move |_| c.on_update_pkg(src.clone(), name.clone()));
        row.add_suffix(&btn);
        group.add(&row);
    }
    container.append(&group);
}

/// Rebuilds the Sources view with repo add/disable/remove controls.
pub fn populate_sources<C: PageCallbacks>(
    container: &gtk::Box,
    model: &GuiModel,
    snap: &SchedulerSnapshot,
    cb: &C,
) {
    clear_children(container);

    let add_group = adw::PreferencesGroup::builder()
        .title("Add Repository / Remote")
        .description(
            "Supports COPR (`owner/project` or URL), OBS (`project:sub`), and Flatpak remotes.",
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
    let add_btn = gtk::Button::with_label("Add Source");
    add_btn.add_css_class("suggested-action");
    add_btn.add_css_class("rpmx-btn");
    apply_lock_state(
        &add_btn,
        action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
    );
    {
        let c = cb.clone();
        let sc = src_combo.clone();
        let ne = name_entry.clone();
        let ue = uri_entry.clone();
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
                return;
            }
            let u_raw = ue.text().trim().to_owned();
            let uri = if u_raw.is_empty() { None } else { Some(u_raw) };
            c.on_source_add(from, name, uri);
        });
    }
    add_group.add(&src_combo);
    add_group.add(&name_entry);
    add_group.add(&uri_entry);
    add_group.add(&add_btn);
    container.append(&add_group);

    let list_group = adw::PreferencesGroup::builder()
        .title("Configured Repositories")
        .build();
    for src in model.sources_items() {
        let row = adw::ActionRow::builder()
            .title(&src.name)
            .subtitle(src.uri.as_deref().unwrap_or(&src.id))
            .build();
        let rm_btn = gtk::Button::with_label("Disable");
        rm_btn.add_css_class("rpmx-btn");
        apply_lock_state(
            &rm_btn,
            action_availability_for_locks(snap, &[ResourceLock::NativeSystem]),
        );
        let c = cb.clone();
        let id = src.id.clone();
        rm_btn.connect_clicked(move |_| c.on_source_toggle("native".to_owned(), id.clone(), false));
        row.add_suffix(&rm_btn);
        list_group.add(&row);
    }
    container.append(&list_group);
}

/// Rebuilds the Activity & History view with redacted streaming logs and export trigger.
pub fn populate_activity<C: PageCallbacks>(container: &gtk::Box, model: &GuiModel, cb: &C) {
    clear_children(container);

    let bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let export_btn = gtk::Button::with_label("Export Redacted Diagnostics");
    export_btn.add_css_class("rpmx-btn");
    {
        let c = cb.clone();
        export_btn.connect_clicked(move |_| c.on_export_diagnostics());
    }
    bar.append(&export_btn);
    container.append(&bar);

    let logs_group = adw::PreferencesGroup::builder()
        .title("Recent Activity Stream")
        .build();
    let tv = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    let combined: String = model
        .activity_logs()
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    tv.buffer().set_text(&combined);
    let sw = gtk::ScrolledWindow::builder()
        .min_content_height(220)
        .child(&tv)
        .build();
    logs_group.add(&sw);
    container.append(&logs_group);

    let hist_group = adw::PreferencesGroup::builder()
        .title("Merged Package & Tarball History")
        .build();
    for h in model.history_items().iter().take(40) {
        hist_group.add(
            &adw::ActionRow::builder()
                .title(&h.command)
                .subtitle(format!(
                    "{} • {}",
                    h.timestamp.as_deref().unwrap_or("unknown"),
                    h.id
                ))
                .build(),
        );
    }
    container.append(&hist_group);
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
