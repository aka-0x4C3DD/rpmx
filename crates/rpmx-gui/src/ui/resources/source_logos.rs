//! Source provider logo resolution and bundled symbolic `SVG` decoding for `rpmx-gui`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;

use relm4::adw;
use relm4::gtk;
use relm4::gtk::prelude::*;
use rpmx_core::distro::{DistroFamily, DistroInfo};

use crate::model::source_icon_name;

/// Base stroke/fill hex color encoded in bundled light-foreground symbolic `SVG`s.
pub const LIGHT_SYMBOLIC_HEX: &str = "#2e2e2e";
/// Target stroke/fill hex color substituted when rendering symbolic `SVG`s on dark surfaces.
pub const DARK_SYMBOLIC_HEX: &str = "#ededed";

/// Embedded `Fedora` native source symbolic `SVG` bytes.
const SOURCE_FEDORA_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-fedora.svg");
/// Embedded `openSUSE` native source symbolic `SVG` bytes.
const SOURCE_OPENSUSE_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-opensuse.svg");
/// Embedded native `RPM` source symbolic `SVG` bytes.
const SOURCE_NATIVE_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-native.svg");
/// Embedded `Flatpak` source symbolic `SVG` bytes.
const SOURCE_FLATPAK_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-flatpak.svg");
/// Embedded `Homebrew` source symbolic `SVG` bytes.
const SOURCE_HOMEBREW_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-homebrew.svg");
/// Embedded `COPR` source symbolic `SVG` bytes.
const SOURCE_COPR_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-copr.svg");
/// Embedded `OBS` source symbolic `SVG` bytes.
const SOURCE_OBS_SVG: &[u8] = include_bytes!("../../../../../assets/icons/sources/source-obs.svg");
/// Embedded `Cargo` source symbolic `SVG` bytes.
const SOURCE_CARGO_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-cargo.svg");
/// Embedded `GitHub` source symbolic `SVG` bytes.
const SOURCE_GITHUB_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-github.svg");
/// Embedded `AppImage` source symbolic `SVG` bytes.
const SOURCE_APPIMAGE_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-appimage.svg");
/// Embedded tarball source symbolic `SVG` bytes.
const SOURCE_TARBALL_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-tarball.svg");
/// Embedded generic fallback source symbolic `SVG` bytes.
const SOURCE_GENERIC_SVG: &[u8] =
    include_bytes!("../../../../../assets/icons/sources/source-generic.svg");

/// Normalized native package manager backend aliases mapped to host distro or `RPM` branding.
const NATIVE_SOURCE_ALIASES: [&str; 6] = [
    "native",
    "dnf",
    "dnf5",
    "rpm-ostree",
    "zypper",
    "transactional-update",
];

/// Mapping from static provider IDs to their bundled geometric symbolic badge variants.
const STATIC_SOURCE_BADGES: [(&str, BundledSourceSvg); 8] = [
    ("flatpak", BundledSourceSvg::Flatpak),
    ("homebrew", BundledSourceSvg::Homebrew),
    ("copr", BundledSourceSvg::Copr),
    ("obs", BundledSourceSvg::Obs),
    ("cargo-binstall", BundledSourceSvg::Cargo),
    ("github-releases", BundledSourceSvg::GitHub),
    ("appimage", BundledSourceSvg::AppImage),
    ("tarball", BundledSourceSvg::Tarball),
];

/// Lookup table pairing every [`BundledSourceSvg`] variant with its embedded `SVG` slice.
const BUNDLED_SVG_BYTES: [(BundledSourceSvg, &[u8]); 12] = [
    (BundledSourceSvg::Fedora, SOURCE_FEDORA_SVG),
    (BundledSourceSvg::OpenSuse, SOURCE_OPENSUSE_SVG),
    (BundledSourceSvg::NativeRpm, SOURCE_NATIVE_SVG),
    (BundledSourceSvg::Flatpak, SOURCE_FLATPAK_SVG),
    (BundledSourceSvg::Homebrew, SOURCE_HOMEBREW_SVG),
    (BundledSourceSvg::Copr, SOURCE_COPR_SVG),
    (BundledSourceSvg::Obs, SOURCE_OBS_SVG),
    (BundledSourceSvg::Cargo, SOURCE_CARGO_SVG),
    (BundledSourceSvg::GitHub, SOURCE_GITHUB_SVG),
    (BundledSourceSvg::AppImage, SOURCE_APPIMAGE_SVG),
    (BundledSourceSvg::Tarball, SOURCE_TARBALL_SVG),
    (BundledSourceSvg::Generic, SOURCE_GENERIC_SVG),
];

thread_local! {
    /// Main-thread cache of decoded `(variant, dark_fg)` `64x64` symbolic source textures.
    static SOURCE_TEXTURE_CACHE: RefCell<HashMap<(BundledSourceSvg, bool), gtk::gdk::Texture>> =
        RefCell::new(HashMap::new());
}

/// Bundled geometric monochrome symbolic `SVG` badges for package and repository sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BundledSourceSvg {
    /// Monochrome symbolic `Fedora` speech-bubble infinity-loop `f` badge for native `RPM` sources.
    Fedora,
    /// Monochrome symbolic `openSUSE` Geeko chameleon badge for native `RPM` sources.
    OpenSuse,
    /// Geometric symbolic `RPM` cube icon used when no host distro variant applies.
    NativeRpm,
    /// Monochrome symbolic `Flatpak` isometric box mark for `Flatpak` remotes.
    Flatpak,
    /// Monochrome symbolic `Homebrew` frothy beer mug silhouette for `Homebrew` on Linux formulas.
    Homebrew,
    /// Monochrome symbolic `Fedora` `COPR` copper ring and dual-arc sphere mark.
    Copr,
    /// Monochrome symbolic `openSUSE` `OBS` three-tower architectural mark.
    Obs,
    /// Monochrome symbolic `Cargo` isometric crate bearing the `Rust` cog seal for `cargo-binstall`.
    Cargo,
    /// Monochrome symbolic `GitHub` Octocat silhouette for `GitHub` `Releases` sources.
    GitHub,
    /// Monochrome symbolic `AppImage` downward arrow over cogwheel mark.
    AppImage,
    /// Geometric symbolic archive-box icon for prebuilt tarball sources.
    Tarball,
    /// Geometric symbolic server-stack icon for custom or unrecognized sources.
    Generic,
}

impl BundledSourceSvg {
    /// Ordered list of all 12 bundled symbolic source `SVG` badge variants.
    pub const ALL: [Self; 12] = [
        Self::Fedora,
        Self::OpenSuse,
        Self::NativeRpm,
        Self::Flatpak,
        Self::Homebrew,
        Self::Copr,
        Self::Obs,
        Self::Cargo,
        Self::GitHub,
        Self::AppImage,
        Self::Tarball,
        Self::Generic,
    ];

    /// Returns the embedded static `SVG` bytes for this symbolic badge variant.
    #[must_use]
    pub fn svg_bytes(self) -> &'static [u8] {
        BUNDLED_SVG_BYTES
            .iter()
            .find_map(|(variant, bytes)| (*variant == self).then_some(*bytes))
            .unwrap_or(SOURCE_GENERIC_SVG)
    }
}

/// Resolves native `RPM` source branding from `distro`, defaulting to [`BundledSourceSvg::NativeRpm`].
fn resolve_native_source_logo(distro: Option<&DistroInfo>) -> BundledSourceSvg {
    let Some(info) = distro.filter(|d| !d.id.eq_ignore_ascii_case("generic-linux")) else {
        return BundledSourceSvg::NativeRpm;
    };
    match info.family {
        DistroFamily::Fedora => BundledSourceSvg::Fedora,
        DistroFamily::OpenSuse => BundledSourceSvg::OpenSuse,
    }
}

/// Resolves the bundled geometric symbolic `SVG` badge for a package or repository `source`.
#[must_use]
pub fn resolve_source_logo(source: &str, distro: Option<&DistroInfo>) -> BundledSourceSvg {
    let normalized = source.trim().to_ascii_lowercase();
    if NATIVE_SOURCE_ALIASES.contains(&normalized.as_str()) {
        return resolve_native_source_logo(distro);
    }
    if normalized == "brew" {
        return BundledSourceSvg::Homebrew;
    }
    STATIC_SOURCE_BADGES
        .iter()
        .find_map(|(id, badge)| (*id == normalized).then_some(*badge))
        .unwrap_or(BundledSourceSvg::Generic)
}

/// Rewrites bundled light-mode symbolic `SVG` hex literals to match light (`false`) or dark (`true`) foregrounds.
#[must_use]
pub fn symbolic_svg_bytes_for_scheme(svg: BundledSourceSvg, dark: bool) -> Cow<'static, [u8]> {
    let raw = svg.svg_bytes();
    if !dark {
        return Cow::Borrowed(raw);
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return Cow::Borrowed(raw);
    };
    Cow::Owned(
        text.replace(LIGHT_SYMBOLIC_HEX, DARK_SYMBOLIC_HEX)
            .into_bytes(),
    )
}

/// Decodes raw `SVG` bytes into a `64x64` `GTK` texture without reading or updating the cache.
fn decode_svg_texture_uncached(bytes: &[u8]) -> Option<gtk::gdk::Texture> {
    if let Ok(tex) = gtk::gdk::Texture::from_bytes(&gtk::glib::Bytes::from(bytes)) {
        return Some(tex);
    }
    let loader = gtk::gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(64, 64);
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(gtk::gdk::Texture::for_pixbuf(&pixbuf))
}

/// Decodes and caches a `64x64` symbolic source texture for an explicit light (`false`) or dark (`true`) scheme.
#[must_use]
pub fn decode_bundled_source_texture_for_scheme(
    svg: BundledSourceSvg,
    dark: bool,
) -> Option<gtk::gdk::Texture> {
    if let Some(cached) =
        SOURCE_TEXTURE_CACHE.with(|cache| cache.borrow().get(&(svg, dark)).cloned())
    {
        return Some(cached);
    }
    let rendered = symbolic_svg_bytes_for_scheme(svg, dark);
    let decoded = decode_svg_texture_uncached(rendered.as_ref())?;
    SOURCE_TEXTURE_CACHE.with(|cache| {
        cache.borrow_mut().insert((svg, dark), decoded.clone());
    });
    Some(decoded)
}

/// Decodes and caches a `64x64` symbolic source texture using the active `Libadwaita` color scheme.
#[must_use]
pub fn decode_bundled_source_texture(svg: BundledSourceSvg) -> Option<gtk::gdk::Texture> {
    let dark = adw::StyleManager::default().is_dark();
    decode_bundled_source_texture_for_scheme(svg, dark)
}

/// Syncs `img` paintable to match `dark` light/dark foreground polarity when cached decoding succeeds.
fn apply_symbolic_paintable(img: &gtk::Image, svg: BundledSourceSvg, dark: bool) {
    if let Some(tex) = decode_bundled_source_texture_for_scheme(svg, dark) {
        img.set_paintable(Some(&tex));
    }
}

/// Computes whether the resolved `GTK` foreground color on `widget` targets a dark surface (`lum > 0.5`).
fn widget_foreground_is_dark_surface(widget: &impl WidgetExt) -> bool {
    let fg = widget.color();
    let lum = 0.2126 * f64::from(fg.red())
        + 0.7152 * f64::from(fg.green())
        + 0.0722 * f64::from(fg.blue());
    lum > 0.5
}

/// Builds a decorative symbolic source logo `gtk::Image` at `pixel_size` synced to the theme foreground.
#[must_use]
pub fn source_logo_image_sized(
    source: &str,
    distro: Option<&DistroInfo>,
    pixel_size: i32,
) -> gtk::Image {
    let svg = resolve_source_logo(source, distro);
    let style_mgr = adw::StyleManager::default();
    let img = decode_bundled_source_texture_for_scheme(svg, style_mgr.is_dark()).map_or_else(
        || gtk::Image::from_icon_name(source_icon_name(source)),
        |tex| gtk::Image::from_paintable(Some(&tex)),
    );
    img.set_pixel_size(pixel_size);
    img.set_valign(gtk::Align::Center);
    img.set_accessible_role(gtk::AccessibleRole::Presentation);

    let weak_realize = img.downgrade();
    img.connect_realize(move |_| {
        let Some(widget) = weak_realize.upgrade() else {
            return;
        };
        let dark_surface = widget_foreground_is_dark_surface(&widget);
        apply_symbolic_paintable(&widget, svg, dark_surface);
    });

    let weak_scheme = img.downgrade();
    let handler = style_mgr.connect_dark_notify(move |mgr| {
        let Some(widget) = weak_scheme.upgrade() else {
            return;
        };
        let dark = mgr.is_dark() || widget_foreground_is_dark_surface(&widget);
        apply_symbolic_paintable(&widget, svg, dark);
    });
    let mgr_for_destroy = style_mgr;
    let handler_cell = std::cell::Cell::new(Some(handler));
    img.connect_destroy(move |_| {
        if let Some(id) = handler_cell.take() {
            mgr_for_destroy.disconnect(id);
        }
    });
    img
}

/// Builds a decorative symbolic source logo `gtk::Image` sized for standard (`24px`) or `compact` (`20px`) rows.
#[must_use]
pub fn source_logo_image(source: &str, distro: Option<&DistroInfo>, compact: bool) -> gtk::Image {
    let pixel_size = if compact { 20 } else { 24 };
    source_logo_image_sized(source, distro, pixel_size)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

    use super::gtk::prelude::*;
    use super::{
        BundledSourceSvg, DARK_SYMBOLIC_HEX, LIGHT_SYMBOLIC_HEX, resolve_source_logo,
        symbolic_svg_bytes_for_scheme,
    };

    /// Builds a minimal [`DistroInfo`] fixture for source logo resolution tests.
    fn sample_distro(id: &str, family: DistroFamily, logo: Option<&str>) -> DistroInfo {
        DistroInfo {
            id: id.to_owned(),
            family,
            variant: None,
            version_id: None,
            pretty_name: "Sample Linux".to_owned(),
            logo: logo.map(str::to_owned),
            is_immutable: false,
            package_manager: PackageManager::Dnf5,
            upgrade_mode: UpgradeMode::Upgrade,
            supports_rollback: true,
        }
    }

    /// Verifies native aliases always resolve to bundled monochrome distro or `RPM` `SVG` badges.
    #[test]
    fn native_aliases_always_resolve_to_bundled_monochrome_svg() {
        let fedora = sample_distro("fedora", DistroFamily::Fedora, None);
        let opensuse = sample_distro("opensuse-tumbleweed", DistroFamily::OpenSuse, None);
        let generic = sample_distro("generic-linux", DistroFamily::Fedora, None);

        for alias in [
            "native",
            "dnf",
            "DNF5",
            " rpm-ostree ",
            "zypper",
            "transactional-update",
        ] {
            assert_eq!(
                resolve_source_logo(alias, Some(&fedora)),
                BundledSourceSvg::Fedora
            );
            assert_eq!(
                resolve_source_logo(alias, Some(&opensuse)),
                BundledSourceSvg::OpenSuse
            );
            assert_eq!(
                resolve_source_logo(alias, Some(&generic)),
                BundledSourceSvg::NativeRpm
            );
            assert_eq!(
                resolve_source_logo(alias, None),
                BundledSourceSvg::NativeRpm
            );
        }
    }

    /// Verifies `Flatpak` and `Homebrew` resolve to their dedicated bundled symbolic `SVG` badges.
    #[test]
    fn flatpak_and_homebrew_resolve_to_bundled_svgs() {
        assert_eq!(
            resolve_source_logo("flatpak", None),
            BundledSourceSvg::Flatpak
        );
        assert_eq!(
            resolve_source_logo(" FLATPAK ", None),
            BundledSourceSvg::Flatpak
        );
        assert_eq!(
            resolve_source_logo("homebrew", None),
            BundledSourceSvg::Homebrew
        );
        assert_eq!(
            resolve_source_logo(" brew ", None),
            BundledSourceSvg::Homebrew
        );
    }

    /// Verifies static third-party providers and unknown custom names resolve to distinct badges.
    #[test]
    fn static_providers_and_unknown_sources_resolve_cleanly() {
        let opensuse = sample_distro("opensuse-tumbleweed", DistroFamily::OpenSuse, None);
        let fedora = sample_distro("fedora", DistroFamily::Fedora, None);
        let cases = [
            ("copr", BundledSourceSvg::Copr),
            ("obs", BundledSourceSvg::Obs),
            ("cargo-binstall", BundledSourceSvg::Cargo),
            ("github-releases", BundledSourceSvg::GitHub),
            ("appimage", BundledSourceSvg::AppImage),
            ("tarball", BundledSourceSvg::Tarball),
            ("custom-mirror", BundledSourceSvg::Generic),
            ("", BundledSourceSvg::Generic),
        ];

        for (src, expected) in cases {
            assert_eq!(resolve_source_logo(src, Some(&fedora)), expected);
            assert_eq!(
                resolve_source_logo(&src.to_ascii_uppercase(), Some(&opensuse)),
                expected
            );
        }
    }

    /// Verifies all 12 bundled `SVG` assets are distinct, non-empty, transparent-canvas `64x64` geometric vectors.
    #[test]
    fn bundled_svg_assets_are_non_empty_valid_geometric_symbolics() {
        let unique: HashSet<BundledSourceSvg> = BundledSourceSvg::ALL.into_iter().collect();
        assert_eq!(unique.len(), 12);

        for variant in BundledSourceSvg::ALL {
            let text = std::str::from_utf8(variant.svg_bytes()).expect("valid UTF-8 SVG");
            assert_ne!(text.trim(), "");
            assert!(text.contains("<svg "));
            assert!(text.contains("viewBox=\"0 0 64 64\""));
            assert!(text.contains("</svg>"));
            assert!(!text.contains("<script"));
            assert!(!text.contains("onload="));
            assert!(
                !text.contains("rx=\"13\""),
                "{variant:?} must use transparent canvas rather than nested rounded-square tile"
            );
        }
    }

    /// Verifies dark-scheme rewriting swaps the light symbolic hex for the high-contrast dark foreground hex.
    #[test]
    fn dark_scheme_rewrites_symbolic_foreground_hex() {
        for variant in BundledSourceSvg::ALL {
            let light =
                String::from_utf8(symbolic_svg_bytes_for_scheme(variant, false).into_owned())
                    .expect("light utf8");
            let dark = String::from_utf8(symbolic_svg_bytes_for_scheme(variant, true).into_owned())
                .expect("dark utf8");
            assert!(light.contains(LIGHT_SYMBOLIC_HEX));
            assert!(!dark.contains(LIGHT_SYMBOLIC_HEX));
            assert!(dark.contains(DARK_SYMBOLIC_HEX));
        }
    }

    /// Returns `true` when `hex` encodes equal red, green, and blue channels.
    fn is_achromatic_hex(hex: &str) -> bool {
        let bytes = hex.as_bytes();
        match bytes.len() {
            3 | 4 => {
                bytes[0].eq_ignore_ascii_case(&bytes[1]) && bytes[1].eq_ignore_ascii_case(&bytes[2])
            }
            6 | 8 => {
                bytes[0..2].eq_ignore_ascii_case(&bytes[2..4])
                    && bytes[2..4].eq_ignore_ascii_case(&bytes[4..6])
            }
            _ => false,
        }
    }

    /// Returns `true` when `svg` omits `<defs>`, gradients, and filters and uses neutral gray hexes.
    fn is_flat_monochrome_svg(svg: &str) -> bool {
        let lower = svg.to_ascii_lowercase();
        let forbidden = ["<defs", "<lineargradient", "<radialgradient", "<filter"];
        if forbidden.iter().any(|tag| lower.contains(tag)) {
            return false;
        }
        svg.match_indices('#').all(|(idx, _)| {
            if idx > 0 && svg.as_bytes()[idx - 1] == b'&' {
                return true;
            }
            let hex: String = svg[idx + 1..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .collect();
            hex.is_empty() || is_achromatic_hex(&hex)
        })
    }

    /// Verifies all 12 source `SVG`s and sample fixtures pass flat monochrome checks.
    #[test]
    fn bundled_source_svgs_are_all_flat_monochrome() {
        for variant in BundledSourceSvg::ALL {
            let text = std::str::from_utf8(variant.svg_bytes()).expect("valid UTF-8 SVG");
            assert!(
                is_flat_monochrome_svg(text),
                "{variant:?} must be flat monochrome"
            );
        }

        let positive = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect fill="#1a1a1a" stroke="#fff"/><circle fill="#d4d4d4"/></svg>"##;
        assert!(is_flat_monochrome_svg(positive));

        assert!(!is_flat_monochrome_svg(
            r##"<svg><rect fill="#12345"/></svg>"##
        ));
        assert!(is_flat_monochrome_svg(
            r##"<svg xmlns="http://www.w3.org/2000/svg"><text>&#x2022;</text><rect fill="#fff"/></svg>"##
        ));

        for negative in [
            r##"<svg><defs><rect fill="#111111"/></defs></svg>"##,
            r#"<svg><linearGradient id="g"/></svg>"#,
            r#"<svg><radialGradient id="g"/></svg>"#,
            r#"<svg><filter id="f"/></svg>"#,
            r##"<svg><rect fill="#3584e4"/></svg>"##,
            r##"<svg><rect fill="#f00"/></svg>"##,
        ] {
            assert!(
                !is_flat_monochrome_svg(negative),
                "expected failure for {negative}"
            );
        }
    }

    /// Verifies all 12 source `SVG`s are pairwise distinct and rasterize with non-zero alpha in light and dark schemes.
    #[test]
    fn all_bundled_source_svgs_are_distinct_and_rasterize_in_both_schemes() {
        let mut seen: HashSet<&'static [u8]> = HashSet::new();
        for variant in BundledSourceSvg::ALL {
            assert!(
                seen.insert(variant.svg_bytes()),
                "duplicate bundled SVG bytes detected for {variant:?}"
            );
            for dark in [false, true] {
                let raw = symbolic_svg_bytes_for_scheme(variant, dark);
                let loader =
                    super::gtk::gdk_pixbuf::PixbufLoader::with_type("svg").expect("svg loader");
                loader.set_size(64, 64);
                loader.write(raw.as_ref()).expect("write svg bytes");
                loader.close().expect("close svg loader");
                let pixbuf = loader.pixbuf().expect("decoded pixbuf");
                assert_eq!(pixbuf.width(), 64);
                assert_eq!(pixbuf.height(), 64);
                assert!(pixbuf.has_alpha());
                let pixels = pixbuf.read_pixel_bytes();
                assert!(
                    pixels
                        .as_ref()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|px| px[3] > 0),
                    "{variant:?} (dark={dark}) rendered completely transparent"
                );
            }
        }
        assert_eq!(seen.len(), BundledSourceSvg::ALL.len());
    }
}
