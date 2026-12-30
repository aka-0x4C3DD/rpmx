//! Top-level message dispatch, dialogs, installs, rollbacks, and bulk updates for [`AppModel`].

use std::sync::Arc;

use super::{
    AppModel, AppMsg, ExecutionScheduler, GuiModel, MutatingOp, ResourceLock, ToastItem,
    TwoStepRepoTrust, dialogs, infer_locks_for_action, move_source_priority,
};
use relm4::adw;
use relm4::adw::prelude::*;

impl AppModel {
    pub(super) fn handle_modal_dialog_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
            AppMsg::OpenPreferences => self.open_preferences_dialog(root, None),
            AppMsg::OpenPreferencesPage(page_name) => {
                self.open_preferences_dialog(root, Some(page_name));
            }
            AppMsg::OpenAbout => dialogs::present_about_dialog(root),
            AppMsg::OpenShortcuts => dialogs::present_shortcuts_dialog(root),
            AppMsg::OpenTaskCentre => dialogs::present_task_centre_dialog(root, &self.scheduler),
            AppMsg::OpenFeedback => self.present_feedback(root),
            unhandled_msg => return Some(unhandled_msg),
        }
        None
    }

    pub(super) fn handle_window_or_dialog_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        let next_msg = self.handle_modal_dialog_msg(msg, root)?;
        match next_msg {
            AppMsg::SelectTab(tab) => self.handle_select_tab(tab),
            AppMsg::BannerAction => self.handle_banner_action(root),
            AppMsg::QuitApp => root.close(),
            unhandled_msg => return Some(unhandled_msg),
        }
        None
    }

    pub(super) fn handle_browse_or_file_msg(
        &mut self,
        msg: AppMsg,
        root: &adw::ApplicationWindow,
    ) -> Option<AppMsg> {
        match msg {
            AppMsg::OpenLocalFileChooser => self.open_local_file_chooser(root),
            AppMsg::DropLocalFile(path) => self.handle_local_file(&path),
            AppMsg::Search {
                query,
                provides,
                source,
            } => self.handle_search_msg(&query, provides, source),
            AppMsg::SelectBrowseCategory(category) => {
                self.handle_select_browse_category_msg(&category);
            }
            AppMsg::ClearSearch => self.handle_clear_search(false),
            AppMsg::ClearSearchIfSearched => self.handle_clear_search(true),
            AppMsg::RetryBrowse => self.refresh_or_retry_browse(),
            other => return Some(other),
        }
        None
    }

    pub(super) fn handle_pkg_mutation_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::SystemUpgrade => {
                let _ = self.dispatch_two_phase(
                    "System upgrade",
                    &["upgrade".into()],
                    &["--yes".into(), "upgrade".into()],
                    vec![ResourceLock::NativeSystem],
                );
            }
            AppMsg::Install { source, pkg, repo } => {
                self.handle_install(source, pkg, repo.as_deref());
            }
            AppMsg::Remove { source, pkg, scope } => {
                let _ = self.handle_remove_msg(source, pkg, scope.as_deref());
            }
            AppMsg::UpdatePkg { source, pkg } => {
                self.dispatch_scoped_pkg_action("Update", "update", source, pkg);
            }
            AppMsg::UpdateAll => self.handle_update_all(),
            AppMsg::IgnoreUpdate(pkg) => self.handle_ignore_update_msg(pkg, true),
            AppMsg::UnignoreUpdate(pkg) => self.handle_ignore_update_msg(pkg, false),
            other => return Some(other),
        }
        None
    }

    pub(super) fn handle_source_or_rollback_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::SourceAdd { from, name, uri } => {
                self.handle_source_add_msg(&from, &name, uri.as_deref());
            }
            AppMsg::SourceEnable { from, id } => {
                self.dispatch_source_verb("Enable source", "add", &from, &id);
            }
            AppMsg::SourceToggle { from, id, remove } => {
                let verb = if remove { "remove" } else { "disable" };
                self.dispatch_source_verb("Source", verb, &from, &id);
            }
            AppMsg::MoveSourcePriority { index, delta } => self.commit_config_change(
                |cfg| move_source_priority(cfg, index, delta),
                |app| {
                    app.toast_queue
                        .push(ToastItem::plain("Saved source priority order.".to_owned()));
                },
            ),
            AppMsg::Rollback { source, tx_id } => self.handle_rollback(&source, &tx_id),
            _ => {}
        }
    }

    pub(super) fn handle_installed_batch_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::InstalledChip(chip) => {
                self.model.set_installed_chip(chip);
                self.content_dirty = true;
            }
            AppMsg::InstalledToggleSelect(active) => {
                self.model.set_installed_select_mode(active);
                self.content_dirty = true;
            }
            AppMsg::InstalledTogglePkg { target, selected } => {
                self.model.set_installed_pkg_selected(&target, selected);
                self.content_dirty = true;
            }
            AppMsg::InstalledRemoveSelected => self.handle_batch_remove_msg(),
            AppMsg::InstalledCleanUnused => self.handle_clean_unused_msg(),
            other => return Some(other),
        }
        None
    }

    pub(super) fn handle_installed_adopt_ostree_msg(&mut self, msg: AppMsg) -> Option<AppMsg> {
        match msg {
            AppMsg::AdoptAppImage(path) => self.handle_adopt_appimage_msg(&path),
            AppMsg::OstreeOverrideRemove(pkgs) => {
                self.handle_ostree_override_msg("remove", pkgs);
            }
            AppMsg::OstreeOverrideReplace(rpm_path) => {
                self.handle_ostree_override_msg("replace", vec![rpm_path]);
            }
            AppMsg::OstreeOverrideReset(pkgs) => {
                self.handle_ostree_override_msg("reset", pkgs);
            }
            other => return Some(other),
        }
        None
    }

    pub(super) fn handle_input(&mut self, msg: AppMsg, root: &adw::ApplicationWindow) {
        if self.handle_refresh_query_msg(&msg) {
            return;
        }
        if let Some(rest) = self
            .handle_window_or_dialog_msg(msg, root)
            .and_then(|m| self.handle_browse_or_file_msg(m, root))
            .and_then(|m| self.handle_pkg_mutation_msg(m))
            .and_then(|m| self.handle_installed_batch_msg(m))
            .and_then(|m| self.handle_installed_adopt_ostree_msg(m))
            .and_then(|m| self.handle_list_bar_msg(m))
            .and_then(|m| self.handle_ui_layout_msg(m, root))
        {
            self.handle_source_or_rollback_msg(rest);
        }
    }

    /// Returns an immutable reference to the underlying pure-Rust [`GuiModel`].
    #[must_use]
    pub const fn state(&self) -> &GuiModel {
        &self.model
    }

    /// Returns the shared [`ExecutionScheduler`].
    #[must_use]
    pub const fn scheduler(&self) -> &Arc<ExecutionScheduler> {
        &self.scheduler
    }

    pub(super) fn open_preferences_dialog(
        &self,
        root: &adw::ApplicationWindow,
        page_name: Option<&str>,
    ) {
        let cfg = self.model.config().clone();
        let input_tx = self.sender.input_sender().clone();
        let dlg = dialogs::present_preferences_dialog_with_path(
            root,
            &cfg,
            self.model.distro(),
            self.config_path.clone(),
            move |new_cfg| {
                let _ = input_tx.send(AppMsg::ApplySavedConfig(Box::new(new_cfg)));
            },
        );
        if let Some(page) = page_name {
            dlg.set_visible_page_name(page);
        }
    }

    pub(super) fn refresh_or_retry_browse(&mut self) {
        if self.model.is_browse_loading() {
            return;
        }
        if let Some(cat) = self.model.active_browse_category().map(str::to_owned) {
            self.model.select_browse_category(&cat);
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        } else if let Some(q) = self.model.last_browse_query().map(str::to_owned) {
            let provides = self.model.last_browse_provides();
            let source = self.model.last_browse_source().map(str::to_owned);
            let _ = self.sender.input_sender().send(AppMsg::Search {
                query: q,
                provides,
                source,
            });
        }
    }

    pub(super) fn handle_install(&mut self, source: String, pkg: String, repo: Option<&str>) {
        let cfg = self.model.config().clone();
        if let Some(repo_id) = repo
            && let Some(flow) = TwoStepRepoTrust::plan_if_needed(&source, repo_id, &pkg, &cfg)
            && let MutatingOp::SourceAdd { name, .. } = flow.op_step_1()
            && let Some(step1_id) = self.dispatch_two_phase(
                &format!("Enable repo {name}"),
                &[
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    source.clone(),
                    name.clone(),
                ],
                &[
                    "--yes".into(),
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    source.clone(),
                    name,
                ],
                vec![ResourceLock::NativeSystem],
            )
        {
            self.model.register_two_step(step1_id, flow);
            return;
        }
        if source.eq_ignore_ascii_case("copr") && pkg.contains('/') {
            let _ = self.dispatch_two_phase(
                &format!("Enable repo {pkg}"),
                &[
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    "copr".into(),
                    pkg.clone(),
                ],
                &[
                    "--yes".into(),
                    "sources".into(),
                    "add".into(),
                    "--from".into(),
                    "copr".into(),
                    pkg,
                ],
                vec![ResourceLock::NativeSystem],
            );
            return;
        }
        let effective_source = if source.eq_ignore_ascii_case("obs") {
            "native".to_owned()
        } else {
            source
        };
        self.dispatch_scoped_pkg_action("Install", "install", effective_source, pkg);
    }

    pub(super) fn handle_rollback(&mut self, source: &str, tx_id: &str) {
        let provider_from = match source {
            "dnf" | "dnf5" | "zypper" | "rpm-ostree" | "transactional-update" => "native",
            other => other,
        };
        let cfg = self.model.config();
        let locks = infer_locks_for_action(
            provider_from,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            tx_id,
        );
        let mut plan = vec!["rollback".into(), "--from".into(), provider_from.to_owned()];
        match provider_from {
            "flatpak" => match cfg.flatpak_scope_setting {
                rpmx_core::config::ScopeSetting::User => plan.push("--user".into()),
                rpmx_core::config::ScopeSetting::System => plan.push("--system".into()),
                rpmx_core::config::ScopeSetting::Ask => {}
            },
            "tarball" => match cfg.tarball_scope_setting {
                rpmx_core::config::ScopeSetting::User => plan.push("--user".into()),
                rpmx_core::config::ScopeSetting::System => plan.push("--system".into()),
                rpmx_core::config::ScopeSetting::Ask => {}
            },
            _ => {}
        }
        plan.push(tx_id.to_owned());
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let _ = self.dispatch_two_phase(
            &format!("Rollback {provider_from} #{tx_id}"),
            &plan,
            &apply,
            locks,
        );
    }

    /// Dispatches one bulk `--from <src>` two-phase update request.
    pub(super) fn dispatch_bulk_source_update(&mut self, src: &str, label: &str) {
        let locks = if src == "native" {
            vec![ResourceLock::NativeSystem]
        } else {
            infer_locks_for_action(
                src,
                self.model.config().flatpak_scope_setting,
                self.model.config().tarball_scope_setting,
                src,
            )
        };
        let _ = self.dispatch_two_phase(
            label,
            &["update".into(), "--from".into(), src.into()],
            &["--yes".into(), "update".into(), "--from".into(), src.into()],
            locks,
        );
    }

    /// Dispatches a two-phase update for a single user-scoped package (`appimage` or `github-releases`).
    pub(super) fn dispatch_single_pkg_update(&mut self, pkg: &rpmx_core::adapter::PackageSummary) {
        let locks = infer_locks_for_action(
            &pkg.source,
            self.model.config().flatpak_scope_setting,
            self.model.config().tarball_scope_setting,
            &pkg.name,
        );
        let _ = self.dispatch_two_phase(
            &format!("Update {}", pkg.name),
            &[
                "update".into(),
                "--from".into(),
                pkg.source.clone(),
                pkg.name.clone(),
            ],
            &[
                "--yes".into(),
                "update".into(),
                "--from".into(),
                pkg.source.clone(),
                pkg.name.clone(),
            ],
            locks,
        );
    }

    /// Updates all pending packages across bulk sources first, then single-item providers.
    pub(super) fn handle_update_all(&mut self) {
        const BULK_SOURCES: [(&str, &str); 4] = [
            ("native", "Update all native packages"),
            ("flatpak", "Update all Flatpaks"),
            ("homebrew", "Update all Homebrew formulae"),
            ("cargo-binstall", "Update all Cargo packages"),
        ];
        let updates = self.model.updates_items().to_vec();
        if updates.is_empty() {
            return;
        }
        for (src, label) in BULK_SOURCES {
            if updates.iter().any(|u| u.source == src) {
                self.dispatch_bulk_source_update(src, label);
            }
        }
        let mut skipped: Vec<String> = Vec::new();
        for pkg in updates {
            match pkg.source.as_str() {
                "appimage" | "github-releases" => self.dispatch_single_pkg_update(&pkg),
                "native" | "flatpak" | "homebrew" | "cargo-binstall" => {}
                _ => skipped.push(pkg.name),
            }
        }
        if !skipped.is_empty() {
            self.toast_queue.push(ToastItem::plain(format!(
                "Update individually ({}): automatic bulk update unsupported for this source.",
                skipped.join(", ")
            )));
        }
    }
}
