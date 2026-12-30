//! Relm4 `Component` lifecycle implementation for [`AppModel`].

use std::path::Path;
use std::rc::Rc;

use super::{
    APP_ID, AppCmd, AppInit, AppModel, AppMsg, AppWidgets, FocusContext, PackageSortOrder, TABS,
    UiCallbacks, ViewTab, build_app_model, build_shell_widgets, capture_focus_state, desktop_icon,
    dispatch_startup_queries, ensure_back_button_a11y, find_descendant_by_name_any,
    focus_context_for_msg, init_runtime_deps, local_cache_root, pages, restore_focus_after_rebuild,
    schedule_headless_smoke_close, should_show_list_filter, subscribe_scheduler_batches,
    sync_banner, sync_content_stack, sync_nav_badges, sync_progress_pill, sync_top_bar_slot,
    tab_title, themes,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::{Component, ComponentParts, ComponentSender, gtk};

fn register_startup_app_icon(
    root: &adw::ApplicationWindow,
    cache_dir: Option<&Path>,
) -> gtk::gdk::Display {
    let display = gtk::prelude::WidgetExt::display(root);
    let cache_root = cache_dir.map_or_else(local_cache_root, Path::to_path_buf);
    desktop_icon::ensure_bundled_app_icon_at(&gtk::IconTheme::for_display(&display), &cache_root);
    gtk::Window::set_default_icon_name(APP_ID);
    root.set_icon_name(Some(APP_ID));
    display
}

impl Component for AppModel {
    type CommandOutput = AppCmd;
    type Input = AppMsg;
    type Output = ();
    type Init = AppInit;
    type Root = adw::ApplicationWindow;
    type Widgets = AppWidgets;

    fn init_root() -> Self::Root {
        adw::ApplicationWindow::builder()
            .title("YAPA")
            .default_width(1024)
            .default_height(680)
            .build()
    }

    fn init(
        mut init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let display = register_startup_app_icon(&root, init.cache_dir.as_deref());
        let theme_css = themes::ThemeCssController::install(&display);
        let dark_tx = sender.input_sender().clone();
        adw::StyleManager::default().connect_dark_notify(move |_| {
            let _ = dark_tx.send(AppMsg::ThemeAppearanceChanged);
        });

        let (model, scheduler, icon_cache_dirs) = init_runtime_deps(&mut init);
        let widgets = build_shell_widgets(&root, &sender);
        subscribe_scheduler_batches(&scheduler, &sender);
        let run_startup = !init.headless_smoke && !init.skip_startup_queries;
        let mut app = build_app_model(
            &init,
            (model, scheduler, icon_cache_dirs),
            theme_css,
            &sender,
        );

        if run_startup {
            dispatch_startup_queries(
                &mut app,
                init.open_file.as_deref(),
                init.open_settings,
                &sender,
            );
        }
        app.theme_css
            .apply(&root, app.model.config(), app.model.distro(), true);
        schedule_headless_smoke_close(&root, init.headless_smoke);
        app.update_view(&mut widgets_clone_ref(&widgets), sender);
        ComponentParts {
            model: app,
            widgets,
        }
    }

    fn update(&mut self, message: Self::Input, _sender: ComponentSender<Self>, root: &Self::Root) {
        self.handle_input(message, root);
    }

    fn update_cmd(
        &mut self,
        message: Self::CommandOutput,
        _sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        match message {
            AppCmd::SchedulerBatch(batch) => self.handle_scheduler_batch(&batch, root),
            AppCmd::IconsCached(count) => {
                if count > 0
                    && matches!(
                        self.model.tab(),
                        ViewTab::Browse | ViewTab::Installed | ViewTab::Updates
                    )
                {
                    self.content_dirty = true;
                }
            }
            AppCmd::CatalogLoaded(catalog) => {
                self.model.set_catalog(*catalog);
                if let Some(cat) = self.model.active_browse_category().map(str::to_owned) {
                    self.model.select_browse_category(&cat);
                }
                if matches!(
                    self.model.tab(),
                    ViewTab::Browse | ViewTab::Installed | ViewTab::Updates
                ) {
                    self.content_dirty = true;
                    self.maybe_fetch_remote_icons();
                }
            }
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        let snap = self.scheduler.snapshot();
        sync_progress_pill(
            &widgets.pill_revealer,
            &widgets.pill_btn,
            &widgets.pill_label,
            &widgets.pill_progress,
            &snap,
        );
        sync_nav_badges(
            &widgets.nav_list,
            &widgets.nav_updates_badge,
            &widgets.nav_activity_badge,
            &self.model,
            &snap,
        );
        let is_browse = self.model.tab() == ViewTab::Browse;
        let show_list_filter = should_show_list_filter(&self.model);
        widgets.content_page.set_title(tab_title(self.model.tab()));
        ensure_back_button_a11y(widgets.content_page.upcast_ref());
        sync_top_bar_slot(
            &widgets.top_bar_slot,
            &widgets.search_bar,
            &widgets.list_filter_bar,
            is_browse,
            show_list_filter,
        );
        if show_list_filter {
            let (expected_filter, expected_sort) = match self.model.tab() {
                ViewTab::Installed => (self.model.installed_filter(), self.model.installed_sort()),
                _ => (self.model.updates_filter(), self.model.updates_sort()),
            };
            let sort_idx = match expected_sort {
                PackageSortOrder::NameAsc => 0,
                PackageSortOrder::SourceThenName => 1,
            };
            widgets.syncing_list_bar.set(true);
            if widgets.list_filter_entry.text().as_str() != expected_filter {
                widgets.list_filter_entry.set_text(expected_filter);
            }
            if widgets.list_sort_dropdown.selected() != sort_idx {
                widgets.list_sort_dropdown.set_selected(sort_idx);
            }
            widgets.syncing_list_bar.set(false);
        }
        sync_banner(&widgets.banner, &self.model);

        if let Some(idx) = TABS.iter().position(|(_, _, t)| *t == self.model.tab())
            && let Some(row) = widgets
                .nav_list
                .row_at_index(i32::try_from(idx).unwrap_or(0))
            && widgets.nav_list.selected_row().as_ref() != Some(&row)
        {
            widgets.syncing_nav_list.set(true);
            widgets.nav_list.select_row(Some(&row));
            widgets.syncing_nav_list.set(false);
        }

        let cb = UiCallbacks(self.sender.input_sender().clone());
        match self.model.tab() {
            ViewTab::Dashboard => {
                pages::populate_dashboard(&widgets.content_box, &self.model, &snap, &cb);
            }
            ViewTab::Browse => pages::populate_browse(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Installed => pages::populate_installed(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Updates => pages::populate_updates(
                &widgets.content_box,
                &self.model,
                &snap,
                &self.icon_cache_dirs,
                &cb,
            ),
            ViewTab::Sources => {
                pages::populate_sources(
                    &widgets.content_box,
                    &widgets.sources_widgets,
                    &self.model,
                    &snap,
                    &cb,
                );
            }
            ViewTab::Activity => {
                pages::populate_activity(&widgets.content_box, &self.model, &snap, &cb);
            }
        }
        sync_content_stack(
            &widgets.content_stack,
            &widgets.content_scroll,
            &widgets.content_box,
            &widgets.status_box,
        );
    }

    fn update_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::Input,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.content_dirty = false;
        let (prev_focus, prev_focus_name) = capture_focus_state(root);
        let prev_priority = matches!(message, AppMsg::MoveSourcePriority { .. })
            .then(|| self.model.config().priority.clone());
        let mut focus_ctx = focus_context_for_msg(&message);
        let handle_focus = matches!(message, AppMsg::FocusSearch);
        let clear_entry = matches!(message, AppMsg::ClearSearch);
        self.handle_input(message, root);
        if let Some(ref before) = prev_priority
            && self.model.config().priority == *before
        {
            focus_ctx = FocusContext::Preserved;
        }
        self.flush_toasts(&widgets.toast_overlay);
        if self.pending_show_content {
            widgets.split_view.set_show_content(true);
            self.pending_show_content = false;
        }
        if clear_entry {
            widgets.syncing_search_entry.set(true);
            widgets.search_entry.set_text("");
            widgets.source_dropdown.set_selected(0);
            widgets.syncing_search_entry.set(false);
        }
        if self.content_dirty {
            self.update_view(widgets, sender);
            restore_focus_after_rebuild(
                widgets.content_stack.upcast_ref(),
                prev_focus.as_ref(),
                prev_focus_name.as_deref(),
                focus_ctx,
                &self.model,
            );
        } else {
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_btn,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_list,
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, &self.model);
        }
        if handle_focus {
            if matches!(self.model.tab(), ViewTab::Installed | ViewTab::Updates)
                && should_show_list_filter(&self.model)
            {
                let _ = widgets.list_filter_entry.grab_focus();
            } else {
                let _ = widgets.search_entry.grab_focus();
            }
        }
    }

    fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::CommandOutput,
        sender: ComponentSender<Self>,
        root: &Self::Root,
    ) {
        self.content_dirty = false;
        let (prev_focus, prev_focus_name) = capture_focus_state(root);
        self.update_cmd(message, sender.clone(), root);
        self.flush_toasts(&widgets.toast_overlay);
        if self.content_dirty {
            self.update_view(widgets, sender);
            restore_focus_after_rebuild(
                widgets.content_stack.upcast_ref(),
                prev_focus.as_ref(),
                prev_focus_name.as_deref(),
                FocusContext::Preserved,
                &self.model,
            );
        } else {
            if self.model.tab() == ViewTab::Activity
                && let Some(tv_w) = find_descendant_by_name_any(
                    widgets.content_box.upcast_ref(),
                    "rpmx-activity-log-tv",
                )
                && let Ok(tv) = tv_w.downcast::<gtk::TextView>()
            {
                tv.buffer()
                    .set_text(&pages::format_activity_log_text(&self.model));
            }
            let snap = self.scheduler.snapshot();
            sync_progress_pill(
                &widgets.pill_revealer,
                &widgets.pill_btn,
                &widgets.pill_label,
                &widgets.pill_progress,
                &snap,
            );
            sync_nav_badges(
                &widgets.nav_list,
                &widgets.nav_updates_badge,
                &widgets.nav_activity_badge,
                &self.model,
                &snap,
            );
            sync_banner(&widgets.banner, &self.model);
        }
    }
}

fn widgets_clone_ref(w: &AppWidgets) -> AppWidgets {
    AppWidgets {
        window: w.window.clone(),
        split_view: w.split_view.clone(),
        content_page: w.content_page.clone(),
        nav_list: w.nav_list.clone(),
        nav_updates_badge: w.nav_updates_badge.clone(),
        nav_activity_badge: w.nav_activity_badge.clone(),
        top_bar_slot: w.top_bar_slot.clone(),
        search_bar: w.search_bar.clone(),
        search_entry: w.search_entry.clone(),
        syncing_search_entry: Rc::clone(&w.syncing_search_entry),
        provides_toggle: w.provides_toggle.clone(),
        source_dropdown: w.source_dropdown.clone(),
        list_filter_bar: w.list_filter_bar.clone(),
        list_filter_entry: w.list_filter_entry.clone(),
        list_sort_dropdown: w.list_sort_dropdown.clone(),
        syncing_list_bar: Rc::clone(&w.syncing_list_bar),
        syncing_nav_list: Rc::clone(&w.syncing_nav_list),
        banner: w.banner.clone(),
        content_stack: w.content_stack.clone(),
        content_scroll: w.content_scroll.clone(),
        status_box: w.status_box.clone(),
        content_box: w.content_box.clone(),
        sources_widgets: w.sources_widgets.clone(),
        pill_revealer: w.pill_revealer.clone(),
        pill_btn: w.pill_btn.clone(),
        pill_label: w.pill_label.clone(),
        pill_progress: w.pill_progress.clone(),
        toast_overlay: w.toast_overlay.clone(),
    }
}
