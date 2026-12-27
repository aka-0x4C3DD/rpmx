//! Sources and Appearance pages for the Preferences dialog.

use std::cell::RefCell;
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::config::RpmxConfig;
use rpmx_core::distro::DistroInfo;

use super::super::pages::{build_priority_row_shell, icon_frame, set_button_a11y_label};
use super::super::source_logos::source_logo_image;
use super::preferences::{
    PrefControls, PrefState, PriorityRowList, density_to_index, scheme_to_index, startup_to_index,
    surface_to_index, sync_accent_controls, theme_to_index,
};
use super::{
    build_page_reset_group, configure_row_suffix_button, new_named_combo_row,
    new_named_preferences_group, new_named_preferences_page, set_row_a11y_description,
};
use crate::model::move_source_priority;

const KNOWN_PROVIDERS: [(&str, &str, &str); 9] = [
    (
        "native",
        "System Native Packages",
        "DNF, DNF5, Zypper, or Atomic host backend",
    ),
    (
        "flatpak",
        "Flatpak",
        "Flathub and configured Flatpak remotes",
    ),
    (
        "homebrew",
        "Homebrew (Linuxbrew)",
        "User-scoped Linux CLI formulae on Fedora and openSUSE",
    ),
    (
        "copr",
        "Fedora COPR",
        "Community COPR repositories on Fedora",
    ),
    (
        "obs",
        "openSUSE OBS",
        "Open Build Service repositories on openSUSE",
    ),
    (
        "appimage",
        "AppImage",
        "Standalone desktop AppImage bundles",
    ),
    (
        "tarball",
        "Prebuilt Tarballs",
        "Verified archive binaries installed cleanly",
    ),
    (
        "cargo-binstall",
        "Cargo Binaries (crates.io)",
        "User-scoped Rust CLI tools via cargo-binstall",
    ),
    (
        "github-releases",
        "GitHub Releases",
        "Verified user-scoped Linux release archives and AppImages",
    ),
];

pub(super) struct SourcesPageParts {
    pub(super) page: adw::PreferencesPage,
    pub(super) provider_switches: Vec<(String, adw::SwitchRow)>,
    pub(super) priority_group: adw::PreferencesGroup,
    pub(super) priority_rows: PriorityRowList,
    pub(super) reset_btn: gtk::Button,
}

fn build_enabled_sources_group(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
) -> (adw::PreferencesGroup, Vec<(String, adw::SwitchRow)>) {
    let prov_group = new_named_preferences_group(
        "pref-grp-providers",
        Some("Enabled Sources"),
        Some("Toggle native, Flatpak, COPR, OBS, AppImage, and tarball backends."),
    );
    let mut switches = Vec::new();
    for (id, title, subtitle) in KNOWN_PROVIDERS {
        let sw = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .active(cfg.is_enabled(id))
            .build();
        sw.add_prefix(&icon_frame(&source_logo_image(id, distro, false)));
        prov_group.add(&sw);
        switches.push((id.to_owned(), sw));
    }
    (prov_group, switches)
}

pub(super) fn build_sources_page(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> SourcesPageParts {
    let page = new_named_preferences_page(
        "pref-page-sources",
        "sources",
        "Sources",
        "network-server-symbolic",
    );

    let (prov_group, switches) = build_enabled_sources_group(cfg, distro);
    page.add(&prov_group);

    let priority_group = new_named_preferences_group(
        "pref-grp-priority",
        Some("Source Priority Order"),
        Some("Search and default install precedence when no specific source is chosen."),
    );
    page.add(&priority_group);

    let (reset_group, reset_btn) = build_page_reset_group(
        "pref-grp-sources-reset",
        "Restore Source Defaults",
        "Reset Sources to Defaults",
        narrow,
    );
    page.add(&reset_group);

    SourcesPageParts {
        page,
        provider_switches: switches,
        priority_group,
        priority_rows: Rc::new(RefCell::new(Vec::new())),
        reset_btn,
    }
}

pub(super) fn priority_focus_target(
    idx: usize,
    delta: isize,
    len: usize,
    committed: bool,
) -> (usize, bool) {
    let target_idx = if committed {
        idx.checked_add_signed(delta)
            .filter(|&i| i < len)
            .unwrap_or(idx)
    } else {
        idx
    };
    let prefer_up = if delta < 0 {
        target_idx > 0
    } else {
        target_idx + 1 >= len
    };
    (target_idx, prefer_up)
}

fn move_and_focus_priority(
    idx: usize,
    delta: isize,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
) {
    let committed = state
        .borrow_mut()
        .commit(|c| move_source_priority(c, idx, delta));
    let snap = state.borrow().cfg.clone();
    rebuild_priority_rows(
        &controls.priority_group,
        &controls.priority_rows,
        &snap,
        state,
        controls,
    );
    let (target_idx, prefer_up) = priority_focus_target(idx, delta, snap.priority.len(), committed);
    let focus_btn = controls
        .priority_rows
        .borrow()
        .get(target_idx)
        .map(|(_, u, d)| {
            if prefer_up {
                if u.is_sensitive() {
                    u.clone()
                } else {
                    d.clone()
                }
            } else if d.is_sensitive() {
                d.clone()
            } else {
                u.clone()
            }
        });
    if let Some(btn) = focus_btn
        && btn.is_sensitive()
    {
        let _ = btn.grab_focus();
    }
}

pub(super) fn rebuild_priority_rows(
    group: &adw::PreferencesGroup,
    rows_ref: &PriorityRowList,
    cfg: &RpmxConfig,
    state: &Rc<RefCell<PrefState>>,
    controls: &PrefControls,
) {
    for (old, _, _) in rows_ref.borrow_mut().drain(..) {
        group.remove(&old);
    }
    let distro = state.borrow().distro.clone();
    let len = cfg.priority.len();
    for (idx, src_id) in cfg.priority.iter().enumerate() {
        let (row, up, dn) = build_priority_row_shell(idx, len, src_id, distro.as_ref(), false);
        {
            let st = Rc::clone(state);
            let ctrl = controls.clone();
            up.connect_clicked(move |_| move_and_focus_priority(idx, -1, &st, &ctrl));
        }
        {
            let st = Rc::clone(state);
            let ctrl = controls.clone();
            dn.connect_clicked(move |_| move_and_focus_priority(idx, 1, &st, &ctrl));
        }
        group.add(&row);
        rows_ref.borrow_mut().push((row, up, dn));
    }
}

pub(super) struct AppearancePageParts {
    pub(super) page: adw::PreferencesPage,
    pub(super) widgets: AppearanceGroupParts,
    pub(super) reset_btn: gtk::Button,
}

pub(super) fn build_appearance_page(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> AppearancePageParts {
    let page = new_named_preferences_page(
        "pref-page-appearance",
        "appearance",
        "Appearance",
        "applications-graphics-symbolic",
    );

    let appear = build_appearance_group(cfg, distro, narrow);
    let (reset_group, reset_btn) = build_page_reset_group(
        "pref-grp-appearance-reset",
        "Restore Appearance Defaults",
        "Reset Appearance to Defaults",
        narrow,
    );

    page.add(&appear.group);
    page.add(&reset_group);
    AppearancePageParts {
        page,
        widgets: appear,
        reset_btn,
    }
}

#[derive(Clone)]
pub(super) struct AppearanceGroupParts {
    pub(super) group: adw::PreferencesGroup,
    pub(super) startup_tab: adw::ComboRow,
    pub(super) color_scheme: adw::ComboRow,
    pub(super) theme: adw::ComboRow,
    pub(super) surface: adw::ComboRow,
    pub(super) accent_row: adw::ActionRow,
    pub(super) accent_btn: gtk::ColorDialogButton,
    pub(super) accent_reset_btn: gtk::Button,
    pub(super) density: adw::ComboRow,
    pub(super) browse_suggestions: adw::SwitchRow,
}

fn build_accent_override_row(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> (adw::ActionRow, gtk::ColorDialogButton, gtk::Button) {
    let color_dlg = gtk::ColorDialog::builder()
        .title("Custom Accent Color")
        .with_alpha(false)
        .build();
    let accent_btn = gtk::ColorDialogButton::new(Some(color_dlg));
    accent_btn.set_valign(gtk::Align::Center);
    accent_btn.set_tooltip_text(Some("Pick custom accent color"));
    accent_btn.update_property(&[gtk::accessible::Property::Label("Pick custom accent color")]);
    if let Some(inner) = accent_btn.first_child() {
        inner.set_tooltip_text(Some("Pick custom accent color"));
        inner.update_property(&[gtk::accessible::Property::Label("Pick custom accent color")]);
    }
    let accent_reset_btn = gtk::Button::with_label("Default");
    accent_reset_btn.add_css_class("rpmx-btn");
    accent_reset_btn.set_valign(gtk::Align::Center);
    accent_reset_btn.set_tooltip_text(Some("Reset custom accent color to theme default"));
    let accent_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .build();
    configure_row_suffix_button(&accent_reset_btn, narrow);
    accent_box.append(&accent_btn);
    accent_box.append(&accent_reset_btn);
    let accent_row = adw::ActionRow::builder()
        .title("Custom Accent Color")
        .title_lines(2)
        .subtitle_lines(2)
        .use_markup(false)
        .build();
    accent_row.set_focusable(false);
    accent_row.add_suffix(&accent_box);
    set_button_a11y_label(
        &accent_reset_btn,
        "Reset custom accent color to theme default",
        Some(accent_row.upcast_ref()),
    );
    sync_accent_controls(&accent_row, &accent_btn, &accent_reset_btn, cfg, distro);
    (accent_row, accent_btn, accent_reset_btn)
}

fn build_palette_and_surface_combos(cfg: &RpmxConfig) -> (adw::ComboRow, adw::ComboRow) {
    let theme = new_named_combo_row(
        "pref-theme",
        "Theme",
        Some("Follow host GTK4/Libadwaita theme by default, or pick a built-in palette"),
        &gtk::StringList::new(&[
            "System (Host Theme)",
            "Distro Auto",
            "Cobalt Blue",
            "openSUSE Sage",
            "Nord Frost",
            "Catppuccin Mauve",
            "Sunset Amber",
            "Graphite Mono",
        ]),
        theme_to_index(cfg.ui.theme),
    );
    set_row_a11y_description(&theme, "Select host system theme or built-in color palette");
    let surface = new_named_combo_row(
        "pref-surface-style",
        "Surface Style",
        Some("Subtle tonal washes or vivid tinted surfaces across sidebars and cards"),
        &gtk::StringList::new(&["Subtle Tonal", "Vivid Tinted"]),
        surface_to_index(cfg.ui.surface),
    );
    set_row_a11y_description(
        &surface,
        "Select subtle tonal or vivid tinted surface style",
    );
    (theme, surface)
}

fn build_appearance_theme_combos(
    cfg: &RpmxConfig,
) -> (adw::ComboRow, adw::ComboRow, adw::ComboRow, adw::ComboRow) {
    let startup_tab = new_named_combo_row(
        "pref-startup-tab",
        "Startup Tab",
        None,
        &gtk::StringList::new(&["Dashboard", "Browse", "Installed", "Updates"]),
        startup_to_index(cfg.ui.startup_tab),
    );
    set_row_a11y_description(
        &startup_tab,
        "Select initial view opened when YAPA launches",
    );
    let color_scheme = new_named_combo_row(
        "pref-color-scheme",
        "Color Scheme",
        None,
        &gtk::StringList::new(&["System", "Light", "Dark"]),
        scheme_to_index(cfg.ui.color_scheme),
    );
    set_row_a11y_description(&color_scheme, "Select system, light, or dark color scheme");
    let (theme, surface) = build_palette_and_surface_combos(cfg);
    (startup_tab, color_scheme, theme, surface)
}

fn build_appearance_group(
    cfg: &RpmxConfig,
    distro: Option<&DistroInfo>,
    narrow: bool,
) -> AppearanceGroupParts {
    let group =
        new_named_preferences_group("pref-grp-appearance", Some("Appearance and Startup"), None);
    let (startup_tab, color_scheme, theme, surface) = build_appearance_theme_combos(cfg);
    let (accent_row, accent_btn, accent_reset_btn) = build_accent_override_row(cfg, distro, narrow);
    let density = new_named_combo_row(
        "pref-layout-density",
        "Layout Density",
        None,
        &gtk::StringList::new(&["Comfortable", "Compact"]),
        density_to_index(cfg.ui.density),
    );
    set_row_a11y_description(&density, "Select comfortable or compact list spacing");
    let browse_suggestions = adw::SwitchRow::builder()
        .title("Day-1 Category Suggestions")
        .subtitle("Show local AppStream category chips on Browse before searching")
        .active(cfg.ui.browse_suggestions)
        .build();
    for row in [
        startup_tab.upcast_ref::<gtk::Widget>(),
        color_scheme.upcast_ref(),
        theme.upcast_ref(),
        surface.upcast_ref(),
        accent_row.upcast_ref(),
        density.upcast_ref(),
        browse_suggestions.upcast_ref(),
    ] {
        group.add(row);
    }
    AppearanceGroupParts {
        group,
        startup_tab,
        color_scheme,
        theme,
        surface,
        accent_row,
        accent_btn,
        accent_reset_btn,
        density,
        browse_suggestions,
    }
}
