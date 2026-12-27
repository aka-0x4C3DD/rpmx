//! About YAPA dialog, Keyboard Shortcuts dialog, and pure dialog helper unit tests.

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;
use rpmx_core::APP_ID;

use super::super::desktop_icon::ensure_bundled_app_icon;
use super::{build_dialog_body_box, build_dialog_toolbar_chrome, build_scrolled_never};

fn select_about_icon_name(has_icon: impl Fn(&str) -> bool) -> &'static str {
    [
        APP_ID,
        "system-software-install-symbolic",
        "application-x-executable-symbolic",
        "package-x-generic-symbolic",
    ]
    .into_iter()
    .find(|name| has_icon(name))
    .unwrap_or("package-x-generic-symbolic")
}

/// Presents the Libadwaita `AboutDialog`.
pub fn present_about_dialog(parent: &adw::ApplicationWindow) {
    let display = gtk::prelude::WidgetExt::display(parent);
    let theme = gtk::IconTheme::for_display(&display);
    ensure_bundled_app_icon(&display);
    let icon_name = select_about_icon_name(|name| theme.has_icon(name));
    let about = adw::AboutDialog::builder()
        .application_name("YAPA")
        .application_icon(icon_name)
        .developer_name("aka-0x4C3DD")
        .version(env!("CARGO_PKG_VERSION"))
        .website("https://github.com/aka-0x4C3DD/rpmx")
        .issue_url("https://github.com/aka-0x4C3DD/rpmx/issues/new/choose")
        .license_type(gtk::License::Custom)
        .license("MIT OR Apache-2.0\nSee LICENSE-MIT and LICENSE-APACHE.")
        .comments("Yet Another Package management Application — Fedora and openSUSE software manager driving the headless rpmx CLI.")
        .build();
    for cls in ["rpmx-distro-theme", "rpmx-custom-accent"] {
        if parent.has_css_class(cls) {
            about.add_css_class(cls);
        }
    }
    about.present(Some(parent));
}

fn build_shortcut_group(title: &str, items: &[(&str, &str)]) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(title).build();
    for &(keys, label) in items {
        group.add(&shortcut_row(keys, label));
    }
    group
}

/// Presents a Libadwaita `adw::Dialog` listing all keyboard shortcuts.
pub fn present_shortcuts_dialog(parent: &adw::ApplicationWindow) {
    let (dialog, toolbar) = build_dialog_toolbar_chrome("Keyboard Shortcuts", 480, 520, false);
    let body = build_dialog_body_box();

    let nav_group = build_shortcut_group(
        "Navigation and Search",
        &[
            ("Ctrl+F", "Search Packages or Filter Active List"),
            ("Alt+1 – 6", "Switch Section Tab"),
            ("Ctrl+O", "Install Local File…"),
            ("F5 / Ctrl+R", "Refresh Active View"),
        ],
    );
    let app_group = build_shortcut_group(
        "Application",
        &[
            ("Ctrl+,", "Open Preferences"),
            ("Ctrl+? / Ctrl+Shift+/", "Keyboard Shortcuts"),
            ("Esc", "Dismiss Dialog"),
            ("Ctrl+Q", "Quit"),
        ],
    );

    body.append(&nav_group);
    body.append(&app_group);
    toolbar.set_content(Some(&build_scrolled_never(&body)));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn shortcut_row(keys: &str, title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .title_lines(2)
        .use_markup(false)
        .build();
    row.set_focusable(false);
    let keycap = gtk::Label::builder()
        .label(keys)
        .css_classes(["rpmx-keycap", "numeric"])
        .valign(gtk::Align::Center)
        .justify(gtk::Justification::Right)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .use_markup(false)
        .build();
    row.add_suffix(&keycap);
    row
}

#[cfg(test)]
mod tests {
    use relm4::gtk::gdk;
    use rpmx_core::APP_ID;
    use rpmx_core::config::{RpmxConfig, UiTheme};

    use super::super::confirmation::format_change_action_verb;
    use super::super::confirmation_options::confirmation_scope_labels;
    use super::super::preferences::resolve_accent_swatch_rgba_with;
    use super::super::preferences_actions::reset_toast_title;
    use super::super::preferences_sources_appearance::priority_focus_target;
    use super::select_about_icon_name;
    use crate::model::PreferencesPageId;

    #[test]
    fn about_icon_probes_standard_fallbacks_in_order() {
        assert_eq!(select_about_icon_name(|n| n == APP_ID), APP_ID);
        assert_eq!(
            select_about_icon_name(|n| n == "system-software-install-symbolic"
                || n == "application-x-executable-symbolic"),
            "system-software-install-symbolic"
        );
        assert_eq!(
            select_about_icon_name(|n| n == "application-x-executable-symbolic"),
            "application-x-executable-symbolic"
        );
        assert_eq!(
            select_about_icon_name(|n| n == "package-x-generic-symbolic"),
            "package-x-generic-symbolic"
        );
    }

    #[test]
    fn confirmation_scope_labels_and_verbs_follow_hig() {
        assert_eq!(
            confirmation_scope_labels("flatpak"),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels("Flatpak"),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels(" Flatpak "),
            ["User", "System (Administrator)"]
        );
        assert_eq!(
            confirmation_scope_labels("tarball"),
            ["User (~/.local)", "System (/usr/local)"]
        );
        assert_eq!(format_change_action_verb("install"), "Install");
        assert_eq!(format_change_action_verb("remove"), "Remove");
        assert_eq!(format_change_action_verb("rollback"), "Roll Back");
        assert_eq!(format_change_action_verb("sources-add"), "Add Source");
        assert_eq!(
            reset_toast_title(PreferencesPageId::UpdatesAndBehavior),
            "Behavior & Updates reset to defaults"
        );
    }

    #[test]
    fn priority_focus_target_tracks_moved_row_and_edge_buttons() {
        // Moving row 0 down -> lands at row 1 (middle of 3), keeps Down button focused
        assert_eq!(priority_focus_target(0, 1, 3, true), (1, false));
        // Moving row 1 down -> lands at row 2 (bottom of 3), switches to Up button
        assert_eq!(priority_focus_target(1, 1, 3, true), (2, true));
        // Moving row 1 up -> lands at row 0 (top of 3), switches to Down button
        assert_eq!(priority_focus_target(1, -1, 3, true), (0, false));
        // Moving row 2 up -> lands at row 1 (middle of 3), keeps Up button focused
        assert_eq!(priority_focus_target(2, -1, 3, true), (1, true));
        // Save failure (!committed) stays on original row
        assert_eq!(priority_focus_target(0, 1, 3, false), (0, false));
    }

    #[test]
    fn sync_accent_controls_uses_live_system_accent_and_falls_back_cleanly() {
        let mut sys = RpmxConfig::default();
        sys.ui.theme = UiTheme::System;
        sys.ui.accent_color = None;

        // Live non-blue host accent (GNOME Green #3a944a) overrides default Cobalt fallback.
        let green = gdk::RGBA::new(58.0 / 255.0, 148.0 / 255.0, 74.0 / 255.0, 1.0);
        let live_rgba = resolve_accent_swatch_rgba_with(&sys, None, false, || Some(green));
        assert!((live_rgba.green() - green.green()).abs() < 1e-5);
        assert!(live_rgba.green() > live_rgba.blue());

        // Unsupported host accent falls back to preview_accent_rgb cleanly.
        let fallback_light = resolve_accent_swatch_rgba_with(&sys, None, false, || None);
        assert!((fallback_light.red() - 28.0 / 255.0).abs() < 1e-5);
        assert!((fallback_light.blue() - 216.0 / 255.0).abs() < 1e-5);

        // Explicit custom hex and non-System presets bypass live system accent reader.
        sys.ui.accent_color = Some("#f5c211".to_owned());
        let custom_rgba = resolve_accent_swatch_rgba_with(&sys, None, false, || {
            panic!("custom hex should not read system accent")
        });
        assert!((custom_rgba.red() - 245.0 / 255.0).abs() < 1e-5);

        sys.ui.accent_color = None;
        sys.ui.theme = UiTheme::Sage;
        let sage_rgba = resolve_accent_swatch_rgba_with(&sys, None, true, || {
            panic!("explicit preset should not read system accent")
        });
        assert!((sage_rgba.green() - 227.0 / 255.0).abs() < 1e-5);
    }
}
