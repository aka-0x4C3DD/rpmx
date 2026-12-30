//! Pure-Rust Installed tab filtering, protection/external classification, and batch selection state.

use rpmx_core::adapter::protection::{is_protected_system_package, normalize_rpm_package_name};
use rpmx_core::adapter::{OstreeOverridesSummary, PackageSummary};
use rpmx_core::config::ScopeSetting;
use rpmx_core::scheduler::ResourceLock;
use serde_json::Value;

use super::PackageSortOrder;
use crate::catalog::AppStreamCatalog;

/// External unadopted `AppImage` binary path and verified `.desktop` launchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAppImageMeta {
    /// Derived application identifier.
    pub id: String,
    /// Path to the external `.AppImage` binary.
    pub binary_path: String,
    /// Verified `.desktop` launcher paths pointing to [`Self::binary_path`].
    pub desktop_paths: Vec<String>,
}

/// Metadata emitted by `rpmx --output json list --installed --include-meta`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstalledMeta {
    /// Whether explicit user-installed native package tracking was available from the backend.
    pub user_installed_known: bool,
    /// Explicitly user-installed native package names.
    pub user_installed_native: Vec<String>,
    /// Critical system package names matching installed native packages.
    pub protected_native: Vec<String>,
    /// Discovered unadopted external `.AppImage` binaries and verified `.desktop` launchers.
    pub external_appimages: Vec<ExternalAppImageMeta>,
    /// Active `rpm-ostree` layered/base-override deployment summary on Fedora Atomic.
    pub ostree_overrides: Option<OstreeOverridesSummary>,
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_external_appimages(val: Option<&Value>) -> Vec<ExternalAppImageMeta> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let binary_path = item.get("binary_path").and_then(Value::as_str)?.trim();
            if id.is_empty() || binary_path.is_empty() {
                return None;
            }
            Some(ExternalAppImageMeta {
                id: id.to_owned(),
                binary_path: binary_path.to_owned(),
                desktop_paths: parse_string_list(item.get("desktop_paths")),
            })
        })
        .collect()
}

fn strip_disambiguation_suffix(name: &str) -> &str {
    let before_at = name.split_once('@').map_or(name, |(head, _)| head);
    before_at
        .split_once('#')
        .map_or(before_at, |(head, _)| head)
}

impl InstalledMeta {
    /// Parses an `"installed-meta"` JSON item payload into [`InstalledMeta`].
    #[must_use]
    pub fn from_json_value(data: &Value) -> Option<Self> {
        if !data.is_object() {
            return None;
        }
        let user_installed_known = data
            .get("user_installed_known")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ostree_overrides = data
            .get("ostree_overrides")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<OstreeOverridesSummary>(v.clone()).ok());
        Some(Self {
            user_installed_known,
            user_installed_native: parse_string_list(data.get("user_installed_native")),
            protected_native: parse_string_list(data.get("protected_native")),
            external_appimages: parse_external_appimages(data.get("external_appimages")),
            ostree_overrides,
        })
    }

    /// Returns `true` when `name` matches an entry in [`Self::user_installed_native`].
    #[must_use]
    pub fn is_user_installed(&self, name: &str) -> bool {
        let norm_target = normalize_rpm_package_name(name);
        self.user_installed_native.iter().any(|entry| {
            entry.eq_ignore_ascii_case(name) || normalize_rpm_package_name(entry) == norm_target
        })
    }

    /// Returns `true` when `name` matches an entry in [`Self::protected_native`].
    #[must_use]
    pub fn is_protected_native(&self, name: &str) -> bool {
        let norm_target = normalize_rpm_package_name(name);
        self.protected_native.iter().any(|entry| {
            entry.eq_ignore_ascii_case(name) || normalize_rpm_package_name(entry) == norm_target
        })
    }

    /// Resolves external `.AppImage` metadata matching a package name and optional summary path.
    #[must_use]
    pub fn find_external_appimage(
        &self,
        pkg_name: &str,
        summary: Option<&str>,
    ) -> Option<&ExternalAppImageMeta> {
        if let Some(path_hint) = parse_external_binary_from_summary(summary)
            && let Some(hit) = self
                .external_appimages
                .iter()
                .find(|ext| ext.binary_path == path_hint)
        {
            return Some(hit);
        }
        let trimmed = pkg_name.trim();
        let base_id = strip_disambiguation_suffix(trimmed);
        self.external_appimages.iter().find(|ext| {
            ext.id.eq_ignore_ascii_case(trimmed) || ext.id.eq_ignore_ascii_case(base_id)
        })
    }
}

/// Filter chip selection on the `Installed` packages view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstalledFilterChip {
    /// Explicitly user-installed native RPMs plus all user-scoped packages (excludes `base`).
    #[default]
    UserInstalled,
    /// Graphical applications, Flatpak apps, `AppImages`, and user-installed desktop/CLI tools.
    Apps,
    /// All installed packages including system libraries and `rpm-ostree` base packages.
    All,
}

impl InstalledFilterChip {
    /// Ordered filter chips rendered in the `Installed` view controls.
    pub const ALL: [Self; 3] = [Self::UserInstalled, Self::Apps, Self::All];

    /// Human-readable label shown on the chip button.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UserInstalled => "User-Installed",
            Self::Apps => "Apps",
            Self::All => "All Packages",
        }
    }

    /// Stable GTK widget name assigned to the chip toggle button.
    #[must_use]
    pub const fn widget_name(self) -> &'static str {
        match self {
            Self::UserInstalled => "installed-chip-user",
            Self::Apps => "installed-chip-apps",
            Self::All => "installed-chip-all",
        }
    }
}

/// Effective lifecycle role for one row in the `Installed` list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstalledRowRole {
    /// Standard removable package (`Remove` button and eligible for `Select` batch removal).
    Standard,
    /// Unadopted external `.AppImage` (`Manage with YAPA` action, never direct `Remove`).
    ExternalAppImage,
    /// Immutable `rpm-ostree` base image RPM (`Base Image` read-only indicator).
    BaseImage,
    /// Critical system RPM guarded against removal (`Protected` disabled indicator).
    ProtectedSystem,
}

/// Unique key identifying one selectable package row for batch removal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BatchSelectionTarget {
    /// Owning source identifier (e.g. `"native"`, `"flatpak"`).
    pub source: String,
    /// Package or app identifier.
    pub name: String,
    /// Optional install scope (`"user"`, `"system"`, etc.).
    pub scope: Option<String>,
}

impl BatchSelectionTarget {
    /// Constructs a selection key from a [`PackageSummary`].
    #[must_use]
    pub fn from_package(pkg: &PackageSummary) -> Self {
        Self {
            source: pkg.source.clone(),
            name: pkg.name.clone(),
            scope: pkg.scope.clone(),
        }
    }

    /// Stable widget suffix identifying this row's prefix checkbox.
    #[must_use]
    pub fn widget_key(&self) -> String {
        let sc = self.scope.as_deref().unwrap_or("default");
        format!("{}::{}::{sc}", self.source, self.name)
    }
}

/// Parameters controlling [`filter_installed_packages`].
pub struct InstalledFilterQuery<'a> {
    /// Active `Installed` filter chip.
    pub chip: InstalledFilterChip,
    /// Optional host metadata emitted by `list --installed --include-meta`.
    pub meta: Option<&'a InstalledMeta>,
    /// Local `AppStream` and `.desktop` catalog used to recognize GUI apps.
    pub catalog: &'a AppStreamCatalog,
    /// Inline text filter query.
    pub text: &'a str,
    /// Active list sort ordering.
    pub sort: PackageSortOrder,
}

/// Returns `true` when `source` denotes the host's native RPM package backend.
#[must_use]
pub fn is_native_source(source: &str) -> bool {
    matches!(
        source.trim().to_ascii_lowercase().as_str(),
        "native" | "dnf" | "dnf5" | "rpm-ostree" | "zypper" | "transactional-update"
    )
}

/// Returns `true` when `scope` marks an immutable `rpm-ostree` base-image package.
#[must_use]
pub fn is_base_image_scope(scope: Option<&str>) -> bool {
    scope.is_some_and(|s| {
        let clean = s.trim();
        clean.eq_ignore_ascii_case("base") || clean.eq_ignore_ascii_case("base-image")
    })
}

/// Returns `true` when `scope` marks an unadopted external `.AppImage`.
#[must_use]
pub fn is_external_scope(scope: Option<&str>) -> bool {
    scope.is_some_and(|s| s.trim().eq_ignore_ascii_case("external"))
}

/// Extracts an external `.AppImage` binary path from summary strings (`External AppImage (<path>)` or `: <path>`).
#[must_use]
pub fn parse_external_binary_from_summary(summary: Option<&str>) -> Option<&str> {
    let trimmed = summary?.trim();
    trimmed
        .strip_prefix("External AppImage (")
        .and_then(|rest| rest.strip_suffix(')'))
        .or_else(|| trimmed.strip_prefix("External AppImage:"))
        .map(str::trim)
        .filter(|p| !p.is_empty())
}

/// Classifies an installed [`PackageSummary`] into its lifecycle/action role.
#[must_use]
pub fn classify_installed_row(
    pkg: &PackageSummary,
    meta: Option<&InstalledMeta>,
) -> InstalledRowRole {
    if is_external_scope(pkg.scope.as_deref()) {
        return InstalledRowRole::ExternalAppImage;
    }
    if is_base_image_scope(pkg.scope.as_deref()) {
        return InstalledRowRole::BaseImage;
    }
    let is_protected = is_native_source(&pkg.source)
        && (is_protected_system_package(&pkg.name)
            || meta.is_some_and(|m| m.is_protected_native(&pkg.name)));
    if is_protected {
        InstalledRowRole::ProtectedSystem
    } else {
        InstalledRowRole::Standard
    }
}

/// Returns `true` when `pkg` is eligible for opt-in `Select` batch removal.
#[must_use]
pub fn is_batch_selectable(pkg: &PackageSummary, meta: Option<&InstalledMeta>) -> bool {
    matches!(
        classify_installed_row(pkg, meta),
        InstalledRowRole::Standard
    )
}

fn is_user_app_source(source: &str) -> bool {
    matches!(
        source.trim().to_ascii_lowercase().as_str(),
        "flatpak" | "appimage" | "github-releases" | "cargo-binstall" | "tarball" | "homebrew"
    )
}

fn matches_app_catalog(pkg: &PackageSummary, catalog: &AppStreamCatalog) -> bool {
    catalog.find_for_package(&pkg.name).is_some()
        || catalog
            .find_desktop_icon(&pkg.name)
            .is_some_and(|entry| !entry.no_display)
}

/// Returns `true` when `pkg` should appear under the active [`InstalledFilterChip`].
#[must_use]
pub fn matches_installed_chip(
    pkg: &PackageSummary,
    chip: InstalledFilterChip,
    meta: Option<&InstalledMeta>,
    catalog: &AppStreamCatalog,
) -> bool {
    match chip {
        InstalledFilterChip::All => true,
        InstalledFilterChip::UserInstalled => {
            if is_base_image_scope(pkg.scope.as_deref()) {
                return false;
            }
            if !is_native_source(&pkg.source) {
                return true;
            }
            meta.is_none_or(|m| !m.user_installed_known || m.is_user_installed(&pkg.name))
        }
        InstalledFilterChip::Apps => {
            if is_base_image_scope(pkg.scope.as_deref()) {
                return false;
            }
            is_user_app_source(&pkg.source) || matches_app_catalog(pkg, catalog)
        }
    }
}

fn matches_text_needle(pkg: &PackageSummary, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    pkg.name.to_ascii_lowercase().contains(needle)
        || pkg.source.to_ascii_lowercase().contains(needle)
        || pkg
            .summary
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
}

fn sort_installed_packages(out: &mut [PackageSummary], sort: PackageSortOrder) {
    match sort {
        PackageSortOrder::NameAsc => out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.source.cmp(&b.source))
        }),
        PackageSortOrder::SourceThenName => out.sort_by(|a, b| {
            a.source.cmp(&b.source).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        }),
    }
}

/// Returns the [`ResourceLock`] set required for `Clean Unused` given `flatpak_scope`.
#[must_use]
pub fn clean_unused_locks(flatpak_scope: ScopeSetting) -> Vec<ResourceLock> {
    match flatpak_scope {
        ScopeSetting::System => vec![ResourceLock::NativeSystem],
        ScopeSetting::User | ScopeSetting::Ask => {
            vec![ResourceLock::NativeSystem, ResourceLock::FlatpakUser]
        }
    }
}

/// Formats one batch selection target as a CLI `--target-spec` `<SOURCE[:SCOPE]=PKG>` value.
#[must_use]
pub fn format_batch_target_spec(target: &BatchSelectionTarget) -> String {
    match target.scope.as_deref().map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("user") => {
            format!("{}:user={}", target.source, target.name)
        }
        Some(s) if s.eq_ignore_ascii_case("system") => {
            format!("{}:system={}", target.source, target.name)
        }
        _ => format!("{}={}", target.source, target.name),
    }
}

/// Builds `rpmx remove --target-spec ...` arguments preserving every row's exact source and scope.
#[must_use]
pub fn build_batch_remove_plan_args(targets: &[BatchSelectionTarget]) -> Vec<String> {
    let mut plan_args = Vec::with_capacity(targets.len() * 2 + 1);
    plan_args.push("remove".into());
    for target in targets {
        plan_args.push("--target-spec".into());
        plan_args.push(format_batch_target_spec(target));
    }
    plan_args
}

/// Filters installed packages by chip, text query, and sort order.
#[must_use]
pub fn filter_installed_packages(
    items: &[PackageSummary],
    query: &InstalledFilterQuery<'_>,
) -> Vec<PackageSummary> {
    let needle = query.text.trim().to_ascii_lowercase();
    let mut out: Vec<PackageSummary> = items
        .iter()
        .filter(|pkg| {
            matches_installed_chip(pkg, query.chip, query.meta, query.catalog)
                && matches_text_needle(pkg, &needle)
        })
        .cloned()
        .collect();
    sort_installed_packages(&mut out, query.sort);
    out
}
