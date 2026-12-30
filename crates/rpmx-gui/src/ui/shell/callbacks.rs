//! Relm4 `PageCallbacks` bridge forwarding page interactions into [`AppMsg`].

use super::{
    AppMsg, BatchSelectionTarget, InstalledFilterChip, PackageSortOrder, UiCallbacks, ViewTab,
    pages,
};

impl pages::PageCallbacks for UiCallbacks {
    fn on_check_updates(&self) {
        let _ = self.0.send(AppMsg::CheckUpdates);
    }

    fn on_upgrade(&self) {
        let _ = self.0.send(AppMsg::SystemUpgrade);
    }

    fn on_open_local_file(&self) {
        let _ = self.0.send(AppMsg::OpenLocalFileChooser);
    }

    fn on_open_task_centre(&self) {
        let _ = self.0.send(AppMsg::OpenTaskCentre);
    }

    fn on_open_preferences(&self) {
        let _ = self.0.send(AppMsg::OpenPreferences);
    }

    fn on_manage_ignored(&self) {
        let _ = self.0.send(AppMsg::OpenPreferencesPage("updates"));
    }

    fn on_select_tab(&self, tab: ViewTab) {
        let _ = self.0.send(AppMsg::SelectTab(tab));
    }

    fn on_refresh_installed(&self) {
        let _ = self.0.send(AppMsg::RefreshInstalled);
    }

    fn on_refresh_sources(&self) {
        let _ = self.0.send(AppMsg::RefreshSources);
    }

    fn on_refresh_history(&self) {
        let _ = self.0.send(AppMsg::RefreshHistory);
    }

    fn on_retry_browse(&self) {
        let _ = self.0.send(AppMsg::RetryBrowse);
    }

    fn on_search(&self, query: String, provides: bool, source: Option<String>) {
        let _ = self.0.send(AppMsg::Search {
            query,
            provides,
            source,
        });
    }

    fn on_select_category(&self, category: String) {
        let _ = self.0.send(AppMsg::SelectBrowseCategory(category));
    }

    fn on_clear_search(&self) {
        let _ = self.0.send(AppMsg::ClearSearch);
    }

    fn on_browse_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::BrowsePage(page));
    }

    fn on_installed_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::InstalledPage(page));
    }

    fn on_updates_page(&self, page: usize) {
        let _ = self.0.send(AppMsg::UpdatesPage(page));
    }

    fn on_installed_filter(&self, query: String) {
        let _ = self.0.send(AppMsg::InstalledFilter(query));
    }

    fn on_installed_sort(&self, sort: PackageSortOrder) {
        let _ = self.0.send(AppMsg::InstalledSort(sort));
    }

    fn on_installed_chip(&self, chip: InstalledFilterChip) {
        let _ = self.0.send(AppMsg::InstalledChip(chip));
    }

    fn on_installed_toggle_select(&self, active: bool) {
        let _ = self.0.send(AppMsg::InstalledToggleSelect(active));
    }

    fn on_installed_toggle_pkg(&self, target: BatchSelectionTarget, selected: bool) {
        let _ = self.0.send(AppMsg::InstalledTogglePkg { target, selected });
    }

    fn on_installed_remove_selected(&self) {
        let _ = self.0.send(AppMsg::InstalledRemoveSelected);
    }

    fn on_installed_clean_unused(&self) {
        let _ = self.0.send(AppMsg::InstalledCleanUnused);
    }

    fn on_adopt_appimage(&self, binary_path: String) {
        let _ = self.0.send(AppMsg::AdoptAppImage(binary_path));
    }

    fn on_ostree_override_remove(&self, pkgs: Vec<String>) {
        let _ = self.0.send(AppMsg::OstreeOverrideRemove(pkgs));
    }

    fn on_ostree_override_replace(&self, rpm_path: String) {
        let _ = self.0.send(AppMsg::OstreeOverrideReplace(rpm_path));
    }

    fn on_ostree_override_reset(&self, pkgs: Vec<String>) {
        let _ = self.0.send(AppMsg::OstreeOverrideReset(pkgs));
    }

    fn on_updates_filter(&self, query: String) {
        let _ = self.0.send(AppMsg::UpdatesFilter(query));
    }

    fn on_updates_sort(&self, sort: PackageSortOrder) {
        let _ = self.0.send(AppMsg::UpdatesSort(sort));
    }

    fn on_install(&self, source: String, pkg: String, repo: Option<String>) {
        let _ = self.0.send(AppMsg::Install { source, pkg, repo });
    }

    fn on_remove(&self, source: String, pkg: String, scope: Option<String>) {
        let _ = self.0.send(AppMsg::Remove { source, pkg, scope });
    }

    fn on_update_pkg(&self, source: String, pkg: String) {
        let _ = self.0.send(AppMsg::UpdatePkg { source, pkg });
    }

    fn on_update_all(&self) {
        let _ = self.0.send(AppMsg::UpdateAll);
    }

    fn on_ignore_update(&self, pkg: String) {
        let _ = self.0.send(AppMsg::IgnoreUpdate(pkg));
    }

    fn on_source_add(&self, from: String, name: String, uri: Option<String>) {
        let _ = self.0.send(AppMsg::SourceAdd { from, name, uri });
    }

    fn on_source_enable(&self, from: String, id: String) {
        let _ = self.0.send(AppMsg::SourceEnable { from, id });
    }

    fn on_source_toggle(&self, from: String, id: String, remove: bool) {
        let _ = self.0.send(AppMsg::SourceToggle { from, id, remove });
    }

    fn on_move_priority(&self, index: usize, delta: isize) {
        let _ = self.0.send(AppMsg::MoveSourcePriority { index, delta });
    }

    fn on_rollback(&self, source: String, tx_id: String) {
        let _ = self.0.send(AppMsg::Rollback { source, tx_id });
    }

    fn on_export_diagnostics(&self) {
        let _ = self.0.send(AppMsg::OpenFeedback);
    }
}
