//! Config persistence, query dispatch, icon fetching, and scheduler batch handling for [`AppModel`].

use std::path::{Path, PathBuf};

use super::{
    AppCmd, AppModel, AppMsg, IconResolution, IconResolveQuery, LayoutMode,
    MAX_CONCURRENT_ICON_DOWNLOADS, QueryKind, ResourceLock, RpmxConfig, SchedulerBatchSummary,
    SchedulerEvent, TaskId, TaskRequest, TaskState, ToastItem, UiBanner, ViewTab,
    cached_flathub_icon_candidates, cached_icon_filename, classify_local_artifact, dialogs,
    infer_locks_for_action, is_valid_flatpak_app_id, local_cache_root, pages,
    record_updates_cache_now_at, resolve_package_icon_with,
    spawn_remote_and_flathub_icon_downloads, user_icon_cache_dir,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk};

impl AppModel {
    pub(super) fn save_config(&self) -> Result<(), String> {
        if let Some(ref path) = self.config_path {
            self.model.config().save_to(path)
        } else {
            self.model.config().save().map(|_| ())
        }
    }

    pub(super) fn commit_config_change(
        &mut self,
        mutate: impl FnOnce(&mut RpmxConfig) -> bool,
        on_ok: impl FnOnce(&mut Self),
    ) {
        let prev_cfg = self.model.config().clone();
        if mutate(self.model.config_mut()) {
            match self.save_config() {
                Ok(()) => {
                    on_ok(self);
                    self.content_dirty = true;
                }
                Err(err) => {
                    *self.model.config_mut() = prev_cfg;
                    let msg = format!("Could not save configuration: {err}");
                    self.toast_queue.push(ToastItem::plain(msg.clone()));
                    self.model
                        .set_error_banner("config_save_failed", &msg, None);
                    self.content_dirty = true;
                }
            }
        }
    }

    pub(super) fn flush_toasts(&mut self, overlay: &adw::ToastOverlay) {
        for item in self.toast_queue.drain(..) {
            let toast = adw::Toast::new(&item.title);
            toast.set_use_markup(false);
            if let Some(pkg) = item.undo_ignore_pkg {
                toast.set_button_label(Some("Undo"));
                let tx = self.sender.input_sender().clone();
                toast.connect_button_clicked(move |_| {
                    let _ = tx.send(AppMsg::UnignoreUpdate(pkg.clone()));
                });
            }
            overlay.add_toast(toast);
        }
    }

    pub(super) fn effective_cache_root(&self) -> PathBuf {
        self.cache_dir.clone().unwrap_or_else(local_cache_root)
    }

    pub(super) fn dispatch_query(&mut self, label: &str, args: &[&str], kind: QueryKind) {
        let Some(inv) = self
            .model
            .invocation_with_cache_root(args, &self.effective_cache_root())
        else {
            return;
        };
        let id = self.scheduler.submit(TaskRequest::direct(
            label.to_owned(),
            inv,
            Vec::new(),
            false,
        ));
        self.assign_query_task(id, kind);
        self.content_dirty = true;
    }

    pub(super) fn assign_query_task(&mut self, id: TaskId, kind: QueryKind) {
        match kind {
            QueryKind::Detect => self.model.set_active_detect_task(Some(id)),
            QueryKind::Installed => self.model.set_active_installed_task(Some(id)),
            QueryKind::Updates => self.model.set_active_updates_task(Some(id)),
            QueryKind::Sources => self.model.set_active_sources_task(Some(id)),
            QueryKind::History => self.model.set_active_history_task(Some(id)),
        }
    }

    pub(super) fn dispatch_two_phase(
        &mut self,
        label: &str,
        plan_args: &[String],
        apply_args: &[String],
        locks: Vec<ResourceLock>,
    ) -> Option<TaskId> {
        let cache_root = self.effective_cache_root();
        let plan_inv = self
            .model
            .invocation_strings_with_cache_root(plan_args, &cache_root)?;
        let apply_inv = self
            .model
            .invocation_strings_with_cache_root(apply_args, &cache_root)?;
        let id = self.scheduler.submit(TaskRequest::two_phase(
            label.to_owned(),
            plan_inv,
            apply_inv,
            locks,
            true,
        ));
        self.content_dirty = true;
        Some(id)
    }

    pub(super) fn maybe_present_next_confirmation(&mut self, root: &adw::ApplicationWindow) {
        if root.visible_dialog().is_some() {
            return;
        }
        let snap = self.scheduler.snapshot();
        while let Some(draft) = self.model.take_pending_confirmation() {
            let awaiting = snap
                .tasks
                .iter()
                .find(|t| t.id == draft.task_id)
                .is_some_and(|t| t.state == TaskState::AwaitingConfirmation);
            if awaiting {
                let input_tx = self.sender.input_sender().clone();
                dialogs::present_confirmation_dialog(root, &draft, &self.scheduler, move |_| {
                    let _ = input_tx.send(AppMsg::RefreshAfterConfirm);
                });
                break;
            }
        }
    }

    pub(super) fn handle_local_file(&mut self, path: &Path) {
        let path_str = path.to_string_lossy().into_owned();
        let kind = match classify_local_artifact(&path_str) {
            Ok(k) => k,
            Err(err) => {
                self.toast_queue.push(ToastItem::plain(err));
                return;
            }
        };
        let from = match kind {
            crate::model::ArtifactKind::LocalRpm => "native",
            crate::model::ArtifactKind::AppImage => "appimage",
            crate::model::ArtifactKind::Tarball => "tarball",
            crate::model::ArtifactKind::FlatpakBundle => "flatpak",
        };
        let cfg = self.model.config();
        let locks = infer_locks_for_action(
            from,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &path_str,
        );
        self.dispatch_two_phase(
            &format!(
                "Install {}",
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("artifact")
            ),
            &[
                "install".into(),
                "--from".into(),
                from.into(),
                path_str.clone(),
            ],
            &[
                "--yes".into(),
                "install".into(),
                "--from".into(),
                from.into(),
                path_str,
            ],
            locks,
        );
    }

    pub(super) fn clear_stale_icon_file(path: &Path) {
        if path.is_file() && !pages::can_load_icon_file(path) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub(super) fn collect_single_pending_icon(
        &mut self,
        pkg: &rpmx_core::adapter::PackageSummary,
        display_theme: Option<&gtk::IconTheme>,
        pixel_size: i32,
        user_cache: &Path,
    ) -> (Option<String>, Option<String>) {
        match resolve_package_icon_with(
            IconResolveQuery {
                catalog: self.model.catalog(),
                pkg_name: &pkg.name,
                icon_dirs: &self.icon_cache_dirs,
                config: self.model.config(),
                force_offline: false,
            },
            pages::can_load_icon_file,
            |name| pages::resolve_full_color_theme_icon(display_theme, name, pixel_size),
        ) {
            IconResolution::RemoteDownload(url) if self.in_flight_icon_urls.insert(url.clone()) => {
                Self::clear_stale_icon_file(&user_cache.join(cached_icon_filename(&url)));
                (Some(url), None)
            }
            IconResolution::FallbackIcon(_) if pkg.source.eq_ignore_ascii_case("flatpak") => {
                if is_valid_flatpak_app_id(&pkg.name)
                    && self.attempted_flathub_ids.insert(pkg.name.clone())
                {
                    for cached in cached_flathub_icon_candidates(user_cache, &pkg.name) {
                        Self::clear_stale_icon_file(&cached);
                    }
                    return (None, Some(pkg.name.clone()));
                }
                (None, None)
            }
            _ => (None, None),
        }
    }

    pub(super) fn collect_pending_icon_fetches(
        &mut self,
        visible: &[rpmx_core::adapter::PackageSummary],
    ) -> (Vec<String>, Vec<String>) {
        let display_theme = gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
        let pixel_size = if self.model.layout() == LayoutMode::Compact {
            24
        } else {
            32
        };
        let mut urls = Vec::new();
        let mut flathub_ids = Vec::new();
        let user_cache = user_icon_cache_dir();
        for pkg in visible {
            if urls.len() + flathub_ids.len() >= 32 {
                break;
            }
            let (url_hit, fb_hit) = self.collect_single_pending_icon(
                pkg,
                display_theme.as_ref(),
                pixel_size,
                &user_cache,
            );
            if let Some(url) = url_hit {
                urls.push(url);
            }
            if let Some(fb) = fb_hit {
                flathub_ids.push(fb);
            }
        }
        (urls, flathub_ids)
    }

    pub(super) fn maybe_fetch_remote_icons(&mut self) {
        if self.model.is_effective_offline() || !self.model.config().downloads.icons {
            return;
        }
        let visible = match self.model.tab() {
            ViewTab::Browse => self.model.browse_visible_page(),
            ViewTab::Installed => self.model.installed_visible_page(),
            ViewTab::Updates => self.model.updates_visible_page(),
            _ => return,
        }
        .to_vec();
        let (urls, flathub_ids) = self.collect_pending_icon_fetches(&visible);
        if urls.is_empty() && flathub_ids.is_empty() {
            return;
        }
        let cmd_sender = self.sender.command_sender().clone();
        spawn_remote_and_flathub_icon_downloads(
            urls,
            flathub_ids,
            user_icon_cache_dir(),
            MAX_CONCURRENT_ICON_DOWNLOADS,
            move |count| {
                let _ = cmd_sender.send(AppCmd::IconsCached(count));
            },
        );
    }

    pub(super) fn handle_scheduler_batch(
        &mut self,
        batch: &[SchedulerEvent],
        root: &adw::ApplicationWindow,
    ) {
        let mut summary = SchedulerBatchSummary::default();
        for ev in batch {
            self.classify_scheduler_event(ev, &mut summary);
        }

        self.model.ingest_events(batch);
        let snap = self.scheduler.snapshot();
        let locks_changed = snap.held_locks != self.prev_held_locks;
        self.prev_held_locks = snap.held_locks;

        if summary.saw_distro {
            self.theme_css
                .apply(root, self.model.config(), self.model.distro(), false);
        }
        if summary.saw_structural_change || locks_changed {
            self.content_dirty = true;
        }
        if let Some(toast_msg) = summary.mutation_toast {
            self.toast_queue.push(ToastItem::plain(toast_msg));
            if matches!(self.model.banner(), UiBanner::Success { .. }) {
                self.model.dismiss_banner();
            }
        }

        self.maybe_present_next_confirmation(root);
        self.process_completed_mutations(summary.completed_mutations);

        if summary.finished_list_tab {
            self.maybe_fetch_remote_icons();
        }
    }

    pub(super) fn is_active_list_tab_task(&self, task_id: TaskId, tab: ViewTab) -> bool {
        matches!(
            tab,
            ViewTab::Browse if self.model.is_browse_task(task_id)
        ) || matches!(
            tab,
            ViewTab::Installed if self.model.is_installed_task(task_id)
        ) || matches!(
            tab,
            ViewTab::Updates if self.model.is_updates_task(task_id)
        )
    }

    pub(super) fn maybe_mark_mutation_completed(
        summary_txt: Option<&str>,
        task_id: TaskId,
        state: TaskState,
        out: &mut SchedulerBatchSummary,
    ) {
        if matches!(state, TaskState::Succeeded | TaskState::RebootRequired) {
            out.completed_mutations.push(task_id);
        }
        if state == TaskState::Succeeded {
            out.mutation_toast =
                Some(summary_txt.map_or_else(|| "Operation completed.".to_owned(), str::to_owned));
        }
    }

    pub(super) fn classify_finished_event(
        &self,
        task_id: TaskId,
        state: TaskState,
        summary_txt: Option<&str>,
        tab: ViewTab,
        out: &mut SchedulerBatchSummary,
    ) {
        if self.is_active_list_tab_task(task_id, tab) {
            out.finished_list_tab = true;
        }
        if self.model.is_updates_task(task_id) && state == TaskState::Succeeded {
            record_updates_cache_now_at(&self.effective_cache_root());
        }
        if self.model.is_query_task(task_id) {
            if tab == ViewTab::Dashboard || self.task_matches_tab(task_id, tab) {
                out.saw_structural_change = true;
            }
            return;
        }
        out.saw_structural_change = true;
        Self::maybe_mark_mutation_completed(summary_txt, task_id, state, out);
    }

    pub(super) fn classify_scheduler_event(
        &self,
        ev: &SchedulerEvent,
        out: &mut SchedulerBatchSummary,
    ) {
        let tab = self.model.tab();
        match ev {
            SchedulerEvent::TaskSubmitted { .. }
            | SchedulerEvent::StateChanged { .. }
            | SchedulerEvent::PlanReady { .. }
            | SchedulerEvent::Progress { .. }
            | SchedulerEvent::Warning { .. } => {}
            SchedulerEvent::Error { task_id, .. } => {
                if tab == ViewTab::Dashboard || self.task_matches_tab(*task_id, tab) {
                    out.saw_structural_change = true;
                }
            }
            SchedulerEvent::Item { task_id, kind, .. } => {
                if kind == "distro" {
                    out.saw_distro = true;
                }
                if self.item_matches_tab(*task_id, kind, tab) {
                    out.saw_structural_change = true;
                }
            }
            SchedulerEvent::Finished {
                task_id,
                state,
                summary,
                ..
            } => self.classify_finished_event(*task_id, *state, summary.as_deref(), tab, out),
        }
    }

    pub(super) const fn task_matches_tab(&self, task_id: TaskId, tab: ViewTab) -> bool {
        match tab {
            ViewTab::Dashboard => true,
            ViewTab::Browse => self.model.is_browse_task(task_id),
            ViewTab::Installed => self.model.is_installed_task(task_id),
            ViewTab::Updates => self.model.is_updates_task(task_id),
            ViewTab::Sources => self.model.is_sources_task(task_id),
            ViewTab::Activity => self.model.is_history_task(task_id),
        }
    }

    pub(super) fn package_item_matches_tab(&self, task_id: TaskId, tab: ViewTab) -> bool {
        (self.model.is_browse_task(task_id) && tab == ViewTab::Browse)
            || (self.model.is_installed_task(task_id)
                && matches!(tab, ViewTab::Installed | ViewTab::Dashboard))
            || (self.model.is_updates_task(task_id)
                && matches!(tab, ViewTab::Updates | ViewTab::Dashboard))
    }

    pub(super) fn item_matches_tab(&self, task_id: TaskId, kind: &str, tab: ViewTab) -> bool {
        match kind {
            "distro" => tab == ViewTab::Dashboard,
            "package" => self.package_item_matches_tab(task_id, tab),
            "source" => matches!(tab, ViewTab::Sources | ViewTab::Dashboard),
            "history-entry" => matches!(tab, ViewTab::Activity | ViewTab::Dashboard),
            "installed-meta" => {
                self.model.is_installed_task(task_id)
                    && matches!(tab, ViewTab::Installed | ViewTab::Dashboard)
            }
            _ => false,
        }
    }

    pub(super) fn clear_completed_batch_selection(&mut self, tid: TaskId) {
        if self.pending_batch_remove_task == Some(tid) {
            self.pending_batch_remove_task = None;
            self.model.set_installed_select_mode(false);
            self.content_dirty = true;
        }
    }
}
