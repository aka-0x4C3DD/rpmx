//! Headless GUI view-model, backpressure ring buffers, confirmation/preferences state, and timers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use rpmx_core::adapter::{
    HistoryRecord, MutatingOp, OstreeOverridesSummary, PackageSummary, RepoSource,
};
use rpmx_core::config::{FlatpakScope, RpmxConfig, ScopeSetting, StartupTab};
use rpmx_core::diagnostics::{
    DEFAULT_REPO_URL, DiagnosticLogger, DiagnosticReport, IssueTemplate, RedactionContext,
    build_github_issue_url, collect_diagnostics, export_report, redact_text,
};
use rpmx_core::distro::{DistroInfo, PackageManager};
use rpmx_core::events::{Event, read_v1_stdout, unix_now_secs};
use rpmx_core::scheduler::{
    CommandInvocation, ConfirmOverrides, ConfirmPlan, PlanDelta, ResourceLock, SchedulerEvent,
    SchedulerSnapshot, ScopeChoice, TaskId, TaskState,
};

use crate::bridge::{CliBridge, infer_locks_for_action};
use crate::catalog::AppStreamCatalog;

#[path = "installed_state.rs"]
mod installed_state;
pub use installed_state::{
    BatchSelectionTarget, ExternalAppImageMeta, InstalledFilterChip, InstalledMeta,
    InstalledRowRole, build_batch_remove_plan_args, classify_installed_row, clean_unused_locks,
    is_batch_selectable, parse_external_binary_from_summary,
};
#[path = "row_format.rs"]
mod row_format;
pub use row_format::{
    format_package_row_subtitle, format_package_source_subtext, normalize_scope_label,
};

/// Upper bound of retained live log lines rendered inside the Activity view.
pub const MAX_ACTIVITY_LOG_LINES: usize = 500;

/// Page size for virtualized/paginated package rendering (`10k`-item search responsiveness).
pub const BROWSE_PAGE_SIZE: usize = 100;

/// Bound on concurrent optional HTTP icon downloads when enabled.
pub const MAX_CONCURRENT_ICON_DOWNLOADS: usize = 4;

/// Top-level navigation pages shown in `adw::NavigationSplitView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Dashboard,
    Browse,
    Installed,
    Updates,
    Sources,
    Activity,
}

/// Client-side list sort mode for `Installed` and `Updates` views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackageSortOrder {
    #[default]
    NameAsc,
    SourceThenName,
}

/// Startup parameters passed from CLI arguments (`rpmx-gui`) into `launch_gtk`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuiLaunchOptions {
    pub headless_smoke: bool,
    pub open_file: Option<PathBuf>,
    pub open_settings: bool,
    pub force_offline: bool,
    pub initial_tab: Option<ViewTab>,
}

/// Maps persisted `ui.startup_tab` configuration into an initial [`ViewTab`].
#[must_use]
pub const fn startup_tab_to_view(tab: StartupTab) -> ViewTab {
    match tab {
        StartupTab::Dashboard => ViewTab::Dashboard,
        StartupTab::Browse => ViewTab::Browse,
        StartupTab::Installed => ViewTab::Installed,
        StartupTab::Updates => ViewTab::Updates,
    }
}

/// Breakpoint layout width tier (`Compact` fits phone/narrow panes `< 720px`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Compact,
    Desktop,
}

impl LayoutMode {
    /// Classifies window pixel width into phone/narrow (`Compact`) vs wide (`Desktop`).
    #[must_use]
    pub const fn for_width(width_px: i32) -> Self {
        if width_px < 720 {
            Self::Compact
        } else {
            Self::Desktop
        }
    }
}

/// Status banner rendered explicitly without masking other working UI views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiBanner {
    None,
    Offline,
    MissingHostCli,
    RebootRequired {
        summary: String,
    },
    PermissionDenied {
        message: String,
    },
    Error {
        code: String,
        message: String,
        hint: Option<String>,
    },
    Success {
        message: String,
    },
}

/// Per-control availability derived from live scheduler locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionAvailability {
    Available,
    Busy(&'static str),
}

/// Checks whether candidate resource locks overlap any active task lock in `snapshot`.
#[must_use]
pub fn action_availability_for_locks(
    snapshot: &SchedulerSnapshot,
    candidate: &[ResourceLock],
) -> ActionAvailability {
    if !snapshot.conflicts_with(candidate) {
        return ActionAvailability::Available;
    }
    if candidate.contains(&ResourceLock::NativeSystem) {
        ActionAvailability::Busy("Waiting for active system transaction")
    } else if candidate.contains(&ResourceLock::FlatpakUser) {
        ActionAvailability::Busy("Waiting for active Flatpak user task")
    } else {
        ActionAvailability::Busy("Waiting for active operation on this target")
    }
}

/// Supported drop/file-open local package artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactKind {
    LocalRpm,
    AppImage,
    Tarball,
    FlatpakBundle,
}

/// Classifies a dragged/dropped local package artifact or rejects unsupported types.
///
/// # Errors
/// Returns a clear user-facing validation message for unsupported or empty paths.
pub fn classify_local_artifact(path: &str) -> Result<ArtifactKind, String> {
    let clean = path.trim();
    if clean.is_empty() {
        return Err("Empty file path dropped.".to_owned());
    }
    let path = std::path::Path::new(clean);
    let ext = path.extension();
    if ext.is_some_and(|e| e.eq_ignore_ascii_case("rpm")) {
        Ok(ArtifactKind::LocalRpm)
    } else if ext.is_some_and(|e| e.eq_ignore_ascii_case("appimage")) {
        Ok(ArtifactKind::AppImage)
    } else if ext
        .is_some_and(|e| e.eq_ignore_ascii_case("flatpak") || e.eq_ignore_ascii_case("flatpakref"))
    {
        Ok(ArtifactKind::FlatpakBundle)
    } else {
        let lower = clean.to_ascii_lowercase();
        if [
            ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".tar",
        ]
        .iter()
        .any(|tar_ext| lower.ends_with(tar_ext))
        {
            Ok(ArtifactKind::Tarball)
        } else {
            Err(format!(
                "Unsupported file `{clean}` (expected `.rpm`, `.AppImage`, `.tar.*`, `.flatpak`, or `.flatpakref`)."
            ))
        }
    }
}

/// Returns whether `action` + `source` at `effective_scope` supports opt-in user data/cache removal.
#[must_use]
pub fn supports_delete_data_for(action: &str, source: &str, effective_scope: ScopeSetting) -> bool {
    if !action.trim().eq_ignore_ascii_case("remove") {
        return false;
    }
    match source.trim().to_ascii_lowercase().as_str() {
        "appimage" | "github-releases" => true,
        "flatpak" | "tarball" => !matches!(effective_scope, ScopeSetting::System),
        _ => false,
    }
}

/// Draft backing the non-blocking Confirmation sheet (`confirm-required` + `PlanDelta`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationDraft {
    pub task_id: TaskId,
    pub plan: ConfirmPlan,
    pub delta: Option<PlanDelta>,
    pub allow_scope_choice: bool,
    pub selected_scope: Option<ScopeChoice>,
    pub configured_scope: ScopeSetting,
    pub requires_sha256: bool,
    pub sha256_hex: String,
    pub delete_data: bool,
    pub pending_reboot_warning: Option<String>,
}

fn allow_scope_for_plan(action: &str, src: &str, config: &RpmxConfig) -> bool {
    let is_cleanup_fp_ask = action.eq_ignore_ascii_case("cleanup")
        && config.flatpak_scope_setting == ScopeSetting::Ask
        && config.is_enabled("flatpak");
    is_cleanup_fp_ask
        || (src == "flatpak" && config.flatpak_scope_setting == ScopeSetting::Ask)
        || (src == "tarball" && config.tarball_scope_setting == ScopeSetting::Ask)
}

fn resolve_flatpak_configured_scope(requires_elevation: bool, config: &RpmxConfig) -> ScopeSetting {
    if config.flatpak_scope_setting == ScopeSetting::Ask {
        return ScopeSetting::Ask;
    }
    if config.flatpak_scope_setting == ScopeSetting::System
        || config.flatpak_scope == FlatpakScope::System
        || requires_elevation
    {
        ScopeSetting::System
    } else {
        ScopeSetting::User
    }
}

fn resolve_tarball_configured_scope(requires_elevation: bool, config: &RpmxConfig) -> ScopeSetting {
    if config.tarball_scope_setting == ScopeSetting::Ask {
        ScopeSetting::Ask
    } else if config.tarball_scope_setting == ScopeSetting::System || requires_elevation {
        ScopeSetting::System
    } else {
        ScopeSetting::User
    }
}

impl ConfirmationDraft {
    /// Builds a confirmation state matching `config` scope/security policy.
    #[must_use]
    pub fn from_plan(
        task_id: TaskId,
        plan: ConfirmPlan,
        delta: Option<PlanDelta>,
        config: &RpmxConfig,
    ) -> Self {
        let src = plan.source.trim().to_ascii_lowercase();
        let action = plan.action.trim();
        let allow_scope_choice = allow_scope_for_plan(action, &src, config);
        let selected_scope = allow_scope_choice.then_some(
            if (src == "flatpak" || src == "tarball") && plan.requires_elevation {
                ScopeChoice::System
            } else {
                ScopeChoice::User
            },
        );
        let configured_scope =
            Self::resolve_configured_scope(&src, plan.requires_elevation, config);
        let requires_sha256 = src == "tarball"
            && action.eq_ignore_ascii_case("install")
            && config.security.require_sha256;

        Self {
            task_id,
            plan,
            delta,
            allow_scope_choice,
            selected_scope,
            configured_scope,
            requires_sha256,
            sha256_hex: String::new(),
            delete_data: false,
            pending_reboot_warning: None,
        }
    }

    fn resolve_configured_scope(
        src: &str,
        requires_elevation: bool,
        config: &RpmxConfig,
    ) -> ScopeSetting {
        match src {
            "flatpak" => resolve_flatpak_configured_scope(requires_elevation, config),
            "tarball" => resolve_tarball_configured_scope(requires_elevation, config),
            _ if requires_elevation => ScopeSetting::System,
            _ => ScopeSetting::User,
        }
    }

    /// Disables global scope override controls for tasks whose CLI args already carry explicit `--target-spec` scopes.
    pub const fn disable_scope_override(&mut self) {
        self.allow_scope_choice = false;
        self.selected_scope = None;
    }

    /// Attaches a stacked-transaction warning when an immutable reboot is already pending.
    #[must_use]
    pub fn with_pending_reboot_warning(mut self, warning: Option<String>) -> Self {
        self.pending_reboot_warning = warning;
        self
    }

    /// Returns whether this confirmation may show the opt-in data/cache removal switch.
    #[must_use]
    pub fn supports_delete_data(&self) -> bool {
        if !self.plan.action.trim().eq_ignore_ascii_case("remove") {
            return false;
        }
        let src = self.plan.source.trim().to_ascii_lowercase();
        if matches!(src.as_str(), "appimage" | "github-releases") {
            return !self.plan.requires_elevation;
        }
        if matches!(src.as_str(), "flatpak" | "tarball") && self.plan.changes.len() > 1 {
            return false;
        }
        supports_delete_data_for(&self.plan.action, &src, self.configured_scope)
    }

    /// Returns whether data/cache removal is currently allowed under the active scope selection.
    #[must_use]
    pub fn can_delete_data(&self) -> bool {
        self.supports_delete_data() && self.selected_scope != Some(ScopeChoice::System)
    }

    /// Updates `selected_scope` and resets `delete_data` if the new scope disallows it.
    pub fn set_selected_scope(&mut self, scope: Option<ScopeChoice>) {
        self.selected_scope = scope;
        if !self.can_delete_data() {
            self.delete_data = false;
        }
    }

    /// Sets `delete_data` when supported and permitted for the current scope.
    pub fn set_delete_data(&mut self, enabled: bool) {
        self.delete_data = enabled && self.can_delete_data();
    }

    /// Returns the effective opt-in `delete_data` flag safe to pass to `ExecutionScheduler`.
    #[must_use]
    pub fn effective_delete_data(&self) -> bool {
        self.delete_data && self.can_delete_data()
    }

    /// Formats the Review Transaction header subtitle with source, elevation, and staged restart state.
    #[must_use]
    pub fn header_subtitle_for(
        source: &str,
        requires_elevation: bool,
        reboot_required: bool,
    ) -> String {
        let mut sub = format!(
            "Source: {} • Elevation: {}",
            source_badge_label(source),
            if requires_elevation {
                "Administrator (Polkit)"
            } else {
                "Unprivileged"
            }
        );
        if reboot_required {
            sub.push_str(" • Restart required");
        }
        sub
    }

    fn is_cleanup_ask_scope(&self) -> bool {
        self.allow_scope_choice && self.plan.action.trim().eq_ignore_ascii_case("cleanup")
    }

    fn validate_confirm_sha256(
        sha_hex: &str,
        requires_sha256: bool,
    ) -> Result<Option<String>, String> {
        let sha_clean = sha_hex.trim();
        if sha_clean.is_empty() {
            if requires_sha256 {
                return Err(
                    "SHA256 verification is required for tarball installs by security policy."
                        .to_owned(),
                );
            }
            return Ok(None);
        }
        if sha_clean.len() == 64 && sha_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Some(sha_clean.to_ascii_lowercase()));
        }
        Err("SHA256 checksum must be exactly 64 hexadecimal characters.".to_owned())
    }

    /// Formats the active confirmation header subtitle reflecting any user-selected scope override.
    #[must_use]
    pub fn header_subtitle(&self) -> String {
        let elev = match self.selected_scope {
            Some(scope) if self.is_cleanup_ask_scope() => {
                self.plan.requires_elevation || scope == ScopeChoice::System
            }
            Some(scope) => scope == ScopeChoice::System,
            None => self.plan.requires_elevation,
        };
        Self::header_subtitle_for(&self.plan.source, elev, self.plan.reboot_required)
    }

    fn resolve_confirm_scope_overrides(&self, scope: ScopeChoice) -> (Vec<ResourceLock>, bool) {
        let scope_setting = match scope {
            ScopeChoice::User => ScopeSetting::User,
            ScopeChoice::System => ScopeSetting::System,
        };
        if self.is_cleanup_ask_scope() {
            return (
                clean_unused_locks(scope_setting),
                self.plan.requires_elevation || scope == ScopeChoice::System,
            );
        }
        let target = self.plan.changes.first().map_or("", |c| c.name.as_str());
        (
            infer_locks_for_action(&self.plan.source, scope_setting, scope_setting, target),
            scope == ScopeChoice::System,
        )
    }

    /// Validates scope and optional/required SHA256 before returning [`ConfirmOverrides`].
    ///
    /// # Errors
    /// Returns a field validation error suitable for inline display next to the control.
    pub fn validate_before_confirm(&self) -> Result<ConfirmOverrides, String> {
        let sha256 = Self::validate_confirm_sha256(&self.sha256_hex, self.requires_sha256)?;
        let (locks, requires_elevation) = match self.selected_scope {
            Some(scope) => {
                let (l, e) = self.resolve_confirm_scope_overrides(scope);
                (Some(l), Some(e))
            }
            None => (None, None),
        };
        Ok(ConfirmOverrides {
            scope: self.selected_scope,
            sha256,
            locks,
            requires_elevation,
        })
    }
}

/// Guided two-step third-party repo trust flow (enable repo -> install package).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoStepRepoTrust {
    pub repo_source: String,
    pub repo_id: String,
    pub package_target: String,
}

impl TwoStepRepoTrust {
    /// Plans a guided two-step flow if installing from a third-party repo and trust prompts are enabled.
    #[must_use]
    pub fn plan_if_needed(
        source: &str,
        repo_id: &str,
        package_target: &str,
        config: &RpmxConfig,
    ) -> Option<Self> {
        if !config.security.confirm_third_party_repos {
            return None;
        }
        let lower = source.to_ascii_lowercase();
        if !matches!(lower.as_str(), "copr" | "obs") || repo_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            repo_source: lower,
            repo_id: repo_id.trim().to_owned(),
            package_target: package_target.trim().to_owned(),
        })
    }

    /// Step 1: enable the repository explicitly before package installation.
    #[must_use]
    pub fn op_step_1(&self) -> MutatingOp {
        MutatingOp::SourceAdd {
            name: self.repo_id.clone(),
            uri: None,
        }
    }

    /// Step 2: install the selected package from that repository.
    #[must_use]
    pub fn op_step_2(&self) -> MutatingOp {
        MutatingOp::Install {
            target: self.package_target.clone(),
        }
    }
}

/// Extracts a validated COPR or OBS repository identifier from a [`PackageSummary`] without prose.
#[must_use]
pub fn third_party_repo_id(pkg: &PackageSummary) -> Option<String> {
    match pkg.source.trim().to_ascii_lowercase().as_str() {
        "copr" => {
            let trimmed = pkg.name.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('-')
                || trimmed.contains(char::is_whitespace)
                || trimmed.contains('\0')
            {
                return None;
            }
            let parts: Vec<&str> = trimmed.split('/').collect();
            if !matches!(parts.len(), 2 | 3)
                || parts
                    .iter()
                    .any(|p| p.is_empty() || *p == "." || *p == "..")
            {
                return None;
            }
            Some(trimmed.to_owned())
        }
        "obs" => pkg
            .summary
            .as_deref()
            .and_then(|s| s.strip_prefix("OBS project "))
            .map(str::trim)
            .filter(|p| {
                !p.is_empty()
                    && !p.starts_with('-')
                    && !p.contains(char::is_whitespace)
                    && !p.contains('\0')
            })
            .map(str::to_owned),
        _ => None,
    }
}

/// Computes the deduplicated set of scheduler [`ResourceLock`]s needed to update all supported pending updates.
#[must_use]
pub fn locks_for_updates(updates: &[PackageSummary], cfg: &RpmxConfig) -> Vec<ResourceLock> {
    let mut out = Vec::new();
    for pkg in updates {
        if pkg.source.eq_ignore_ascii_case("tarball") {
            continue;
        }
        for lock in infer_locks_for_action(
            &pkg.source,
            cfg.flatpak_scope_setting,
            cfg.tarball_scope_setting,
            &pkg.name,
        ) {
            if !out.contains(&lock) {
                out.push(lock);
            }
        }
    }
    out
}

/// Preferences dialog top-level pages (`Sources`, `Appearance`, `Updates`, `Advanced`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferencesPageId {
    Sources,
    Appearance,
    UpdatesAndBehavior,
    Advanced,
}

/// Searchable metadata descriptor for every setting in `RpmxConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferenceDescriptor {
    pub key: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub page: PreferencesPageId,
}

/// All documented preferences across the 4 searchable dialog pages.
pub const PREFERENCE_DESCRIPTORS: &[PreferenceDescriptor] = &[
    PreferenceDescriptor {
        key: "sources.enabled",
        title: "Enabled Sources",
        subtitle: "Toggle native, Flatpak, Homebrew, COPR, OBS, AppImage, and tarball backends",
        page: PreferencesPageId::Sources,
    },
    PreferenceDescriptor {
        key: "sources.priority",
        title: "Source Priority Order",
        subtitle: "Resolution precedence when installing or searching across sources",
        page: PreferencesPageId::Sources,
    },
    PreferenceDescriptor {
        key: "flatpak.scope",
        title: "Flatpak Scope",
        subtitle: "Default scope: user, system, or ask on each install",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "tarball.scope",
        title: "Tarball Scope",
        subtitle: "Install prebuilt tarballs to ~/.local (user), /usr/local (system), or ask",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "updates.check_interval",
        title: "Update Check Interval",
        subtitle: "Polling cadence in minutes (0 disables background checks)",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "updates.notifications",
        title: "Update Notifications",
        subtitle: "Desktop notification when updates are found",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "updates.ask_for_reboot",
        title: "Prompt for Reboot",
        subtitle: "Highlight reboot banner after atomic staged updates",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "updates.check_on_startup",
        title: "Check Updates on Launch",
        subtitle: "Refresh updates automatically when GUI opens past metadata TTL",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "updates.ignored",
        title: "Ignored Packages",
        subtitle: "Packages hidden from updates with one-click un-ignore",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "appimage.dir",
        title: "AppImage Folder",
        subtitle: "Custom folder where managed AppImage binaries are stored",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "appimage.desktop_entry",
        title: "AppImage Desktop Entries",
        subtitle: "Create .desktop shortcuts in ~/.local/share/applications",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "appimage.auto_update",
        title: "AppImage Auto-Update",
        subtitle: "Use AppImageUpdate delta updates when available",
        page: PreferencesPageId::UpdatesAndBehavior,
    },
    PreferenceDescriptor {
        key: "ui.startup_tab",
        title: "Startup Tab",
        subtitle: "Default section displayed when opening YAPA",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.color_scheme",
        title: "Color Scheme",
        subtitle: "Follow system appearance or force light/dark Adwaita theme",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.theme",
        title: "Theme",
        subtitle: "Follow host GTK4/Libadwaita theme (System default) or choose a preset (Distro Auto, Cobalt, Sage, Nord, Catppuccin, Sunset, Graphite)",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.surface",
        title: "Surface Style",
        subtitle: "Subtle tonal washes or richer vivid glass/surface tinting",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.accent_color",
        title: "Custom Accent Color",
        subtitle: "Optional #RRGGBB accent color override across buttons and highlights",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.density",
        title: "Layout Density",
        subtitle: "Comfortable Libadwaita rhythm or compact rows",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "ui.browse_suggestions",
        title: "Day-1 Category Suggestions",
        subtitle: "Show local AppStream category chips on Browse before searching",
        page: PreferencesPageId::Appearance,
    },
    PreferenceDescriptor {
        key: "offline",
        title: "Offline Mode",
        subtitle: "Query local metadata caches only without touching network mirrors",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "downloads.parallel",
        title: "Parallel Downloads",
        subtitle: "Concurrent downloads on Fedora dnf/dnf5 and provider searches (1-20)",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "downloads.accelerator",
        title: "Download Accelerator",
        subtitle: "Optional tarball downloader backend (auto, curl, aria2c)",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "downloads.icons",
        title: "Download Remote Icons",
        subtitle: "Allow bounded HTTPS AppStream icon fetching when local icons are absent",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "security.require_sha256",
        title: "Require Tarball SHA256",
        subtitle: "Block prebuilt tarball installations unless a valid 64-hex checksum is given",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "security.confirm_third_party_repos",
        title: "Confirm Third-Party Repos",
        subtitle: "Require two-step confirmation before adding COPR or OBS repositories",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "rollback.auto_snapshot",
        title: "Automatic Snapshots",
        subtitle: "Your distribution controls system snapshots",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "rollback.backup_on_overwrite",
        title: "Back Up Before Removal or Replacement",
        subtitle: "Keep user-installed AppImages, tarballs and GitHub releases for rollback",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "rollback.max_backups",
        title: "Max Rollback Backups",
        subtitle: "Retention count for local rollback backups",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "network.timeout_secs",
        title: "Command Timeout (seconds)",
        subtitle: "Abort hung package subprocesses outside active commit stages",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "cache.ttl_minutes",
        title: "Metadata Cache TTL",
        subtitle: "Minutes before startup updates cache triggers a background refresh",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "logs.retention",
        title: "Diagnostic Log Retention",
        subtitle: "Maximum rotated redacted log files kept in XDG state storage",
        page: PreferencesPageId::Advanced,
    },
    PreferenceDescriptor {
        key: "logs.verbose",
        title: "Verbose Diagnostics",
        subtitle: "Emit backend invocation details into rotated diagnostic logs",
        page: PreferencesPageId::Advanced,
    },
];

/// Filters searchable preferences across all 4 pages by `query`.
#[must_use]
pub fn filter_preferences_entries(query: &str) -> Vec<&'static PreferenceDescriptor> {
    let q = query.trim().to_ascii_lowercase();
    PREFERENCE_DESCRIPTORS
        .iter()
        .filter(|d| {
            q.is_empty()
                || d.key.to_ascii_lowercase().contains(&q)
                || d.title.to_ascii_lowercase().contains(&q)
                || d.subtitle.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

/// Resets one configuration page section to built-in defaults while keeping other sections intact.
pub fn reset_preferences_page(cfg: &mut RpmxConfig, page: PreferencesPageId) {
    let defaults = RpmxConfig::default();
    match page {
        PreferencesPageId::Sources => {
            cfg.priority = defaults.priority;
            cfg.enabled = defaults.enabled;
        }
        PreferencesPageId::Appearance => {
            cfg.ui = defaults.ui;
        }
        PreferencesPageId::UpdatesAndBehavior => {
            cfg.flatpak_scope_setting = defaults.flatpak_scope_setting;
            cfg.flatpak_scope = defaults.flatpak_scope;
            cfg.tarball_scope_setting = defaults.tarball_scope_setting;
            cfg.updates = defaults.updates;
            cfg.appimage = defaults.appimage;
        }
        PreferencesPageId::Advanced => {
            cfg.offline = defaults.offline;
            cfg.downloads = defaults.downloads;
            cfg.network = defaults.network;
            cfg.security = defaults.security;
            cfg.rollback = defaults.rollback;
            cfg.cache_ttl_minutes = defaults.cache_ttl_minutes;
            cfg.logs = defaults.logs;
        }
    }
}

/// Builds a minimal diagnostic snapshot when the user opts out of system/log URL attachment.
#[must_use]
pub fn build_opt_out_report_with_context(
    config: &RpmxConfig,
    log_dir: &Path,
    ctx: &RedactionContext,
) -> DiagnosticReport {
    DiagnosticReport {
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        distro: "omitted (user opted out)".to_owned(),
        package_manager: "omitted".to_owned(),
        upgrade_mode: "omitted".to_owned(),
        is_immutable: false,
        enabled_sources: Vec::new(),
        priority: Vec::new(),
        parallel_downloads: config.downloads.parallel,
        download_accelerator: config.downloads.accelerator.as_str().to_owned(),
        zypp_max_concurrent_connections: None,
        log_dir: redact_text(&log_dir.to_string_lossy(), ctx),
        log_files: Vec::new(),
        recent_logs: Vec::new(),
        redacted_config: "(omitted)".to_owned(),
    }
}

/// Appends scrubbed GUI activity log lines onto `report.recent_logs`, skipping empties and duplicates.
pub fn merge_redacted_activity_logs(
    report: &mut DiagnosticReport,
    activity_logs: &[String],
    ctx: &RedactionContext,
) {
    let mut seen: HashSet<String> = report.recent_logs.iter().cloned().collect();
    for raw in activity_logs {
        if raw.trim().is_empty() {
            continue;
        }
        let redacted = redact_text(raw, ctx).replace(['\r', '\n'], " ");
        let trimmed = redacted.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry = trimmed.to_owned();
        if seen.insert(entry.clone()) {
            report.recent_logs.push(entry);
        }
    }
}

/// Extracts a [`DiagnosticReport`] from `rpmx --output json diagnostics` NDJSON stdout.
///
/// # Errors
/// Returns an error unless one report arrived in a complete, successful query.
pub fn parse_diagnostics_ndjson_output(stdout: &str) -> Result<DiagnosticReport, String> {
    let mut item = None;
    let mut error = None;
    let terminal = read_v1_stdout(stdout.as_bytes(), |env| match env.payload {
        Event::Item { kind, data } if kind == "diagnostics" => {
            if item.replace(data).is_some() {
                error = Some("duplicate diagnostics report".to_owned());
            }
        }
        Event::Error { message, .. } => error = Some(message),
        _ => {}
    });
    if let Some(message) = error {
        return Err(message);
    }
    let mut data = item.ok_or_else(|| "no diagnostics item emitted by rpmx".to_owned())?;
    if terminal != Some(0) {
        return Err("incomplete or inconsistent diagnostics result".to_owned());
    }
    let report = data
        .get_mut("report")
        .ok_or_else(|| "diagnostics item missing report field".to_owned())?;
    serde_json::from_value(report.take())
        .map_err(|e| format!("invalid diagnostics report payload: {e}"))
}

/// Queries host `rpmx --output json diagnostics --tail N` via [`CliBridge`].
///
/// # Errors
/// Returns an error string if the bridge is unavailable, the subprocess fails, or NDJSON parsing fails.
pub fn fetch_host_diagnostics_via_bridge(
    bridge: &CliBridge,
    tail_lines: usize,
) -> Result<DiagnosticReport, String> {
    let tail_str = tail_lines.to_string();
    let inv = bridge
        .invocation(&["diagnostics", "--tail", &tail_str])
        .ok_or_else(|| "host rpmx CLI is unavailable".to_owned())?;
    if inv.program.trim().is_empty()
        || inv.program.starts_with('-')
        || inv.program.chars().any(char::is_control)
    {
        return Err("invalid CLI bridge executable".to_owned());
    }
    // nosemgrep: AIK_Rust-command-injection
    let mut cmd = std::process::Command::new(&inv.program);
    cmd.args(&inv.args);
    for (k, v) in &inv.env {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed spawning {}: {e}", inv.program))?;
    let stdout = std::str::from_utf8(&out.stdout)
        .map_err(|_| "invalid UTF-8 in diagnostics output".to_owned())?;
    if !out.status.success() {
        if let Err(parsed_err) = parse_diagnostics_ndjson_output(stdout)
            && !parsed_err.starts_with("no diagnostics item")
        {
            return Err(parsed_err);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("host diagnostics exited with status {}", out.status)
        } else {
            stderr
        });
    }
    parse_diagnostics_ndjson_output(stdout)
}

/// In-app support/feedback draft state with opt-in redacted diagnostics attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackDraft {
    pub template: IssueTemplate,
    pub attach_diagnostics: bool,
}

impl FeedbackDraft {
    /// Initializes opt-in diagnostics default ON only for `BugReport` and OFF for feedback/features.
    #[must_use]
    pub const fn for_template(template: IssueTemplate) -> Self {
        Self {
            template,
            attach_diagnostics: matches!(template, IssueTemplate::BugReport),
        }
    }

    /// Collects redacted diagnostics (`None` when user opted out) and builds the GitHub URL.
    #[must_use]
    pub fn build_url_and_report(
        &self,
        config: &RpmxConfig,
    ) -> (String, Option<DiagnosticReport>, PathBuf) {
        self.build_url_and_report_with_logs(config, None, &[])
    }

    /// Builds the GitHub issue URL and optional attached report, merging scrubbed GUI activity logs.
    #[must_use]
    pub fn build_url_and_report_with_logs(
        &self,
        config: &RpmxConfig,
        base_report: Option<&DiagnosticReport>,
        activity_logs: &[String],
    ) -> (String, Option<DiagnosticReport>, PathBuf) {
        let logger = DiagnosticLogger::from_env(config.logs.retention);
        let log_dir = logger.dir().to_path_buf();
        let ctx = RedactionContext::from_env();
        let report = if self.attach_diagnostics {
            let mut full = base_report
                .cloned()
                .unwrap_or_else(|| collect_diagnostics(config, &logger, 60));
            merge_redacted_activity_logs(&mut full, activity_logs, &ctx);
            full
        } else {
            build_opt_out_report_with_context(config, &log_dir, &ctx)
        };
        let url = build_github_issue_url(DEFAULT_REPO_URL, self.template, &report);
        (url, self.attach_diagnostics.then_some(report), log_dir)
    }

    /// Always builds the full redacted diagnostic report (for preview/copy/save) regardless of URL toggle.
    #[must_use]
    pub fn build_full_report_with_logs(
        &self,
        config: &RpmxConfig,
        base_report: Option<&DiagnosticReport>,
        activity_logs: &[String],
    ) -> DiagnosticReport {
        let logger = DiagnosticLogger::from_env(config.logs.retention);
        let ctx = RedactionContext::from_env();
        let mut full = base_report
            .cloned()
            .unwrap_or_else(|| collect_diagnostics(config, &logger, 60));
        merge_redacted_activity_logs(&mut full, activity_logs, &ctx);
        full
    }

    /// Exports a redacted Markdown bundle into `dir/rpmx-diagnostics.md` with `0o600` permissions.
    ///
    /// # Errors
    /// Returns an error string if creating the directory or writing the report fails.
    pub fn export_bundle_to_dir(&self, config: &RpmxConfig, dir: &Path) -> Result<PathBuf, String> {
        let logger = DiagnosticLogger::from_env(config.logs.retention);
        let report = collect_diagnostics(config, &logger, 120);
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed creating diagnostics folder {}: {e}", dir.display()))?;
        let path = dir.join("rpmx-diagnostics.md");
        export_report(&path, &report)?;
        Ok(path)
    }

    /// Exports a redacted Markdown bundle to [`local_cache_root`]`/rpmx-diagnostics.md`.
    ///
    /// # Errors
    /// Returns an error string if writing the report fails.
    pub fn export_bundle(&self, config: &RpmxConfig) -> Result<PathBuf, String> {
        self.export_bundle_to_dir(config, &local_cache_root())
    }
}

/// Checks whether updates metadata cache should trigger a startup refresh (`ttl_minutes == 0` disables).
#[must_use]
pub const fn should_refresh_updates_cache(
    last_checked_secs: Option<u64>,
    now_secs: u64,
    ttl_minutes: u32,
) -> bool {
    if ttl_minutes == 0 {
        return false;
    }
    let Some(last) = last_checked_secs else {
        return true;
    };
    now_secs.saturating_sub(last) >= (ttl_minutes as u64).saturating_mul(60)
}

/// Resolves user cache root (`$XDG_CACHE_HOME/rpmx`, `$HOME/.cache/rpmx`, or temp fallback).
#[must_use]
pub fn local_cache_root_with_inputs(xdg_cache_home: Option<&str>, home: Option<&str>) -> PathBuf {
    let base = xdg_cache_home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                home.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(env::temp_dir, |h| PathBuf::from(h).join(".cache"))
            },
            PathBuf::from,
        );
    base.join("rpmx")
}

/// User cache root (`$XDG_CACHE_HOME/rpmx`, `~/.cache/rpmx`, or temp fallback).
#[must_use]
pub fn local_cache_root() -> PathBuf {
    let xdg = env::var("XDG_CACHE_HOME").ok();
    let home = env::var("HOME").ok();
    local_cache_root_with_inputs(xdg.as_deref(), home.as_deref())
}

/// Path to the unprivileged GUI updates-check timestamp marker.
#[must_use]
pub fn updates_cache_marker_path() -> PathBuf {
    local_cache_root().join("updates-check.json")
}

/// Sums regular file sizes under `dir` (bounded to 4 nested levels).
#[must_use]
pub fn measure_cache_bytes_at(dir: &Path) -> u64 {
    fn sum_depth(path: &Path, depth: u8) -> u64 {
        if depth > 4 || !path.is_dir() {
            return 0;
        }
        let Ok(entries) = fs::read_dir(path) else {
            return 0;
        };
        let mut total = 0_u64;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(sum_depth(&p, depth + 1));
            } else if let Ok(meta) = p.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
        total
    }
    sum_depth(dir, 0)
}

/// Measures current user GUI cache size in bytes under [`local_cache_root`].
#[must_use]
pub fn measure_local_cache_bytes() -> u64 {
    measure_cache_bytes_at(&local_cache_root())
}

/// Clears updates timestamp markers and downloaded icon caches under `dir`.
///
/// # Errors
/// Returns an error string if removing a cached file or directory fails.
pub fn clear_local_caches_at(dir: &Path) -> Result<(), String> {
    let marker = dir.join("updates-check.json");
    if marker.exists() {
        fs::remove_file(&marker)
            .map_err(|e| format!("failed removing {}: {e}", marker.display()))?;
    }
    let icons = dir.join("icons");
    if icons.exists() {
        fs::remove_dir_all(&icons)
            .map_err(|e| format!("failed clearing {}: {e}", icons.display()))?;
    }
    Ok(())
}

/// Clears GUI update timestamp markers and icon caches under [`local_cache_root`].
///
/// # Errors
/// Returns an error string if cache removal fails.
pub fn clear_local_caches() -> Result<(), String> {
    clear_local_caches_at(&local_cache_root())
}

/// Formats byte size into a compact human-readable string (`B`, `KB`, `MB`).
#[must_use]
pub fn format_bytes_human(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        let tenths = (bytes * 10) / (1024 * 1024);
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

/// Reads the last updates-check Unix timestamp from cache at `cache_root`, returning `None` if absent.
#[must_use]
pub fn read_updates_cache_timestamp_at(cache_root: &Path) -> Option<u64> {
    let content = fs::read_to_string(cache_root.join("updates-check.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&content).ok()?;
    val["last_checked_secs"].as_u64()
}

/// Reads the last updates-check Unix timestamp from cache, returning `None` if absent.
#[must_use]
pub fn read_updates_cache_timestamp() -> Option<u64> {
    read_updates_cache_timestamp_at(&local_cache_root())
}

/// Writes the current updates-check timestamp to cache cleanly at `cache_root`.
pub fn record_updates_cache_now_at(cache_root: &Path) {
    let path = cache_root.join("updates-check.json");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = format!("{{\"last_checked_secs\":{}}}\n", unix_now_secs());
    let _ = fs::write(path, payload);
}

/// Writes the current updates-check timestamp to cache cleanly.
pub fn record_updates_cache_now() {
    record_updates_cache_now_at(&local_cache_root());
}

/// Renders lightweight opt-in `systemd --user` unit and timer contents for `/usr/bin/rpmx-gui`.
#[must_use]
pub fn render_systemd_user_units(interval_minutes: u32) -> (String, String) {
    crate::systemd::render_systemd_units("/usr/bin/rpmx-gui --check-updates", interval_minutes)
}

/// Returns a plain-English status label for [`TaskState`] without Rust debug formatting.
#[must_use]
pub const fn format_task_state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "Queued",
        TaskState::ValidatingPlan => "Preparing plan",
        TaskState::AwaitingConfirmation => "Waiting for confirmation",
        TaskState::AwaitingAuthorization => "Waiting for administrator permission",
        TaskState::Running => "Running",
        TaskState::RunningNonInterruptible => "Committing changes",
        TaskState::Cancelling => "Cancelling",
        TaskState::Succeeded => "Completed",
        TaskState::RebootRequired => "Restart required",
        TaskState::Cancelled => "Cancelled",
        TaskState::ElevationDenied => "Authorization cancelled",
        TaskState::Failed => "Failed",
    }
}

/// Resolves the owning provider ID of a [`RepoSource`], falling back cleanly for legacy `v1` payloads.
#[must_use]
pub fn source_provider_id(src: &RepoSource) -> &str {
    if let Some(ref p) = src.source {
        return p.as_str();
    }
    if src.id == "appimage-user" {
        "appimage"
    } else if src.id.starts_with("tarball-") {
        "tarball"
    } else {
        "native"
    }
}

/// Returns `true` for repository/remote sources supporting disable or removal actions.
#[must_use]
pub fn source_supports_toggle(src: &RepoSource) -> bool {
    matches!(
        source_provider_id(src),
        "native" | "flatpak" | "copr" | "obs"
    )
}

/// Human-friendly badge label for a package/source provider ID.
#[must_use]
pub fn source_badge_label(source: &str) -> &'static str {
    match source.trim().to_ascii_lowercase().as_str() {
        "native" | "dnf" | "dnf5" | "rpm-ostree" | "zypper" | "transactional-update" => "Native",
        "flatpak" => "Flatpak",
        "homebrew" | "brew" => "Homebrew",
        "copr" => "COPR",
        "obs" => "OBS",
        "appimage" => "AppImage",
        "tarball" => "Tarball",
        "cargo-binstall" => "Cargo",
        "github-releases" => "GitHub",
        "mixed" => "Multiple Sources",
        _ => "Source",
    }
}

/// Normalized CSS class suffix (`rpmx-src-*`) for non-clickable source pills.
#[must_use]
pub fn source_css_class(source: &str) -> &'static str {
    match source.trim().to_ascii_lowercase().as_str() {
        "native" | "dnf" | "dnf5" | "rpm-ostree" | "zypper" | "transactional-update" => {
            "rpmx-src-native"
        }
        "flatpak" => "rpmx-src-flatpak",
        "homebrew" | "brew" => "rpmx-src-homebrew",
        "copr" => "rpmx-src-copr",
        "obs" => "rpmx-src-obs",
        "appimage" => "rpmx-src-appimage",
        "cargo-binstall" => "rpmx-src-cargo-binstall",
        "github-releases" => "rpmx-src-github-releases",
        _ => "rpmx-src-tarball",
    }
}

/// Distinct GNOME symbolic icon name used when a package or source has no `AppStream` icon.
#[must_use]
pub fn source_icon_name(source: &str) -> &'static str {
    match source.trim().to_ascii_lowercase().as_str() {
        "flatpak" => "application-x-addon-symbolic",
        "copr" => "software-install-symbolic",
        "obs" => "network-server-symbolic",
        "appimage" => "application-x-executable-symbolic",
        "tarball" => "package-x-generic-symbolic",
        "homebrew" | "brew" | "cargo-binstall" => "utilities-terminal-symbolic",
        "github-releases" => "folder-download-symbolic",
        _ => "system-software-install-symbolic",
    }
}

/// Human-friendly badge label shown only for packages verified by upstream metadata.
#[must_use]
pub const fn verification_badge_label(verified: Option<bool>) -> Option<&'static str> {
    match verified {
        Some(true) => Some("Verified"),
        Some(false) | None => None,
    }
}

/// Descriptive verification provenance text shown in package details and tooltips.
#[must_use]
pub const fn verification_detail_text(verified: Option<bool>) -> &'static str {
    match verified {
        Some(true) => "Verified publisher or official distribution repository",
        Some(false) => "Unverified or third-party source",
        None => "Unavailable (offline or missing metadata)",
    }
}

/// Appends `package` to `updates.ignored` case-insensitively, returning `true` if newly added.
pub fn ignore_update_package(cfg: &mut RpmxConfig, package: &str) -> bool {
    let trimmed = package.trim();
    if trimmed.is_empty()
        || cfg
            .updates
            .ignored
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    cfg.updates.ignored.push(trimmed.to_owned());
    true
}

/// Removes `package` from `updates.ignored` case-insensitively, returning `true` if removed.
pub fn unignore_update_package(cfg: &mut RpmxConfig, package: &str) -> bool {
    let trimmed = package.trim();
    if trimmed.is_empty() {
        return false;
    }
    let before = cfg.updates.ignored.len();
    cfg.updates
        .ignored
        .retain(|existing| !existing.eq_ignore_ascii_case(trimmed));
    cfg.updates.ignored.len() != before
}

/// Enables or disables a package provider inside `cfg.enabled`, returning `true` if mutated.
pub fn toggle_enabled_source(cfg: &mut RpmxConfig, source_id: &str, enable: bool) -> bool {
    let trimmed = source_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if enable {
        if cfg.is_enabled(trimmed) {
            return false;
        }
        cfg.enabled.push(trimmed.to_ascii_lowercase());
        true
    } else {
        let before = cfg.enabled.len();
        cfg.enabled.retain(|s| !s.eq_ignore_ascii_case(trimmed));
        cfg.enabled.len() != before
    }
}

fn filter_and_sort_packages(
    items: &[PackageSummary],
    filter: &str,
    sort: PackageSortOrder,
    ignored: &[String],
) -> Vec<PackageSummary> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut out: Vec<PackageSummary> = items
        .iter()
        .filter(|pkg| {
            let is_ignored = ignored
                .iter()
                .any(|ign| ign.eq_ignore_ascii_case(&pkg.name));
            if is_ignored {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            pkg.name.to_ascii_lowercase().contains(&needle)
                || pkg.source.to_ascii_lowercase().contains(&needle)
                || pkg
                    .summary
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
        })
        .cloned()
        .collect();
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
    out
}

/// Shifts a priority item at `index` up (`delta = -1`) or down (`delta = 1`).
pub fn move_source_priority(cfg: &mut RpmxConfig, index: usize, delta: isize) -> bool {
    let Some(target_idx) = index.checked_add_signed(delta) else {
        return false;
    };
    if index >= cfg.priority.len() || target_idx >= cfg.priority.len() || index == target_idx {
        return false;
    }
    cfg.priority.swap(index, target_idx);
    true
}

const fn total_pages_for(len: usize) -> usize {
    if len == 0 {
        0
    } else {
        len.div_ceil(BROWSE_PAGE_SIZE)
    }
}

fn clamp_page_for(len: usize, page: usize) -> usize {
    page.min(len.saturating_sub(1) / BROWSE_PAGE_SIZE)
}

fn slice_page_items<T>(items: &[T], page: usize) -> &[T] {
    let start = page.saturating_mul(BROWSE_PAGE_SIZE);
    if start >= items.len() {
        return &[];
    }
    let end = (start + BROWSE_PAGE_SIZE).min(items.len());
    &items[start..end]
}

/// Pure-Rust view-model driving `rpmx-gui` screens and headless regression tests.
#[allow(clippy::struct_excessive_bools)]
pub struct GuiModel {
    config: RpmxConfig,
    bridge: CliBridge,
    tab: ViewTab,
    layout: LayoutMode,
    stat_strip_compact: bool,
    package_row_compact: bool,
    banner: UiBanner,
    distro: Option<DistroInfo>,
    catalog: AppStreamCatalog,
    active_browse_task: Option<TaskId>,
    active_installed_task: Option<TaskId>,
    active_updates_task: Option<TaskId>,
    active_sources_task: Option<TaskId>,
    active_history_task: Option<TaskId>,
    active_detect_task: Option<TaskId>,
    known_query_tasks: HashSet<TaskId>,
    browse_loading: bool,
    installed_loading: bool,
    updates_loading: bool,
    sources_loading: bool,
    history_loading: bool,
    installed_queried: bool,
    updates_queried: bool,
    sources_queried: bool,
    history_queried: bool,
    browse_error: Option<String>,
    installed_error: Option<String>,
    updates_error: Option<String>,
    sources_error: Option<String>,
    history_error: Option<String>,
    last_browse_query: Option<String>,
    last_browse_provides: bool,
    last_browse_source: Option<String>,
    active_browse_category: Option<String>,
    browse_has_searched: bool,
    browse_items: Vec<PackageSummary>,
    browse_page: usize,
    raw_installed_items: Vec<PackageSummary>,
    installed_items: Vec<PackageSummary>,
    installed_meta: Option<InstalledMeta>,
    installed_chip: InstalledFilterChip,
    installed_select_mode: bool,
    installed_selected: HashSet<BatchSelectionTarget>,
    installed_filter: String,
    installed_sort: PackageSortOrder,
    installed_page: usize,
    raw_updates_items: Vec<PackageSummary>,
    updates_items: Vec<PackageSummary>,
    updates_filter: String,
    updates_sort: PackageSortOrder,
    updates_page: usize,
    transient_offline: bool,
    sources_items: Vec<RepoSource>,
    history_items: Vec<HistoryRecord>,
    latest_progress: HashMap<TaskId, (String, Option<f32>, bool)>,
    activity_logs: VecDeque<String>,
    pending_confirmations: VecDeque<ConfirmationDraft>,
    explicit_scope_tasks: HashSet<TaskId>,
    pending_two_steps: HashMap<TaskId, TwoStepRepoTrust>,
    ready_two_steps: HashMap<TaskId, TwoStepRepoTrust>,
}

impl GuiModel {
    /// Creates an initial view-model from loaded `config` and host `bridge`.
    #[must_use]
    pub fn new(config: RpmxConfig, bridge: CliBridge) -> Self {
        Self::new_with_startup(config, bridge, None, false)
    }

    /// Creates an initial view-model applying optional CLI startup tab and transient offline flags.
    #[must_use]
    pub fn new_with_startup(
        config: RpmxConfig,
        bridge: CliBridge,
        tab_override: Option<ViewTab>,
        force_offline: bool,
    ) -> Self {
        let initial_tab =
            tab_override.unwrap_or_else(|| startup_tab_to_view(config.ui.startup_tab));
        let banner = if !bridge.is_ready() {
            UiBanner::MissingHostCli
        } else if config.offline || force_offline {
            UiBanner::Offline
        } else {
            UiBanner::None
        };
        Self {
            config,
            bridge,
            tab: initial_tab,
            layout: LayoutMode::Desktop,
            stat_strip_compact: false,
            package_row_compact: false,
            banner,
            distro: None,
            catalog: AppStreamCatalog::default(),
            active_browse_task: None,
            active_installed_task: None,
            active_updates_task: None,
            active_sources_task: None,
            active_history_task: None,
            active_detect_task: None,
            known_query_tasks: HashSet::new(),
            browse_loading: false,
            installed_loading: false,
            updates_loading: false,
            sources_loading: false,
            history_loading: false,
            installed_queried: false,
            updates_queried: false,
            sources_queried: false,
            history_queried: false,
            browse_error: None,
            installed_error: None,
            updates_error: None,
            sources_error: None,
            history_error: None,
            last_browse_query: None,
            last_browse_provides: false,
            last_browse_source: None,
            active_browse_category: None,
            browse_has_searched: false,
            browse_items: Vec::new(),
            browse_page: 0,
            raw_installed_items: Vec::new(),
            installed_items: Vec::new(),
            installed_meta: None,
            installed_chip: InstalledFilterChip::UserInstalled,
            installed_select_mode: false,
            installed_selected: HashSet::new(),
            installed_filter: String::new(),
            installed_sort: PackageSortOrder::NameAsc,
            installed_page: 0,
            raw_updates_items: Vec::new(),
            updates_items: Vec::new(),
            updates_filter: String::new(),
            updates_sort: PackageSortOrder::NameAsc,
            updates_page: 0,
            transient_offline: force_offline,
            sources_items: Vec::new(),
            history_items: Vec::new(),
            latest_progress: HashMap::new(),
            activity_logs: VecDeque::with_capacity(MAX_ACTIVITY_LOG_LINES),
            pending_confirmations: VecDeque::new(),
            explicit_scope_tasks: HashSet::new(),
            pending_two_steps: HashMap::new(),
            ready_two_steps: HashMap::new(),
        }
    }

    /// Sets preloaded offline `AppStream` catalog metadata.
    pub fn set_catalog(&mut self, catalog: AppStreamCatalog) {
        self.catalog = catalog;
        if !self.raw_installed_items.is_empty() {
            self.rebuild_installed_view();
        }
    }

    /// Returns the loaded offline `AppStream` catalog.
    #[must_use]
    pub const fn catalog(&self) -> &AppStreamCatalog {
        &self.catalog
    }

    /// Returns a shared reference to the current [`RpmxConfig`].
    #[must_use]
    pub const fn config(&self) -> &RpmxConfig {
        &self.config
    }

    /// Returns a mutable reference to the current [`RpmxConfig`].
    pub const fn config_mut(&mut self) -> &mut RpmxConfig {
        &mut self.config
    }

    /// Returns the resolved host CLI bridge strategy.
    #[must_use]
    pub const fn bridge(&self) -> &CliBridge {
        &self.bridge
    }

    /// Returns the active top-level [`UiBanner`] state.
    #[must_use]
    pub const fn banner(&self) -> &UiBanner {
        &self.banner
    }

    /// Dismisses transient error/info banners while preserving host CLI or offline banners.
    pub fn dismiss_banner(&mut self) {
        self.banner = if !self.bridge.is_ready() {
            UiBanner::MissingHostCli
        } else if self.config.offline || self.transient_offline {
            UiBanner::Offline
        } else {
            UiBanner::None
        };
    }

    /// Returns whether offline behavior is active via config or `--offline` launch flag.
    #[must_use]
    pub const fn is_effective_offline(&self) -> bool {
        self.config.offline || self.transient_offline
    }

    /// Returns whether transient `--offline` mode is active without being persisted in config.
    #[must_use]
    pub const fn is_transient_offline(&self) -> bool {
        self.transient_offline && !self.config.offline
    }

    /// Clears transient `--offline` mode for this session and updates the banner.
    pub fn clear_transient_offline(&mut self) {
        self.transient_offline = false;
        let _ = fs::remove_file(local_cache_root().join("transient-offline-config.toml"));
        self.dismiss_banner();
    }

    /// Builds a JSON-streaming [`CommandInvocation`], attaching a transient offline config when effective offline is active.
    #[must_use]
    pub fn invocation(&self, cli_args: &[&str]) -> Option<CommandInvocation> {
        self.invocation_with_cache_root(cli_args, &local_cache_root())
    }

    /// Builds a JSON-streaming [`CommandInvocation`] from owned strings, attaching a transient offline config when effective offline is active.
    #[must_use]
    pub fn invocation_strings(&self, cli_args: &[String]) -> Option<CommandInvocation> {
        self.invocation_strings_with_cache_root(cli_args, &local_cache_root())
    }

    /// Testable [`GuiModel::invocation`] writing any transient offline config under `cache_root`.
    #[must_use]
    pub fn invocation_with_cache_root(
        &self,
        cli_args: &[&str],
        cache_root: &Path,
    ) -> Option<CommandInvocation> {
        let owned: Vec<String> = cli_args.iter().map(|s| (*s).to_owned()).collect();
        self.invocation_strings_with_cache_root(&owned, cache_root)
    }

    /// Testable [`GuiModel::invocation_strings`] writing any transient offline config under `cache_root`.
    #[must_use]
    pub fn invocation_strings_with_cache_root(
        &self,
        cli_args: &[String],
        cache_root: &Path,
    ) -> Option<CommandInvocation> {
        let mut inv = self.bridge.invocation_strings(cli_args)?;
        if self.is_effective_offline() {
            // shortcut: propagates transient offline via RPMX_CONFIG file in user cache; switch to CLI --offline flag once rpmx CLI adds global --offline.
            let mut tmp = self.config.clone();
            tmp.offline = true;
            let path = cache_root.join("transient-offline-config.toml");
            if tmp.save_to(&path).is_ok() {
                let path_str = path.to_string_lossy().into_owned();
                match self.bridge {
                    CliBridge::Direct { .. } => {
                        inv.env.retain(|(k, _)| k != "RPMX_CONFIG");
                        inv.env.push(("RPMX_CONFIG".to_owned(), path_str));
                    }
                    CliBridge::FlatpakHost => {
                        let env_arg = format!("--env=RPMX_CONFIG={path_str}");
                        let pos = inv.args.iter().position(|a| a == "rpmx").unwrap_or(1);
                        inv.args.insert(pos, env_arg);
                    }
                    CliBridge::MissingHostCli => {}
                }
            }
        }
        Some(inv)
    }

    /// Sets an explicit error banner without overwriting higher-priority host CLI errors.
    pub fn set_error_banner(&mut self, code: &str, message: &str, hint: Option<String>) {
        self.banner = UiBanner::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            hint,
        };
    }

    /// Returns the currently selected navigation tab.
    #[must_use]
    pub const fn tab(&self) -> ViewTab {
        self.tab
    }

    /// Switches the active navigation tab.
    pub fn set_tab(&mut self, tab: ViewTab) {
        self.tab = tab;
    }

    /// Returns the current responsive [`LayoutMode`].
    #[must_use]
    pub const fn layout(&self) -> LayoutMode {
        self.layout
    }

    /// Recomputes layout, compact stat-strip, and compact package-row state for `width_px`.
    pub fn set_width(&mut self, width_px: i32) {
        self.layout = LayoutMode::for_width(width_px);
        self.stat_strip_compact = width_px <= 960;
        self.package_row_compact = width_px < 600;
    }

    /// Updates only the sidebar collapse layout mode, leaving `stat_strip_compact`
    /// under the exclusive control of `bp_probe_bin` / `StatStripCompact`.
    pub const fn set_layout_collapsed(&mut self, collapsed: bool) {
        self.layout = if collapsed {
            LayoutMode::Compact
        } else {
            LayoutMode::Desktop
        };
    }

    /// Returns whether the dashboard stat strip should render in compact mode.
    #[must_use]
    pub const fn is_stat_strip_compact(&self) -> bool {
        matches!(self.layout, LayoutMode::Compact) || self.stat_strip_compact
    }

    /// Sets whether the dashboard stat strip uses compact mode.
    pub fn set_stat_strip_compact(&mut self, compact: bool) {
        self.stat_strip_compact = compact;
    }

    /// Sets whether package rows use compact inline metadata layout.
    pub fn set_package_row_compact(&mut self, compact: bool) {
        self.package_row_compact = compact;
    }

    /// Returns whether package rows should render in compact inline metadata mode.
    #[must_use]
    pub const fn is_package_row_compact(&self) -> bool {
        matches!(self.layout, LayoutMode::Compact) || self.package_row_compact
    }

    /// Returns whether the active tab is currently loading data.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        match self.tab {
            ViewTab::Browse => self.browse_loading,
            ViewTab::Installed => self.installed_loading,
            ViewTab::Updates => self.updates_loading,
            ViewTab::Sources => self.sources_loading,
            ViewTab::Activity => self.history_loading,
            ViewTab::Dashboard => false,
        }
    }

    /// Updates the loading flag for the currently active tab.
    pub fn set_loading(&mut self, loading: bool) {
        match self.tab {
            ViewTab::Browse => self.browse_loading = loading,
            ViewTab::Installed => self.installed_loading = loading,
            ViewTab::Updates => self.updates_loading = loading,
            ViewTab::Sources => self.sources_loading = loading,
            ViewTab::Activity => self.history_loading = loading,
            ViewTab::Dashboard => {}
        }
    }

    /// Returns whether a Browse search is currently running.
    #[must_use]
    pub const fn is_browse_loading(&self) -> bool {
        self.browse_loading
    }

    /// Returns whether the Installed list query is currently running.
    #[must_use]
    pub const fn is_installed_loading(&self) -> bool {
        self.installed_loading
    }

    /// Returns whether the Updates list query is currently running.
    #[must_use]
    pub const fn is_updates_loading(&self) -> bool {
        self.updates_loading
    }

    /// Returns whether the Sources list query is currently running.
    #[must_use]
    pub const fn is_sources_loading(&self) -> bool {
        self.sources_loading
    }

    /// Returns whether the Activity history query is currently running.
    #[must_use]
    pub const fn is_history_loading(&self) -> bool {
        self.history_loading
    }

    /// Returns whether Installed packages have been queried at least once.
    #[must_use]
    pub const fn has_queried_installed(&self) -> bool {
        self.installed_queried
    }

    /// Returns whether pending Updates have been queried at least once.
    #[must_use]
    pub const fn has_queried_updates(&self) -> bool {
        self.updates_queried
    }

    /// Returns whether configured Sources have been queried at least once.
    #[must_use]
    pub const fn has_queried_sources(&self) -> bool {
        self.sources_queried
    }

    /// Returns whether Activity history has been queried at least once.
    #[must_use]
    pub const fn has_queried_history(&self) -> bool {
        self.history_queried
    }

    /// Returns the most recent Browse error message, if any.
    #[must_use]
    pub fn browse_error(&self) -> Option<&str> {
        self.browse_error.as_deref()
    }

    /// Returns the most recent Installed query error message, if any.
    #[must_use]
    pub fn installed_error(&self) -> Option<&str> {
        self.installed_error.as_deref()
    }

    /// Returns the most recent Updates query error message, if any.
    #[must_use]
    pub fn updates_error(&self) -> Option<&str> {
        self.updates_error.as_deref()
    }

    /// Returns the most recent Sources query error message, if any.
    #[must_use]
    pub fn sources_error(&self) -> Option<&str> {
        self.sources_error.as_deref()
    }

    /// Returns the most recent Activity history error message, if any.
    #[must_use]
    pub fn history_error(&self) -> Option<&str> {
        self.history_error.as_deref()
    }

    /// Applies an updated [`RpmxConfig`], rebuilding filtered views and banner state.
    pub fn apply_config(&mut self, config: RpmxConfig) {
        self.config = config;
        self.rebuild_updates_view();
        if !self.bridge.is_ready() {
            self.banner = UiBanner::MissingHostCli;
        } else if self.config.offline || self.transient_offline {
            self.banner = UiBanner::Offline;
        } else if matches!(self.banner, UiBanner::Offline)
            || (!self.config.updates.ask_for_reboot
                && matches!(self.banner, UiBanner::RebootRequired { .. }))
        {
            self.banner = UiBanner::None;
        }
    }

    /// Starts a standard Browse search for `query` tracked under `id`.
    pub fn begin_browse_search(&mut self, query: &str, id: Option<TaskId>) {
        self.begin_browse_search_with_opts(query, false, None, id);
    }

    /// Starts a Browse search with explicit `provides` and `source` filter options.
    pub fn begin_browse_search_with_opts(
        &mut self,
        query: &str,
        provides: bool,
        source: Option<String>,
        id: Option<TaskId>,
    ) {
        self.active_browse_category = None;
        self.last_browse_query = Some(query.trim().to_owned());
        self.last_browse_provides = provides;
        self.last_browse_source = source;
        self.browse_has_searched = true;
        self.browse_error = None;
        self.set_active_browse_task(id);
    }

    /// Clears the current Browse query, filters, errors, and results.
    pub fn clear_browse_search(&mut self) {
        self.active_browse_category = None;
        self.last_browse_query = None;
        self.last_browse_provides = false;
        self.last_browse_source = None;
        self.browse_has_searched = false;
        self.browse_error = None;
        self.browse_items.clear();
        self.browse_page = 0;
        self.browse_loading = false;
        self.active_browse_task = None;
    }

    /// Populates Browse locally from `AppStreamCatalog` items matching `category`.
    pub fn select_browse_category(&mut self, category: &str) {
        let cat_clean = category.trim();
        let installed_names: HashSet<String> = self
            .raw_installed_items
            .iter()
            .map(|p| p.name.to_ascii_lowercase())
            .collect();
        self.active_browse_task = None;
        self.active_browse_category = Some(cat_clean.to_owned());
        self.last_browse_query = Some(format!("Category: {cat_clean}"));
        self.last_browse_provides = false;
        self.last_browse_source = None;
        self.browse_has_searched = true;
        self.browse_error = None;
        self.browse_loading = false;
        self.browse_page = 0;
        self.browse_items = self
            .catalog
            .components_in_category(cat_clean)
            .into_iter()
            .map(|comp| {
                let target = comp.pkgname.clone().unwrap_or_else(|| comp.id.clone());
                let is_inst = installed_names.contains(&target.to_ascii_lowercase())
                    || installed_names.contains(&comp.id.to_ascii_lowercase());
                let has_pkgname = comp
                    .pkgname
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty());
                let source = if has_pkgname || !comp.id.contains('.') {
                    "native"
                } else {
                    "flatpak"
                }
                .to_owned();
                PackageSummary {
                    name: target,
                    version: None,
                    source,
                    installed: is_inst,
                    summary: comp.summary.clone(),
                    verified: None,
                    scope: None,
                }
            })
            .collect();
    }

    /// Returns whether at least one Browse search or category filter has been executed.
    #[must_use]
    pub const fn browse_has_searched(&self) -> bool {
        self.browse_has_searched
    }

    /// Returns the most recent Browse search query string, if any.
    #[must_use]
    pub fn last_browse_query(&self) -> Option<&str> {
        self.last_browse_query.as_deref()
    }

    /// Returns whether the last Browse search used `--provides`.
    #[must_use]
    pub const fn last_browse_provides(&self) -> bool {
        self.last_browse_provides
    }

    /// Returns the source filter applied to the last Browse search, if any.
    #[must_use]
    pub fn last_browse_source(&self) -> Option<&str> {
        self.last_browse_source.as_deref()
    }

    /// Returns the currently selected local `AppStream` category, if any.
    #[must_use]
    pub fn active_browse_category(&self) -> Option<&str> {
        self.active_browse_category.as_deref()
    }

    /// Returns the active Browse scheduler task ID, if any.
    #[must_use]
    pub const fn active_browse_task(&self) -> Option<TaskId> {
        self.active_browse_task
    }

    /// Sets the active Browse task ID and resets Browse state when starting a new task.
    pub fn set_active_browse_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_browse_task = id;
        self.browse_loading = id.is_some();
        if id.is_some() {
            self.browse_error = None;
            self.browse_items.clear();
            self.browse_page = 0;
        }
    }

    /// Sets the active Installed query task ID and resets list state when starting a new task.
    pub fn set_active_installed_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_installed_task = id;
        self.installed_loading = id.is_some();
        if id.is_some() {
            self.installed_error = None;
            self.installed_queried = false;
            self.raw_installed_items.clear();
            self.installed_items.clear();
            self.installed_meta = None;
            self.installed_page = 0;
        }
    }

    /// Sets the active Updates query task ID and resets list state when starting a new task.
    pub fn set_active_updates_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_updates_task = id;
        self.updates_loading = id.is_some();
        if id.is_some() {
            self.updates_error = None;
            self.updates_queried = false;
            self.raw_updates_items.clear();
            self.updates_items.clear();
            self.updates_page = 0;
        }
    }

    /// Sets the active Sources query task ID and resets source state when starting a new task.
    pub fn set_active_sources_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_sources_task = id;
        self.sources_loading = id.is_some();
        if id.is_some() {
            self.sources_error = None;
            self.sources_queried = false;
            self.sources_items.clear();
        }
    }

    /// Sets the active Activity history task ID and resets history state when starting a new task.
    pub fn set_active_history_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_history_task = id;
        self.history_loading = id.is_some();
        if id.is_some() {
            self.history_error = None;
            self.history_queried = false;
            self.history_items.clear();
        }
    }

    /// Sets the active distro-detection scheduler task ID.
    pub fn set_active_detect_task(&mut self, id: Option<TaskId>) {
        if let Some(tid) = id {
            self.known_query_tasks.insert(tid);
        }
        self.active_detect_task = id;
    }

    /// Returns the total number of Browse result items.
    #[must_use]
    pub const fn browse_total_items(&self) -> usize {
        self.browse_items.len()
    }

    /// Returns the current zero-based Browse page index.
    #[must_use]
    pub const fn browse_page(&self) -> usize {
        self.browse_page
    }

    /// Returns the total number of Browse result pages.
    #[must_use]
    pub const fn browse_total_pages(&self) -> usize {
        total_pages_for(self.browse_items.len())
    }

    /// Returns the slice of Browse items visible on the current page.
    #[must_use]
    pub fn browse_visible_page(&self) -> &[PackageSummary] {
        slice_page_items(&self.browse_items, self.browse_page)
    }

    /// Clamps and updates the active Browse page index.
    pub fn set_browse_page(&mut self, page: usize) {
        self.browse_page = clamp_page_for(self.browse_items.len(), page);
    }

    /// Returns the filtered and sorted Installed package list.
    #[must_use]
    pub fn installed_items(&self) -> &[PackageSummary] {
        &self.installed_items
    }

    /// Returns the current zero-based Installed page index.
    #[must_use]
    pub const fn installed_page(&self) -> usize {
        self.installed_page
    }

    /// Returns the total number of Installed pages.
    #[must_use]
    pub const fn installed_total_pages(&self) -> usize {
        total_pages_for(self.installed_items.len())
    }

    /// Returns the slice of Installed items visible on the current page.
    #[must_use]
    pub fn installed_visible_page(&self) -> &[PackageSummary] {
        slice_page_items(&self.installed_items, self.installed_page)
    }

    /// Clamps and updates the active Installed page index.
    pub fn set_installed_page(&mut self, page: usize) {
        self.installed_page = clamp_page_for(self.installed_items.len(), page);
    }

    /// Returns the filtered and sorted pending Updates list.
    #[must_use]
    pub fn updates_items(&self) -> &[PackageSummary] {
        &self.updates_items
    }

    /// Returns the current zero-based Updates page index.
    #[must_use]
    pub const fn updates_page(&self) -> usize {
        self.updates_page
    }

    /// Returns the total number of Updates pages.
    #[must_use]
    pub const fn updates_total_pages(&self) -> usize {
        total_pages_for(self.updates_items.len())
    }

    /// Returns the slice of Updates items visible on the current page.
    #[must_use]
    pub fn updates_visible_page(&self) -> &[PackageSummary] {
        slice_page_items(&self.updates_items, self.updates_page)
    }

    /// Clamps and updates the active Updates page index.
    pub fn set_updates_page(&mut self, page: usize) {
        self.updates_page = clamp_page_for(self.updates_items.len(), page);
    }

    /// Rebuilds the Updates view after ignoring `package`.
    pub fn drop_ignored_update(&mut self, package: &str) {
        let _ = package;
        self.rebuild_updates_view();
    }

    fn rebuild_installed_view(&mut self) {
        self.installed_items = installed_state::filter_installed_packages(
            &self.raw_installed_items,
            &installed_state::InstalledFilterQuery {
                chip: self.installed_chip,
                meta: self.installed_meta.as_ref(),
                catalog: &self.catalog,
                text: &self.installed_filter,
                sort: self.installed_sort,
            },
        );
        self.installed_page = clamp_page_for(self.installed_items.len(), self.installed_page);
        if !self.installed_loading {
            self.prune_installed_selection();
        }
    }

    fn prune_installed_selection(&mut self) {
        if self.installed_selected.is_empty() {
            return;
        }
        let meta = self.installed_meta.as_ref();
        let eligible: HashSet<BatchSelectionTarget> = self
            .installed_items
            .iter()
            .filter(|pkg| is_batch_selectable(pkg, meta))
            .map(BatchSelectionTarget::from_package)
            .collect();
        self.installed_selected.retain(|k| eligible.contains(k));
    }

    /// Returns parsed `installed-meta` host metadata when received from `rpmx list --installed --include-meta`.
    #[must_use]
    pub const fn installed_meta(&self) -> Option<&InstalledMeta> {
        self.installed_meta.as_ref()
    }

    /// Returns the active [`InstalledFilterChip`] on the `Installed` view.
    #[must_use]
    pub const fn installed_chip(&self) -> InstalledFilterChip {
        self.installed_chip
    }

    /// Updates the active [`InstalledFilterChip`] and rebuilds the `Installed` view.
    pub fn set_installed_chip(&mut self, chip: InstalledFilterChip) {
        self.installed_chip = chip;
        self.installed_page = 0;
        self.rebuild_installed_view();
    }

    /// Returns whether opt-in `Select` batch removal mode is active on `Installed`.
    #[must_use]
    pub const fn is_installed_select_mode(&self) -> bool {
        self.installed_select_mode
    }

    /// Enables or disables opt-in `Select` batch removal mode, clearing selections when turned off.
    pub fn set_installed_select_mode(&mut self, active: bool) {
        self.installed_select_mode = active;
        if !active {
            self.installed_selected.clear();
        }
    }

    /// Returns `true` when `pkg` is currently checked in batch selection mode.
    #[must_use]
    pub fn is_installed_pkg_selected(&self, pkg: &PackageSummary) -> bool {
        self.installed_selected
            .contains(&BatchSelectionTarget::from_package(pkg))
    }

    /// Marks `task_id` as already explicitly scoped (`--target-spec`), suppressing confirmation scope overrides.
    pub fn mark_explicit_scope_task(&mut self, task_id: TaskId) {
        self.explicit_scope_tasks.insert(task_id);
    }

    /// Updates batch selection state for `target`, ignoring ineligible packages.
    pub fn set_installed_pkg_selected(&mut self, target: &BatchSelectionTarget, selected: bool) {
        if !selected {
            self.installed_selected.remove(target);
            return;
        }
        let meta = self.installed_meta.as_ref();
        let eligible = self.installed_items.iter().any(|pkg| {
            BatchSelectionTarget::from_package(pkg) == *target && is_batch_selectable(pkg, meta)
        });
        if eligible {
            self.installed_selected.insert(target.clone());
        }
    }

    /// Clears all selected packages in `Installed` batch selection mode.
    pub fn clear_installed_selection(&mut self) {
        self.installed_selected.clear();
    }

    /// Returns the number of selected packages in `Installed` batch selection mode.
    #[must_use]
    pub fn selected_installed_count(&self) -> usize {
        self.installed_selected.len()
    }

    /// Returns deterministically ordered selected packages eligible for batch removal.
    #[must_use]
    pub fn selected_installed_targets(&self) -> Vec<BatchSelectionTarget> {
        let mut out: Vec<BatchSelectionTarget> = self.installed_selected.iter().cloned().collect();
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.scope.cmp(&b.scope))
        });
        out
    }

    /// Returns active `rpm-ostree` layered/override deployment status when available.
    #[must_use]
    pub fn ostree_overrides(&self) -> Option<&OstreeOverridesSummary> {
        self.installed_meta
            .as_ref()
            .and_then(|m| m.ostree_overrides.as_ref())
    }

    /// Returns `true` when the detected host or `installed-meta` indicates `rpm-ostree`.
    #[must_use]
    pub fn is_rpm_ostree_host(&self) -> bool {
        self.distro
            .as_ref()
            .is_some_and(|d| d.package_manager == PackageManager::RpmOstree)
            || self.ostree_overrides().is_some()
    }

    /// Resolves external `.AppImage` metadata for `pkg`, if available.
    #[must_use]
    pub fn external_appimage_for(&self, pkg: &PackageSummary) -> Option<&ExternalAppImageMeta> {
        self.installed_meta
            .as_ref()
            .and_then(|m| m.find_external_appimage(&pkg.name, pkg.summary.as_deref()))
    }

    fn rebuild_updates_view(&mut self) {
        self.updates_items = filter_and_sort_packages(
            &self.raw_updates_items,
            &self.updates_filter,
            self.updates_sort,
            &self.config.updates.ignored,
        );
        self.updates_page = clamp_page_for(self.updates_items.len(), self.updates_page);
    }

    /// Updates inline text filter for Installed packages cleanly.
    pub fn set_installed_filter(&mut self, filter: &str) {
        filter.clone_into(&mut self.installed_filter);
        self.installed_page = 0;
        self.rebuild_installed_view();
    }

    /// Returns the active text filter for Installed packages.
    #[must_use]
    pub fn installed_filter(&self) -> &str {
        &self.installed_filter
    }

    /// Updates sort order for Installed packages cleanly.
    pub fn set_installed_sort(&mut self, sort: PackageSortOrder) {
        self.installed_sort = sort;
        self.installed_page = 0;
        self.rebuild_installed_view();
    }

    /// Returns the active sort order for Installed packages.
    #[must_use]
    pub const fn installed_sort(&self) -> PackageSortOrder {
        self.installed_sort
    }

    /// Total unfiltered installed package count before inline text filtering.
    #[must_use]
    pub fn installed_total_raw_items(&self) -> usize {
        self.raw_installed_items.len()
    }

    /// Updates inline text filter for Updates list cleanly.
    pub fn set_updates_filter(&mut self, filter: &str) {
        filter.clone_into(&mut self.updates_filter);
        self.updates_page = 0;
        self.rebuild_updates_view();
    }

    /// Returns the active text filter for pending Updates.
    #[must_use]
    pub fn updates_filter(&self) -> &str {
        &self.updates_filter
    }

    /// Updates sort order for pending updates cleanly.
    pub fn set_updates_sort(&mut self, sort: PackageSortOrder) {
        self.updates_sort = sort;
        self.updates_page = 0;
        self.rebuild_updates_view();
    }

    /// Returns the active sort order for pending Updates.
    #[must_use]
    pub const fn updates_sort(&self) -> PackageSortOrder {
        self.updates_sort
    }

    /// Count of pending updates currently hidden due to `updates.ignored`.
    #[must_use]
    pub fn hidden_ignored_updates_count(&self) -> usize {
        self.raw_updates_items
            .iter()
            .filter(|pkg| {
                self.config
                    .updates
                    .ignored
                    .iter()
                    .any(|ign| ign.eq_ignore_ascii_case(&pkg.name))
            })
            .count()
    }

    /// Returns the configured repository and source entries.
    #[must_use]
    pub fn sources_items(&self) -> &[RepoSource] {
        &self.sources_items
    }

    /// Returns the loaded transaction history entries.
    #[must_use]
    pub fn history_items(&self) -> &[HistoryRecord] {
        &self.history_items
    }

    /// Returns detected host distribution metadata, if available.
    #[must_use]
    pub const fn distro(&self) -> Option<&DistroInfo> {
        self.distro.as_ref()
    }

    /// Returns the bounded ring buffer of redacted Activity log lines.
    #[must_use]
    pub const fn activity_logs(&self) -> &VecDeque<String> {
        &self.activity_logs
    }

    /// Returns the latest progress message recorded for `task_id`, if any.
    #[must_use]
    pub fn latest_progress_message(&self, task_id: TaskId) -> Option<&str> {
        self.latest_progress
            .get(&task_id)
            .map(|(m, _, _)| m.as_str())
    }

    /// Returns the next queued confirmation dialog draft, if any.
    #[must_use]
    pub fn pending_confirmation(&self) -> Option<&ConfirmationDraft> {
        self.pending_confirmations.front()
    }

    /// Returns the number of queued confirmation dialog drafts.
    #[must_use]
    pub fn pending_confirmation_count(&self) -> usize {
        self.pending_confirmations.len()
    }

    /// Removes and returns the next queued confirmation dialog draft.
    pub fn take_pending_confirmation(&mut self) -> Option<ConfirmationDraft> {
        self.pending_confirmations.pop_front()
    }

    /// Registers a two-step repository trust follow-up keyed by `step1_id`.
    pub fn register_two_step(&mut self, step1_id: TaskId, flow: TwoStepRepoTrust) {
        self.pending_two_steps.insert(step1_id, flow);
    }

    /// Returns whether a two-step repository trust flow is waiting on `step1_id`.
    #[must_use]
    pub fn has_pending_two_step(&self, step1_id: TaskId) -> bool {
        self.pending_two_steps.contains_key(&step1_id)
    }

    /// Removes and returns the completed two-step follow-up for `step1_id`.
    pub fn take_ready_two_step(&mut self, step1_id: TaskId) -> Option<TwoStepRepoTrust> {
        self.ready_two_steps.remove(&step1_id)
    }

    fn push_log(&mut self, line: String) {
        if self.activity_logs.len() >= MAX_ACTIVITY_LOG_LINES {
            self.activity_logs.pop_front();
        }
        self.activity_logs.push_back(line);
    }

    /// Ingests a batch of [`SchedulerEvent`] values with bounded progress/log coalescing.
    /// Terminal errors, confirmation plans, and `RebootRequired` states are never dropped.
    pub fn ingest_events(&mut self, events: &[SchedulerEvent]) {
        let mut seen_progress: HashSet<TaskId> = HashSet::new();
        for ev in events.iter().rev() {
            if let SchedulerEvent::Progress {
                task_id,
                message,
                percent,
                cancellable,
                ..
            } = ev
                && seen_progress.insert(*task_id)
            {
                self.latest_progress.insert(
                    *task_id,
                    (message.clone(), *percent, cancellable.unwrap_or(true)),
                );
            }
        }

        let mut dirty_installed = false;
        let mut dirty_updates = false;
        for ev in events {
            self.ingest_single_event(ev, &mut dirty_installed, &mut dirty_updates);
        }
        if dirty_installed {
            self.rebuild_installed_view();
        }
        if dirty_updates {
            self.rebuild_updates_view();
        }
    }

    fn ingest_single_event(
        &mut self,
        ev: &SchedulerEvent,
        dirty_installed: &mut bool,
        dirty_updates: &mut bool,
    ) {
        match ev {
            SchedulerEvent::TaskSubmitted { task_id, label } => {
                self.push_log(format!("[task {}] queued: {label}", task_id.0));
            }
            SchedulerEvent::StateChanged { task_id, from, to } => {
                self.push_log(format!(
                    "[task {}] {} → {}",
                    task_id.0,
                    format_task_state_label(*from),
                    format_task_state_label(*to)
                ));
            }
            SchedulerEvent::PlanReady {
                task_id,
                plan,
                delta,
            } => self.handle_plan_ready_event(*task_id, plan, delta.as_ref()),
            SchedulerEvent::Progress {
                task_id,
                stage,
                message,
                ..
            } => {
                let is_latest = self
                    .latest_progress
                    .get(task_id)
                    .is_some_and(|(m, _, _)| m == message);
                if is_latest {
                    self.push_log(format!("[task {}] [{stage}] {message}", task_id.0));
                }
            }
            SchedulerEvent::Item {
                task_id,
                kind,
                data,
            } => {
                let (inst, upd) = self.ingest_item(*task_id, kind, data);
                *dirty_installed |= inst;
                *dirty_updates |= upd;
            }
            SchedulerEvent::Warning {
                task_id,
                code,
                message,
            } => {
                self.push_log(format!("[task {}] warning ({code}): {message}", task_id.0));
            }
            SchedulerEvent::Error {
                task_id,
                code,
                message,
                hint,
            } => {
                self.push_log(format!("[task {}] error ({code}): {message}", task_id.0));
                self.record_view_error(*task_id, message);
                self.banner = UiBanner::Error {
                    code: code.clone(),
                    message: message.clone(),
                    hint: hint.clone(),
                };
            }
            SchedulerEvent::Finished {
                task_id,
                state,
                exit_code,
                reboot_required,
                summary,
                ..
            } => self.handle_finished_event(
                *task_id,
                *state,
                *exit_code,
                *reboot_required,
                summary.as_deref(),
            ),
        }
    }

    fn handle_plan_ready_event(
        &mut self,
        task_id: TaskId,
        plan: &ConfirmPlan,
        delta: Option<&PlanDelta>,
    ) {
        self.push_log(format!("[task {}] plan ready: {}", task_id.0, plan.summary));
        let mut draft =
            ConfirmationDraft::from_plan(task_id, plan.clone(), delta.cloned(), &self.config);
        if self.explicit_scope_tasks.contains(&task_id) {
            draft.disable_scope_override();
        }
        if self.distro.as_ref().is_some_and(|d| d.is_immutable)
            && matches!(self.banner, UiBanner::RebootRequired { .. })
            && (plan.requires_elevation || plan.source.trim().eq_ignore_ascii_case("native"))
        {
            draft = draft.with_pending_reboot_warning(Some(
                "A system reboot is already pending from a previous immutable transaction; reboot first to avoid discarding or stacking unbooted snapshots."
                    .to_owned(),
            ));
        }
        if let Some(existing) = self
            .pending_confirmations
            .iter_mut()
            .find(|d| d.task_id == task_id)
        {
            *existing = draft;
        } else {
            self.pending_confirmations.push_back(draft);
        }
    }

    fn handle_finished_event(
        &mut self,
        task_id: TaskId,
        state: TaskState,
        exit_code: i32,
        reboot_required: bool,
        summary: Option<&str>,
    ) {
        self.pending_confirmations.retain(|d| d.task_id != task_id);
        self.explicit_scope_tasks.remove(&task_id);
        if self.active_browse_task == Some(task_id) {
            self.browse_loading = false;
        }
        if self.active_installed_task == Some(task_id) {
            self.installed_loading = false;
            self.prune_installed_selection();
        }
        if self.active_updates_task == Some(task_id) {
            self.updates_loading = false;
        }
        if self.active_sources_task == Some(task_id) {
            self.sources_loading = false;
        }
        if self.active_history_task == Some(task_id) {
            self.history_loading = false;
        }
        self.push_log(format!(
            "[task {}] {} (exit {})",
            task_id.0,
            format_task_state_label(state),
            exit_code
        ));
        if matches!(state, TaskState::Succeeded | TaskState::RebootRequired) {
            if let Some(flow) = self.pending_two_steps.remove(&task_id) {
                self.ready_two_steps.insert(task_id, flow);
            }
            self.mark_view_queried_and_clear_error(task_id);
        } else {
            self.pending_two_steps.remove(&task_id);
            let fallback = summary.map_or_else(
                || format!("{} (exit {exit_code})", format_task_state_label(state)),
                ToOwned::to_owned,
            );
            self.record_view_error_if_absent(task_id, &fallback);
        }
        match state {
            TaskState::RebootRequired if self.config.updates.ask_for_reboot => {
                self.banner = UiBanner::RebootRequired {
                    summary: summary
                        .unwrap_or("Restart required to apply staged updates.")
                        .to_owned(),
                };
            }
            TaskState::ElevationDenied => {
                self.banner = UiBanner::PermissionDenied {
                    message: summary
                        .unwrap_or(
                            "Administrator authorization is required to complete this action.",
                        )
                        .to_owned(),
                };
            }
            TaskState::Succeeded if reboot_required && self.config.updates.ask_for_reboot => {
                self.banner = UiBanner::RebootRequired {
                    summary: summary
                        .unwrap_or("Restart required to finish operation.")
                        .to_owned(),
                };
            }
            TaskState::Succeeded | TaskState::RebootRequired => {
                let is_query = self.is_query_task(task_id);
                if is_query
                    && matches!(self.banner, UiBanner::Error { ref code, .. } if code != "config_save_failed")
                {
                    self.dismiss_banner();
                } else if let Some(msg) = summary
                    && !is_query
                    && !matches!(self.banner, UiBanner::RebootRequired { .. })
                {
                    self.banner = UiBanner::Success {
                        message: msg.to_owned(),
                    };
                }
            }
            TaskState::Failed if !matches!(self.banner, UiBanner::Error { .. }) => {
                self.banner = UiBanner::Error {
                    code: format!("exit_{exit_code}"),
                    message: summary
                        .unwrap_or("Operation failed. Inspect Activity logs for details.")
                        .to_owned(),
                    hint: Some(
                        "Open Activity or Report Issue to export redacted diagnostics.".to_owned(),
                    ),
                };
            }
            _ => {}
        }
        self.known_query_tasks.remove(&task_id);
    }

    fn record_view_error(&mut self, task_id: TaskId, message: &str) {
        if self.active_browse_task == Some(task_id) {
            self.browse_error = Some(message.to_owned());
        } else if self.active_installed_task == Some(task_id) {
            self.installed_error = Some(message.to_owned());
        } else if self.active_updates_task == Some(task_id) {
            self.updates_error = Some(message.to_owned());
        } else if self.active_sources_task == Some(task_id) {
            self.sources_error = Some(message.to_owned());
        } else if self.active_history_task == Some(task_id) {
            self.history_error = Some(message.to_owned());
        }
    }

    fn record_view_error_if_absent(&mut self, task_id: TaskId, message: &str) {
        if self.active_browse_task == Some(task_id) && self.browse_error.is_none() {
            self.browse_error = Some(message.to_owned());
        } else if self.active_installed_task == Some(task_id) && self.installed_error.is_none() {
            self.installed_error = Some(message.to_owned());
        } else if self.active_updates_task == Some(task_id) && self.updates_error.is_none() {
            self.updates_error = Some(message.to_owned());
        } else if self.active_sources_task == Some(task_id) && self.sources_error.is_none() {
            self.sources_error = Some(message.to_owned());
        } else if self.active_history_task == Some(task_id) && self.history_error.is_none() {
            self.history_error = Some(message.to_owned());
        }
    }

    fn mark_view_queried_and_clear_error(&mut self, task_id: TaskId) {
        if self.active_browse_task == Some(task_id) {
            self.browse_error = None;
        } else if self.active_installed_task == Some(task_id) {
            self.installed_error = None;
            self.installed_queried = true;
        } else if self.active_updates_task == Some(task_id) {
            self.updates_error = None;
            self.updates_queried = true;
        } else if self.active_sources_task == Some(task_id) {
            self.sources_error = None;
            self.sources_queried = true;
        } else if self.active_history_task == Some(task_id) {
            self.history_error = None;
            self.history_queried = true;
        }
    }

    /// Returns whether `task_id` matches the active Browse task.
    #[must_use]
    pub const fn is_browse_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_browse_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` matches the active Installed query task.
    #[must_use]
    pub const fn is_installed_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_installed_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` matches the active Updates query task.
    #[must_use]
    pub const fn is_updates_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_updates_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` matches the active Sources query task.
    #[must_use]
    pub const fn is_sources_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_sources_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` matches the active Activity history task.
    #[must_use]
    pub const fn is_history_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_history_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` matches the active distro-detection task.
    #[must_use]
    pub const fn is_detect_task(&self, task_id: TaskId) -> bool {
        matches!(self.active_detect_task, Some(id) if id.0 == task_id.0)
    }

    /// Returns whether `task_id` belongs to any read-only query task.
    #[must_use]
    pub fn is_query_task(&self, task_id: TaskId) -> bool {
        self.known_query_tasks.contains(&task_id)
            || self.is_browse_task(task_id)
            || self.is_installed_task(task_id)
            || self.is_updates_task(task_id)
            || self.is_sources_task(task_id)
            || self.is_history_task(task_id)
            || self.is_detect_task(task_id)
    }

    fn ingest_item(
        &mut self,
        task_id: TaskId,
        kind: &str,
        data: &serde_json::Value,
    ) -> (bool, bool) {
        match kind {
            "distro" => {
                if let Ok(info) = serde_json::from_value::<DistroInfo>(data.clone()) {
                    self.distro = Some(info);
                }
            }
            "package" => {
                let pkg = match serde_json::from_value::<PackageSummary>(data.clone()) {
                    Ok(pkg) => Some(pkg),
                    Err(_)
                        if data
                            .get("verified")
                            .is_some_and(|v| !v.is_boolean() && !v.is_null()) =>
                    {
                        let mut patched = data.clone();
                        if let Some(obj) = patched.as_object_mut() {
                            obj.insert("verified".to_owned(), serde_json::Value::Null);
                        }
                        serde_json::from_value::<PackageSummary>(patched).ok()
                    }
                    Err(_) => None,
                };
                if let Some(pkg) = pkg {
                    if self.active_browse_task == Some(task_id) {
                        self.browse_items.push(pkg);
                    } else if self.active_installed_task == Some(task_id) {
                        self.installed_queried = true;
                        self.raw_installed_items.push(pkg);
                        return (true, false);
                    } else if self.active_updates_task == Some(task_id) {
                        self.updates_queried = true;
                        self.raw_updates_items.push(pkg);
                        return (false, true);
                    }
                }
            }
            "installed-meta" => {
                if self.active_installed_task.is_none_or(|id| id == task_id)
                    && let Some(meta) = InstalledMeta::from_json_value(data)
                {
                    self.installed_queried = true;
                    self.installed_meta = Some(meta);
                    return (true, false);
                }
            }
            "source" => {
                if self.active_sources_task.is_none_or(|id| id == task_id)
                    && let Ok(src) = serde_json::from_value::<RepoSource>(data.clone())
                {
                    self.sources_queried = true;
                    self.sources_items.push(src);
                }
            }
            "history-entry" => {
                if self.active_history_task.is_none_or(|id| id == task_id)
                    && let Ok(rec) = serde_json::from_value::<HistoryRecord>(data.clone())
                {
                    self.history_queried = true;
                    self.history_items.push(rec);
                }
            }
            _ => {}
        }
        (false, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_host_diagnostics_rejects_invalid_bridge_executables() {
        for bad in ["   ", "-bad", "rpmx\nbad"] {
            let err = fetch_host_diagnostics_via_bridge(
                &CliBridge::Direct {
                    program: bad.to_owned(),
                },
                20,
            )
            .expect_err("invalid CLI bridge executable must be rejected");
            assert_eq!(err, "invalid CLI bridge executable");
        }
    }
}
