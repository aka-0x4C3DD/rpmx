//! Source provider logo resolution and bundled `SVG` badge decoding for `rpmx-gui`.

use std::cell::RefCell;
use std::collections::HashMap;

use relm4::gtk;
use relm4::gtk::prelude::*;
use rpmx_core::distro::{DistroFamily, DistroInfo};

use crate::model::source_icon_name;

/// Embedded `Fedora` native source `SVG` bytes.
const SOURCE_FEDORA_SVG: &[u8] = include_bytes!("../../../../assets/source-fedora.svg");
/// Embedded `openSUSE` native source `SVG` bytes.
const SOURCE_OPENSUSE_SVG: &[u8] = include_bytes!("../../../../assets/source-opensuse.svg");
/// Embedded native `RPM` source `SVG` bytes.
const SOURCE_NATIVE_SVG: &[u8] = include_bytes!("../../../../assets/source-native.svg");
/// Embedded `Flatpak` source `SVG` bytes.
const SOURCE_FLATPAK_SVG: &[u8] = include_bytes!("../../../../assets/source-flatpak.svg");
/// Embedded `COPR` source `SVG` bytes.
const SOURCE_COPR_SVG: &[u8] = include_bytes!("../../../../assets/source-copr.svg");
/// Embedded `OBS` source `SVG` bytes.
const SOURCE_OBS_SVG: &[u8] = include_bytes!("../../../../assets/source-obs.svg");
/// Embedded `Cargo` source `SVG` bytes.
const SOURCE_CARGO_SVG: &[u8] = include_bytes!("../../../../assets/source-cargo.svg");
/// Embedded `GitHub` source `SVG` bytes.
const SOURCE_GITHUB_SVG: &[u8] = include_bytes!("../../../../assets/source-github.svg");
/// Embedded `AppImage` source `SVG` bytes.
const SOURCE_APPIMAGE_SVG: &[u8] = include_bytes!("../../../../assets/source-appimage.svg");
/// Embedded tarball source `SVG` bytes.
const SOURCE_TARBALL_SVG: &[u8] = include_bytes!("../../../../assets/source-tarball.svg");
/// Embedded generic fallback source `SVG` bytes.
const SOURCE_GENERIC_SVG: &[u8] = include_bytes!("../../../../assets/source-generic.svg");

/// Normalized native package manager backend aliases mapped to host distro or `RPM` branding.
const NATIVE_SOURCE_ALIASES: [&str; 6] = [
    "native",
    "dnf",
    "dnf5",
    "rpm-ostree",
    "zypper",
    "transactional-update",
];

/// Mapping from static provider IDs to their bundled vector badge variants.
const STATIC_SOURCE_BADGES: [(&str, BundledSourceSvg); 7] = [
    ("flatpak", BundledSourceSvg::Flatpak),
    ("copr", BundledSourceSvg::Copr),
    ("obs", BundledSourceSvg::Obs),
    ("cargo-binstall", BundledSourceSvg::Cargo),
    ("github-releases", BundledSourceSvg::GitHub),
    ("appimage", BundledSourceSvg::AppImage),
    ("tarball", BundledSourceSvg::Tarball),
];

/// Lookup table pairing every [`BundledSourceSvg`] variant with its embedded `SVG` slice.
const BUNDLED_SVG_BYTES: [(BundledSourceSvg, &[u8]); 11] = [
    (BundledSourceSvg::Fedora, SOURCE_FEDORA_SVG),
    (BundledSourceSvg::OpenSuse, SOURCE_OPENSUSE_SVG),
    (BundledSourceSvg::NativeRpm, SOURCE_NATIVE_SVG),
    (BundledSourceSvg::Flatpak, SOURCE_FLATPAK_SVG),
    (BundledSourceSvg::Copr, SOURCE_COPR_SVG),
    (BundledSourceSvg::Obs, SOURCE_OBS_SVG),
    (BundledSourceSvg::Cargo, SOURCE_CARGO_SVG),
    (BundledSourceSvg::GitHub, SOURCE_GITHUB_SVG),
    (BundledSourceSvg::AppImage, SOURCE_APPIMAGE_SVG),
    (BundledSourceSvg::Tarball, SOURCE_TARBALL_SVG),
    (BundledSourceSvg::Generic, SOURCE_GENERIC_SVG),
];

thread_local! {
    /// Main-thread cache of decoded bundled `64x64` source textures.
    static SOURCE_TEXTURE_CACHE: RefCell<HashMap<BundledSourceSvg, gtk::gdk::Texture>> =
        RefCell::new(HashMap::new());
}

/// Bundled monochrome `SVG` badges for built-in package and repository source providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BundledSourceSvg {
    /// Monochrome `Fedora` badge for native `RPM` sources.
    Fedora,
    /// Monochrome `openSUSE` badge for native `RPM` sources.
    OpenSuse,
    /// Monochrome `RPM` package badge used when no host distro variant applies.
    NativeRpm,
    /// Monochrome isometric cube badge for `Flatpak` remotes.
    Flatpak,
    /// Monochrome build-gear badge for `Fedora` `COPR` repositories.
    Copr,
    /// Monochrome interconnected-nodes badge for `openSUSE` `OBS` projects.
    Obs,
    /// Monochrome crate-and-cog badge for `cargo-binstall` tools.
    Cargo,
    /// Monochrome branch-and-tag badge for `GitHub` `Releases` sources.
    GitHub,
    /// Monochrome disc-and-arrow badge for portable `AppImage` bundles.
    AppImage,
    /// Monochrome archive-and-zipper badge for prebuilt tarball sources.
    Tarball,
    /// Monochrome server-stack badge for custom or unrecognized sources.
    Generic,
}

impl BundledSourceSvg {
    /// Ordered list of all 11 bundled source `SVG` badge variants.
    pub const ALL: [Self; 11] = [
        Self::Fedora,
        Self::OpenSuse,
        Self::NativeRpm,
        Self::Flatpak,
        Self::Copr,
        Self::Obs,
        Self::Cargo,
        Self::GitHub,
        Self::AppImage,
        Self::Tarball,
        Self::Generic,
    ];

    /// Returns the embedded static `SVG` bytes for this badge variant.
    #[must_use]
    pub fn svg_bytes(self) -> &'static [u8] {
        BUNDLED_SVG_BYTES
            .iter()
            .find_map(|(variant, bytes)| (*variant == self).then_some(*bytes))
            .unwrap_or(SOURCE_GENERIC_SVG)
    }
}

/// Resolution result for a package or repository source provider logo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceLogoResolution {
    /// Legacy host `GTK` icon theme variant retained for compatibility.
    #[allow(dead_code)]
    ThemeIcon(String),
    /// Embedded monochrome vector badge bundled with `rpmx-gui`.
    BundledSvg(BundledSourceSvg),
}

/// Resolves native `RPM` source branding from `distro`, defaulting to [`BundledSourceSvg::NativeRpm`].
fn resolve_native_source_logo(distro: Option<&DistroInfo>) -> SourceLogoResolution {
    let Some(info) = distro.filter(|d| !d.id.eq_ignore_ascii_case("generic-linux")) else {
        return SourceLogoResolution::BundledSvg(BundledSourceSvg::NativeRpm);
    };
    let badge = match info.family {
        DistroFamily::Fedora => BundledSourceSvg::Fedora,
        DistroFamily::OpenSuse => BundledSourceSvg::OpenSuse,
    };
    SourceLogoResolution::BundledSvg(badge)
}

/// Resolves the bundled monochrome `SVG` badge for a package or repository `source`.
#[must_use]
pub fn resolve_source_logo_with(
    source: &str,
    distro: Option<&DistroInfo>,
    _theme_has_full_color: impl Fn(&str) -> bool,
) -> SourceLogoResolution {
    let normalized = source.trim().to_ascii_lowercase();
    if NATIVE_SOURCE_ALIASES.contains(&normalized.as_str()) {
        return resolve_native_source_logo(distro);
    }
    let svg = STATIC_SOURCE_BADGES
        .iter()
        .find_map(|(id, badge)| (*id == normalized).then_some(*badge))
        .unwrap_or(BundledSourceSvg::Generic);
    SourceLogoResolution::BundledSvg(svg)
}

/// Decodes raw `SVG` bytes into a `64x64` `GTK` texture without reading or updating the cache.
fn decode_svg_texture_uncached(svg: BundledSourceSvg) -> Option<gtk::gdk::Texture> {
    let bytes = svg.svg_bytes();
    if let Ok(tex) = gtk::gdk::Texture::from_bytes(&gtk::glib::Bytes::from_static(bytes)) {
        return Some(tex);
    }
    let loader = gtk::gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
    loader.set_size(64, 64);
    loader.write(bytes).ok()?;
    loader.close().ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(gtk::gdk::Texture::for_pixbuf(&pixbuf))
}

/// Decodes and caches a bundled `64x64` source badge texture on the main `GTK` thread.
#[must_use]
pub fn decode_bundled_source_texture(svg: BundledSourceSvg) -> Option<gtk::gdk::Texture> {
    if let Some(cached) = SOURCE_TEXTURE_CACHE.with(|cache| cache.borrow().get(&svg).cloned()) {
        return Some(cached);
    }
    let decoded = decode_svg_texture_uncached(svg)?;
    SOURCE_TEXTURE_CACHE.with(|cache| {
        cache.borrow_mut().insert(svg, decoded.clone());
    });
    Some(decoded)
}

/// Builds a decorative source logo `gtk::Image` from bundled monochrome `SVG` assets.
#[must_use]
pub fn source_logo_image_with_theme(
    source: &str,
    distro: Option<&DistroInfo>,
    _theme: Option<&gtk::IconTheme>,
    pixel_size: i32,
) -> gtk::Image {
    let resolved = resolve_source_logo_with(source, distro, |_| false);
    let img = match resolved {
        SourceLogoResolution::ThemeIcon(name) => gtk::Image::from_icon_name(&name),
        SourceLogoResolution::BundledSvg(svg) => decode_bundled_source_texture(svg).map_or_else(
            || gtk::Image::from_icon_name(source_icon_name(source)),
            |tex| gtk::Image::from_paintable(Some(&tex)),
        ),
    };
    img.set_pixel_size(pixel_size);
    img.set_valign(gtk::Align::Center);
    img.set_accessible_role(gtk::AccessibleRole::Presentation);
    img
}

/// Builds a decorative source logo `gtk::Image` sized for standard (`24px`) or `compact` (`20px`) rows.
#[must_use]
pub fn source_logo_image(source: &str, distro: Option<&DistroInfo>, compact: bool) -> gtk::Image {
    let pixel_size = if compact { 20 } else { 24 };
    let display_theme = gtk::gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
    source_logo_image_with_theme(source, distro, display_theme.as_ref(), pixel_size)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rpmx_core::distro::{DistroFamily, DistroInfo, PackageManager, UpgradeMode};

    use super::{BundledSourceSvg, SourceLogoResolution, resolve_source_logo_with};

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
            for check_theme in [true, false] {
                assert_eq!(
                    resolve_source_logo_with(alias, Some(&fedora), |_| check_theme),
                    SourceLogoResolution::BundledSvg(BundledSourceSvg::Fedora)
                );
                assert_eq!(
                    resolve_source_logo_with(alias, Some(&opensuse), |_| check_theme),
                    SourceLogoResolution::BundledSvg(BundledSourceSvg::OpenSuse)
                );
                assert_eq!(
                    resolve_source_logo_with(alias, Some(&generic), |_| check_theme),
                    SourceLogoResolution::BundledSvg(BundledSourceSvg::NativeRpm)
                );
                assert_eq!(
                    resolve_source_logo_with(alias, None, |_| check_theme),
                    SourceLogoResolution::BundledSvg(BundledSourceSvg::NativeRpm)
                );
            }
        }
    }

    /// Verifies `Flatpak` always resolves to its bundled monochrome `SVG` badge.
    #[test]
    fn flatpak_always_resolves_to_bundled_svg() {
        assert_eq!(
            resolve_source_logo_with("flatpak", None, |n| n == "org.flatpak.Flatpak"),
            SourceLogoResolution::BundledSvg(BundledSourceSvg::Flatpak)
        );
        assert_eq!(
            resolve_source_logo_with("flatpak", None, |_| true),
            SourceLogoResolution::BundledSvg(BundledSourceSvg::Flatpak)
        );
        assert_eq!(
            resolve_source_logo_with(" FLATPAK ", None, |_| false),
            SourceLogoResolution::BundledSvg(BundledSourceSvg::Flatpak)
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
            assert_eq!(
                resolve_source_logo_with(src, Some(&fedora), |_| true),
                SourceLogoResolution::BundledSvg(expected)
            );
            assert_eq!(
                resolve_source_logo_with(&src.to_ascii_uppercase(), Some(&opensuse), |_| false),
                SourceLogoResolution::BundledSvg(expected)
            );
        }
    }

    /// Verifies all 11 bundled `SVG` assets are distinct, non-empty, static `64x64` vector documents.
    #[test]
    fn bundled_svg_assets_are_non_empty_valid_static_vectors() {
        let unique: HashSet<BundledSourceSvg> = BundledSourceSvg::ALL.into_iter().collect();
        assert_eq!(unique.len(), 11);

        for variant in BundledSourceSvg::ALL {
            let text = std::str::from_utf8(variant.svg_bytes()).expect("valid UTF-8 SVG");
            assert_ne!(text.trim(), "");
            assert!(text.contains("<svg "));
            assert!(text.contains("viewBox=\"0 0 64 64\""));
            assert!(text.contains("</svg>"));
            assert!(!text.contains("<script"));
            assert!(!text.contains("onload="));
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

    /// Verifies `Fedora` and `openSUSE` source `SVG`s and sample fixtures pass flat monochrome checks.
    #[test]
    fn bundled_fedora_and_opensuse_svgs_are_flat_monochrome() {
        for variant in [BundledSourceSvg::Fedora, BundledSourceSvg::OpenSuse] {
            let text = std::str::from_utf8(variant.svg_bytes()).expect("valid UTF-8 SVG");
            assert!(
                is_flat_monochrome_svg(text),
                "{variant:?} must be flat monochrome"
            );
        }

        let positive = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect fill="#1a1a1a" stroke="#fff"/><circle fill="#d4d4d4"/></svg>"##;
        assert!(is_flat_monochrome_svg(positive));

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
}
