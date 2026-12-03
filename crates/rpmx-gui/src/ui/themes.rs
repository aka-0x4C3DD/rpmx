//! Semantic palette tokens (`@define-color`) and structural CSS kit for `rpmx-gui`.
//!
//! All hex/alpha color literals are isolated inside this module (`render_token_css`).
//! Screen builders and [`KIT_CSS`] reference only semantic `@...` tokens and CSS classes.

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk};
use rpmx_core::config::{RpmxConfig, UiColorScheme, UiSurfaceStyle, UiTheme};
use rpmx_core::distro::{DistroFamily, DistroInfo};

/// Owns display-scoped GTK CSS providers for dynamic `@define-color` tokens and static layout rules.
#[derive(Clone)]
pub struct ThemeCssController {
    tokens: gtk::CssProvider,
    _kit: gtk::CssProvider,
}

impl ThemeCssController {
    /// Registers static layout kit + dynamic token providers for `display`.
    #[must_use]
    pub fn install(display: &gdk::Display) -> Self {
        let kit = gtk::CssProvider::new();
        kit.load_from_string(KIT_CSS);
        gtk::style_context_add_provider_for_display(
            display,
            &kit,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
        );

        let tokens = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            display,
            &tokens,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 2,
        );

        Self { tokens, _kit: kit }
    }

    /// Applies color scheme (when `apply_scheme`), root density/surface classes, and token palette.
    pub fn apply(
        &self,
        root: &adw::ApplicationWindow,
        cfg: &RpmxConfig,
        distro: Option<&DistroInfo>,
        apply_scheme: bool,
    ) {
        let mgr = adw::StyleManager::default();
        if apply_scheme {
            mgr.set_color_scheme(match cfg.ui.color_scheme {
                UiColorScheme::System => adw::ColorScheme::Default,
                UiColorScheme::Light => adw::ColorScheme::ForceLight,
                UiColorScheme::Dark => adw::ColorScheme::ForceDark,
            });
        }
        match cfg.ui.density {
            rpmx_core::config::UiDensity::Comfortable => root.remove_css_class("rpmx-compact"),
            rpmx_core::config::UiDensity::Compact => root.add_css_class("rpmx-compact"),
        }
        match cfg.ui.surface {
            UiSurfaceStyle::Subtle => root.remove_css_class("rpmx-vivid"),
            UiSurfaceStyle::Vivid => root.add_css_class("rpmx-vivid"),
        }
        let custom_accent = !matches!(resolve_theme_variant(cfg.ui.theme, distro), UiTheme::System)
            || cfg.ui.accent_color.is_some();
        if custom_accent {
            root.add_css_class("rpmx-custom-accent");
        } else {
            root.remove_css_class("rpmx-custom-accent");
        }
        let dark = mgr.is_dark();
        let css = render_token_css(cfg, distro, dark);
        self.tokens.load_from_string(&css);
    }
}

/// Resolves `UiTheme::Distro` into the host family's native preset (`Cobalt` or `Sage`).
#[must_use]
pub const fn resolve_theme_variant(theme: UiTheme, distro: Option<&DistroInfo>) -> UiTheme {
    if !matches!(theme, UiTheme::Distro) {
        return theme;
    }
    match distro {
        Some(d) if matches!(d.family, DistroFamily::OpenSuse) => UiTheme::Sage,
        _ => UiTheme::Cobalt,
    }
}

/// Resolves the preview RGB triple shown in Preferences color swatches and hero accents.
#[must_use]
pub fn preview_accent_rgb(
    theme: UiTheme,
    distro: Option<&DistroInfo>,
    custom_hex: Option<&str>,
    dark: bool,
) -> (u8, u8, u8) {
    if let Some(hex) = custom_hex
        && let Some(rgb) = parse_hex_rgb(hex)
    {
        return rgb;
    }
    match resolve_theme_variant(theme, distro) {
        UiTheme::System | UiTheme::Distro | UiTheme::Cobalt => {
            if dark {
                (98, 160, 234)
            } else {
                (53, 132, 228)
            }
        }
        UiTheme::Sage => {
            if dark {
                (87, 227, 137)
            } else {
                (33, 133, 85)
            }
        }
        UiTheme::Nord => {
            if dark {
                (136, 192, 208)
            } else {
                (76, 111, 156)
            }
        }
        UiTheme::Catppuccin => {
            if dark {
                (203, 166, 247)
            } else {
                (136, 57, 239)
            }
        }
        UiTheme::Sunset => {
            if dark {
                (255, 190, 111)
            } else {
                (198, 70, 0)
            }
        }
        UiTheme::Graphite => {
            if dark {
                (154, 153, 150)
            } else {
                (94, 92, 100)
            }
        }
    }
}

/// Parses a `#RRGGBB` string into RGB bytes.
#[must_use]
pub fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let raw = hex.trim().strip_prefix('#')?;
    if raw.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some((r, g, b))
}

/// Generates dynamic GTK `@define-color` rules for the active theme, surface style, and scheme.
///
/// Surface and status tokens mix against Libadwaita's `@card_bg_color`, `@window_bg_color`,
/// `@view_bg_color`, and `@window_fg_color` so text contrast stays crisp even when host
/// GTK themes override light/dark base colors.
#[must_use]
pub fn render_token_css(cfg: &RpmxConfig, distro: Option<&DistroInfo>, dark: bool) -> String {
    let resolved = resolve_theme_variant(cfg.ui.theme, distro);
    let custom = cfg.ui.accent_color.as_deref().and_then(parse_hex_rgb);
    let accent_rgb = custom.unwrap_or_else(|| preview_accent_rgb(resolved, distro, None, dark));
    let use_system_accent = matches!(resolved, UiTheme::System) && custom.is_none();
    let vivid = matches!(cfg.ui.surface, UiSurfaceStyle::Vivid);

    let mut css = String::with_capacity(1400);
    append_accent_and_surface_tokens(&mut css, accent_rgb, use_system_accent, vivid);
    append_semantic_tokens(&mut css);
    css
}

fn append_accent_and_surface_tokens(
    css: &mut String,
    accent_rgb: (u8, u8, u8),
    use_system_accent: bool,
    vivid: bool,
) {
    use std::fmt::Write;

    let (ar, ag, ab) = accent_rgb;
    let accent_hex = format!("#{ar:02x}{ag:02x}{ab:02x}");
    let accent_fg = contrast_fg_for_bg(accent_rgb);

    if use_system_accent {
        let _ = writeln!(css, "@define-color rpmx_accent @accent_color;");
        let _ = writeln!(css, "@define-color rpmx_accent_bg @accent_bg_color;");
        let _ = writeln!(css, "@define-color rpmx_accent_fg @accent_fg_color;");
    } else {
        let _ = writeln!(css, "@define-color accent_bg_color {accent_hex};");
        let _ = writeln!(css, "@define-color accent_fg_color {accent_fg};");
        let _ = writeln!(
            css,
            "@define-color accent_color mix({accent_hex}, @window_fg_color, 0.24);"
        );
        let _ = writeln!(css, "@define-color rpmx_accent @accent_color;");
        let _ = writeln!(css, "@define-color rpmx_accent_bg @accent_bg_color;");
        let _ = writeln!(css, "@define-color rpmx_accent_fg @accent_fg_color;");
    }

    let hero_top_mix = if vivid { "0.18" } else { "0.10" };
    let hero_bot_mix = if vivid { "0.08" } else { "0.03" };
    let hero_border_alpha = if vivid { "0.36" } else { "0.22" };
    let sidebar_mix = if vivid { "0.07" } else { "0.00" };
    let header_mix = if vivid { "0.05" } else { "0.00" };
    let card_mix = if vivid { "0.05" } else { "0.00" };

    let _ = writeln!(
        css,
        "@define-color rpmx_hero_top mix(@card_bg_color, @rpmx_accent_bg, {hero_top_mix});"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_hero_bottom mix(@card_bg_color, @rpmx_accent_bg, {hero_bot_mix});"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_hero_border alpha(@rpmx_accent_bg, {hero_border_alpha});"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_sidebar_bg mix(@window_bg_color, @rpmx_accent_bg, {sidebar_mix});"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_header_bg mix(@headerbar_bg_color, @rpmx_accent_bg, {header_mix});"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_card_tint mix(@card_bg_color, @rpmx_accent_bg, {card_mix});"
    );
}

fn append_semantic_tokens(css: &mut String) {
    use std::fmt::Write;

    let _ = writeln!(
        css,
        "@define-color rpmx_src_native mix(#3584e4, @window_fg_color, 0.34);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_flatpak mix(#0ea5c6, @window_fg_color, 0.32);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_copr mix(#8b5cf6, @window_fg_color, 0.32);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_obs mix(#26a269, @window_fg_color, 0.32);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_appimage mix(#e66100, @window_fg_color, 0.32);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_tarball mix(#77767b, @window_fg_color, 0.38);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_cargo_binstall mix(#d97706, @window_fg_color, 0.34);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_src_github_releases mix(#6e7681, @window_fg_color, 0.36);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_status_ok mix(#26a269, @window_fg_color, 0.34);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_status_warn mix(#e5a50a, @window_fg_color, 0.32);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_status_err mix(#e01b24, @window_fg_color, 0.30);"
    );
    let _ = writeln!(
        css,
        "@define-color rpmx_terminal_bg mix(@view_bg_color, @window_bg_color, 0.45);"
    );
    let _ = writeln!(css, "@define-color rpmx_terminal_fg @view_fg_color;");
}

fn contrast_fg_for_bg((r, g, b): (u8, u8, u8)) -> &'static str {
    let luma = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
    if luma > 146_000 { "#1b1b21" } else { "#ffffff" }
}

/// Static structural CSS primitives referencing only semantic `@...` tokens.
pub const KIT_CSS: &str = "
.rpmx-btn {
  border-radius: 8px;
  transition: all 140ms ease;
}
button.rpmx-btn:disabled {
  background-color: alpha(@window_fg_color, 0.06);
  color: alpha(@window_fg_color, 0.72);
}

.rpmx-compact row {
  min-height: 40px;
  padding-top: 2px;
  padding-bottom: 2px;
}

.rpmx-vivid .rpmx-sidebar-bar,
.rpmx-vivid .rpmx-sidebar-list {
  background-color: @rpmx_sidebar_bg;
}
.rpmx-vivid .rpmx-content-header {
  background-color: @rpmx_header_bg;
}

.rpmx-custom-accent button.suggested-action {
  background-color: @rpmx_accent_bg;
  background-image: none;
  color: @rpmx_accent_fg;
}
.rpmx-custom-accent button.suggested-action:hover {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.12);
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected {
  background-color: @rpmx_accent_bg;
  color: @rpmx_accent_fg;
}
.rpmx-custom-accent switch:checked {
  background-color: @rpmx_accent_bg;
}

.rpmx-brand-badge {
  border-radius: 8px;
  padding: 5px;
  background-color: alpha(@rpmx_accent_bg, 0.16);
  border: 1px solid alpha(@rpmx_accent_bg, 0.30);
  color: @rpmx_accent;
}

.rpmx-nav-badge {
  border-radius: 999px;
  padding: 1px 7px;
  min-width: 20px;
  font-size: 0.78em;
  font-weight: 500;
}
.rpmx-nav-badge-accent {
  background-color: alpha(@rpmx_accent_bg, 0.18);
  border: 1px solid alpha(@rpmx_accent_bg, 0.32);
  color: @rpmx_accent;
}
.rpmx-nav-badge-muted {
  background-color: alpha(@window_fg_color, 0.09);
  border: 1px solid alpha(@window_fg_color, 0.14);
  color: alpha(@window_fg_color, 0.82);
}
row:selected .rpmx-nav-badge-accent,
row:selected .rpmx-nav-badge-muted {
  background-color: alpha(@accent_fg_color, 0.22);
  border-color: alpha(@accent_fg_color, 0.42);
  color: @accent_fg_color;
}

.rpmx-hero-card {
  border-radius: 14px;
  padding: 18px;
  border: 1px solid @rpmx_hero_border;
  background-image: linear-gradient(135deg, @rpmx_hero_top, @rpmx_hero_bottom);
  box-shadow: 0 2px 10px alpha(#000000, 0.06);
}
.rpmx-vivid .rpmx-hero-card {
  box-shadow: 0 6px 20px alpha(@rpmx_accent_bg, 0.14);
}
.rpmx-hero-emblem {
  border-radius: 12px;
  padding: 12px;
  background-color: alpha(@rpmx_accent_bg, 0.15);
  border: 1px solid alpha(@rpmx_accent_bg, 0.28);
  color: @rpmx_accent;
}
.rpmx-hero-title {
  font-size: 1.32em;
  font-weight: 700;
}

.rpmx-stat-strip {
  border-radius: 12px;
  padding: 4px;
  border: 1px solid @borders;
  background-color: @rpmx_card_tint;
}
.rpmx-vivid .rpmx-stat-strip {
  border-color: @rpmx_hero_border;
}
button.rpmx-stat-cell {
  border-radius: 8px;
  padding: 10px 10px;
  background-color: transparent;
  background-image: none;
  border: 1px solid transparent;
  box-shadow: none;
  transition: all 140ms ease;
}
button.rpmx-stat-cell:hover {
  background-color: alpha(@rpmx_accent_bg, 0.10);
  border-color: alpha(@rpmx_accent_bg, 0.24);
}
.rpmx-stat-value {
  font-size: 1.38em;
  font-weight: 700;
}
.rpmx-stat-value-accent {
  color: @rpmx_accent;
}
.rpmx-stat-label {
  font-size: 0.84em;
  opacity: 0.78;
}

.rpmx-pill {
  border-radius: 8px;
  background-color: @rpmx_card_tint;
  border: 1px solid @borders;
  padding: 8px 12px;
}

.rpmx-pill-tag {
  border-radius: 999px;
  padding: 2px 9px;
  font-size: 0.78em;
  font-weight: 500;
  border: 1px solid alpha(@window_fg_color, 0.14);
  background-color: alpha(@window_fg_color, 0.06);
  color: alpha(@window_fg_color, 0.84);
}

.rpmx-src-native {
  background-color: alpha(@rpmx_src_native, 0.13);
  border-color: alpha(@rpmx_src_native, 0.28);
  color: @rpmx_src_native;
}
.rpmx-src-flatpak {
  background-color: alpha(@rpmx_src_flatpak, 0.13);
  border-color: alpha(@rpmx_src_flatpak, 0.28);
  color: @rpmx_src_flatpak;
}
.rpmx-src-copr {
  background-color: alpha(@rpmx_src_copr, 0.13);
  border-color: alpha(@rpmx_src_copr, 0.28);
  color: @rpmx_src_copr;
}
.rpmx-src-obs {
  background-color: alpha(@rpmx_src_obs, 0.13);
  border-color: alpha(@rpmx_src_obs, 0.28);
  color: @rpmx_src_obs;
}
.rpmx-src-appimage {
  background-color: alpha(@rpmx_src_appimage, 0.13);
  border-color: alpha(@rpmx_src_appimage, 0.28);
  color: @rpmx_src_appimage;
}
.rpmx-src-tarball {
  background-color: alpha(@rpmx_src_tarball, 0.13);
  border-color: alpha(@rpmx_src_tarball, 0.28);
  color: @rpmx_src_tarball;
}
.rpmx-src-cargo-binstall {
  background-color: alpha(@rpmx_src_cargo_binstall, 0.13);
  border-color: alpha(@rpmx_src_cargo_binstall, 0.28);
  color: @rpmx_src_cargo_binstall;
}
.rpmx-src-github-releases {
  background-color: alpha(@rpmx_src_github_releases, 0.13);
  border-color: alpha(@rpmx_src_github_releases, 0.28);
  color: @rpmx_src_github_releases;
}

.rpmx-status-ok {
  background-color: alpha(@rpmx_status_ok, 0.13);
  border-color: alpha(@rpmx_status_ok, 0.28);
  color: @rpmx_status_ok;
}
.rpmx-status-warn {
  background-color: alpha(@rpmx_status_warn, 0.14);
  border-color: alpha(@rpmx_status_warn, 0.30);
  color: @rpmx_status_warn;
}
.rpmx-status-err {
  background-color: alpha(@rpmx_status_err, 0.14);
  border-color: alpha(@rpmx_status_err, 0.30);
  color: @rpmx_status_err;
}
.rpmx-status-muted {
  background-color: alpha(@window_fg_color, 0.06);
  border-color: alpha(@window_fg_color, 0.14);
  color: alpha(@window_fg_color, 0.72);
}

.rpmx-rank-pill {
  min-width: 24px;
  padding: 2px 7px;
  background-color: alpha(@rpmx_accent_bg, 0.14);
  border-color: alpha(@rpmx_accent_bg, 0.28);
  color: @rpmx_accent;
}

.rpmx-icon-frame {
  border-radius: 10px;
  padding: 6px;
  background-color: alpha(@window_fg_color, 0.05);
  border: 1px solid alpha(@borders, 0.8);
}
.rpmx-vivid .rpmx-icon-frame {
  background-color: alpha(@rpmx_accent_bg, 0.08);
  border-color: alpha(@rpmx_accent_bg, 0.20);
}

button.rpmx-category-card {
  border-radius: 8px;
  padding: 10px 14px;
  border: 1px solid @borders;
  background-color: @rpmx_card_tint;
  background-image: none;
  box-shadow: none;
  transition: all 140ms ease;
}
button.rpmx-category-card:hover {
  border-color: alpha(@rpmx_accent_bg, 0.42);
  background-color: alpha(@rpmx_accent_bg, 0.09);
}

.rpmx-terminal-card {
  border-radius: 10px;
  padding: 10px 12px;
  background-color: @rpmx_terminal_bg;
  color: @rpmx_terminal_fg;
  border: 1px solid @borders;
}
.rpmx-terminal-text,
.rpmx-terminal-text text {
  background-color: transparent;
  color: @rpmx_terminal_fg;
}

.rpmx-vivid row.expander:hover,
.rpmx-vivid row.action:hover {
  background-color: alpha(@rpmx_accent_bg, 0.04);
}
";

#[cfg(test)]
mod tests {
    use rpmx_core::config::{RpmxConfig, UiSurfaceStyle, UiTheme};
    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

    use super::{KIT_CSS, contrast_fg_for_bg, render_token_css, resolve_theme_variant};

    fn sample_distro(family: DistroFamily) -> DistroInfo {
        DistroInfo {
            id: match family {
                DistroFamily::OpenSuse => "opensuse-tumbleweed".to_owned(),
                DistroFamily::Fedora => "fedora".to_owned(),
            },
            family,
            variant: None,
            pretty_name: "Linux".to_owned(),
            version_id: None,
            is_immutable: false,
            package_manager: PackageManager::Dnf5,
            upgrade_mode: UpgradeMode::Upgrade,
            supports_rollback: false,
        }
    }

    #[test]
    fn distro_theme_tracks_fedora_cobalt_and_opensuse_sage() {
        assert_eq!(
            resolve_theme_variant(UiTheme::Distro, Some(&sample_distro(DistroFamily::Fedora))),
            UiTheme::Cobalt
        );
        assert_eq!(
            resolve_theme_variant(
                UiTheme::Distro,
                Some(&sample_distro(DistroFamily::OpenSuse))
            ),
            UiTheme::Sage
        );
        assert_eq!(
            resolve_theme_variant(
                UiTheme::Catppuccin,
                Some(&sample_distro(DistroFamily::OpenSuse))
            ),
            UiTheme::Catppuccin
        );
    }

    #[test]
    fn system_theme_defers_accent_and_custom_accent_computes_contrast_fg() {
        let mut sys = RpmxConfig::default();
        sys.ui.theme = UiTheme::System;
        let sys_css = render_token_css(&sys, None, false);
        assert!(!sys_css.contains("@define-color accent_bg_color"));
        assert!(sys_css.contains("@define-color rpmx_accent @accent_color;"));

        sys.ui.accent_color = Some("#57e389".to_owned());
        sys.ui.surface = UiSurfaceStyle::Vivid;
        let custom_css = render_token_css(&sys, None, true);
        assert!(custom_css.contains("@define-color accent_bg_color #57e389;"));
        assert!(custom_css.contains("@define-color accent_fg_color #1b1b21;"));
        assert!(custom_css.contains("mix(@card_bg_color, @rpmx_accent_bg, 0.18)"));
        assert_eq!(contrast_fg_for_bg((26, 95, 180)), "#ffffff");
        assert!(!KIT_CSS.contains("white-space"));
        assert!(!KIT_CSS.contains("cursor:"));
    }
}
