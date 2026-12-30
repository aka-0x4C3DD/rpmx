//! Batch removal, `AppImage` adoption, `OSTree` overrides, list filter/sort, and layout handlers for [`AppModel`].

use super::{
    AppModel, AppMsg, BatchSelectionTarget, LIST_INSTALLED_ARGS, PackageSortOrder, QueryKind,
    ResourceLock, ScopeSetting, ToastItem, ViewTab, ignore_update_package, infer_locks_for_action,
    should_show_list_filter, unignore_update_package,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gio};

impl AppModel {
    pub(super) fn explicit_scope_for_str(raw: Option<&str>) -> Option<ScopeSetting> {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("user") => Some(ScopeSetting::User),
            Some(s) if s.eq_ignore_ascii_case("system") => Some(ScopeSetting::System),
            _ => None,
        }
    }

    pub(super) fn build_batch_remove_locks(
        &self,
        targets: &[BatchSelectionTarget],
    ) -> Vec<ResourceLock> {
        let cfg = self.model.config();
        let mut locks = Vec::new();
        for target in targets {
            let explicit = Self::explicit_scope_for_str(target.scope.as_deref());
            let fp = explicit.unwrap_or(cfg.flatpak_scope_setting);
            let tb = explicit.unwrap_or(cfg.tarball_scope_setting);
            for lock in infer_locks_for_action(&target.source, fp, tb, &target.name) {
                if !locks.contains(&lock) {
                    locks.push(lock);
                }
            }
        }
        locks
    }

    pub(super) fn build_batch_plan_args(targets: &[BatchSelectionTarget]) -> Vec<String> {
        crate::model::build_batch_remove_plan_args(targets)
    }

    pub(super) fn handle_batch_remove_msg(&mut self) {
        let targets = self.model.selected_installed_targets();
        if targets.is_empty() {
            return;
        }
        if targets.len() == 1 {
            let t = &targets[0];
            self.pending_batch_remove_task =
                self.handle_remove_msg(t.source.clone(), t.name.clone(), t.scope.as_deref());
            return;
        }
        let plan_args = Self::build_batch_plan_args(&targets);
        let mut apply_args = Vec::with_capacity(plan_args.len() + 1);
        apply_args.push("--yes".into());
        apply_args.extend(plan_args.iter().cloned());
        let label = format!("Remove {} packages", targets.len());
        let locks = self.build_batch_remove_locks(&targets);
        let tid = self.dispatch_two_phase(&label, &plan_args, &apply_args, locks);
        if let Some(id) = tid {
            self.model.mark_explicit_scope_task(id);
        }
        self.pending_batch_remove_task = tid;
    }

    pub(super) fn handle_clean_unused_msg(&mut self) {
        let plan_args = vec!["cleanup".to_owned()];
        let apply_args = vec!["--yes".to_owned(), "cleanup".to_owned()];
        let locks = crate::model::clean_unused_locks(self.model.config().flatpak_scope_setting);
        let _ = self.dispatch_two_phase("Clean unused packages", &plan_args, &apply_args, locks);
    }

    pub(super) fn handle_adopt_appimage_msg(&mut self, binary_path: &str) {
        let trimmed = binary_path.trim();
        if trimmed.is_empty() {
            return;
        }
        let plan_args = vec!["adopt".to_owned(), "--".to_owned(), trimmed.to_owned()];
        let apply_args = vec![
            "--yes".to_owned(),
            "adopt".to_owned(),
            "--".to_owned(),
            trimmed.to_owned(),
        ];
        let locks = infer_locks_for_action(
            "appimage",
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            trimmed,
        );
        let _ = self.dispatch_two_phase("Adopt AppImage", &plan_args, &apply_args, locks);
    }

    pub(super) fn handle_ostree_override_msg(&mut self, subcmd: &str, targets: Vec<String>) {
        let clean: Vec<String> = targets
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        if clean.is_empty() {
            return;
        }
        let mut plan_args = Vec::with_capacity(clean.len() + 3);
        plan_args.extend([
            "ostree-override".to_owned(),
            subcmd.to_owned(),
            "--".to_owned(),
        ]);
        plan_args.extend(clean);
        let mut apply_args = Vec::with_capacity(plan_args.len() + 1);
        apply_args.push("--yes".to_owned());
        apply_args.extend(plan_args.iter().cloned());
        let label = format!("Base override {subcmd}");
        let _ = self.dispatch_two_phase(
            &label,
            &plan_args,
            &apply_args,
            vec![ResourceLock::NativeSystem],
        );
    }

    pub(super) fn open_local_file_chooser(&self, root: &adw::ApplicationWindow) {
        let chooser = gtk::FileDialog::builder()
            .title("Open Local Package")
            .build();
        let input_tx = self.sender.input_sender().clone();
        chooser.open(Some(root), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                let _ = input_tx.send(AppMsg::DropLocalFile(path));
            }
        });
    }

    pub(super) fn handle_clear_search(&mut self, only_if_active: bool) {
        let should_clear = !only_if_active
            || self.model.browse_has_searched()
            || self.model.is_browse_loading()
            || self.model.browse_error().is_some();
        if !should_clear {
            return;
        }
        if let Some(tid) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(tid);
        }
        self.model.clear_browse_search();
        self.content_dirty = true;
    }

    pub(super) fn apply_active_list_filter(&mut self, query: &str) -> bool {
        match self.model.tab() {
            ViewTab::Installed => self.model.set_installed_filter(query),
            ViewTab::Updates => self.model.set_updates_filter(query),
            _ => return false,
        }
        true
    }

    pub(super) fn apply_active_list_sort(&mut self, sort_order: PackageSortOrder) -> bool {
        match self.model.tab() {
            ViewTab::Installed => self.model.set_installed_sort(sort_order),
            ViewTab::Updates => self.model.set_updates_sort(sort_order),
            _ => return false,
        }
        true
    }

    pub(super) fn apply_direct_list_bar_state(&mut self, msg: AppMsg) -> Result<(), AppMsg> {
        match msg {
            AppMsg::BrowsePage(page) => self.model.set_browse_page(page),
            AppMsg::InstalledPage(page) => self.model.set_installed_page(page),
            AppMsg::UpdatesPage(page) => self.model.set_updates_page(page),
            AppMsg::InstalledFilter(query) => self.model.set_installed_filter(&query),
            AppMsg::InstalledSort(sort_order) => self.model.set_installed_sort(sort_order),
            unhandled_msg => return Err(unhandled_msg),
        }
        Ok(())
    }

    pub(super) fn apply_active_or_updates_list_bar_state(
        &mut self,
        msg: AppMsg,
    ) -> Result<bool, AppMsg> {
        let changed = match msg {
            AppMsg::UpdatesFilter(query) => {
                self.model.set_updates_filter(&query);
                true
            }
            AppMsg::UpdatesSort(sort_order) => {
                self.model.set_updates_sort(sort_order);
                true
            }
            AppMsg::ListFilterInput(query) => self.apply_active_list_filter(&query),
            AppMsg::ListSortInput(sort_order) => self.apply_active_list_sort(sort_order),
            unhandled_msg => return Err(unhandled_msg),
        };
        Ok(changed)
    }

    pub(super) fn handle_list_bar_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        let changed = match self.apply_direct_list_bar_state(msg) {
            Ok(()) => true,
            Err(next_msg) => match self.apply_active_or_updates_list_bar_state(next_msg) {
                Ok(applied) => applied,
                Err(unhandled_msg) => return Some(unhandled_msg),
            },
        };
        if changed {
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        }
        None
    }

    pub(super) fn handle_ignore_update_msg(&mut self, pkg: String, ignore: bool) {
        let pkg_cb = pkg.clone();
        self.commit_config_change(
            move |cfg| {
                if ignore {
                    ignore_update_package(cfg, &pkg)
                } else {
                    unignore_update_package(cfg, &pkg)
                }
            },
            move |app| {
                app.model.drop_ignored_update(&pkg_cb);
                let toast = if ignore {
                    ToastItem::with_undo(format!("Ignored updates for {pkg_cb}."), pkg_cb)
                } else {
                    ToastItem::plain(format!("Restored updates for {pkg_cb}."))
                };
                app.toast_queue.push(toast);
            },
        );
    }

    pub(super) fn handle_source_add_msg(&mut self, from: &str, name: &str, uri: Option<&str>) {
        let mut plan = vec![
            "sources".into(),
            "add".into(),
            "--from".into(),
            from.into(),
            name.into(),
        ];
        if let Some(u) = uri {
            plan.push(u.into());
        }
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let locks = infer_locks_for_action(
            from,
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            name,
        );
        let _ = self.dispatch_two_phase(&format!("Add source {name}"), &plan, &apply, locks);
    }

    pub(super) fn handle_viewport_collapsed(&mut self, collapsed: bool) {
        let prev = self.model.layout();
        let prev_stats = self.model.is_stat_strip_compact();
        self.model.set_layout_collapsed(collapsed);
        if self.model.layout() != prev || self.model.is_stat_strip_compact() != prev_stats {
            self.content_dirty = true;
        }
    }

    pub(super) fn handle_focus_search_msg(&mut self) {
        let keep_list_filter = matches!(self.model.tab(), ViewTab::Installed | ViewTab::Updates)
            && should_show_list_filter(&self.model);
        self.pending_show_content = true;
        if !keep_list_filter {
            self.model.set_tab(ViewTab::Browse);
            self.content_dirty = true;
        }
    }

    pub(super) fn update_compact_flag(&mut self, is_row: bool, compact: bool) {
        let changed = if is_row {
            let prev = self.model.is_package_row_compact();
            self.model.set_package_row_compact(compact);
            self.model.is_package_row_compact() != prev
        } else {
            let prev = self.model.is_stat_strip_compact();
            self.model.set_stat_strip_compact(compact);
            self.model.is_stat_strip_compact() != prev
        };
        if changed {
            self.content_dirty = true;
        }
    }

    pub(super) fn handle_ui_layout_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
            AppMsg::ApplySavedConfig(cfg) => {
                self.model.apply_config(*cfg);
                self.theme_css
                    .apply(root, self.model.config(), self.model.distro(), true);
                self.content_dirty = true;
            }
            AppMsg::ThemeAppearanceChanged => {
                self.theme_css
                    .apply(root, self.model.config(), self.model.distro(), false);
            }
            AppMsg::ViewportCollapsed(collapsed) => self.handle_viewport_collapsed(collapsed),
            AppMsg::StatStripCompact(compact) => self.update_compact_flag(false, compact),
            AppMsg::PackageRowCompact(compact) => self.update_compact_flag(true, compact),
            AppMsg::RefreshAfterConfirm => {
                self.content_dirty = true;
                self.maybe_present_next_confirmation(root);
            }
            AppMsg::FocusSearch => self.handle_focus_search_msg(),
            other => return Some(other),
        }
        None
    }

    pub(super) fn handle_select_browse_category_msg(&mut self, category: &str) {
        if let Some(prev_id) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(prev_id);
        }
        self.pending_show_content = true;
        self.model.select_browse_category(category);
        self.content_dirty = true;
        self.maybe_fetch_remote_icons();
    }

    pub(super) fn handle_refresh_query_msg(&mut self, msg: &AppMsg) -> bool {
        match msg {
            AppMsg::CheckUpdates => self.dispatch_query_if_idle(
                self.model.is_updates_loading(),
                "Check updates",
                &["list", "--updates"],
                QueryKind::Updates,
            ),
            AppMsg::RefreshInstalled => self.dispatch_query_if_idle(
                self.model.is_installed_loading(),
                "List installed",
                LIST_INSTALLED_ARGS,
                QueryKind::Installed,
            ),
            AppMsg::RefreshSources => self.dispatch_query_if_idle(
                self.model.is_sources_loading(),
                "List sources",
                &["sources", "list"],
                QueryKind::Sources,
            ),
            AppMsg::RefreshHistory => self.dispatch_query_if_idle(
                self.model.is_history_loading(),
                "Load history",
                &["history"],
                QueryKind::History,
            ),
            AppMsg::RefreshActiveTab => self.handle_refresh_active_tab(),
            _ => return false,
        }
        true
    }
}
