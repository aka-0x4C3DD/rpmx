//! Configuration loading, saving, validation, and source priority routing (`config.toml`).

use std::collections::HashSet;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapter::is_effective_root;

macro_rules! impl_config_str_enum {
    ($ty:ty, $as_str_doc:literal, $err_prefix:literal, $expected:literal, [$($lit:literal => $variant:ident),+ $(,)?]) => {
        impl $ty {
            #[doc = $as_str_doc]
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $lit,)+
                }
            }

            fn parse_value(raw: &str, label: &str) -> Result<Self, String> {
                match raw.trim().to_ascii_lowercase().as_str() {
                    $($lit => Ok(Self::$variant),)+
                    other => Err(format!("invalid {label} `{other}` (expected {})", $expected)),
                }
            }
        }
    };
}

/// Execution scope for Flatpak operations (`--user` unprivileged vs `--system` elevated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlatpakScope {
    /// Unprivileged user-local Flatpak installation (`--user`).
    #[default]
    User,
    /// System-wide Flatpak installation (`--system`).
    System,
}

impl FlatpakScope {
    /// Returns the CLI flag (`--user` or `--system`) for this scope.
    #[must_use]
    pub const fn flag(self) -> &'static str {
        match self {
            Self::User => "--user",
            Self::System => "--system",
        }
    }

    /// Returns the canonical lowercase string label (`"user"` or `"system"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }
}

/// Preference setting for user vs system vs interactive ask scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScopeSetting {
    /// Default to user-local installations.
    #[default]
    User,
    /// Default to system-wide installations.
    System,
    /// Prompt interactively when both scopes are applicable.
    Ask,
}

impl ScopeSetting {
    /// Returns the canonical lowercase configuration string (`"user"`, `"system"`, or `"ask"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
            Self::Ask => "ask",
        }
    }

    /// Resolves this preference into a concrete [`FlatpakScope`] (`Ask` defaults to [`FlatpakScope::User`]).
    #[must_use]
    pub const fn flatpak_default(self) -> FlatpakScope {
        match self {
            Self::System => FlatpakScope::System,
            Self::User | Self::Ask => FlatpakScope::User,
        }
    }

    fn parse(raw: &str, field: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "system" => Ok(Self::System),
            "ask" => Ok(Self::Ask),
            other => Err(format!(
                "invalid {field} `{other}` (expected `user`, `system`, or `ask`)"
            )),
        }
    }
}

/// Optional download backend selection for tarball/archive fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownloadAccelerator {
    /// Automatically prefer `aria2c` when available, falling back to `curl`.
    #[default]
    Auto,
    /// Always use `curl`.
    Curl,
    /// Always use `aria2c`.
    Aria2c,
}

impl_config_str_enum!(
    DownloadAccelerator,
    "Returns the canonical lowercase backend identifier (`\"auto\"`, `\"curl\"`, or `\"aria2c\"`).",
    "download accelerator",
    "`auto`, `curl`, or `aria2c`",
    ["auto" => Auto, "curl" => Curl, "aria2c" => Aria2c]
);

impl DownloadAccelerator {
    fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "download accelerator")
    }
}

/// Update polling and notification preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatesConfig {
    /// Background update check interval in minutes.
    pub check_interval: u32,
    /// Whether desktop update notifications are enabled.
    pub notifications: bool,
    /// Whether to prompt for a reboot when staged updates require one.
    pub ask_for_reboot: bool,
    /// Whether the GUI checks for updates automatically at startup.
    pub check_on_startup: bool,
    /// Package names excluded from update notifications and upgrade all actions.
    pub ignored: Vec<String>,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check_interval: 360,
            notifications: true,
            ask_for_reboot: true,
            check_on_startup: true,
            ignored: Vec::new(),
        }
    }
}

/// Default initial page opened when launching the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupTab {
    /// System overview dashboard.
    #[default]
    Dashboard,
    /// Cross-source package search and catalog browser.
    Browse,
    /// Installed packages management view.
    Installed,
    /// Pending updates queue view.
    Updates,
}

impl_config_str_enum!(
    StartupTab,
    "Returns the canonical lowercase tab identifier (`\"dashboard\"`, `\"browse\"`, `\"installed\"`, or `\"updates\"`).",
    "ui.startup_tab",
    "`dashboard`, `browse`, `installed`, or `updates`",
    ["dashboard" => Dashboard, "browse" => Browse, "installed" => Installed, "updates" => Updates]
);

impl StartupTab {
    fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "ui.startup_tab")
    }
}

/// Visual spacing density for package lists in the GTK frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiDensity {
    /// Standard Libadwaita row padding.
    #[default]
    Comfortable,
    /// Tighter row padding showing more entries on screen.
    Compact,
}

impl_config_str_enum!(
    UiDensity,
    "Returns the canonical lowercase density name (`\"comfortable\"` or `\"compact\"`).",
    "ui.density",
    "`comfortable` or `compact`",
    ["comfortable" => Comfortable, "compact" => Compact]
);

impl UiDensity {
    fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "ui.density")
    }
}

/// Color scheme override applied to `adw::StyleManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiColorScheme {
    /// Follow the desktop environment color scheme.
    #[default]
    System,
    /// Force light appearance.
    Light,
    /// Force dark appearance.
    Dark,
}

impl_config_str_enum!(
    UiColorScheme,
    "Returns the canonical lowercase color-scheme key (`\"system\"`, `\"light\"`, or `\"dark\"`).",
    "ui.color_scheme",
    "`system`, `light`, or `dark`",
    ["system" => System, "light" => Light, "dark" => Dark]
);

impl UiColorScheme {
    fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "ui.color_scheme")
    }
}

/// Visual palette theme preset applied in `rpmx-gui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiTheme {
    /// Inherit native system/desktop styling without overriding surfaces or accents.
    #[default]
    System,
    /// Adapt surfaces/accents to the host Linux distribution while keeping calm typography.
    Distro,
    /// Cool cobalt blue preset.
    Cobalt,
    /// Muted botanical green preset.
    Sage,
    /// Arctic Nord palette preset.
    Nord,
    /// Warm pastel Catppuccin preset.
    Catppuccin,
    /// Warm amber-coral Sunset preset.
    Sunset,
    /// Neutral monochrome Graphite preset.
    Graphite,
}

impl_config_str_enum!(
    UiTheme,
    "Returns the canonical lowercase preset key for `config.toml`.",
    "ui.theme",
    "`distro`, `system`, `cobalt`, `sage`, `nord`, `catppuccin`, `sunset`, or `graphite`",
    [
        "distro" => Distro,
        "system" => System,
        "cobalt" => Cobalt,
        "sage" => Sage,
        "nord" => Nord,
        "catppuccin" => Catppuccin,
        "sunset" => Sunset,
        "graphite" => Graphite,
    ]
);

impl UiTheme {
    /// Selectable theme presets in display order.
    pub const ALL: [Self; 8] = [
        Self::System,
        Self::Distro,
        Self::Cobalt,
        Self::Sage,
        Self::Nord,
        Self::Catppuccin,
        Self::Sunset,
        Self::Graphite,
    ];

    /// Parses a `ui.theme` preset identifier.
    ///
    /// # Errors
    /// Returns an error if `raw` is not one of the supported presets.
    pub fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "ui.theme")
    }
}

/// Visual surface richness for cards, hero panels, and sidebar tinting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiSurfaceStyle {
    /// Low-saturation tinted surfaces.
    #[default]
    Subtle,
    /// Higher-saturation accented surfaces and icon frames.
    Vivid,
}

impl_config_str_enum!(
    UiSurfaceStyle,
    "Returns the canonical lowercase surface style identifier (`\"subtle\"` or `\"vivid\"`).",
    "ui.surface",
    "`subtle` or `vivid`",
    ["subtle" => Subtle, "vivid" => Vivid]
);

impl UiSurfaceStyle {
    /// Parses a `ui.surface` value (`subtle` or `vivid`).
    ///
    /// # Errors
    /// Returns an error if `raw` is not recognized.
    pub fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_value(raw, "ui.surface")
    }
}

/// Validates and canonicalizes an optional `#RRGGBB` hex accent override.
///
/// Empty strings, `"none"`, or `"default"` clear the custom override (`Ok(None)`).
///
/// # Errors
/// Returns an error if a non-empty value is not valid `#RRGGBB` hex.
pub fn parse_accent_color(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("default")
    {
        return Ok(None);
    }
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Ok(Some(format!("#{}", hex.to_ascii_lowercase())));
    }
    Err(format!(
        "invalid ui.accent_color `{trimmed}` (expected `#RRGGBB` hex or empty)"
    ))
}

/// Desktop appearance and Day-1 Browse discovery preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    pub startup_tab: StartupTab,
    pub density: UiDensity,
    pub color_scheme: UiColorScheme,
    pub theme: UiTheme,
    pub surface: UiSurfaceStyle,
    pub accent_color: Option<String>,
    pub browse_suggestions: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            startup_tab: StartupTab::Dashboard,
            density: UiDensity::Comfortable,
            color_scheme: UiColorScheme::System,
            theme: UiTheme::System,
            surface: UiSurfaceStyle::Subtle,
            accent_color: None,
            browse_suggestions: true,
        }
    }
}

/// `AppImage` storage and integration defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppImageConfig {
    pub dir: Option<String>,
    pub desktop_entry: bool,
    pub auto_update: bool,
}

impl Default for AppImageConfig {
    fn default() -> Self {
        Self {
            dir: None,
            desktop_entry: true,
            auto_update: true,
        }
    }
}

/// Parallel download and bandwidth settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadsConfig {
    pub parallel: u8,
    pub accelerator: DownloadAccelerator,
    pub icons: bool,
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            parallel: 5,
            accelerator: DownloadAccelerator::Auto,
            icons: true,
        }
    }
}

/// Security and trust confirmation defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityConfig {
    pub require_sha256: bool,
    pub confirm_third_party_repos: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            require_sha256: false,
            confirm_third_party_repos: true,
        }
    }
}

/// Rollback backup retention and snapshot defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackConfig {
    pub backup_on_overwrite: bool,
    pub max_backups: u32,
    pub auto_snapshot: bool,
}

impl Default for RollbackConfig {
    fn default() -> Self {
        Self {
            backup_on_overwrite: true,
            max_backups: 10,
            auto_snapshot: true,
        }
    }
}

/// Network and subprocess execution timeout configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    pub timeout_secs: u32,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self { timeout_secs: 120 }
    }
}

/// Persistent diagnostic logging settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsConfig {
    pub retention: u32,
    pub verbose: bool,
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            retention: 5,
            verbose: false,
        }
    }
}

/// User/system `config.toml` settings controlling source routing, downloads, security, and UI defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpmxConfig {
    pub priority: Vec<String>,
    pub enabled: Vec<String>,
    pub flatpak_scope: FlatpakScope,
    pub flatpak_scope_setting: ScopeSetting,
    pub tarball_scope_setting: ScopeSetting,
    pub updates: UpdatesConfig,
    pub offline: bool,
    pub appimage: AppImageConfig,
    pub downloads: DownloadsConfig,
    pub security: SecurityConfig,
    pub rollback: RollbackConfig,
    pub network: NetworkConfig,
    pub cache_ttl_minutes: u32,
    pub logs: LogsConfig,
    pub ui: UiConfig,
}

impl Default for RpmxConfig {
    /// Returns built-in configuration defaults across all providers, downloads, rollback, and `UI` keys.
    fn default() -> Self {
        Self {
            priority: vec![
                "native".to_owned(),
                "flatpak".to_owned(),
                "homebrew".to_owned(),
                "copr".to_owned(),
                "obs".to_owned(),
                "cargo-binstall".to_owned(),
                "github-releases".to_owned(),
                "appimage".to_owned(),
                "tarball".to_owned(),
            ],
            enabled: vec![
                "native".to_owned(),
                "flatpak".to_owned(),
                "appimage".to_owned(),
                "tarball".to_owned(),
            ],
            flatpak_scope: FlatpakScope::User,
            flatpak_scope_setting: ScopeSetting::User,
            tarball_scope_setting: ScopeSetting::User,
            updates: UpdatesConfig::default(),
            offline: false,
            appimage: AppImageConfig::default(),
            downloads: DownloadsConfig::default(),
            security: SecurityConfig::default(),
            rollback: RollbackConfig::default(),
            network: NetworkConfig::default(),
            cache_ttl_minutes: 60,
            logs: LogsConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

impl RpmxConfig {
    /// Loads `config.toml` from `$RPMX_CONFIG` or merges `/etc/rpmx/config.toml` with the user config.
    ///
    /// # Errors
    /// Returns a human-readable message if an explicit/existing config file is unreadable or malformed.
    pub fn load() -> Result<Self, String> {
        if let Some(explicit) = env::var_os("RPMX_CONFIG").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(explicit);
            let raw = fs::read_to_string(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            return Self::parse(&raw);
        }

        let sys_raw = Path::new("/etc/rpmx/config.toml")
            .is_file()
            .then(|| fs::read_to_string("/etc/rpmx/config.toml"))
            .transpose()
            .map_err(|e| format!("failed to read /etc/rpmx/config.toml: {e}"))?;

        let user_raw = user_config_path()
            .filter(|p| p.is_file())
            .map(|p| {
                fs::read_to_string(&p).map_err(|e| format!("failed to read {}: {e}", p.display()))
            })
            .transpose()?;

        Self::parse_layered(sys_raw.as_deref(), user_raw.as_deref())
    }

    /// Merges optional `/etc/rpmx/config.toml` system settings with user overlay TOML text.
    ///
    /// # Errors
    /// Returns an error if either TOML layer is invalid.
    pub fn parse_layered(system_raw: Option<&str>, user_raw: Option<&str>) -> Result<Self, String> {
        let mut cfg = Self::default();
        if let Some(sys) = system_raw {
            cfg.apply_toml_layer(sys)?;
        }
        if let Some(user) = user_raw {
            cfg.apply_toml_layer(user)?;
        }
        Ok(cfg)
    }

    /// Parses `config.toml` text into an [`RpmxConfig`], supporting comments,
    /// multi-line arrays, and dotted/nested TOML table sections.
    ///
    /// # Errors
    /// Returns an error if a value or array syntax is malformed or invalid.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        cfg.apply_toml_layer(raw)?;
        Ok(cfg)
    }

    fn apply_toml_layer(&mut self, raw: &str) -> Result<(), String> {
        let mut section = String::new();
        for (stmt_idx, stmt) in collect_toml_statements(raw)?.into_iter().enumerate() {
            if let Some(inner) = stmt.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = normalize_section(inner);
                continue;
            }
            let Some((raw_k, raw_v)) = stmt.split_once('=') else {
                return Err(format!(
                    "invalid config statement {}: expected key = value",
                    stmt_idx + 1
                ));
            };
            let key = raw_k.trim().to_ascii_lowercase();
            let val = raw_v.trim();
            self.apply_section_key(&section, &key, val, true)?;
        }
        Ok(())
    }

    /// Resolves effective Flatpak scope (`Ask` falls back to `User` unless overridden via CLI).
    #[must_use]
    pub const fn effective_flatpak_scope(&self) -> FlatpakScope {
        self.flatpak_scope
    }

    /// Serializes this configuration to canonical multi-section TOML text.
    #[must_use]
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "[sources]");
        let _ = writeln!(out, "priority = {}", format_toml_array(&self.priority));
        let _ = writeln!(out, "enabled = {}\n", format_toml_array(&self.enabled));

        let _ = writeln!(
            out,
            "[flatpak]\nscope = \"{}\"\n",
            self.flatpak_scope_setting.as_str()
        );
        let _ = writeln!(
            out,
            "[tarball]\nscope = \"{}\"\n",
            self.tarball_scope_setting.as_str()
        );

        let _ = writeln!(out, "[updates]");
        let _ = writeln!(out, "check_interval = {}", self.updates.check_interval);
        let _ = writeln!(out, "notifications = {}", self.updates.notifications);
        let _ = writeln!(out, "ask_for_reboot = {}", self.updates.ask_for_reboot);
        let _ = writeln!(out, "check_on_startup = {}", self.updates.check_on_startup);
        let _ = writeln!(
            out,
            "ignored = {}\n",
            format_toml_array(&self.updates.ignored)
        );

        let _ = writeln!(out, "[behavior]\noffline = {}\n", self.offline);

        let _ = writeln!(out, "[appimage]");
        let _ = writeln!(
            out,
            "dir = \"{}\"",
            escape_toml_string(self.appimage.dir.as_deref().unwrap_or(""))
        );
        let _ = writeln!(out, "desktop_entry = {}", self.appimage.desktop_entry);
        let _ = writeln!(out, "auto_update = {}\n", self.appimage.auto_update);

        let _ = writeln!(out, "[downloads]");
        let _ = writeln!(out, "parallel = {}", self.downloads.parallel);
        let _ = writeln!(
            out,
            "accelerator = \"{}\"",
            self.downloads.accelerator.as_str()
        );
        let _ = writeln!(out, "icons = {}\n", self.downloads.icons);

        let _ = writeln!(out, "[security]");
        let _ = writeln!(out, "require_sha256 = {}", self.security.require_sha256);
        let _ = writeln!(
            out,
            "confirm_third_party_repos = {}\n",
            self.security.confirm_third_party_repos
        );

        let _ = writeln!(out, "[rollback]");
        let _ = writeln!(
            out,
            "backup_on_overwrite = {}",
            self.rollback.backup_on_overwrite
        );
        let _ = writeln!(out, "max_backups = {}", self.rollback.max_backups);
        let _ = writeln!(out, "auto_snapshot = {}\n", self.rollback.auto_snapshot);

        let _ = writeln!(out, "[network]");
        let _ = writeln!(out, "timeout_secs = {}\n", self.network.timeout_secs);

        let _ = writeln!(out, "[cache]\nttl_minutes = {}\n", self.cache_ttl_minutes);

        let _ = writeln!(out, "[logs]");
        let _ = writeln!(out, "retention = {}", self.logs.retention);
        let _ = writeln!(out, "verbose = {}\n", self.logs.verbose);

        let _ = writeln!(out, "[ui]");
        let _ = writeln!(out, "startup_tab = \"{}\"", self.ui.startup_tab.as_str());
        let _ = writeln!(out, "density = \"{}\"", self.ui.density.as_str());
        let _ = writeln!(out, "color_scheme = \"{}\"", self.ui.color_scheme.as_str());
        let _ = writeln!(out, "theme = \"{}\"", self.ui.theme.as_str());
        let _ = writeln!(out, "surface = \"{}\"", self.ui.surface.as_str());
        if let Some(ref accent) = self.ui.accent_color {
            let _ = writeln!(out, "accent_color = \"{accent}\"");
        }
        let _ = writeln!(out, "browse_suggestions = {}", self.ui.browse_suggestions);
        out
    }

    /// Saves this configuration atomically to `$RPMX_CONFIG`, `$XDG_CONFIG_HOME/rpmx/config.toml`,
    /// or `~/.config/rpmx/config.toml`.
    ///
    /// # Errors
    /// Returns an error if running as `pkexec` root targeting user `$HOME`, or on I/O failure.
    pub fn save(&self) -> Result<PathBuf, String> {
        let target = writable_config_path()?;
        self.save_to(&target)?;
        Ok(target)
    }

    /// Atomically writes serialized configuration TOML to `path`.
    ///
    /// # Errors
    /// Returns an error on directory creation, write, or atomic rename failure.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| {
                format!("failed creating config directory {}: {e}", parent.display())
            })?;
        }
        let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
        fs::write(&tmp, self.to_toml())
            .map_err(|e| format!("failed writing temp config {}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("failed saving config {}: {e}", path.display())
        })
    }

    /// Lists all supported dotted configuration keys paired with their formatted values.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, String)> {
        [
            ("sources.priority", self.priority.join(",")),
            ("sources.enabled", self.enabled.join(",")),
            (
                "flatpak.scope",
                self.flatpak_scope_setting.as_str().to_owned(),
            ),
            (
                "tarball.scope",
                self.tarball_scope_setting.as_str().to_owned(),
            ),
            (
                "updates.check_interval",
                self.updates.check_interval.to_string(),
            ),
            (
                "updates.notifications",
                self.updates.notifications.to_string(),
            ),
            (
                "updates.ask_for_reboot",
                self.updates.ask_for_reboot.to_string(),
            ),
            (
                "updates.check_on_startup",
                self.updates.check_on_startup.to_string(),
            ),
            ("updates.ignored", self.updates.ignored.join(",")),
            ("offline", self.offline.to_string()),
            (
                "appimage.dir",
                self.appimage.dir.clone().unwrap_or_default(),
            ),
            (
                "appimage.desktop_entry",
                self.appimage.desktop_entry.to_string(),
            ),
            (
                "appimage.auto_update",
                self.appimage.auto_update.to_string(),
            ),
            ("downloads.parallel", self.downloads.parallel.to_string()),
            (
                "downloads.accelerator",
                self.downloads.accelerator.as_str().to_owned(),
            ),
            ("downloads.icons", self.downloads.icons.to_string()),
            (
                "security.require_sha256",
                self.security.require_sha256.to_string(),
            ),
            (
                "security.confirm_third_party_repos",
                self.security.confirm_third_party_repos.to_string(),
            ),
            (
                "rollback.backup_on_overwrite",
                self.rollback.backup_on_overwrite.to_string(),
            ),
            (
                "rollback.max_backups",
                self.rollback.max_backups.to_string(),
            ),
            (
                "rollback.auto_snapshot",
                self.rollback.auto_snapshot.to_string(),
            ),
            (
                "network.timeout_secs",
                self.network.timeout_secs.to_string(),
            ),
            ("cache.ttl_minutes", self.cache_ttl_minutes.to_string()),
            ("logs.retention", self.logs.retention.to_string()),
            ("logs.verbose", self.logs.verbose.to_string()),
            ("ui.startup_tab", self.ui.startup_tab.as_str().to_owned()),
            ("ui.density", self.ui.density.as_str().to_owned()),
            ("ui.color_scheme", self.ui.color_scheme.as_str().to_owned()),
            ("ui.theme", self.ui.theme.as_str().to_owned()),
            ("ui.surface", self.ui.surface.as_str().to_owned()),
            (
                "ui.accent_color",
                self.ui.accent_color.clone().unwrap_or_default(),
            ),
            (
                "ui.browse_suggestions",
                self.ui.browse_suggestions.to_string(),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }

    /// Reads one configuration value by dotted key.
    ///
    /// # Errors
    /// Returns an error if `key` is unknown.
    pub fn get(&self, key: &str) -> Result<String, String> {
        let normalized = normalize_dotted_key(key);
        self.entries()
            .into_iter()
            .find(|(k, _)| k == &normalized)
            .map(|(_, v)| v)
            .ok_or_else(|| format!("unknown configuration key `{key}`"))
    }

    /// Sets one configuration key from a CLI or user string value.
    ///
    /// # Errors
    /// Returns an error if `key` is unknown or `value` is invalid.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let normalized = normalize_dotted_key(key);
        let (section, leaf) = split_dotted_key(&normalized);
        if !self.apply_section_key(section, leaf, value, false)? {
            return Err(format!("unknown configuration key `{key}`"));
        }
        Ok(())
    }

    /// Resets one configuration key (or the entire config when `key` is `None`) to defaults.
    ///
    /// # Errors
    /// Returns an error if `key` is `Some` and unknown.
    pub fn reset(&mut self, key: Option<&str>) -> Result<(), String> {
        let defaults = Self::default();
        let Some(k) = key else {
            *self = defaults;
            return Ok(());
        };
        let normalized = normalize_dotted_key(k);
        let default_val = defaults
            .entries()
            .into_iter()
            .find(|(entry_k, _)| entry_k == &normalized)
            .map(|(_, v)| v)
            .ok_or_else(|| format!("unknown configuration key `{k}`"))?;
        self.set(&normalized, &default_val)
    }

    fn apply_section_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        match section {
            "" | "sources" | "flatpak" | "sources.flatpak" | "tarball" | "sources.tarball"
            | "behavior" => self.apply_sources_and_scope_key(section, key, val, toml_mode),
            "updates" => self.apply_updates_key(key, val, toml_mode),
            "appimage" => self.apply_appimage_key(key, val, toml_mode),
            "downloads" => self.apply_downloads_key(key, val, toml_mode),
            "security" | "rollback" => self.apply_security_or_rollback_key(section, key, val),
            "network" | "cache" | "logs" => self.apply_runtime_key(section, key, val),
            _ => self.apply_ui_section_key(section, key, val, toml_mode),
        }
    }

    fn apply_sources_and_scope_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        match (section, key) {
            ("" | "sources", "priority") => self.priority = parse_list_value(val, toml_mode)?,
            ("" | "sources", "enabled") => self.enabled = parse_list_value(val, toml_mode)?,
            ("" | "behavior", "offline") => self.offline = parse_bool_value(val, "offline")?,
            _ => return self.apply_scope_key(section, key, val, toml_mode),
        }
        Ok(true)
    }

    fn apply_scope_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        match (section, key) {
            ("" | "flatpak" | "sources.flatpak", "scope") | ("", "flatpak_scope") => {
                let raw = parse_str_value(val, toml_mode)?;
                let setting = ScopeSetting::parse(&raw, "flatpak.scope")?;
                self.flatpak_scope_setting = setting;
                self.flatpak_scope = setting.flatpak_default();
            }
            ("tarball" | "sources.tarball", "scope") => {
                let raw = parse_str_value(val, toml_mode)?;
                self.tarball_scope_setting = ScopeSetting::parse(&raw, "tarball.scope")?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn updates_bool_slot(&mut self, key: &str) -> Option<(&'static str, &mut bool)> {
        match key {
            "notifications" => Some(("updates.notifications", &mut self.updates.notifications)),
            "ask_for_reboot" => Some(("updates.ask_for_reboot", &mut self.updates.ask_for_reboot)),
            "check_on_startup" => Some((
                "updates.check_on_startup",
                &mut self.updates.check_on_startup,
            )),
            _ => None,
        }
    }

    fn apply_updates_key(&mut self, key: &str, val: &str, toml_mode: bool) -> Result<bool, String> {
        match key {
            "check_interval" => {
                self.updates.check_interval = parse_u32_value(val, "updates.check_interval")?;
                return Ok(true);
            }
            "ignored" => {
                self.updates.ignored = parse_list_value(val, toml_mode)?;
                return Ok(true);
            }
            _ => {}
        }
        let Some((label, slot)) = self.updates_bool_slot(key) else {
            return Ok(false);
        };
        *slot = parse_bool_value(val, label)?;
        Ok(true)
    }

    fn apply_appimage_key(
        &mut self,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        match key {
            "dir" => {
                let raw = parse_str_value(val, toml_mode)?;
                self.appimage.dir = (!raw.trim().is_empty()).then_some(raw);
            }
            "desktop_entry" => {
                self.appimage.desktop_entry = parse_bool_value(val, "appimage.desktop_entry")?;
            }
            "auto_update" => {
                self.appimage.auto_update = parse_bool_value(val, "appimage.auto_update")?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn apply_downloads_key(
        &mut self,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        match key {
            "parallel" => {
                let parsed = parse_bounded_u32(val, "downloads.parallel", 1, 20)?;
                self.downloads.parallel = u8::try_from(parsed).unwrap_or(20);
            }
            "accelerator" => {
                let raw = parse_str_value(val, toml_mode)?;
                self.downloads.accelerator = DownloadAccelerator::parse(&raw)?;
            }
            "icons" => self.downloads.icons = parse_bool_value(val, "downloads.icons")?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn security_rollback_bool_slot(
        &mut self,
        section: &str,
        key: &str,
    ) -> Option<(&'static str, &mut bool)> {
        match (section, key) {
            ("security", "require_sha256") => {
                Some(("security.require_sha256", &mut self.security.require_sha256))
            }
            ("security", "confirm_third_party_repos") => Some((
                "security.confirm_third_party_repos",
                &mut self.security.confirm_third_party_repos,
            )),
            ("rollback", "backup_on_overwrite") => Some((
                "rollback.backup_on_overwrite",
                &mut self.rollback.backup_on_overwrite,
            )),
            ("rollback", "auto_snapshot") => {
                Some(("rollback.auto_snapshot", &mut self.rollback.auto_snapshot))
            }
            _ => None,
        }
    }

    fn apply_security_or_rollback_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
    ) -> Result<bool, String> {
        if (section, key) == ("rollback", "max_backups") {
            self.rollback.max_backups = parse_u32_value(val, "rollback.max_backups")?;
            return Ok(true);
        }
        let Some((label, slot)) = self.security_rollback_bool_slot(section, key) else {
            return Ok(false);
        };
        *slot = parse_bool_value(val, label)?;
        Ok(true)
    }

    fn apply_cache_or_log_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
    ) -> Result<bool, String> {
        match (section, key) {
            ("cache", "ttl_minutes") => {
                self.cache_ttl_minutes = parse_u32_value(val, "cache.ttl_minutes")?;
            }
            ("logs", "retention") => self.logs.retention = parse_u32_value(val, "logs.retention")?,
            ("logs", "verbose") => self.logs.verbose = parse_bool_value(val, "logs.verbose")?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn apply_runtime_key(&mut self, section: &str, key: &str, val: &str) -> Result<bool, String> {
        if (section, key) == ("network", "timeout_secs") {
            self.network.timeout_secs = parse_bounded_u32(val, "network.timeout_secs", 5, 3600)?;
            return Ok(true);
        }
        self.apply_cache_or_log_key(section, key, val)
    }

    fn apply_ui_section_key(
        &mut self,
        section: &str,
        key: &str,
        val: &str,
        toml_mode: bool,
    ) -> Result<bool, String> {
        if matches!(
            (section, key),
            ("ui", "browse_suggestions") | ("browse", "suggestions")
        ) {
            self.ui.browse_suggestions = parse_bool_value(val, "ui.browse_suggestions")?;
            return Ok(true);
        }
        if section != "ui" {
            return Ok(false);
        }
        let raw = parse_str_value(val, toml_mode)?;
        self.apply_ui_enum_key(key, &raw)
    }

    fn apply_ui_visual_key(&mut self, key: &str, raw: &str) -> Result<bool, String> {
        match key {
            "theme" => self.ui.theme = UiTheme::parse(raw)?,
            "surface" => self.ui.surface = UiSurfaceStyle::parse(raw)?,
            "accent_color" => self.ui.accent_color = parse_accent_color(raw)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn apply_ui_enum_key(&mut self, key: &str, raw: &str) -> Result<bool, String> {
        match key {
            "startup_tab" => self.ui.startup_tab = StartupTab::parse(raw)?,
            "density" => self.ui.density = UiDensity::parse(raw)?,
            "color_scheme" => self.ui.color_scheme = UiColorScheme::parse(raw)?,
            _ => return self.apply_ui_visual_key(key, raw),
        }
        Ok(true)
    }

    /// Returns enabled source IDs ordered by `priority`, followed by any extra enabled sources.
    #[must_use]
    pub fn ordered_enabled_sources(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &self.priority {
            if self.is_enabled(p) && seen.insert(p.as_str()) {
                out.push(p.as_str());
            }
        }
        for e in &self.enabled {
            if seen.insert(e.as_str()) {
                out.push(e.as_str());
            }
        }
        out
    }

    /// Returns `true` if `source_id` appears in the `enabled` list.
    #[must_use]
    pub fn is_enabled(&self, source_id: &str) -> bool {
        self.enabled
            .iter()
            .any(|s| s.eq_ignore_ascii_case(source_id))
    }
}

/// Parses `download.max_concurrent_connections` from libzypp `zypp.conf` text cleanly.
#[must_use]
pub fn parse_zypp_max_concurrent_connections(raw: &str) -> Option<u32> {
    let mut found = None;
    for line in raw.lines() {
        let no_comment = strip_comment(line).trim();
        if let Some((k, v)) = no_comment.split_once('=')
            && k.trim()
                .eq_ignore_ascii_case("download.max_concurrent_connections")
            && let Ok(n) = v.trim().parse::<u32>()
        {
            found = Some(n);
        }
    }
    found
}

/// Reads active system-configured `download.max_concurrent_connections` from openSUSE `zypp.conf` paths.
#[must_use]
pub fn read_host_zypp_max_concurrent_connections() -> Option<u32> {
    let mut candidates = vec![
        PathBuf::from("/usr/etc/zypp/zypp.conf"),
        PathBuf::from("/etc/zypp/zypp.conf"),
    ];
    for dir in ["/usr/etc/zypp/zypp.conf.d", "/etc/zypp/zypp.conf.d"] {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut dropins: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "conf"))
                .collect();
            dropins.sort();
            candidates.extend(dropins);
        }
    }
    let mut active = None;
    for path in candidates {
        if let Ok(raw) = fs::read_to_string(&path)
            && let Some(val) = parse_zypp_max_concurrent_connections(&raw)
        {
            active = Some(val);
        }
    }
    active
}

fn user_config_path() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("rpmx/config.toml"));
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config/rpmx/config.toml"))
}

fn writable_config_path() -> Result<PathBuf, String> {
    if is_effective_root() && env::var_os("PKEXEC_UID").is_some() {
        return Err(
            "refusing to write user config.toml while running elevated via pkexec".to_owned(),
        );
    }
    if let Some(explicit) = env::var_os("RPMX_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(explicit));
    }
    user_config_path().ok_or_else(|| "cannot resolve user config path ($HOME is unset)".to_owned())
}

fn normalize_dotted_key(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "behavior.offline" => "offline".to_owned(),
        "sources.flatpak.scope" | "flatpak_scope" => "flatpak.scope".to_owned(),
        "sources.tarball.scope" => "tarball.scope".to_owned(),
        "priority" | "enabled" => format!("sources.{lower}"),
        _ => lower,
    }
}

fn split_dotted_key(normalized: &str) -> (&str, &str) {
    normalized.rsplit_once('.').unwrap_or(("", normalized))
}

fn normalize_section(raw: &str) -> String {
    raw.split('.')
        .map(|seg| seg.trim().trim_matches(|c| c == '"' || c == '\''))
        .collect::<Vec<_>>()
        .join(".")
        .to_ascii_lowercase()
}

fn collect_toml_statements(raw: &str) -> Result<Vec<String>, String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut bracket_depth: usize = 0;

    for raw_line in raw.lines() {
        let stripped = strip_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(stripped);
        bracket_depth = update_bracket_depth(bracket_depth, stripped)?;
        if bracket_depth == 0 {
            statements.push(std::mem::take(&mut current));
        }
    }

    if bracket_depth > 0 {
        return Err("unclosed `[` in config.toml".to_owned());
    }
    Ok(statements)
}

fn update_bracket_depth(mut depth: usize, slice: &str) -> Result<usize, String> {
    let mut in_quotes = false;
    let mut quote_char = '"';
    for ch in slice.chars() {
        match ch {
            '"' | '\'' => {
                if !in_quotes {
                    in_quotes = true;
                    quote_char = ch;
                } else if quote_char == ch {
                    in_quotes = false;
                }
            }
            '[' if !in_quotes => depth += 1,
            ']' if !in_quotes => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| "unexpected `]` in config.toml".to_owned())?;
            }
            _ => {}
        }
    }
    Ok(depth)
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut quote_char = '"';
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' | '\'' => {
                if !in_quotes {
                    in_quotes = true;
                    quote_char = ch;
                } else if quote_char == ch {
                    in_quotes = false;
                }
            }
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_str_value(raw: &str, toml_mode: bool) -> Result<String, String> {
    if toml_mode {
        parse_string_scalar(raw)
    } else {
        let trimmed = raw.trim();
        parse_string_scalar(trimmed).or_else(|_| Ok(trimmed.to_owned()))
    }
}

fn parse_bool_value(raw: &str, field: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(format!("invalid boolean for {field}: `{other}`")),
    }
}

fn parse_u32_value(raw: &str, field: &str) -> Result<u32, String> {
    raw.trim()
        .parse::<u32>()
        .map_err(|e| format!("invalid integer for {field}: `{raw}` ({e})"))
}

fn parse_bounded_u32(raw: &str, field: &str, min: u32, max: u32) -> Result<u32, String> {
    let parsed = parse_u32_value(raw, field)?;
    if !(min..=max).contains(&parsed) {
        return Err(format!(
            "invalid {field} `{parsed}` (expected integer {min}..={max})"
        ));
    }
    Ok(parsed)
}

fn parse_list_value(raw: &str, toml_mode: bool) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') || toml_mode {
        return parse_string_array(trimmed);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let tok = part.trim().to_ascii_lowercase();
        if !tok.is_empty() && seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    Ok(out)
}

fn parse_string_scalar(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Ok(inner.replace("\\\"", "\"").replace("\\\\", "\\"));
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return Ok(inner.to_owned());
    }
    Err(format!("expected quoted string, got `{trimmed}`"))
}

fn parse_string_array(raw: &str) -> Result<Vec<String>, String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected array `[...]`, got `{raw}`"))?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for part in inner.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let value = parse_string_scalar(token)?.to_ascii_lowercase();
        if !value.is_empty() && seen.insert(value.clone()) {
            items.push(value);
        }
    }
    Ok(items)
}

fn escape_toml_string(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn format_toml_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_toml_string(s)))
        .collect();
    format!("[{}]", quoted.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appimage_auto_update_parses_updates_and_rejects_invalid_bools() {
        let defaults = RpmxConfig::default();
        assert!(defaults.appimage.dir.is_none());
        assert!(defaults.appimage.desktop_entry);
        assert!(defaults.appimage.auto_update);

        let mut cfg = RpmxConfig::parse("[appimage]\nauto_update = true\n")
            .expect("parse appimage.auto_update");
        assert!(cfg.appimage.auto_update);

        let disabled = RpmxConfig::parse("[appimage]\nauto_update = false\n")
            .expect("parse appimage.auto_update false");
        assert!(!disabled.appimage.auto_update);

        cfg.set("appimage.auto_update", "false")
            .expect("set appimage.auto_update false");
        assert!(!cfg.appimage.auto_update);

        assert!(cfg.set("appimage.auto_update", "invalid").is_err());
        assert!(!cfg.appimage.auto_update);
    }
}
