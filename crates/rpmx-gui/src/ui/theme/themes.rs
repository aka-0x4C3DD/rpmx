//! Semantic palette tokens (`@define-color`) and structural CSS kit for `rpmx-gui`.
//!
//! All hex/alpha color literals are isolated inside this module (`render_token_css`).
//! Screen builders and `KIT_CSS` reference only semantic `@...` tokens and CSS classes.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, glib};
use rpmx_core::config::{RpmxConfig, UiColorScheme, UiSurfaceStyle, UiTheme};
use rpmx_core::distro::{DistroFamily, DistroInfo};

const ADWAITA_FALLBACK_ICON_DIRS: &[&str] = &[
    "/usr/share/icons/Adwaita",
    "/usr/share/icons/Adwaita/symbolic/actions",
    "/usr/share/icons/Adwaita/symbolic/categories",
    "/usr/share/icons/Adwaita/symbolic/devices",
    "/usr/share/icons/Adwaita/symbolic/legacy",
    "/usr/share/icons/Adwaita/symbolic/mimetypes",
    "/usr/share/icons/Adwaita/symbolic/places",
    "/usr/share/icons/Adwaita/symbolic/status",
    "/usr/share/icons/Adwaita/symbolic/ui",
];

struct ThemeCssInner {
    display: gdk::Display,
    tokens: gtk::CssProvider,
    kit: gtk::CssProvider,
    elevated_priority: Cell<bool>,
}

impl Drop for ThemeCssInner {
    fn drop(&mut self) {
        gtk::style_context_remove_provider_for_display(&self.display, &self.tokens);
        gtk::style_context_remove_provider_for_display(&self.display, &self.kit);
    }
}

/// Owns display-scoped GTK CSS providers for dynamic `@define-color` tokens and static layout rules.
#[derive(Clone)]
pub struct ThemeCssController {
    inner: Rc<ThemeCssInner>,
}

impl ThemeCssController {
    /// Registers static layout kit + dynamic token providers for `display`.
    ///
    /// Defaults to `STYLE_PROVIDER_PRIORITY_APPLICATION` so user GTK4 themes (`~/.config/gtk-4.0/gtk.css`
    /// at `STYLE_PROVIDER_PRIORITY_USER`) strictly outrank app base rules in `UiTheme::System` mode,
    /// and appends `/usr/share/icons/Adwaita` fallback directories without mutating `gtk-icon-theme-name`.
    #[must_use]
    pub fn install(display: &gdk::Display) -> Self {
        let icon_theme = gtk::IconTheme::for_display(display);
        if !icon_theme.has_icon("application-x-addon-symbolic") {
            let existing = icon_theme.search_path();
            for raw_dir in ADWAITA_FALLBACK_ICON_DIRS {
                let candidate = Path::new(raw_dir);
                if candidate.is_dir() && !existing.iter().any(|p| p == candidate) {
                    icon_theme.add_search_path(candidate);
                }
            }
        }

        let kit = gtk::CssProvider::new();
        kit.load_from_string(KIT_CSS);
        gtk::style_context_add_provider_for_display(
            display,
            &kit,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let tokens = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            display,
            &tokens,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );

        Self {
            inner: Rc::new(ThemeCssInner {
                display: display.clone(),
                tokens,
                kit,
                elevated_priority: Cell::new(false),
            }),
        }
    }

    fn sync_provider_priority(&self, custom_accent: bool) {
        if self.inner.elevated_priority.get() == custom_accent {
            return;
        }
        gtk::style_context_remove_provider_for_display(&self.inner.display, &self.inner.tokens);
        gtk::style_context_remove_provider_for_display(&self.inner.display, &self.inner.kit);
        let (kit_prio, tokens_prio) = if custom_accent {
            (
                gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
                gtk::STYLE_PROVIDER_PRIORITY_USER + 2,
            )
        } else {
            (
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            )
        };
        gtk::style_context_add_provider_for_display(&self.inner.display, &self.inner.kit, kit_prio);
        gtk::style_context_add_provider_for_display(
            &self.inner.display,
            &self.inner.tokens,
            tokens_prio,
        );
        self.inner.elevated_priority.set(custom_accent);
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
            mgr.set_color_scheme(color_scheme_for(cfg.ui.color_scheme));
        }
        let custom_accent = !matches!(resolve_theme_variant(cfg.ui.theme, distro), UiTheme::System)
            || cfg.ui.accent_color.is_some();
        self.sync_provider_priority(custom_accent);
        apply_root_theme_classes(root, cfg, custom_accent);

        let dark = mgr.is_dark();
        let css = render_token_css(cfg, distro, dark);
        self.inner.tokens.load_from_string(&css);
        if !dark {
            self.schedule_host_dark_surface_check(root, cfg, distro);
        }
    }

    // Host user gtk.css themes (e.g. MacTahoe-Dark-solid) can pin dark surfaces and light fg even under ForceLight.
    fn schedule_host_dark_surface_check(
        &self,
        root: &adw::ApplicationWindow,
        cfg: &RpmxConfig,
        distro: Option<&DistroInfo>,
    ) {
        let root_weak = root.downgrade();
        let tokens_weak = self.inner.tokens.downgrade();
        let cfg_snap = cfg.clone();
        let distro_snap = distro.cloned();
        glib::idle_add_local_once(move || {
            let (Some(win), Some(provider)) = (root_weak.upgrade(), tokens_weak.upgrade()) else {
                return;
            };
            if adw::StyleManager::default().is_dark() {
                return;
            }
            let fg = win.color();
            let lum = 0.2126 * f64::from(fg.red())
                + 0.7152 * f64::from(fg.green())
                + 0.0722 * f64::from(fg.blue());
            if lum > 0.5 {
                let dark_css = render_token_css(&cfg_snap, distro_snap.as_ref(), true);
                provider.load_from_string(&dark_css);
            }
        });
    }
}

const fn color_scheme_for(scheme: UiColorScheme) -> adw::ColorScheme {
    match scheme {
        UiColorScheme::System => adw::ColorScheme::Default,
        UiColorScheme::Light => adw::ColorScheme::ForceLight,
        UiColorScheme::Dark => adw::ColorScheme::ForceDark,
    }
}

fn toggle_css_class(root: &adw::ApplicationWindow, class_name: &str, active: bool) {
    if active {
        root.add_css_class(class_name);
    } else {
        root.remove_css_class(class_name);
    }
}

fn apply_root_theme_classes(root: &adw::ApplicationWindow, cfg: &RpmxConfig, custom_accent: bool) {
    toggle_css_class(
        root,
        "rpmx-compact",
        matches!(cfg.ui.density, rpmx_core::config::UiDensity::Compact),
    );
    toggle_css_class(
        root,
        "rpmx-vivid",
        matches!(cfg.ui.surface, UiSurfaceStyle::Vivid),
    );
    toggle_css_class(root, "rpmx-custom-accent", custom_accent);
    toggle_css_class(root, "rpmx-distro-theme", is_implicit_distro_theme(cfg));
}

/// Returns `true` when automatic host-distro tinting is active without an explicit user accent override.
#[must_use]
pub const fn is_implicit_distro_theme(cfg: &RpmxConfig) -> bool {
    matches!(cfg.ui.theme, UiTheme::Distro) && cfg.ui.accent_color.is_none()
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

type Rgb = (u8, u8, u8);
type AccentEntry = (UiTheme, Rgb, Rgb);

const ACCENT_PALETTE: [AccentEntry; 6] = [
    (UiTheme::Cobalt, (98, 160, 234), (28, 113, 216)),
    (UiTheme::Sage, (87, 227, 137), (33, 133, 85)),
    (UiTheme::Nord, (136, 192, 208), (76, 111, 156)),
    (UiTheme::Catppuccin, (203, 166, 247), (136, 57, 239)),
    (UiTheme::Sunset, (255, 190, 111), (198, 70, 0)),
    (UiTheme::Graphite, (154, 153, 150), (94, 92, 100)),
];

/// Resolves the preview RGB triple shown in Preferences color swatches and hero accents.
#[must_use]
pub fn preview_accent_rgb(
    theme: UiTheme,
    distro: Option<&DistroInfo>,
    custom_hex: Option<&str>,
    dark: bool,
) -> (u8, u8, u8) {
    if let Some(rgb) = custom_hex.and_then(parse_hex_rgb) {
        return rgb;
    }
    let resolved = resolve_theme_variant(theme, distro);
    let (_, dark_rgb, light_rgb) = ACCENT_PALETTE
        .iter()
        .copied()
        .find(|(preset, _, _)| *preset == resolved)
        .unwrap_or(ACCENT_PALETTE[0]);
    if dark { dark_rgb } else { light_rgb }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccentScope {
    System,
    ImplicitDistro,
    Custom,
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
    let scope = if matches!(resolved, UiTheme::System) && custom.is_none() {
        AccentScope::System
    } else if is_implicit_distro_theme(cfg) {
        AccentScope::ImplicitDistro
    } else {
        AccentScope::Custom
    };
    let vivid = matches!(cfg.ui.surface, UiSurfaceStyle::Vivid);

    let mut css = String::with_capacity(1600);
    append_accent_and_surface_tokens(&mut css, accent_rgb, scope, vivid, dark);
    append_semantic_tokens(&mut css, dark);
    css
}

fn append_accent_and_surface_tokens(
    css: &mut String,
    accent_rgb: (u8, u8, u8),
    scope: AccentScope,
    vivid: bool,
    dark: bool,
) {
    let (ar, ag, ab) = accent_rgb;
    let accent_hex = format!("#{ar:02x}{ag:02x}{ab:02x}");
    let accent_fg = contrast_fg_for_bg(accent_rgb);
    let accent_lum = wcag_relative_luminance(accent_rgb);
    let accent_mix = if (!dark && accent_lum > 0.25) || (dark && accent_lum < 0.25) {
        "0.48"
    } else {
        "0.24"
    };
    append_accent_scope_tokens(css, &accent_hex, accent_fg, accent_mix, scope);
    if !matches!(scope, AccentScope::System) {
        append_surface_tokens(css, vivid);
    }
}

fn append_accent_scope_tokens(
    css: &mut String,
    accent_hex: &str,
    accent_fg: &str,
    accent_mix: &str,
    scope: AccentScope,
) {
    use std::fmt::Write;

    match scope {
        AccentScope::System => {
            for (name, val) in [
                ("rpmx_accent", "@accent_color"),
                ("rpmx_accent_bg", "@accent_bg_color"),
                ("rpmx_accent_fg", "@accent_fg_color"),
            ] {
                let _ = writeln!(css, "@define-color {name} {val};");
            }
        }
        AccentScope::ImplicitDistro => {
            let _ = writeln!(
                css,
                "@define-color rpmx_accent mix({accent_hex}, @window_fg_color, {accent_mix});"
            );
            let _ = writeln!(css, "@define-color rpmx_accent_bg {accent_hex};");
            let _ = writeln!(css, "@define-color rpmx_accent_fg {accent_fg};");
        }
        AccentScope::Custom => {
            let _ = writeln!(css, "@define-color accent_bg_color {accent_hex};");
            let _ = writeln!(css, "@define-color accent_fg_color {accent_fg};");
            let _ = writeln!(
                css,
                "@define-color accent_color mix({accent_hex}, @window_fg_color, {accent_mix});"
            );
            let _ = writeln!(
                css,
                ":root {{\n  --accent-bg-color: {accent_hex};\n  --accent-fg-color: {accent_fg};\n  --accent-color: @accent_color;\n}}"
            );
            for (name, val) in [
                ("rpmx_accent", "@accent_color"),
                ("rpmx_accent_bg", "@accent_bg_color"),
                ("rpmx_accent_fg", "@accent_fg_color"),
            ] {
                let _ = writeln!(css, "@define-color {name} {val};");
            }
        }
    }
}

fn append_surface_tokens(css: &mut String, vivid: bool) {
    use std::fmt::Write;

    let mix_rules = [
        (
            "rpmx_hero_top",
            "@card_bg_color",
            if vivid { "0.18" } else { "0.10" },
        ),
        (
            "rpmx_hero_bottom",
            "@card_bg_color",
            if vivid { "0.08" } else { "0.03" },
        ),
        (
            "rpmx_sidebar_bg",
            "@window_bg_color",
            if vivid { "0.07" } else { "0.00" },
        ),
        (
            "rpmx_header_bg",
            "@headerbar_bg_color",
            if vivid { "0.05" } else { "0.00" },
        ),
        (
            "rpmx_card_tint",
            "@card_bg_color",
            if vivid { "0.05" } else { "0.00" },
        ),
    ];
    let hero_border_alpha = if vivid { "0.36" } else { "0.22" };
    let _ = writeln!(
        css,
        "@define-color rpmx_hero_border alpha(@rpmx_accent_bg, {hero_border_alpha});"
    );
    for (name, base, pct) in mix_rules {
        let _ = writeln!(
            css,
            "@define-color {name} mix({base}, @rpmx_accent_bg, {pct});"
        );
    }
    let _ = writeln!(css, "@define-color rpmx_hero_shadow alpha(#000000, 0.06);");
    let _ = writeln!(
        css,
        "@define-color rpmx_terminal_bg mix(@view_bg_color, @window_bg_color, 0.45);"
    );
    let _ = writeln!(css, "@define-color rpmx_terminal_fg @view_fg_color;");
}

/// Appends uniform neutral source pill tokens and semantic status tokens into `css`.
fn append_semantic_tokens(css: &mut String, dark: bool) {
    use std::fmt::Write;

    const SRC_TOKENS: [&str; 9] = [
        "rpmx_src_native",
        "rpmx_src_flatpak",
        "rpmx_src_homebrew",
        "rpmx_src_copr",
        "rpmx_src_obs",
        "rpmx_src_appimage",
        "rpmx_src_tarball",
        "rpmx_src_cargo_binstall",
        "rpmx_src_github_releases",
    ];
    let (src_hex, src_mix) = if dark {
        ("#d4d4d8", "0.20")
    } else {
        ("#3a3a40", "0.35")
    };
    for name in SRC_TOKENS {
        let _ = writeln!(
            css,
            "@define-color {name} mix({src_hex}, @window_fg_color, {src_mix});"
        );
    }

    let status_tokens: [(&str, &str, &str); 3] = if dark {
        [
            ("rpmx_status_ok", "#57e389", "0.15"),
            ("rpmx_status_warn", "#f8c44f", "0.15"),
            ("rpmx_status_err", "#ff9096", "0.18"),
        ]
    } else {
        [
            ("rpmx_status_ok", "#1a7f4e", "0.24"),
            ("rpmx_status_warn", "#8f5d00", "0.26"),
            ("rpmx_status_err", "#c01c28", "0.22"),
        ]
    };

    for (name, hex, mix_pct) in status_tokens {
        let _ = writeln!(
            css,
            "@define-color {name} mix({hex}, @window_fg_color, {mix_pct});"
        );
    }
}

fn srgb_to_linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn wcag_relative_luminance((r, g, b): (u8, u8, u8)) -> f64 {
    0.2126 * srgb_to_linear(r) + 0.7152 * srgb_to_linear(g) + 0.0722 * srgb_to_linear(b)
}

fn wcag_contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
    let la = wcag_relative_luminance(a);
    let lb = wcag_relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn contrast_fg_for_bg(bg: (u8, u8, u8)) -> &'static str {
    let c_dark = wcag_contrast_ratio(bg, (27, 27, 33));
    let c_light = wcag_contrast_ratio(bg, (255, 255, 255));
    if c_dark >= c_light {
        if c_dark >= 4.5 { "#1b1b21" } else { "#000000" }
    } else if c_light >= 4.5 {
        "#ffffff"
    } else {
        "#000000"
    }
}

/// Static structural CSS primitives referencing only semantic `@...` tokens.
pub const KIT_CSS: &str = "
switch > image {
  font-size: 1rem;
}

.rpmx-custom-accent .rpmx-btn {
  border-radius: 8px;
  transition: all 140ms ease;
}
.rpmx-custom-accent .rpmx-btn:disabled,
.rpmx-custom-accent button.rpmx-btn:disabled,
.rpmx-custom-accent button.rpmx-btn.suggested-action:disabled,
.rpmx-custom-accent button.rpmx-btn.destructive-action:disabled,
.rpmx-custom-accent button.rpmx-stat-cell:disabled {
  color: alpha(@window_fg_color, 0.72);
  background-color: alpha(@window_fg_color, 0.06);
  background-image: none;
  border-color: alpha(@window_fg_color, 0.14);
  opacity: 1;
  filter: none;
}
.rpmx-custom-accent .rpmx-btn:disabled label,
.rpmx-custom-accent .rpmx-btn:disabled > label,
.rpmx-custom-accent button.rpmx-btn:disabled label,
.rpmx-custom-accent button.rpmx-btn:disabled > label,
.rpmx-custom-accent button.rpmx-btn.suggested-action:disabled label,
.rpmx-custom-accent button.rpmx-btn.destructive-action:disabled label,
.rpmx-custom-accent .rpmx-btn:disabled image,
.rpmx-custom-accent button.rpmx-btn:disabled image,
.rpmx-custom-accent button.rpmx-btn.suggested-action:disabled image,
.rpmx-custom-accent button.rpmx-btn.destructive-action:disabled image,
.rpmx-custom-accent button.rpmx-stat-cell:disabled label,
.rpmx-custom-accent button.rpmx-stat-cell:disabled image {
  color: alpha(@window_fg_color, 0.72);
  opacity: 1;
  filter: none;
}
.rpmx-custom-accent .rpmx-option-row:disabled,
.rpmx-custom-accent row.rpmx-option-row:disabled {
  opacity: 1;
  filter: none;
}
.rpmx-custom-accent .rpmx-option-row:disabled label,
.rpmx-custom-accent row.rpmx-option-row:disabled label,
.rpmx-custom-accent .rpmx-option-row:disabled .title,
.rpmx-custom-accent row.rpmx-option-row:disabled .title,
.rpmx-custom-accent .rpmx-option-row:disabled .subtitle,
.rpmx-custom-accent row.rpmx-option-row:disabled .subtitle {
  color: alpha(@window_fg_color, 0.72);
  opacity: 1;
  filter: none;
}
.rpmx-btn:focus-visible,
button.rpmx-category-card:focus-visible,
button.rpmx-pill:focus-visible {
  outline: 2px solid @rpmx_accent;
  outline-offset: 2px;
}
list.boxed-list > row:focus-visible {
  outline: 2px solid @rpmx_accent;
  outline-offset: -2px;
}

.rpmx-sidebar-list row {
  min-height: 42px;
  border: 1px solid transparent;
}
.rpmx-sidebar-list.navigation-sidebar > row:focus-visible,
.rpmx-sidebar-list.navigation-sidebar > row:selected:focus-visible,
.rpmx-sidebar-list.navigation-sidebar > row:selected:focus-visible:focus-within {
  outline: 2px solid @rpmx_accent;
  outline-offset: -2px;
}

.rpmx-custom-accent row.entry.error,
.rpmx-custom-accent row.spin.error,
.rpmx-custom-accent label.error {
  color: @rpmx_status_err;
}

.rpmx-compact list.boxed-list:not(.navigation-sidebar) > row,
.rpmx-compact list.boxed-list:not(.navigation-sidebar) row.header,
.rpmx-compact list.boxed-list:not(.navigation-sidebar) box.header {
  min-height: 40px;
  padding-top: 0;
  padding-bottom: 0;
}
.rpmx-compact list.boxed-list:not(.navigation-sidebar) box.header > box.title {
  padding-top: 2px;
  padding-bottom: 2px;
  margin-top: 0;
  margin-bottom: 0;
}
.rpmx-compact .rpmx-icon-frame {
  padding: 2px;
}

.rpmx-custom-accent.rpmx-vivid .rpmx-sidebar-bar,
.rpmx-custom-accent.rpmx-vivid .rpmx-sidebar-list {
  background-color: @rpmx_sidebar_bg;
}
.rpmx-custom-accent.rpmx-vivid .rpmx-content-header {
  background-color: @rpmx_header_bg;
}

.rpmx-custom-accent button.suggested-action:not(:disabled) {
  background-color: @rpmx_accent_bg;
  background-image: none;
  color: @rpmx_accent_fg;
}
.rpmx-custom-accent button.suggested-action:not(:disabled):hover {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.12);
}
.rpmx-custom-accent button.suggested-action:not(:disabled):active {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.22);
}
.rpmx-custom-accent toggle:checked:not(:disabled),
.rpmx-custom-accent button.toggle:checked:not(:disabled) {
  background-color: @rpmx_accent_bg;
  background-image: none;
  color: @rpmx_accent_fg;
}
.rpmx-custom-accent toggle:checked:not(:disabled):hover,
.rpmx-custom-accent button.toggle:checked:not(:disabled):hover {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.12);
}
.rpmx-custom-accent toggle:checked:not(:disabled):active,
.rpmx-custom-accent button.toggle:checked:not(:disabled):active {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.22);
}
.rpmx-custom-accent progressbar > trough > progress {
  background-color: @rpmx_accent_bg;
}
.rpmx-custom-accent link,
.rpmx-custom-accent button.link {
  color: @rpmx_accent;
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected {
  background-color: alpha(@rpmx_accent_bg, 0.16);
  border: 1px solid alpha(@rpmx_accent_bg, 0.28);
  color: @window_fg_color;
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected:hover {
  background-color: alpha(@rpmx_accent_bg, 0.22);
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected:focus-visible {
  outline-color: @rpmx_accent;
}
.rpmx-custom-accent switch:checked {
  background-color: @rpmx_accent_bg;
}
.rpmx-custom-accent switch:checked:active {
  background-color: mix(@rpmx_accent_bg, @rpmx_accent_fg, 0.16);
}

.rpmx-brand-badge {
  border-radius: 0;
  padding: 0;
  background-color: transparent;
  border: none;
}

.rpmx-nav-badge {
  border-radius: 999px;
  padding: 1px 7px;
  min-width: 20px;
  font-size: 0.85em;
  font-weight: 500;
}
.rpmx-nav-badge-accent {
  background-color: alpha(@rpmx_accent_bg, 0.18);
  border: 1px solid alpha(@rpmx_accent_bg, 0.32);
  color: mix(@rpmx_accent, @window_fg_color, 0.45);
}
.rpmx-nav-badge-muted {
  background-color: alpha(@window_fg_color, 0.09);
  border: 1px solid alpha(@window_fg_color, 0.14);
  color: alpha(@window_fg_color, 0.82);
}
.rpmx-sidebar-list row:selected .rpmx-nav-badge-accent,
.rpmx-sidebar-list row:selected .rpmx-nav-badge-muted {
  color: @window_fg_color;
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected .rpmx-nav-badge-accent {
  background-color: alpha(@rpmx_accent_bg, 0.22);
  border-color: alpha(@rpmx_accent_bg, 0.42);
  color: @window_fg_color;
}
.rpmx-custom-accent .rpmx-sidebar-list row:selected .rpmx-nav-badge-muted {
  background-color: alpha(@window_fg_color, 0.14);
  border-color: alpha(@window_fg_color, 0.24);
  color: @window_fg_color;
}

.rpmx-hero-card {
  border-radius: 12px;
  padding: 18px;
}
.rpmx-custom-accent .rpmx-hero-card {
  border: 1px solid @rpmx_hero_border;
  background-image: linear-gradient(135deg, @rpmx_hero_top, @rpmx_hero_bottom);
  box-shadow: 0 2px 10px @rpmx_hero_shadow;
}
.rpmx-collapsed .rpmx-hero-card {
  padding: 12px;
}
.rpmx-collapsed .rpmx-icon-frame {
  padding: 2px;
}
.rpmx-collapsed list.boxed-list:not(.navigation-sidebar) box.header {
  margin-left: 6px;
  margin-right: 6px;
}
.rpmx-collapsed list.boxed-list:not(.navigation-sidebar) box.header button.rpmx-btn {
  padding: 4px 8px;
}
.rpmx-custom-accent.rpmx-vivid .rpmx-hero-card {
  box-shadow: 0 6px 20px alpha(@rpmx_accent_bg, 0.14);
}
.rpmx-hero-emblem {
  border-radius: 12px;
  padding: 12px;
}
.rpmx-custom-accent .rpmx-hero-emblem {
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
}
.rpmx-custom-accent .rpmx-stat-strip {
  border: 1px solid @borders;
  background-color: @rpmx_card_tint;
}
.rpmx-custom-accent.rpmx-vivid .rpmx-stat-strip {
  border-color: @rpmx_hero_border;
}
button.rpmx-stat-cell {
  min-width: 0;
  min-height: 0;
  border-radius: 8px;
  padding: 4px 6px;
}
.rpmx-custom-accent button.rpmx-stat-cell {
  color: @window_fg_color;
  background-color: transparent;
  background-image: none;
  border: 1px solid transparent;
  box-shadow: none;
  transition: all 140ms ease;
}
.rpmx-compact button.rpmx-stat-cell {
  padding: 2px 6px;
}
.rpmx-custom-accent button.rpmx-stat-cell:hover {
  background-color: alpha(@rpmx_accent_bg, 0.10);
  border-color: alpha(@rpmx_accent_bg, 0.24);
}
button.rpmx-stat-cell:focus-visible {
  outline: 2px solid @rpmx_accent;
  outline-offset: -2px;
}
.rpmx-stat-value {
  font-size: 1.5em;
  line-height: 1.35;
  font-weight: 700;
  color: @window_fg_color;
}
.rpmx-stat-value.rpmx-stat-value-accent,
.rpmx-stat-value-accent {
  color: @rpmx_accent;
}
.rpmx-stat-label {
  font-size: 0.86em;
  color: alpha(@window_fg_color, 0.82);
}

.rpmx-pill {
  padding: 8px 12px;
}
.rpmx-custom-accent .rpmx-pill {
  border-radius: 8px;
  background-color: @rpmx_card_tint;
  border: 1px solid @borders;
}
.rpmx-pill progressbar > trough {
  min-width: 0;
}

.rpmx-verified-badge {
  border-radius: 999px;
  padding: 3px;
  background-color: @rpmx_accent_bg;
  color: @rpmx_accent_fg;
}

.rpmx-pill-tag {
  border-radius: 999px;
  padding: 2px 9px;
  font-size: 0.85em;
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
.rpmx-src-homebrew {
  background-color: alpha(@rpmx_src_homebrew, 0.13);
  border-color: alpha(@rpmx_src_homebrew, 0.28);
  color: @rpmx_src_homebrew;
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
  color: alpha(@window_fg_color, 0.80);
}

.rpmx-icon-frame {
  border-radius: 8px;
  padding: 6px;
  background-color: alpha(@window_fg_color, 0.05);
  border: 1px solid alpha(@borders, 0.8);
}
.rpmx-custom-accent.rpmx-vivid .rpmx-icon-frame {
  background-color: alpha(@rpmx_accent_bg, 0.08);
  border-color: alpha(@rpmx_accent_bg, 0.20);
}

button.rpmx-category-card {
  padding: 10px 14px;
}
.rpmx-custom-accent button.rpmx-category-card {
  border-radius: 8px;
  border: 1px solid @borders;
  background-color: @rpmx_card_tint;
  background-image: none;
  box-shadow: none;
  transition: all 140ms ease;
}
.rpmx-custom-accent button.rpmx-category-card:hover {
  border-color: alpha(@rpmx_accent_bg, 0.42);
  background-color: alpha(@rpmx_accent_bg, 0.09);
}

.rpmx-terminal-card {
  border-radius: 12px;
  padding: 10px 12px;
}
.rpmx-custom-accent .rpmx-terminal-card {
  background-color: @rpmx_terminal_bg;
  color: @rpmx_terminal_fg;
  border: 1px solid @borders;
}
.rpmx-terminal-text,
.rpmx-terminal-text text {
  background-color: transparent;
}
.rpmx-custom-accent .rpmx-terminal-text,
.rpmx-custom-accent .rpmx-terminal-text text {
  color: @rpmx_terminal_fg;
}

.rpmx-keycap {
  border-radius: 6px;
  padding: 2px 8px;
  font-size: 0.85em;
  font-weight: 600;
  border: 1px solid @borders;
  background-color: alpha(@window_fg_color, 0.06);
}

.rpmx-custom-accent.rpmx-vivid row.expander:hover,
.rpmx-custom-accent.rpmx-vivid row.action:hover {
  background-color: alpha(@rpmx_accent_bg, 0.04);
}

.rpmx-distro-theme .rpmx-stat-value.rpmx-stat-value-accent,
.rpmx-distro-theme .rpmx-stat-value-accent,
.rpmx-distro-theme .rpmx-nav-badge-accent,
.rpmx-distro-theme .rpmx-brand-badge,
.rpmx-custom-accent.rpmx-distro-theme .rpmx-hero-emblem,
.rpmx-distro-theme .rpmx-hero-emblem,
.rpmx-custom-accent.rpmx-distro-theme link,
.rpmx-custom-accent.rpmx-distro-theme button.link,
.rpmx-distro-theme link,
.rpmx-distro-theme button.link,
.rpmx-custom-accent.rpmx-distro-theme dialog.about .main-page button.app-version,
.rpmx-distro-theme dialog.about .main-page button.app-version,
.rpmx-custom-accent.rpmx-distro-theme button.app-version,
.rpmx-distro-theme button.app-version,
.rpmx-custom-accent.rpmx-distro-theme button.app-version label,
.rpmx-distro-theme button.app-version label,
.rpmx-custom-accent.rpmx-distro-theme row.expander:checked image.expander-row-arrow,
.rpmx-distro-theme row.expander:checked image.expander-row-arrow {
  color: @window_fg_color;
}

.rpmx-row-trailing-track {
  min-width: 24em;
}
.rpmx-row-medium .rpmx-row-trailing-track {
  min-width: 19.5em;
}
.rpmx-row-center-col {
  min-width: 8.5em;
}
.rpmx-row-subtext {
  font-size: 0.85em;
  font-weight: 500;
  color: alpha(@window_fg_color, 0.74);
  background: none;
  border: none;
  padding: 0;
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
            logo: None,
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

    fn test_srgb_linear(c: u8) -> f64 {
        let v = f64::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn test_luminance((r, g, b): (u8, u8, u8)) -> f64 {
        0.2126 * test_srgb_linear(r) + 0.7152 * test_srgb_linear(g) + 0.0722 * test_srgb_linear(b)
    }

    fn test_contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
        let la = test_luminance(a);
        let lb = test_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), b_frac: f64) -> (u8, u8, u8) {
        let blend = |x: u8, y: u8| -> u8 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let out = (f64::from(x) * (1.0 - b_frac) + f64::from(y) * b_frac).round() as u8;
            out
        };
        (blend(a.0, b.0), blend(a.1, b.1), blend(a.2, b.2))
    }

    #[test]
    fn wcag_contrast_fg_and_all_presets_meet_aa() {
        assert_eq!(contrast_fg_for_bg((38, 162, 105)), "#1b1b21");
        for dark in [false, true] {
            for theme in UiTheme::ALL {
                let rgb = super::preview_accent_rgb(theme, None, None, dark);
                let fg_hex = contrast_fg_for_bg(rgb);
                let fg_rgb = super::parse_hex_rgb(fg_hex).expect("fg hex");
                let cr = test_contrast_ratio(rgb, fg_rgb);
                assert!(
                    cr >= 4.5,
                    "preset {theme:?} dark={dark} rgb={rgb:?} fg={fg_hex} contrast {cr:.2} < 4.5"
                );
            }
        }
    }

    const SRC_TOKENS: [&str; 9] = [
        "rpmx_src_native",
        "rpmx_src_flatpak",
        "rpmx_src_homebrew",
        "rpmx_src_copr",
        "rpmx_src_obs",
        "rpmx_src_appimage",
        "rpmx_src_tarball",
        "rpmx_src_cargo_binstall",
        "rpmx_src_github_releases",
    ];
    const STATUS_TOKENS: [&str; 3] = ["rpmx_status_ok", "rpmx_status_warn", "rpmx_status_err"];

    #[test]
    fn semantic_tokens_meet_wcag_aa_in_light_and_dark() {
        for (dark, card_bg, fg_rgb) in [
            (false, (255, 255, 255), (36, 36, 40)),
            (true, (52, 52, 56), (255, 255, 255)),
        ] {
            let css = render_token_css(&RpmxConfig::default(), None, dark);
            for tok in SRC_TOKENS.into_iter().chain(STATUS_TOKENS) {
                let (base, frac) = parse_mix_token(&css, tok);
                let fg_effective = mix_rgb(base, fg_rgb, frac);
                let pill_alpha = if matches!(tok, "rpmx_status_warn" | "rpmx_status_err") {
                    0.14
                } else {
                    0.13
                };
                let pill_bg = mix_rgb(card_bg, fg_effective, pill_alpha);
                let cr = test_contrast_ratio(fg_effective, pill_bg);
                assert!(
                    cr >= 4.5,
                    "token {tok} dark={dark} contrast {cr:.2} < 4.5 (fg={fg_effective:?}, bg={pill_bg:?})"
                );
            }
        }
    }

    /// Parses `@define-color <tok> mix(<hex>, @window_fg_color, <frac>);` into RGB and mix fraction.
    fn parse_mix_token(css: &str, tok: &str) -> ((u8, u8, u8), f64) {
        let prefix = format!("@define-color {tok} mix(");
        let line = css
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing token {tok}"));
        let inner = line
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(");"))
            .expect("mix syntax");
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        assert_eq!(parts.len(), 3, "unexpected mix args for {tok}: {line}");
        let base = super::parse_hex_rgb(parts[0]).expect("base hex");
        let frac: f64 = parts[2].parse().expect("mix fraction");
        (base, frac)
    }

    /// Verifies all 9 source pill tokens emit identical neutral monochrome colors meeting `WCAG` `AA`.
    #[test]
    fn source_tokens_are_uniform_monochrome_and_meet_wcag_aa() {
        for (dark, card_bg, fg_rgb) in [
            (false, (255, 255, 255), (36, 36, 40)),
            (true, (52, 52, 56), (255, 255, 255)),
        ] {
            let css = render_token_css(&RpmxConfig::default(), None, dark);
            let mut expected: Option<((u8, u8, u8), f64)> = None;
            for tok in SRC_TOKENS {
                let (base, frac) = parse_mix_token(&css, tok);
                let first = *expected.get_or_insert((base, frac));
                assert_eq!(base, first.0, "token {tok} base differs for dark={dark}");
                assert!(
                    (frac - first.1).abs() < 1e-9,
                    "token {tok} mix differs for dark={dark}"
                );
                let eff = mix_rgb(base, fg_rgb, frac);
                let spread = eff.0.max(eff.1).max(eff.2) - eff.0.min(eff.1).min(eff.2);
                assert!(spread <= 6, "token {tok} not neutral: {eff:?}");
                let bg = mix_rgb(card_bg, eff, 0.13);
                let cr = test_contrast_ratio(eff, bg);
                assert!(cr >= 4.5, "token {tok} dark={dark} contrast {cr:.2} < 4.5");
            }
        }
    }

    fn assert_kit_contains_all(needles: &[&str], msg: &str) {
        for needle in needles {
            assert!(KIT_CSS.contains(needle), "{msg}: '{needle}'");
        }
    }

    #[test]
    fn kit_css_hygiene_radii_and_accent_vars() {
        assert!(
            !KIT_CSS.contains('#')
                && !KIT_CSS.contains("0.78em")
                && !KIT_CSS.contains("border-radius: 14px")
        );
        assert_kit_contains_all(
            &[
                ".rpmx-btn:disabled",
                ".rpmx-btn:disabled label",
                "button.rpmx-btn:disabled label",
                "button.rpmx-btn.suggested-action:disabled label",
                "button.rpmx-btn.destructive-action:disabled label",
                ".rpmx-btn:disabled image",
                "button.rpmx-stat-cell:disabled label",
                "opacity: 1;",
                "switch > image",
                ".rpmx-keycap",
            ],
            "KIT_CSS hygiene selector missing",
        );
        for (fg, bg) in [
            ((36, 36, 40), (250, 250, 250)),
            ((255, 255, 255), (52, 52, 56)),
            ((218, 218, 218), (31, 31, 31)),
        ] {
            assert!(test_contrast_ratio(mix_rgb(bg, fg, 0.72), mix_rgb(bg, fg, 0.06)) >= 4.5);
        }
        let mut cfg = RpmxConfig::default();
        cfg.ui.theme = UiTheme::System;
        assert!(!render_token_css(&cfg, None, false).contains("--accent-bg-color"));
        cfg.ui.theme = UiTheme::Cobalt;
        let cobalt_css = render_token_css(&cfg, None, false);
        assert!(
            cobalt_css.contains("--accent-bg-color:")
                && cobalt_css.contains("--accent-fg-color:")
                && cobalt_css.contains("--accent-color:")
        );
    }

    #[test]
    fn system_selected_sidebar_badge_retains_high_contrast_css() {
        assert!(!KIT_CSS.contains("\nrow:selected .rpmx-nav-badge-accent"));
        assert_kit_contains_all(
            &[
                ".rpmx-sidebar-list row:selected .rpmx-nav-badge-accent",
                ".rpmx-sidebar-list row:selected .rpmx-nav-badge-muted",
                ".rpmx-custom-accent .rpmx-sidebar-list row:selected .rpmx-nav-badge-accent",
                ".rpmx-custom-accent .rpmx-sidebar-list row:selected .rpmx-nav-badge-muted",
                "color: mix(@rpmx_accent, @window_fg_color, 0.45);",
            ],
            "System selected sidebar badge selector missing",
        );
        for (accent, sel_bg, win_fg) in [
            ((28, 113, 216), (235, 235, 237), (51, 51, 51)), // GNOME Blue Light
            ((77, 153, 117), (235, 235, 237), (51, 51, 51)), // GNOME Teal Light
            ((120, 174, 237), (58, 58, 62), (255, 255, 255)), // GNOME Blue Dark
            ((77, 153, 117), (58, 58, 62), (255, 255, 255)), // GNOME Teal Dark
        ] {
            let fg_eff = mix_rgb(accent, win_fg, 0.45);
            let cr = test_contrast_ratio(fg_eff, sel_bg);
            assert!(
                cr >= 4.5,
                "System selected badge contrast {cr:.2} < 4.5 for accent={accent:?}"
            );
        }
    }

    #[test]
    fn sidebar_tonal_selection_and_compact_scoping_geometry() {
        assert!(!KIT_CSS.contains("row:selected {\n  background-color: @rpmx_accent_bg;"));
        assert!(!KIT_CSS.contains(".rpmx-compact row") && !KIT_CSS.contains("@media"));
        assert_kit_contains_all(
            &[
                ".rpmx-sidebar-list row {\n  min-height: 42px;",
                "background-color: alpha(@rpmx_accent_bg, 0.16);",
                ".rpmx-custom-accent .rpmx-sidebar-list row:selected:focus-visible",
                ".rpmx-compact list.boxed-list:not(.navigation-sidebar) > row",
                ".rpmx-compact list.boxed-list:not(.navigation-sidebar) row.header",
                ".rpmx-compact list.boxed-list:not(.navigation-sidebar) box.header > box.title",
                ".rpmx-compact .rpmx-icon-frame",
                ".rpmx-pill {\n  border-radius: 8px;",
                "button.rpmx-category-card {\n  border-radius: 8px;",
                "line-height: 1.35;",
                "color: @window_fg_color;",
            ],
            "KIT_CSS geometry selector missing",
        );
    }

    #[test]
    fn cross_scheme_accent_mix_and_wcag_contrast() {
        let mut cfg = RpmxConfig::default();
        cfg.ui.accent_color = Some("#57e389".to_owned());
        assert!(
            render_token_css(&cfg, None, false)
                .contains("@define-color accent_color mix(#57e389, @window_fg_color, 0.48);")
        );
        assert!(
            render_token_css(&cfg, None, true)
                .contains("@define-color accent_color mix(#57e389, @window_fg_color, 0.24);")
        );
        cfg.ui.accent_color = Some("#1a5fb4".to_owned());
        assert!(
            render_token_css(&cfg, None, true)
                .contains("@define-color accent_color mix(#1a5fb4, @window_fg_color, 0.48);")
        );
        for hex in [
            "#2ec27e", "#57e389", "#00b4d8", "#f5c211", "#2b7bd6", "#3584e4", "#1a5fb4",
        ] {
            let bg = super::parse_hex_rgb(hex).expect("sample hex");
            let fg = super::parse_hex_rgb(contrast_fg_for_bg(bg)).expect("fg hex");
            assert!(test_contrast_ratio(fg, bg) >= 4.5, "{hex} failed WCAG AA");
        }
    }

    #[test]
    fn kit_css_enforces_focus_rings_error_color_stat_cell_sizing_and_disabled_contrast() {
        assert!(!KIT_CSS.contains("1.38em"));
        assert_kit_contains_all(
            &[
                ".rpmx-sidebar-list",
                "outline: 2px solid",
                "button.rpmx-stat-cell:focus-visible",
                "button.rpmx-category-card:focus-visible",
                ".rpmx-btn:focus-visible",
                "row.entry.error",
                "@rpmx_status_err",
                ".rpmx-stat-value {\n  font-size: 1.5em;\n  line-height: 1.35;",
                "min-width: 0;",
                ".rpmx-btn:disabled",
            ],
            "KIT_CSS focus/error/sizing rule missing",
        );
    }

    #[test]
    fn disabled_option_row_contrast_and_boxed_list_focus_ring() {
        assert!(!KIT_CSS.contains('#') && !KIT_CSS.contains(".rpmx-compact row"));
        assert_kit_contains_all(
            &[
                ".rpmx-option-row:disabled",
                "list.boxed-list > row:focus-visible",
            ],
            "KIT_CSS disabled option row or boxed-list focus rule missing",
        );
    }

    fn extract_kit_css_rule_headers() -> Vec<String> {
        let mut header = String::new();
        let mut in_block = false;
        let mut headers = Vec::new();
        for trimmed in KIT_CSS.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if in_block {
                if trimmed == "}" {
                    in_block = false;
                }
            } else if let Some(sel) = trimmed.strip_suffix('{') {
                header.push_str(sel.trim());
                headers.push(std::mem::take(&mut header).trim().to_owned());
                in_block = true;
            } else {
                if !header.is_empty() {
                    header.push(' ');
                }
                header.push_str(trimmed);
            }
        }
        headers
    }

    fn is_visual_override_selector(sel: &str) -> bool {
        const EXACT: [&str; 4] = [
            ".rpmx-btn",
            "row.entry.error",
            "row.spin.error",
            "label.error",
        ];
        const PREFIXES: [&str; 7] = [
            ".rpmx-btn:",
            "button.rpmx-btn",
            "button.rpmx-stat-cell:disabled",
            "button.rpmx-stat-cell:hover",
            ".rpmx-option-row:disabled",
            "row.rpmx-option-row:disabled",
            ".rpmx-vivid",
        ];
        EXACT.contains(&sel) || PREFIXES.iter().any(|p| sel.starts_with(p))
    }

    #[test]
    fn system_theme_does_not_override_host_surfaces_buttons_or_error_colors() {
        assert!(
            KIT_CSS.contains(".rpmx-verified-badge")
                && KIT_CSS.contains("@rpmx_accent_bg")
                && KIT_CSS.contains("@rpmx_accent_fg")
        );
        for hdr in extract_kit_css_rule_headers() {
            for sel in hdr.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if is_visual_override_selector(sel) && !sel.ends_with(":focus-visible") {
                    assert!(
                        sel.starts_with(".rpmx-custom-accent"),
                        "unscoped override '{sel}'"
                    );
                }
            }
        }
        assert!(KIT_CSS.contains(".rpmx-brand-badge {\n  border-radius: 0;\n  padding: 0;\n  background-color: transparent;\n  border: none;\n}"));
        assert_kit_contains_all(
            &[
                ".rpmx-custom-accent .rpmx-hero-card {",
                ".rpmx-custom-accent .rpmx-hero-emblem {",
                ".rpmx-custom-accent .rpmx-stat-strip {",
                ".rpmx-custom-accent button.rpmx-stat-cell {",
                ".rpmx-custom-accent .rpmx-pill {",
                ".rpmx-custom-accent button.rpmx-category-card {",
                ".rpmx-custom-accent .rpmx-terminal-card {",
                ".rpmx-custom-accent.rpmx-vivid .rpmx-sidebar-bar",
            ],
            "KIT_CSS must scope under .rpmx-custom-accent",
        );
    }

    #[test]
    fn system_mode_omits_custom_accent_tokens() {
        let mut vivid_sys = RpmxConfig::default();
        vivid_sys.ui.theme = UiTheme::System;
        vivid_sys.ui.surface = UiSurfaceStyle::Vivid;
        let sys_css =
            render_token_css(&vivid_sys, Some(&sample_distro(DistroFamily::Fedora)), true);
        assert!(
            [
                "@define-color rpmx_accent @accent_color;",
                "@define-color rpmx_accent_bg @accent_bg_color;",
                "@define-color rpmx_accent_fg @accent_fg_color;",
                "@define-color rpmx_src_native",
                "@define-color rpmx_status_ok"
            ]
            .iter()
            .all(|s| sys_css.contains(s))
        );
        assert!(
            [
                "@define-color accent_bg_color",
                "--accent-bg-color",
                "rpmx_hero_top",
                "rpmx_sidebar_bg",
                "rpmx_header_bg",
                "rpmx_card_tint",
                "rpmx_terminal_bg"
            ]
            .iter()
            .all(|b| !sys_css.contains(b))
        );
    }

    #[test]
    fn implicit_distro_theme_keeps_typography_neutral_without_overriding_root_accent_color() {
        let mut cfg = RpmxConfig::default();
        cfg.ui.theme = UiTheme::Distro;
        cfg.ui.accent_color = None;
        assert!(super::is_implicit_distro_theme(&cfg));

        let suse = sample_distro(DistroFamily::OpenSuse);
        let suse_css = render_token_css(&cfg, Some(&suse), true);
        assert!(
            suse_css.contains("@define-color rpmx_accent mix(#57e389, @window_fg_color, 0.24);")
        );
        assert!(suse_css.contains("@define-color rpmx_accent_bg #57e389;"));
        assert!(suse_css.contains("@define-color rpmx_hero_top"));
        assert!(!suse_css.contains("@define-color accent_color"));
        assert!(!suse_css.contains("--accent-color:"));
        assert_kit_contains_all(
            &[
                ".rpmx-distro-theme .rpmx-stat-value-accent",
                ".rpmx-distro-theme button.link",
                ".rpmx-custom-accent.rpmx-distro-theme dialog.about .main-page button.app-version",
                ".rpmx-distro-theme dialog.about .main-page button.app-version",
                ".rpmx-custom-accent.rpmx-distro-theme button.app-version",
                ".rpmx-distro-theme button.app-version",
                ".rpmx-custom-accent.rpmx-distro-theme button.app-version label",
                ".rpmx-distro-theme button.app-version label",
                ".rpmx-custom-accent.rpmx-distro-theme row.expander:checked image.expander-row-arrow",
                ".rpmx-distro-theme row.expander:checked image.expander-row-arrow",
            ],
            "KIT_CSS must neutralize app-version/expander under .rpmx-distro-theme",
        );

        // Explicit user accent override disables implicit calm mode.
        cfg.ui.accent_color = Some("#57e389".to_owned());
        assert!(!super::is_implicit_distro_theme(&cfg));
        let explicit_css = render_token_css(&cfg, Some(&suse), true);
        assert!(explicit_css.contains("@define-color accent_color"));
        assert!(explicit_css.contains("--accent-color:"));
    }

    #[test]
    fn package_row_three_column_css_rules_and_subtext_contrast_hold() {
        assert!(!KIT_CSS.contains('#'));
        assert_kit_contains_all(
            &[
                ".rpmx-row-trailing-track {\n  min-width: 24em;\n}",
                ".rpmx-row-medium .rpmx-row-trailing-track {\n  min-width: 19.5em;\n}",
                ".rpmx-row-center-col {\n  min-width: 8.5em;\n}",
                ".rpmx-row-subtext {\n  font-size: 0.85em;\n  font-weight: 500;\n  color: alpha(@window_fg_color, 0.74);\n  background: none;\n  border: none;\n  padding: 0;\n}",
            ],
            "KIT_CSS package row rule missing",
        );
        for (bg, fg) in [
            ((255, 255, 255), (36, 36, 40)),
            ((52, 52, 56), (255, 255, 255)),
        ] {
            let eff = mix_rgb(bg, fg, 0.74);
            assert!(test_contrast_ratio(eff, bg) >= 4.5);
        }
    }
}
