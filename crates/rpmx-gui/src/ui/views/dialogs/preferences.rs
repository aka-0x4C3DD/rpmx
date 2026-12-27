//! Searchable 4-page Preferences dialog, shared row builders, state committers, and config sync.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use relm4::gtk::gdk;
use rpmx_core::config::{
    DownloadAccelerator, RpmxConfig, ScopeSetting, StartupTab, UiColorScheme, UiDensity,
    UiSurfaceStyle, UiTheme,
};
use rpmx_core::distro::DistroInfo;

use super::super::themes::preview_accent_rgb;
use super::is_narrow_parent;
use super::preferences_actions::rebuild_ignored_rows;
use super::preferences_advanced::{AdvPageParts, AdvWidgets, build_advanced_page, sync_cache_row};
use super::preferences_sources_appearance::{
    AppearanceGroupParts, AppearancePageParts, SourcesPageParts, build_appearance_page,
    build_sources_page, rebuild_priority_rows,
};
use super::preferences_updates::{
    UpdatesPageParts, build_updates_page, sync_appimage_dir_subtitle,
};
use super::preferences_wiring::{
    PrefWiringExtras, connect_preferences_dark_notify, wire_all_preferences,
};
use crate::model::PreferencesPageId;

const SCOPES: [ScopeSetting; 3] = [ScopeSetting::User, ScopeSetting::System, ScopeSetting::Ask];
const STARTUP_TABS: [StartupTab; 4] = [
    StartupTab::Dashboard,
    StartupTab::Browse,
    StartupTab::Installed,
    StartupTab::Updates,
];
const COLOR_SCHEMES: [UiColorScheme; 3] = [
    UiColorScheme::System,
    UiColorScheme::Light,
    UiColorScheme::Dark,
];
const DENSITIES: [UiDensity; 2] = [UiDensity::Comfortable, UiDensity::Compact];
const SURFACES: [UiSurfaceStyle; 2] = [UiSurfaceStyle::Subtle, UiSurfaceStyle::Vivid];

fn idx_of<T: PartialEq>(items: &[T], target: &T) -> u32 {
    items
        .iter()
        .position(|x| x == target)
        .and_then(|i| u32::try_from(i).ok())
        .unwrap_or(0)
}

fn at_idx<T: Copy>(items: &[T], idx: u32, fallback: T) -> T {
    usize::try_from(idx)
        .ok()
        .and_then(|i| items.get(i).copied())
        .unwrap_or(fallback)
}

pub(super) fn scope_to_index(s: ScopeSetting) -> u32 {
    idx_of(&SCOPES, &s)
}

pub(super) fn index_to_scope(idx: u32) -> ScopeSetting {
    at_idx(&SCOPES, idx, ScopeSetting::User)
}

pub(super) fn startup_to_index(t: StartupTab) -> u32 {
    idx_of(&STARTUP_TABS, &t)
}

pub(super) fn index_to_startup(idx: u32) -> StartupTab {
    at_idx(&STARTUP_TABS, idx, StartupTab::Dashboard)
}

pub(super) fn scheme_to_index(s: UiColorScheme) -> u32 {
    idx_of(&COLOR_SCHEMES, &s)
}

pub(super) fn index_to_scheme(idx: u32) -> UiColorScheme {
    at_idx(&COLOR_SCHEMES, idx, UiColorScheme::System)
}

pub(super) fn density_to_index(d: UiDensity) -> u32 {
    idx_of(&DENSITIES, &d)
}

pub(super) fn index_to_density(idx: u32) -> UiDensity {
    at_idx(&DENSITIES, idx, UiDensity::Comfortable)
}

pub(super) fn theme_to_index(t: UiTheme) -> u32 {
    idx_of(&UiTheme::ALL, &t)
}

pub(super) fn index_to_theme(idx: u32) -> UiTheme {
    at_idx(&UiTheme::ALL, idx, UiTheme::System)
}

pub(super) fn surface_to_index(s: UiSurfaceStyle) -> u32 {
    idx_of(&SURFACES, &s)
}

pub(super) fn index_to_surface(idx: u32) -> UiSurfaceStyle {
    at_idx(&SURFACES, idx, UiSurfaceStyle::Subtle)
}

pub(super) fn show_pref_toast(dialog: &adw::PreferencesDialog, msg: &str) {
    let toast = adw::Toast::new(msg);
    toast.set_use_markup(false);
    dialog.add_toast(toast);
}

pub(super) struct PrefState {
    pub(super) cfg: RpmxConfig,
    pub(super) distro: Option<DistroInfo>,
    config_path: Option<PathBuf>,
    pub(super) syncing: bool,
    on_saved: Rc<dyn Fn(RpmxConfig)>,
    pub(super) dialog: adw::PreferencesDialog,
}

impl PrefState {
    pub(super) fn commit(&mut self, mutate: impl FnOnce(&mut RpmxConfig) -> bool) -> bool {
        if self.syncing {
            return false;
        }
        let mut next = self.cfg.clone();
        if !mutate(&mut next) {
            return false;
        }
        let save_res = match self.config_path {
            Some(ref path) => next.save_to(path),
            None => next.save().map(|_| ()),
        };
        match save_res {
            Ok(()) => {
                self.cfg = next.clone();
                (self.on_saved)(next);
                true
            }
            Err(err) => {
                let msg = format!("Could not save configuration: {err}");
                show_pref_toast(&self.dialog, &msg);
                false
            }
        }
    }
}

pub(super) type PriorityRowList = Rc<RefCell<Vec<(adw::ActionRow, gtk::Button, gtk::Button)>>>;

#[derive(Clone)]
pub(super) struct PrefControls {
    pub(super) provider_switches: Vec<(String, adw::SwitchRow)>,
    pub(super) priority_group: adw::PreferencesGroup,
    pub(super) priority_rows: PriorityRowList,
    pub(super) fp_scope: adw::ComboRow,
    pub(super) tb_scope: adw::ComboRow,
    pub(super) app: AppearanceGroupParts,
    pub(super) ai_dir_row: adw::ActionRow,
    pub(super) ai_reset_btn: gtk::Button,
    pub(super) ai_desktop: adw::SwitchRow,
    pub(super) ai_auto: adw::SwitchRow,
    pub(super) check_on_startup: adw::SwitchRow,
    pub(super) interval: adw::SpinRow,
    pub(super) notif: adw::SwitchRow,
    pub(super) reboot: adw::SwitchRow,
    pub(super) ignored_group: adw::PreferencesGroup,
    pub(super) ignored_rows: Rc<RefCell<Vec<adw::ActionRow>>>,
    pub(super) adv: AdvWidgets,
}

impl PrefControls {
    fn sync_appearance_section(&self, cfg: &RpmxConfig, distro: Option<&DistroInfo>) {
        self.app
            .startup_tab
            .set_selected(startup_to_index(cfg.ui.startup_tab));
        self.app
            .color_scheme
            .set_selected(scheme_to_index(cfg.ui.color_scheme));
        self.app.theme.set_selected(theme_to_index(cfg.ui.theme));
        self.app
            .surface
            .set_selected(surface_to_index(cfg.ui.surface));
        sync_accent_controls(
            &self.app.accent_row,
            &self.app.accent_btn,
            &self.app.accent_reset_btn,
            cfg,
            distro,
        );
        self.app
            .density
            .set_selected(density_to_index(cfg.ui.density));
        self.app
            .browse_suggestions
            .set_active(cfg.ui.browse_suggestions);
    }

    fn sync_updates_section(&self, cfg: &RpmxConfig, state: &Rc<RefCell<PrefState>>) {
        self.fp_scope
            .set_selected(scope_to_index(cfg.flatpak_scope_setting));
        self.tb_scope
            .set_selected(scope_to_index(cfg.tarball_scope_setting));
        sync_appimage_dir_subtitle(&self.ai_dir_row, &self.ai_reset_btn, cfg);
        self.ai_desktop.set_active(cfg.appimage.desktop_entry);
        self.ai_auto.set_active(cfg.appimage.auto_update);
        self.check_on_startup
            .set_active(cfg.updates.check_on_startup);
        self.interval
            .set_value(f64::from(cfg.updates.check_interval));
        self.notif.set_active(cfg.updates.notifications);
        self.reboot.set_active(cfg.updates.ask_for_reboot);
        rebuild_ignored_rows(&self.ignored_group, &self.ignored_rows, cfg, state, self);
    }

    fn sync_advanced_section(&self, cfg: &RpmxConfig) {
        self.adv.offline.set_active(cfg.offline);
        self.adv
            .parallel
            .set_value(f64::from(cfg.downloads.parallel));
        self.adv
            .accel
            .set_selected(match cfg.downloads.accelerator {
                DownloadAccelerator::Auto => 0,
                DownloadAccelerator::Curl => 1,
                DownloadAccelerator::Aria2c => 2,
            });
        self.adv.icons.set_active(cfg.downloads.icons);
        self.adv.ttl.set_value(f64::from(cfg.cache_ttl_minutes));
        self.adv
            .timeout_secs
            .set_value(f64::from(cfg.network.timeout_secs));
        sync_cache_row(&self.adv.cache_row, &self.adv.clear_cache_btn);
        self.adv.req_sha.set_active(cfg.security.require_sha256);
        self.adv
            .trust_repos
            .set_active(cfg.security.confirm_third_party_repos);
        self.adv.backup.set_active(cfg.rollback.backup_on_overwrite);
        self.adv
            .max_bk
            .set_value(f64::from(cfg.rollback.max_backups));
        self.adv.log_ret.set_value(f64::from(cfg.logs.retention));
        self.adv.log_verb.set_active(cfg.logs.verbose);
    }

    pub(super) fn sync_from_config(&self, cfg: &RpmxConfig, state: &Rc<RefCell<PrefState>>) {
        let distro = state.borrow().distro.clone();
        state.borrow_mut().syncing = true;
        for (id, sw) in &self.provider_switches {
            sw.set_active(cfg.is_enabled(id));
        }
        rebuild_priority_rows(&self.priority_group, &self.priority_rows, cfg, state, self);
        self.sync_appearance_section(cfg, distro.as_ref());
        self.sync_updates_section(cfg, state);
        self.sync_advanced_section(cfg);
        state.borrow_mut().syncing = false;
    }
}

/// Presents the searchable instant-apply 4-page `adw::PreferencesDialog`.
pub fn present_preferences_dialog<F>(
    parent: &adw::ApplicationWindow,
    initial_config: &RpmxConfig,
    distro: Option<&DistroInfo>,
    on_saved: F,
) -> adw::PreferencesDialog
where
    F: Fn(RpmxConfig) + 'static,
{
    present_preferences_dialog_with_path(parent, initial_config, distro, None, on_saved)
}

fn assemble_pref_controls(
    src_parts: &SourcesPageParts,
    app_parts: &AppearancePageParts,
    upd_parts: &UpdatesPageParts,
    adv_parts: &AdvPageParts,
) -> PrefControls {
    PrefControls {
        provider_switches: src_parts.provider_switches.clone(),
        priority_group: src_parts.priority_group.clone(),
        priority_rows: Rc::clone(&src_parts.priority_rows),
        fp_scope: upd_parts.widgets.fp_scope.clone(),
        tb_scope: upd_parts.widgets.tb_scope.clone(),
        app: app_parts.widgets.clone(),
        ai_dir_row: upd_parts.widgets.ai_dir_row.clone(),
        ai_reset_btn: upd_parts.widgets.ai_reset_btn.clone(),
        ai_desktop: upd_parts.widgets.ai_desktop.clone(),
        ai_auto: upd_parts.widgets.ai_auto.clone(),
        check_on_startup: upd_parts.widgets.check_on_startup.clone(),
        interval: upd_parts.widgets.interval.clone(),
        notif: upd_parts.widgets.notif.clone(),
        reboot: upd_parts.widgets.reboot.clone(),
        ignored_group: upd_parts.widgets.ignored_group.clone(),
        ignored_rows: Rc::clone(&upd_parts.widgets.ignored_rows),
        adv: adv_parts.widgets.clone(),
    }
}

fn wire_preferences_dialog(
    dialog: &adw::PreferencesDialog,
    controls: &PrefControls,
    state: &Rc<RefCell<PrefState>>,
    pages: (
        &SourcesPageParts,
        &AppearancePageParts,
        &UpdatesPageParts,
        &AdvPageParts,
    ),
) {
    let (src_parts, app_parts, upd_parts, adv_parts) = pages;
    wire_all_preferences(
        dialog,
        controls,
        state,
        &PrefWiringExtras {
            ai_choose_btn: &upd_parts.widgets.ai_choose_btn,
            ignored_add_entry: &upd_parts.widgets.ignored_add_entry,
            ignored_add_btn: &upd_parts.widgets.ignored_add_btn,
            ignored_err_lbl: &upd_parts.widgets.ignored_err_lbl,
            ignored_err_row: &upd_parts.widgets.ignored_err_row,
            export_btn: &adv_parts.export_btn,
            import_btn: &adv_parts.import_btn,
            resets: [
                (&src_parts.reset_btn, PreferencesPageId::Sources),
                (&app_parts.reset_btn, PreferencesPageId::Appearance),
                (&upd_parts.reset_btn, PreferencesPageId::UpdatesAndBehavior),
                (&adv_parts.reset_btn, PreferencesPageId::Advanced),
            ],
        },
    );
    for page in [
        &src_parts.page,
        &app_parts.page,
        &upd_parts.page,
        &adv_parts.page,
    ] {
        dialog.add(page);
    }
}

/// Presents the searchable instant-apply 4-page `adw::PreferencesDialog` saving to `config_path` when set.
pub fn present_preferences_dialog_with_path<F>(
    parent: &adw::ApplicationWindow,
    initial_config: &RpmxConfig,
    distro: Option<&DistroInfo>,
    config_path: Option<PathBuf>,
    on_saved: F,
) -> adw::PreferencesDialog
where
    F: Fn(RpmxConfig) + 'static,
{
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .search_enabled(true)
        .build();
    let state = Rc::new(RefCell::new(PrefState {
        cfg: initial_config.clone(),
        distro: distro.cloned(),
        config_path,
        syncing: false,
        on_saved: Rc::new(on_saved),
        dialog: dialog.clone(),
    }));
    let narrow = is_narrow_parent(parent);
    let src_parts = build_sources_page(initial_config, distro, narrow);
    let app_parts = build_appearance_page(initial_config, distro, narrow);
    let upd_parts = build_updates_page(initial_config, narrow);
    let adv_parts = build_advanced_page(initial_config, narrow);
    let controls = assemble_pref_controls(&src_parts, &app_parts, &upd_parts, &adv_parts);

    wire_preferences_dialog(
        &dialog,
        &controls,
        &state,
        (&src_parts, &app_parts, &upd_parts, &adv_parts),
    );
    controls.sync_from_config(initial_config, &state);
    connect_preferences_dark_notify(&dialog, &controls, &state);
    dialog.present(Some(parent));
    dialog
}

/// Resolves the Preferences accent swatch RGBA, reading live host accent in `UiTheme::System`
/// when no explicit override is configured and falling back to `preview_accent_rgb`.
pub(super) fn resolve_accent_swatch_rgba_with(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    dark: bool,
    read_system_accent: impl FnOnce() -> Option<gdk::RGBA>,
) -> gdk::RGBA {
    if matches!(cfg.ui.theme, UiTheme::System)
        && cfg.ui.accent_color.is_none()
        && let Some(live) = read_system_accent()
    {
        return live;
    }
    let (r, g, b) = preview_accent_rgb(cfg.ui.theme, distro, cfg.ui.accent_color.as_deref(), dark);
    gdk::RGBA::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        1.0,
    )
}

pub(super) fn sync_accent_controls(
    row: &adw::ActionRow,
    btn: &gtk::ColorDialogButton,
    reset_btn: &gtk::Button,
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
) {
    let dark = match cfg.ui.color_scheme {
        UiColorScheme::Light => false,
        UiColorScheme::Dark => true,
        UiColorScheme::System => adw::StyleManager::default().is_dark(),
    };
    let rgba = resolve_accent_swatch_rgba_with(cfg, distro, dark, || {
        let mgr = adw::StyleManager::default();
        let live = mgr.accent_color_rgba();
        let supported_or_non_blue = mgr.is_system_supports_accent_colors()
            || !matches!(mgr.accent_color(), adw::AccentColor::Blue);
        (supported_or_non_blue && live.alpha() > 0.0)
            .then(|| gdk::RGBA::new(live.red(), live.green(), live.blue(), 1.0))
    });
    btn.set_rgba(&rgba);
    reset_btn.set_sensitive(cfg.ui.accent_color.is_some());
    if let Some(ref hex) = cfg.ui.accent_color {
        row.set_subtitle(&format!("Custom override: {hex}"));
    } else {
        row.set_subtitle("Theme default (click swatch to override)");
    }
}

pub(super) fn rgba_to_hex(rgba: &gdk::RGBA) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        chan(rgba.red()),
        chan(rgba.green()),
        chan(rgba.blue())
    )
}
