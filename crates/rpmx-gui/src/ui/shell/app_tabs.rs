//! Completed mutation refreshes, tab navigation, search, and package removal handlers for [`AppModel`].

use super::{
    AppModel, LIST_INSTALLED_ARGS, MutatingOp, QueryKind, ScopeSetting, TaskId, TaskRequest,
    ToastItem, UiBanner, ViewTab, dialogs, infer_locks_for_action, pages,
};
use relm4::adw;

impl AppModel {
    pub(super) fn process_completed_mutations(&mut self, completed_mutations: Vec<TaskId>) {
        let mut need_refresh = false;
        for tid in completed_mutations {
            self.clear_completed_batch_selection(tid);
            if let Some(flow) = self.model.take_ready_two_step(tid)
                && let MutatingOp::Install { target } = flow.op_step_2()
            {
                if flow.repo_source == "copr" && target.contains('/') {
                    self.toast_queue.push(ToastItem::plain(format!(
                        "Enabled COPR repository {}. Search for a package name to install from it.",
                        flow.repo_id
                    )));
                    need_refresh = true;
                } else {
                    let step2_source = if matches!(flow.repo_source.as_str(), "copr" | "obs") {
                        "native"
                    } else {
                        flow.repo_source.as_str()
                    };
                    let cfg = self.model.config();
                    let locks = infer_locks_for_action(
                        step2_source,
                        cfg.flatpak_scope_setting,
                        cfg.tarball_scope_setting,
                        &target,
                    );
                    let _ = self.dispatch_two_phase(
                        &format!("Install {target}"),
                        &[
                            "install".into(),
                            "--from".into(),
                            step2_source.into(),
                            target.clone(),
                        ],
                        &[
                            "--yes".into(),
                            "install".into(),
                            "--from".into(),
                            step2_source.into(),
                            target,
                        ],
                        locks,
                    );
                }
            } else {
                need_refresh = true;
            }
        }
        if need_refresh {
            self.refresh_lists_after_mutation();
        }
    }

    pub(super) fn refresh_lists_after_mutation(&mut self) {
        if !self.model.is_updates_loading() {
            self.dispatch_query("Check updates", &["list", "--updates"], QueryKind::Updates);
        }
        if !self.model.is_installed_loading()
            && (self.model.tab() == ViewTab::Installed
                || self.model.has_queried_installed()
                || !self.model.installed_items().is_empty())
        {
            self.dispatch_query("List installed", LIST_INSTALLED_ARGS, QueryKind::Installed);
        }
        if !self.model.is_sources_loading()
            && (self.model.tab() == ViewTab::Sources
                || self.model.has_queried_sources()
                || !self.model.sources_items().is_empty())
        {
            self.dispatch_query("List sources", &["sources", "list"], QueryKind::Sources);
        }
    }

    pub(super) const fn is_tab_query_unstarted(
        is_loading: bool,
        has_queried: bool,
        has_error: bool,
    ) -> bool {
        !is_loading && !has_queried && !has_error
    }

    pub(super) fn can_run_initial_updates_query(&self) -> bool {
        let model = &self.model;
        !self.skip_startup_queries
            && !model.is_effective_offline()
            && Self::is_tab_query_unstarted(
                model.is_updates_loading(),
                model.has_queried_updates(),
                model.updates_error().is_some(),
            )
    }

    pub(super) fn is_tab_initial_query_ready(&self, tab: ViewTab) -> bool {
        let model = &self.model;
        match tab {
            ViewTab::Installed => Self::is_tab_query_unstarted(
                model.is_installed_loading(),
                model.has_queried_installed(),
                model.installed_error().is_some(),
            ),
            ViewTab::Sources => Self::is_tab_query_unstarted(
                model.is_sources_loading(),
                model.has_queried_sources(),
                model.sources_error().is_some(),
            ),
            ViewTab::Updates => self.can_run_initial_updates_query(),
            ViewTab::Activity => Self::is_tab_query_unstarted(
                model.is_history_loading(),
                model.has_queried_history(),
                model.history_error().is_some(),
            ),
            ViewTab::Dashboard | ViewTab::Browse => false,
        }
    }

    pub(super) fn tab_initial_query_spec(
        &self,
        tab: ViewTab,
    ) -> Option<(&'static str, &'static [&'static str], QueryKind)> {
        if !self.is_tab_initial_query_ready(tab) {
            return None;
        }
        match tab {
            ViewTab::Installed => {
                Some(("List installed", LIST_INSTALLED_ARGS, QueryKind::Installed))
            }
            ViewTab::Sources => Some(("List sources", &["sources", "list"], QueryKind::Sources)),
            ViewTab::Updates => Some(("Check updates", &["list", "--updates"], QueryKind::Updates)),
            ViewTab::Activity => Some(("Load history", &["history"], QueryKind::History)),
            ViewTab::Dashboard | ViewTab::Browse => None,
        }
    }

    pub(super) fn dispatch_tab_initial_query(&mut self, tab: ViewTab) {
        if let Some((title, args, kind)) = self.tab_initial_query_spec(tab) {
            self.dispatch_query(title, args, kind);
        }
    }

    pub(super) fn handle_select_tab(&mut self, tab: ViewTab) {
        let changed = self.model.tab() != tab;
        self.pending_show_content = true;
        self.model.set_tab(tab);
        self.dispatch_tab_initial_query(tab);
        if changed {
            self.content_dirty = true;
            self.maybe_fetch_remote_icons();
        }
    }

    pub(super) fn handle_banner_action(&mut self, root: &adw::ApplicationWindow) {
        match self.model.banner().clone() {
            UiBanner::MissingHostCli => self.present_feedback(root),
            UiBanner::Offline if self.model.is_transient_offline() => {
                self.model.clear_transient_offline();
                self.in_flight_icon_urls.clear();
                self.attempted_flathub_ids.clear();
                self.toast_queue.push(ToastItem::plain(
                    "Returned online for this session.".to_owned(),
                ));
                self.content_dirty = true;
                self.maybe_fetch_remote_icons();
            }
            UiBanner::Offline => self.open_preferences_dialog(root, None),
            _ => {
                self.model.dismiss_banner();
                self.content_dirty = true;
            }
        }
    }

    pub(super) fn present_feedback(&self, root: &adw::ApplicationWindow) {
        let logs: Vec<String> = self.model.activity_logs().iter().cloned().collect();
        dialogs::present_feedback_dialog_with_context(
            root,
            self.model.config(),
            self.model.bridge(),
            self.model.distro(),
            &logs,
        );
    }

    pub(super) fn handle_search_msg(
        &mut self,
        query: &str,
        provides: bool,
        source: Option<String>,
    ) {
        let q = query.trim().to_owned();
        if q.is_empty() {
            return;
        }
        let mut args = vec!["search".to_owned()];
        if provides {
            args.push("--provides".to_owned());
        }
        if let Some(ref src) = source {
            args.push("--from".to_owned());
            args.push(src.clone());
        }
        args.push(q.clone());
        let Some(inv) = self
            .model
            .invocation_strings_with_cache_root(&args, &self.effective_cache_root())
        else {
            return;
        };
        if let Some(prev_id) = self.model.active_browse_task() {
            let _ = self.scheduler.cancel(prev_id);
        }
        let id = self.scheduler.submit(TaskRequest::direct(
            format!("Search {q}"),
            inv,
            Vec::new(),
            false,
        ));
        self.model
            .begin_browse_search_with_opts(&q, provides, source, Some(id));
        self.content_dirty = true;
    }

    pub(super) fn dispatch_query_if_idle(
        &mut self,
        loading: bool,
        title: &str,
        args: &[&str],
        kind: QueryKind,
    ) {
        if !loading {
            self.dispatch_query(title, args, kind);
        }
    }

    pub(super) fn handle_refresh_active_tab(&mut self) {
        match self.model.tab() {
            ViewTab::Dashboard | ViewTab::Updates => self.dispatch_query_if_idle(
                self.model.is_updates_loading(),
                "Check updates",
                &["list", "--updates"],
                QueryKind::Updates,
            ),
            ViewTab::Installed => self.dispatch_query_if_idle(
                self.model.is_installed_loading(),
                "List installed",
                LIST_INSTALLED_ARGS,
                QueryKind::Installed,
            ),
            ViewTab::Sources => self.dispatch_query_if_idle(
                self.model.is_sources_loading(),
                "List sources",
                &["sources", "list"],
                QueryKind::Sources,
            ),
            ViewTab::Activity => self.dispatch_query_if_idle(
                self.model.is_history_loading(),
                "Load history",
                &["history"],
                QueryKind::History,
            ),
            ViewTab::Browse => self.refresh_or_retry_browse(),
        }
    }

    pub(super) fn dispatch_scoped_pkg_action(
        &mut self,
        title_verb: &str,
        subcmd: &str,
        source: String,
        pkg: String,
    ) {
        let cfg = self.model.config();
        let locks = infer_locks_for_action(
            &source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg,
        );
        let _ = self.dispatch_two_phase(
            &format!("{title_verb} {pkg}"),
            &[subcmd.into(), "--from".into(), source.clone(), pkg.clone()],
            &["--yes".into(), subcmd.into(), "--from".into(), source, pkg],
            locks,
        );
    }

    pub(super) fn dispatch_source_verb(
        &mut self,
        title_verb: &str,
        verb: &str,
        from: &str,
        source_id: &str,
    ) {
        let plan = vec![
            "sources".into(),
            verb.into(),
            "--from".into(),
            from.into(),
            source_id.into(),
        ];
        let mut apply = vec!["--yes".into()];
        apply.extend(plan.iter().cloned());
        let locks = pages::configured_source_locks(from, source_id, &self.model);
        let _ = self.dispatch_two_phase(&format!("{title_verb} {source_id}"), &plan, &apply, locks);
    }

    pub(super) fn handle_remove_msg(
        &mut self,
        source: String,
        pkg: String,
        scope: Option<&str>,
    ) -> Option<TaskId> {
        let cfg = self.model.config();
        let explicit_scope = match scope.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("user") => Some(ScopeSetting::User),
            Some(s) if s.eq_ignore_ascii_case("system") => Some(ScopeSetting::System),
            _ => None,
        };
        let locks = infer_locks_for_action(
            &source,
            explicit_scope.unwrap_or(cfg.flatpak_scope_setting),
            explicit_scope.unwrap_or(cfg.tarball_scope_setting),
            &pkg,
        );
        let label = format!("Remove {pkg}");
        let mut plan_args: Vec<String> = Vec::with_capacity(5);
        let mut apply_args: Vec<String> = Vec::with_capacity(6);
        if let Some(sc) = explicit_scope {
            let flag = match sc {
                ScopeSetting::User => "--user",
                ScopeSetting::System => "--system",
                ScopeSetting::Ask => unreachable!("explicit_scope is User or System"),
            };
            plan_args.push(flag.into());
            apply_args.push(flag.into());
        }
        plan_args.extend([
            "remove".into(),
            "--from".into(),
            source.clone(),
            pkg.clone(),
        ]);
        apply_args.extend([
            "--yes".into(),
            "remove".into(),
            "--from".into(),
            source,
            pkg,
        ]);
        self.dispatch_two_phase(&label, &plan_args, &apply_args, locks)
    }
}
