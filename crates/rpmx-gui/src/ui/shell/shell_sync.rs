//! Top-bar, content-stack, badge, progress pill, banner sync, and post-rebuild focus restoration.

use super::{AppMsg, GuiModel, TaskState, UiBanner, ViewTab, format_task_state_label};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;

fn has_items_or_ready_filter(
    has_items: bool,
    filter: &str,
    loading: bool,
    has_error: bool,
) -> bool {
    has_items || (!filter.trim().is_empty() && !loading && !has_error)
}

pub(super) fn should_show_list_filter(model: &GuiModel) -> bool {
    match model.tab() {
        ViewTab::Installed => has_items_or_ready_filter(
            model.installed_total_raw_items() > 0,
            model.installed_filter(),
            model.is_installed_loading(),
            model.installed_error().is_some(),
        ),
        ViewTab::Updates => has_items_or_ready_filter(
            !model.updates_items().is_empty(),
            model.updates_filter(),
            model.is_updates_loading(),
            model.updates_error().is_some(),
        ),
        _ => false,
    }
}

pub(super) fn sync_top_bar_slot(
    slot: &adw::Bin,
    search_bar: &gtk::SearchBar,
    list_filter_bar: &gtk::SearchBar,
    is_browse: bool,
    show_list_filter: bool,
) {
    if is_browse {
        list_filter_bar.set_visible(false);
        list_filter_bar.set_search_mode(false);
        if slot.child().as_ref() != Some(search_bar.upcast_ref()) {
            slot.set_child(Some(search_bar));
        }
        search_bar.set_visible(true);
        search_bar.set_search_mode(true);
        slot.set_visible(true);
    } else if show_list_filter {
        search_bar.set_visible(false);
        search_bar.set_search_mode(false);
        if slot.child().as_ref() != Some(list_filter_bar.upcast_ref()) {
            slot.set_child(Some(list_filter_bar));
        }
        list_filter_bar.set_visible(true);
        list_filter_bar.set_search_mode(true);
        slot.set_visible(true);
    } else {
        search_bar.set_visible(false);
        search_bar.set_search_mode(false);
        list_filter_bar.set_visible(false);
        list_filter_bar.set_search_mode(false);
        if slot.child().is_some() {
            slot.set_child(None::<&gtk::Widget>);
        }
        slot.set_visible(false);
    }
}

fn take_sole_status_page(content_box: &gtk::Box) -> Option<gtk::Widget> {
    let first = content_box.first_child()?;
    if first.next_sibling().is_none() && first.is::<adw::StatusPage>() {
        content_box.remove(&first);
        first.set_vexpand(true);
        Some(first)
    } else {
        None
    }
}

fn activate_stack_child(
    stack: &gtk::Stack,
    hide: &impl IsA<gtk::Widget>,
    show: &impl IsA<gtk::Widget>,
    name: &str,
) {
    if hide.parent().is_some() {
        stack.remove(hide);
    }
    if show.parent().is_none() {
        stack.add_named(show, Some(name));
    }
    stack.set_visible_child_name(name);
}

pub(super) fn sync_content_stack(
    stack: &gtk::Stack,
    content_scroll: &gtk::ScrolledWindow,
    content_box: &gtk::Box,
    status_box: &gtk::Box,
) {
    while let Some(child) = status_box.first_child() {
        status_box.remove(&child);
    }
    if let Some(status_page) = take_sole_status_page(content_box) {
        status_box.append(&status_page);
        activate_stack_child(stack, content_scroll, status_box, "status");
    } else {
        activate_stack_child(stack, status_box, content_scroll, "content");
    }
}

pub(super) const fn tab_title(tab: ViewTab) -> &'static str {
    match tab {
        ViewTab::Dashboard => "Dashboard",
        ViewTab::Browse => "Browse",
        ViewTab::Installed => "Installed",
        ViewTab::Updates => "Updates",
        ViewTab::Sources => "Sources",
        ViewTab::Activity => "Activity",
    }
}

pub(super) fn sync_single_nav_badge(
    nav_list: &gtk::ListBox,
    badge: &gtk::Label,
    row_index: i32,
    count: usize,
    labels: (&str, &str, &str, &str),
) {
    let (tab_title, state_adj, singular, plural) = labels;
    badge.set_visible(count > 0);
    if count > 0 {
        let noun = if count == 1 { singular } else { plural };
        let detail = format!("{count} {state_adj} {noun}");
        badge.set_text(&count.to_string());
        badge.update_property(&[gtk::accessible::Property::Label(&detail)]);
        if let Some(row) = nav_list.row_at_index(row_index) {
            row.update_property(&[gtk::accessible::Property::Label(&format!(
                "{tab_title}, {detail}"
            ))]);
        }
    } else if let Some(row) = nav_list.row_at_index(row_index) {
        row.update_property(&[gtk::accessible::Property::Label(tab_title)]);
    }
}

pub(super) fn sync_nav_badges(
    nav_list: &gtk::ListBox,
    updates_badge: &gtk::Label,
    activity_badge: &gtk::Label,
    model: &GuiModel,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    let upd_count = model.updates_items().len();
    sync_single_nav_badge(
        nav_list,
        updates_badge,
        3,
        upd_count,
        ("Updates", "pending", "update", "updates"),
    );

    let active_tasks = snap.tasks.iter().filter(|t| !t.state.is_terminal()).count();
    sync_single_nav_badge(
        nav_list,
        activity_badge,
        5,
        active_tasks,
        ("Activity", "active", "task", "tasks"),
    );
}

const SOURCE_FILTER_IDS: [&str; 9] = [
    "native",
    "flatpak",
    "copr",
    "obs",
    "appimage",
    "tarball",
    "cargo-binstall",
    "github-releases",
    "homebrew",
];

/// Resolves the selected source filter identifier from the browse source dropdown index.
pub(super) fn selected_source_filter(dd: &gtk::DropDown) -> Option<String> {
    dd.selected()
        .checked_sub(1)
        .and_then(|idx| usize::try_from(idx).ok())
        .and_then(|idx| SOURCE_FILTER_IDS.get(idx))
        .map(|id| (*id).to_owned())
}

pub(super) fn sync_progress_pill(
    revealer: &gtk::Revealer,
    btn: &gtk::Button,
    label: &gtk::Label,
    progress: &gtk::ProgressBar,
    snap: &rpmx_core::scheduler::SchedulerSnapshot,
) {
    let active_task = snap
        .tasks
        .iter()
        .find(|t| {
            matches!(
                t.state,
                TaskState::Running
                    | TaskState::RunningNonInterruptible
                    | TaskState::AwaitingAuthorization
            )
        })
        .or_else(|| snap.tasks.iter().find(|t| !t.state.is_terminal()));
    if let Some(task) = active_task {
        let text = task.progress_message.as_deref().map_or_else(
            || format!("{} — {}", task.label, format_task_state_label(task.state)),
            |msg| format!("{}: {msg}", task.label),
        );
        label.set_text(&text);
        btn.update_property(&[gtk::accessible::Property::Description(&text)]);
        if let Some(pct) = task.progress_percent {
            progress.set_fraction(f64::from((pct / 100.0).clamp(0.0, 1.0)));
        } else {
            progress.pulse();
        }
        revealer.set_visible(true);
        revealer.set_reveal_child(true);
    } else {
        btn.reset_property(gtk::AccessibleProperty::Description);
        revealer.set_reveal_child(false);
        revealer.set_visible(false);
    }
}

fn offline_banner_spec(transient: bool) -> (String, &'static str) {
    if transient {
        (
            "Offline Mode active for this session (--offline) — querying local caches only."
                .to_owned(),
            "Go Online",
        )
    } else {
        (
            "Offline Mode enabled — querying local caches only.".to_owned(),
            "Preferences",
        )
    }
}

fn format_permission_banner_title(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("cancelled") || lower.contains("denied") {
        message.to_owned()
    } else {
        format!("Authorization Cancelled: {message}")
    }
}

fn format_error_banner_title(message: &str, hint: Option<&str>) -> String {
    let Some(h) = hint.map(str::trim).filter(|h| !h.is_empty()) else {
        return message.to_owned();
    };
    if message.contains(h) {
        return message.to_owned();
    }
    if message.ends_with(['.', '!', '?']) {
        format!("{message} {h}")
    } else {
        format!("{message}. {h}")
    }
}

fn resolve_banner_spec(model: &GuiModel) -> Option<(String, &'static str)> {
    match model.banner() {
        UiBanner::None => None,
        UiBanner::MissingHostCli => Some((
            "Host rpmx CLI not found. Install yapa-cli or place rpmx on host PATH (/usr/bin/rpmx or /usr/local/bin/rpmx)."
                .to_owned(),
            "Report Issue",
        )),
        UiBanner::Offline => Some(offline_banner_spec(model.is_transient_offline())),
        UiBanner::RebootRequired { summary } => {
            Some((format!("Restart Required: {summary}"), "Dismiss"))
        }
        UiBanner::PermissionDenied { message } => {
            Some((format_permission_banner_title(message), "Dismiss"))
        }
        UiBanner::Error { message, hint, .. } => {
            Some((format_error_banner_title(message, hint.as_deref()), "Dismiss"))
        }
        UiBanner::Success { message } => Some((message.clone(), "Dismiss")),
    }
}

pub(super) fn sync_banner(widget: &adw::Banner, model: &GuiModel) {
    if let Some((title, button_label)) = resolve_banner_spec(model) {
        widget.set_title(&title);
        widget.set_button_label(Some(button_label));
        widget.set_revealed(true);
    } else {
        widget.set_button_label(None);
        widget.set_revealed(false);
    }
}

#[derive(Clone, Copy)]
pub(super) enum FocusContext {
    Preserved,
    MovePriority { index: usize, delta: isize },
    Pagination,
    IgnoreUpdate,
}

pub(super) const fn focus_context_for_msg(msg: &AppMsg) -> FocusContext {
    match msg {
        AppMsg::MoveSourcePriority { index, delta } => FocusContext::MovePriority {
            index: *index,
            delta: *delta,
        },
        AppMsg::BrowsePage(_) | AppMsg::InstalledPage(_) | AppMsg::UpdatesPage(_) => {
            FocusContext::Pagination
        }
        AppMsg::IgnoreUpdate(_) => FocusContext::IgnoreUpdate,
        _ => FocusContext::Preserved,
    }
}

pub(super) fn capture_focus_state(
    root: &adw::ApplicationWindow,
) -> (Option<gtk::Widget>, Option<String>) {
    let widget = gtk::prelude::RootExt::focus(root);
    let custom_name = widget.as_ref().and_then(|w| {
        let name = w.widget_name();
        (name.as_str() != w.type_().name() && !name.is_empty()).then(|| name.to_string())
    });
    (widget, custom_name)
}

pub(super) fn find_descendant_by_name_any(root: &gtk::Widget, target: &str) -> Option<gtk::Widget> {
    if root.widget_name() == target {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if let Some(found) = find_descendant_by_name_any(&c, target) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

pub(super) fn find_descendant_by_name(root: &gtk::Widget, target: &str) -> Option<gtk::Widget> {
    if root.widget_name() == target && root.is_mapped() && root.is_visible() {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(c) = child {
        if c.is_mapped()
            && c.is_visible()
            && let Some(found) = find_descendant_by_name(&c, target)
        {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

pub(super) fn compute_priority_focus_name(
    index: usize,
    delta: isize,
    len: usize,
) -> Option<String> {
    index
        .checked_add_signed(delta)
        .filter(|&i| i < len)
        .map(|new_idx| {
            let prefer_up = if delta < 0 {
                new_idx > 0
            } else {
                new_idx + 1 >= len
            };
            let prefix = if prefer_up { "prio-up" } else { "prio-dn" };
            format!("{prefix}:{new_idx}")
        })
}

pub(super) fn resolve_pagination_focus(root_widget: &gtk::Widget, prev: &str) -> String {
    if find_descendant_by_name(root_widget, prev).is_some_and(|w| w.is_sensitive()) {
        return prev.to_owned();
    }
    if prev == "page-prev" {
        "page-next".to_owned()
    } else {
        "page-prev".to_owned()
    }
}

pub(super) fn resolve_ignore_focus(prev: &str, rem: usize) -> Option<String> {
    if rem == 0 {
        return None;
    }
    let idx = prev
        .strip_prefix("ignore-btn:")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(rem - 1);
    Some(format!("ignore-btn:{idx}"))
}

pub(super) fn resolve_fallback_focus_name(
    root_widget: &gtk::Widget,
    prev: &str,
    ctx: FocusContext,
    model: &GuiModel,
) -> Option<String> {
    match ctx {
        FocusContext::MovePriority { index, delta }
            if ["prio-up:", "prio-dn:"].iter().any(|p| prev.starts_with(p)) =>
        {
            compute_priority_focus_name(index, delta, model.config().priority.len())
        }
        FocusContext::Pagination if ["page-prev", "page-next"].contains(&prev) => {
            Some(resolve_pagination_focus(root_widget, prev))
        }
        FocusContext::IgnoreUpdate if prev.starts_with("ignore-btn:") => {
            resolve_ignore_focus(prev, model.updates_visible_page().len())
        }
        _ => Some(prev.to_owned()),
    }
}

pub(super) fn can_keep_existing_focus(w: &gtk::Widget, container: &gtk::Widget) -> bool {
    w.is_ancestor(container) && w.is_mapped() && w.is_visible() && w.is_sensitive()
}

pub(super) fn restore_focus_after_rebuild(
    container: &gtk::Widget,
    prev_focus: Option<&gtk::Widget>,
    prev_focus_name: Option<&str>,
    ctx: FocusContext,
    model: &GuiModel,
) {
    if let Some(w) = prev_focus.filter(|w| can_keep_existing_focus(w, container)) {
        if !w.is_focus() {
            let _ = w.grab_focus();
        }
        return;
    }
    let Some(name) =
        prev_focus_name.and_then(|prev| resolve_fallback_focus_name(container, prev, ctx, model))
    else {
        return;
    };
    if let Some(w) = find_descendant_by_name(container, &name)
        && w.is_sensitive()
    {
        let _ = w.grab_focus();
    }
}
