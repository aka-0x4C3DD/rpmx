//! `rpmx` CLI entry point.

#![forbid(unsafe_code)]

mod batch_remove;
mod batch_remove_scopes;
mod cleanup_cmd;
mod lifecycle_cmds;
mod list_meta;

#[cfg(feature = "provider-tarball")]
use std::env;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode as ProcessExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Parser, Subcommand, ValueEnum};
use lifecycle_cmds::{OstreeOverrideAction, dispatch_lifecycle_command};
use list_meta::{dispatch_list_command, format_installed_meta_text};
use rpmx_core::adapter::{
    BackendError, DistroAdapter, HistoryRecord, ListFilter, LogSink, MutatingOp, PackageDetails,
    PackageSummary, ProgressSink, SystemRunner, adapter_for_settings, is_effective_root,
    validate_non_flag,
};
#[cfg(feature = "provider-tarball")]
use rpmx_core::adapter::{CommandRequest, CommandRunner};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::config::FlatpakScope;
use rpmx_core::config::{RpmxConfig, ScopeSetting, read_host_zypp_max_concurrent_connections};
use rpmx_core::diagnostics::{
    DEFAULT_REPO_URL, DiagnosticLogger, DiagnosticReport, IssueTemplate, build_github_issue_url,
    collect_diagnostics, export_report,
};
#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
use rpmx_core::distro::DistroFamily;
#[cfg(feature = "provider-copr")]
use rpmx_core::distro::PackageManager;
#[cfg(any(
    feature = "provider-flatpak",
    feature = "provider-copr",
    feature = "provider-cargo-binstall"
))]
use rpmx_core::distro::is_binary_available;
use rpmx_core::distro::{DetectError, DistroInfo, detect_host};
use rpmx_core::events::{Event, EventEnvelope, ExitCode};
#[cfg(feature = "provider-appimage")]
use rpmx_core::source::AppImageProvider;
#[cfg(feature = "provider-cargo-binstall")]
use rpmx_core::source::CargoBinstallProvider;
#[cfg(feature = "provider-copr")]
use rpmx_core::source::CoprProvider;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;
#[cfg(feature = "provider-github-releases")]
use rpmx_core::source::GithubReleasesProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::TarballProvider;
#[cfg(feature = "provider-homebrew")]
use rpmx_core::source::{HomebrewProvider, resolve_homebrew_paths};
use rpmx_core::source::{NativeSourceProvider, SourceProvider};
#[cfg(feature = "provider-obs")]
use rpmx_core::source::{ObsProvider, obs_distro_target};
#[cfg(feature = "provider-tarball")]
use rpmx_core::state::StateScope;
use rpmx_core::state::StateStore;
use serde::Serialize;

/// Universal software manager CLI for Fedora and openSUSE.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Parser)]
#[command(name = "rpmx", version, about)]
pub(crate) struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub(crate) output: OutputFormat,

    /// Confirm mutating actions without prompting (triggers elevation if needed).
    #[arg(short = 'y', long, global = true)]
    pub(crate) yes: bool,

    /// Plan the operation without applying changes.
    #[arg(long, global = true)]
    pub(crate) dry_run: bool,

    /// Enable verbose diagnostic logging on stderr.
    #[arg(short = 'v', long, global = true)]
    pub(crate) verbose: bool,

    /// Use user-scoped installations when supported (default for Flatpak/tarballs).
    #[arg(long, global = true, conflicts_with = "system")]
    pub(crate) user: bool,

    /// Use system-scoped installations when supported (triggers privilege elevation).
    #[arg(long, global = true)]
    pub(crate) system: bool,

    /// Internal flag used when re-invoked via `pkexec` so the `start` event is not duplicated.
    #[arg(long, hide = true)]
    pub(crate) elevated_worker: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

impl Cli {
    #[cfg(feature = "provider-flatpak")]
    pub(crate) const fn scope_override(&self) -> Option<FlatpakScope> {
        if self.system {
            Some(FlatpakScope::System)
        } else if self.user {
            Some(FlatpakScope::User)
        } else {
            None
        }
    }

    #[cfg(feature = "provider-tarball")]
    const fn tarball_scope(&self, config: &RpmxConfig) -> StateScope {
        if self.system {
            StateScope::System
        } else if self.user {
            StateScope::User
        } else if matches!(config.tarball_scope_setting, ScopeSetting::System) {
            StateScope::System
        } else {
            StateScope::User
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum CleanupFlatpakScope {
    User,
    System,
}

#[cfg(feature = "provider-flatpak")]
impl From<CleanupFlatpakScope> for FlatpakScope {
    fn from(val: CleanupFlatpakScope) -> Self {
        match val {
            CleanupFlatpakScope::User => Self::User,
            CleanupFlatpakScope::System => Self::System,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Detect host distribution and package management capabilities.
    Detect,
    /// List installed packages or available updates.
    List {
        /// Show installed packages (default).
        #[arg(long, conflicts_with = "updates")]
        installed: bool,
        /// Show available updates.
        #[arg(long)]
        updates: bool,
        /// Include additive `installed-meta` JSON metadata item (`--installed` only).
        #[arg(long, requires = "installed", conflicts_with = "updates")]
        include_meta: bool,
    },
    /// Show metadata for a package.
    Info {
        /// Package name or identifier.
        pkg: String,
        /// Override source routing (`native`, `flatpak`, `homebrew`, `copr`, `obs`, `cargo-binstall`, `github-releases`, `appimage`, `tarball`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Search enabled sources for packages.
    Search {
        /// Search query (or file path / capability when `--provides` is set).
        query: String,
        /// Limit search to a specific source.
        #[arg(long)]
        from: Option<String>,
        /// Search package file lists and provided capabilities.
        #[arg(long, visible_alias = "file")]
        provides: bool,
    },
    /// Install a package, `.rpm`, `.flatpak`, `.AppImage`, or prebuilt tarball.
    Install {
        /// Package name, local file path, or supported URL.
        target: String,
        /// Override source routing.
        #[arg(long)]
        from: Option<String>,
        /// Optional expected SHA256 hex checksum (verified on `tarball` and `github-releases` installs).
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Remove one or more installed packages.
    Remove {
        /// Package name(s).
        #[arg(required_unless_present = "target_specs", num_args = 1..)]
        pkgs: Vec<String>,
        /// Limit removal to a specific source.
        #[arg(long)]
        from: Option<String>,
        /// Explicit `SOURCE[:SCOPE]=PKG` targets (repeatable; preserves exact source and scope).
        #[arg(long = "target-spec", value_name = "SOURCE[:SCOPE]=PKG")]
        target_specs: Vec<String>,
        /// Also delete per-app XDG data/cache, `AppImage` portable folders or Flatpak `~/.var/app` data.
        /// Custom `~/.<dotfolder>` paths stay untouched. Rollback cannot restore deleted data.
        #[arg(long, visible_alias = "purge-data")]
        delete_data: bool,
    },
    /// Update specific package(s) or refresh metadata and update.
    Update {
        /// Optional package name.
        pkg: Option<String>,
        /// Limit update to a specific source.
        #[arg(long)]
        from: Option<String>,
    },
    /// Perform a full system upgrade (`dnf upgrade`, `zypper dup`/`up`, `rpm-ostree upgrade`).
    Upgrade,
    /// Manage package sources.
    Sources {
        #[command(subcommand)]
        action: SourcesAction,
    },
    /// Read, update, reset, export, or import `rpmx` configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Inspect, redact, and export diagnostic logs and GitHub issue links.
    Diagnostics {
        /// Write a redacted Markdown diagnostic bundle to PATH (use `-` for stdout).
        #[arg(long)]
        export: Option<PathBuf>,
        /// GitHub issue template (`bug`, `feature`, `feedback`).
        #[arg(long, default_value = "bug")]
        template: String,
        /// Maximum number of recent redacted log lines to include.
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },
    /// Show merged system and user transaction history.
    History,
    /// Roll back a previous transaction or deployment where supported.
    Rollback {
        /// Optional transaction or deployment ID.
        tx_id: Option<String>,
        /// Restrict rollback to a specific provider (`native`, `flatpak`, `github-releases`, `appimage`, `tarball`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Adopt an existing local binary or external `.AppImage` into user-scoped management.
    Adopt {
        /// Path to the existing binary or `.AppImage` inside `$HOME`.
        path: PathBuf,
        /// Optional managed package ID override.
        #[arg(long)]
        name: Option<String>,
        /// Optional GitHub `owner/repo` source tag (binaries only).
        #[arg(long)]
        github: Option<String>,
    },
    /// Remove unused orphan native packages and/or unused Flatpak runtimes.
    Cleanup {
        /// Restrict cleanup to `native` or `flatpak`.
        #[arg(long)]
        from: Option<String>,
        /// Explicit Flatpak scope (`user` or `system`) without altering native cleanup.
        #[arg(long, value_enum)]
        flatpak_scope: Option<CleanupFlatpakScope>,
    },
    /// Manage Fedora Atomic (`rpm-ostree`) base package overrides.
    OstreeOverride {
        #[command(subcommand)]
        action: OstreeOverrideAction,
    },
}

#[derive(Debug, Subcommand)]
enum SourcesAction {
    /// List configured repositories/sources.
    List {
        /// Limit listing to a specific source.
        #[arg(long)]
        from: Option<String>,
    },
    /// Add or enable a repository/source.
    Add {
        name: String,
        uri: Option<String>,
        /// Target source provider (`native`, `flatpak`, `homebrew`, `copr`, `obs`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Disable a repository/source without removing its configuration.
    Disable {
        name: String,
        /// Target source provider (`native`, `flatpak`, `copr`, `obs`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Remove a repository/source.
    Remove {
        name: String,
        /// Target source provider (`native`, `flatpak`, `homebrew`, `copr`, `obs`).
        #[arg(long)]
        from: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// List all configuration keys and current values.
    List,
    /// Read one configuration value by dotted key.
    Get { key: String },
    /// Set one configuration key and persist `config.toml`.
    Set { key: String, value: String },
    /// Reset one key (or the full config) to built-in defaults.
    Reset { key: Option<String> },
    /// Export current `config.toml` to a file (or print TOML to stdout).
    Export { path: Option<PathBuf> },
    /// Import a TOML profile and validate/save it to the active config path.
    Import { path: PathBuf },
}

impl Command {
    const fn lifecycle_name(&self) -> Option<&'static str> {
        match self {
            Self::Adopt { .. } => Some("adopt"),
            Self::Cleanup { .. } => Some("cleanup"),
            Self::OstreeOverride { .. } => Some("ostree-override"),
            _ => None,
        }
    }

    const fn name(&self) -> &'static str {
        match self {
            Self::Detect => "detect",
            Self::List { .. } => "list",
            Self::Info { .. } => "info",
            Self::Search { .. } => "search",
            Self::Install { .. } => "install",
            Self::Remove { .. } => "remove",
            Self::Update { .. } => "update",
            Self::Upgrade => "upgrade",
            Self::Sources { .. } => "sources",
            Self::Config { .. } => "config",
            Self::Diagnostics { .. } => "diagnostics",
            Self::History => "history",
            Self::Rollback { .. } => "rollback",
            _ => match self.lifecycle_name() {
                Some(name) => name,
                None => "unknown",
            },
        }
    }
}

pub(crate) struct ProviderEntry<'a> {
    pub(crate) provider: Box<dyn SourceProvider + 'a>,
    pub(crate) auto_usable: bool,
}

fn write_stdout_line(line: &str) -> bool {
    let mut out = io::stdout().lock();
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => true,
        Err(err) if err.kind() == ErrorKind::BrokenPipe => false,
        Err(err) => {
            eprintln!("error: failed writing stdout: {err}");
            false
        }
    }
}

fn format_text_status_lines(event: &Event) -> Vec<String> {
    match event {
        Event::Progress {
            stage,
            message,
            percent: Some(pct),
            ..
        } => vec![format!("[{stage} {pct:.0}%] {message}")],
        Event::Progress { stage, message, .. } => vec![format!("[{stage}] {message}")],
        Event::ConfirmRequired { summary, .. } => vec![
            format!("Confirmation required: {summary}"),
            "Re-run with --yes to apply.".to_owned(),
        ],
        Event::Done {
            summary: Some(text),
            ..
        } => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn emit_text_status_event(event: Event) -> bool {
    match event {
        Event::Warning { message, .. } => {
            eprintln!("warning: {message}");
            true
        }
        Event::Error { message, hint, .. } => {
            eprintln!("error: {message}");
            if let Some(h) = hint {
                eprintln!("hint: {h}");
            }
            true
        }
        other => format_text_status_lines(&other)
            .into_iter()
            .all(|line| write_stdout_line(&line)),
    }
}

fn emit_text_event(event: Event) -> bool {
    match event {
        Event::Item { kind, data } => print_text_item(&kind, &data),
        other => emit_text_status_event(other),
    }
}

pub(crate) fn emit_event(format: OutputFormat, event: Event) -> bool {
    match format {
        OutputFormat::Json => match EventEnvelope::now(event).to_json_line() {
            Ok(line) => write_stdout_line(&line),
            Err(_) => true,
        },
        OutputFormat::Text => emit_text_event(event),
    }
}

fn json_str<'a>(data: &'a serde_json::Value, key: &str) -> &'a str {
    data[key].as_str().unwrap_or("")
}

fn diagnostics_text_lines(data: &serde_json::Value) -> Vec<String> {
    let report = &data["report"];
    let mut lines = vec![
        format!(
            "Distro: {} ({})",
            json_str(report, "distro"),
            json_str(report, "package_manager")
        ),
        format!("Log dir: {}", json_str(report, "log_dir")),
        format!("Issue URL: {}", json_str(data, "issue_url")),
    ];
    if let Some(exported) = data["exported_path"].as_str() {
        lines.push(format!("Exported: {exported}"));
    }
    lines
}

fn print_diagnostics_text(data: &serde_json::Value) -> bool {
    diagnostics_text_lines(data)
        .into_iter()
        .all(|line| write_stdout_line(&line))
}

fn package_verified_badge(data: &serde_json::Value) -> &'static str {
    if data["verified"].as_bool() == Some(true) {
        "  [verified]"
    } else {
        ""
    }
}

fn source_enabled_label(data: &serde_json::Value) -> &'static str {
    if data["enabled"].as_bool().unwrap_or(false) {
        "enabled"
    } else {
        "disabled"
    }
}

fn format_text_item(kind: &str, data: &serde_json::Value) -> Option<String> {
    match kind {
        "package" => Some(format!(
            "{}  {}{}  {}",
            json_str(data, "name"),
            json_str(data, "version"),
            package_verified_badge(data),
            json_str(data, "summary")
        )),
        "source" => Some(format!(
            "{} [{}]  {}",
            json_str(data, "id"),
            source_enabled_label(data),
            json_str(data, "name")
        )),
        "history-entry" => Some(format!(
            "{}  {}  {}",
            json_str(data, "id"),
            json_str(data, "timestamp"),
            json_str(data, "command")
        )),
        "package-info" => serde_json::to_string_pretty(data).ok(),
        "config-entry" => Some(format!(
            "{} = {}",
            json_str(data, "key"),
            json_str(data, "value")
        )),
        "installed-meta" => format_installed_meta_text(data),
        _ => None,
    }
}

fn print_text_item(kind: &str, data: &serde_json::Value) -> bool {
    if kind == "diagnostics" {
        return print_diagnostics_text(data);
    }
    format_text_item(kind, data).is_none_or(|line| write_stdout_line(&line))
}

#[derive(Serialize)]
struct ConfigEntry {
    key: String,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only: Option<bool>,
}

impl ConfigEntry {
    const fn writable(key: String, value: String) -> Self {
        Self {
            key,
            value,
            read_only: None,
        }
    }

    const fn read_only(key: String, value: String) -> Self {
        Self {
            key,
            value,
            read_only: Some(true),
        }
    }
}

pub(crate) fn emit_items<T: Serialize>(
    output: OutputFormat,
    kind: &str,
    items: &[T],
) -> Result<(), ExitCode> {
    for item in items {
        let Ok(data) = serde_json::to_value(item) else {
            return Err(emit_failure(
                output,
                ExitCode::GeneralError,
                "serialization_error",
                "failed to serialize item",
                None,
            ));
        };
        if !emit_event(
            output,
            Event::Item {
                kind: kind.to_owned(),
                data,
            },
        ) {
            return Err(ExitCode::Ok);
        }
    }
    Ok(())
}

pub(crate) fn emit_done(
    output: OutputFormat,
    exit_code: ExitCode,
    staged: bool,
    reboot_required: bool,
    summary: Option<String>,
) -> ExitCode {
    emit_event(
        output,
        Event::Done {
            ok: exit_code == ExitCode::Ok || exit_code == ExitCode::ConfirmRequired,
            exit_code: exit_code.code(),
            staged,
            reboot_required,
            summary,
        },
    );
    exit_code
}

pub(crate) fn emit_failure(
    output: OutputFormat,
    exit_code: ExitCode,
    code: &str,
    message: &str,
    hint: Option<String>,
) -> ExitCode {
    emit_event(
        output,
        Event::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            hint,
        },
    );
    emit_event(
        output,
        Event::Done {
            ok: false,
            exit_code: exit_code.code(),
            staged: false,
            reboot_required: false,
            summary: None,
        },
    );
    exit_code
}

pub(crate) fn fail_backend(output: OutputFormat, err: &BackendError) -> ExitCode {
    let (exit_code, code) = err.exit_info();
    emit_failure(output, exit_code, code, &err.to_string(), None)
}

fn fail_detect(output: OutputFormat, err: &DetectError) -> ExitCode {
    let (exit_code, code, hint) = match err {
        DetectError::UnsupportedDistro { .. } => (
            ExitCode::UnsupportedDistro,
            "unsupported_distro",
            Some(
                "rpmx supports Fedora and openSUSE (mutable and atomic/immutable variants)."
                    .to_owned(),
            ),
        ),
        DetectError::MissingId | DetectError::Io(_) => {
            (ExitCode::GeneralError, "detect_failed", None)
        }
    };
    emit_failure(output, exit_code, code, &err.to_string(), hint)
}

fn run_detect(output: OutputFormat) -> ExitCode {
    let info = match detect_host() {
        Ok(info) => info,
        Err(err) => return fail_detect(output, &err),
    };
    if let Err(code) = emit_items(output, "distro", std::slice::from_ref(&info)) {
        return code;
    }
    emit_done(
        output,
        ExitCode::Ok,
        false,
        false,
        Some(format_distro_summary(&info)),
    )
}

fn format_distro_summary(info: &DistroInfo) -> String {
    let mutability = if info.is_immutable {
        "immutable"
    } else {
        "mutable"
    };
    format!(
        "Detected {} ({mutability}, backend: {}, upgrade: {})",
        info.pretty_name,
        info.package_manager.as_str(),
        info.upgrade_mode.as_str()
    )
}

/// Registers the `Homebrew` provider once using a single [`resolve_homebrew_paths`] probe.
#[cfg(feature = "provider-homebrew")]
fn push_homebrew_provider<'a>(
    entries: &mut Vec<ProviderEntry<'a>>,
    config: &RpmxConfig,
    runner: &'a SystemRunner,
) {
    let brew_paths = resolve_homebrew_paths();
    let auto_usable = brew_paths.brew_bin.is_some();
    entries.push(ProviderEntry {
        provider: Box::new(
            HomebrewProvider::with_paths(brew_paths, runner).with_offline(config.offline),
        ),
        auto_usable,
    });
}

#[cfg_attr(
    not(all(
        feature = "provider-flatpak",
        feature = "provider-copr",
        feature = "provider-obs",
        feature = "provider-tarball",
        feature = "provider-github-releases"
    )),
    allow(dead_code)
)]
struct RegistryBuildContext<'a> {
    info: &'a DistroInfo,
    native_adapter: &'a dyn rpmx_core::adapter::DistroAdapter,
    config: &'a RpmxConfig,
    cli: &'a Cli,
    sha256: Option<&'a str>,
    runner: &'a SystemRunner,
}

/// Returns whether COPR queries can execute via native `dnf`/`dnf5`.
#[cfg(feature = "provider-copr")]
fn copr_auto_usable(pm: PackageManager, has_dnf_bin: bool) -> bool {
    pm != PackageManager::RpmOstree && has_dnf_bin
}

/// Registers native and compile-time enabled `SourceProvider` adapters for the active host.
#[cfg(feature = "provider-copr")]
fn push_copr_provider<'a>(entries: &mut Vec<ProviderEntry<'a>>, ctx: &RegistryBuildContext<'a>) {
    if ctx.info.family != DistroFamily::Fedora {
        return;
    }
    let use_dnf5 = ctx.info.package_manager == PackageManager::Dnf5;
    let has_dnf = copr_auto_usable(
        ctx.info.package_manager,
        is_binary_available("dnf5") || is_binary_available("dnf"),
    );
    entries.push(ProviderEntry {
        provider: Box::new(
            CoprProvider::new(use_dnf5, ctx.runner).with_offline(ctx.config.offline),
        ),
        auto_usable: has_dnf,
    });
}

#[cfg(feature = "provider-github-releases")]
fn push_github_releases_provider<'a>(
    entries: &mut Vec<ProviderEntry<'a>>,
    ctx: &RegistryBuildContext<'a>,
) {
    let config = ctx.config;
    entries.push(ProviderEntry {
        provider: Box::new(
            GithubReleasesProvider::from_env(ctx.sha256.map(str::to_owned), ctx.runner)
                .with_offline(config.offline)
                .with_appimage_config(
                    config.appimage.dir.as_deref(),
                    config.appimage.desktop_entry,
                )
                .with_accelerator(config.downloads.accelerator, config.downloads.parallel)
                .with_backup_policy(
                    config.rollback.backup_on_overwrite,
                    usize::try_from(config.rollback.max_backups).unwrap_or(usize::MAX),
                ),
        ),
        auto_usable: true,
    });
}

fn push_artifact_providers<'a>(
    entries: &mut Vec<ProviderEntry<'a>>,
    ctx: &RegistryBuildContext<'a>,
) {
    let config = ctx.config;
    let runner = ctx.runner;
    #[cfg(feature = "provider-appimage")]
    entries.push(ProviderEntry {
        provider: Box::new(
            AppImageProvider::from_env(runner)
                .with_appimage_config(
                    config.appimage.dir.as_deref(),
                    config.appimage.desktop_entry,
                )
                .with_backup_policy(
                    config.rollback.backup_on_overwrite,
                    usize::try_from(config.rollback.max_backups).unwrap_or(usize::MAX),
                ),
        ),
        auto_usable: true,
    });
    #[cfg(feature = "provider-tarball")]
    entries.push(ProviderEntry {
        provider: Box::new(
            TarballProvider::from_env(
                ctx.cli.tarball_scope(config),
                ctx.sha256.map(str::to_owned),
                runner,
            )
            .with_accelerator(config.downloads.accelerator, config.downloads.parallel)
            .with_backup_policy(
                config.rollback.backup_on_overwrite,
                usize::try_from(config.rollback.max_backups).unwrap_or(usize::MAX),
            ),
        ),
        auto_usable: true,
    });
    #[cfg(feature = "provider-cargo-binstall")]
    entries.push(ProviderEntry {
        provider: Box::new(CargoBinstallProvider::from_env(runner).with_offline(config.offline)),
        auto_usable: is_binary_available("cargo-binstall"),
    });
    #[cfg(feature = "provider-github-releases")]
    push_github_releases_provider(entries, ctx);
    let _ = (entries, config, runner);
}

fn build_registry<'a>(ctx: &RegistryBuildContext<'a>) -> Vec<ProviderEntry<'a>> {
    #[allow(unused_mut)]
    let mut entries = vec![ProviderEntry {
        provider: Box::new(NativeSourceProvider(ctx.native_adapter)),
        auto_usable: true,
    }];

    #[cfg(feature = "provider-flatpak")]
    {
        let flatpak_scope = ctx
            .cli
            .scope_override()
            .unwrap_or(ctx.config.effective_flatpak_scope());
        entries.push(ProviderEntry {
            provider: Box::new(
                FlatpakProvider::new(flatpak_scope, ctx.runner).with_offline(ctx.config.offline),
            ),
            auto_usable: is_binary_available("flatpak"),
        });
    }
    #[cfg(feature = "provider-homebrew")]
    push_homebrew_provider(&mut entries, ctx.config, ctx.runner);
    #[cfg(feature = "provider-copr")]
    push_copr_provider(&mut entries, ctx);
    #[cfg(feature = "provider-obs")]
    if ctx.info.family == DistroFamily::OpenSuse {
        entries.push(ProviderEntry {
            provider: Box::new(
                ObsProvider::new(obs_distro_target(ctx.info), ctx.runner)
                    .with_offline(ctx.config.offline),
            ),
            auto_usable: true,
        });
    }
    push_artifact_providers(&mut entries, ctx);
    entries
}

fn ordered_available_providers<'a>(
    config: &RpmxConfig,
    registry: &'a [ProviderEntry<'a>],
) -> Vec<&'a dyn SourceProvider> {
    let mut out = Vec::new();
    for id in config.ordered_enabled_sources() {
        if let Some(entry) = registry
            .iter()
            .find(|e| e.auto_usable && e.provider.id().eq_ignore_ascii_case(id))
        {
            out.push(entry.provider.as_ref());
        }
    }
    if out.is_empty() {
        out.push(registry[0].provider.as_ref());
    }
    out
}

pub(crate) fn select_providers<'a>(
    output: OutputFormat,
    from: Option<&str>,
    ordered: &[&'a dyn SourceProvider],
    registry: &'a [ProviderEntry<'a>],
) -> Result<Vec<&'a dyn SourceProvider>, ExitCode> {
    let Some(src) = from else {
        return Ok(ordered.to_vec());
    };
    if let Some(entry) = registry
        .iter()
        .find(|e| e.provider.id().eq_ignore_ascii_case(src))
    {
        return Ok(vec![entry.provider.as_ref()]);
    }
    let available: Vec<&str> = registry.iter().map(|e| e.provider.id()).collect();
    Err(emit_failure(
        output,
        ExitCode::NotFound,
        "unknown_source",
        &format!("Source `{src}` is not available on this host."),
        Some(format!("Available sources: {}", available.join(", "))),
    ))
}

#[cfg(feature = "provider-tarball")]
fn resolve_elevated_install_target(target: &str) -> String {
    if rpmx_core::source::is_http_url(target) {
        return target.to_owned();
    }
    fs::canonicalize(target).map_or_else(
        |_| target.to_owned(),
        |canon| canon.to_string_lossy().into_owned(),
    )
}

#[cfg(feature = "provider-tarball")]
fn push_worker_sha256_arg(cli: &Cli, args: &mut Vec<String>) {
    if let Command::Install {
        sha256: Some(hex), ..
    } = &cli.command
    {
        args.extend(["--sha256".to_owned(), hex.clone()]);
    }
}

#[cfg(feature = "provider-tarball")]
fn worker_invalid_op_err(output: OutputFormat, msg: &str) -> ExitCode {
    emit_failure(
        output,
        ExitCode::CliUsage,
        "invalid_elevation_op",
        msg,
        None,
    )
}

#[cfg(feature = "provider-tarball")]
fn elevated_worker_op_error_msg(op: &MutatingOp) -> &'static str {
    if matches!(
        op,
        MutatingOp::Remove {
            delete_data: true,
            ..
        }
    ) {
        "`--delete-data` cannot be forwarded to an elevated worker."
    } else {
        "Only tarball install, remove, and rollback operations support self-elevation."
    }
}

#[cfg(feature = "provider-tarball")]
fn append_elevated_worker_op_args(
    cli: &Cli,
    op: &MutatingOp,
    args: &mut Vec<String>,
) -> Result<(), ExitCode> {
    match op {
        MutatingOp::Install { target } => {
            args.extend(["install", "--from", "tarball"].map(str::to_owned));
            push_worker_sha256_arg(cli, args);
            args.push(resolve_elevated_install_target(target));
        }
        MutatingOp::Remove {
            pkg,
            delete_data: false,
        } => args.extend(["remove", "--from", "tarball", pkg].map(str::to_owned)),
        MutatingOp::Rollback { tx_id } => {
            args.extend(["rollback", "--from", "tarball"].map(str::to_owned));
            args.extend(tx_id.iter().cloned());
        }
        other => {
            return Err(worker_invalid_op_err(
                cli.output,
                elevated_worker_op_error_msg(other),
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn build_elevated_worker_args_for(
    format: OutputFormat,
    cli: &Cli,
    op: &MutatingOp,
) -> Result<Vec<String>, ExitCode> {
    let format_str = match format {
        OutputFormat::Json => "json",
        OutputFormat::Text => "text",
    };
    let mut args = vec![
        "--elevated-worker".to_owned(),
        "--output".to_owned(),
        format_str.to_owned(),
        "--system".to_owned(),
        "--yes".to_owned(),
    ];
    if cli.verbose {
        args.push("--verbose".to_owned());
    }
    append_elevated_worker_op_args(cli, op, &mut args)?;
    Ok(args)
}

#[cfg(feature = "provider-tarball")]
fn build_elevated_worker_args(cli: &Cli, op: &MutatingOp) -> Result<Vec<String>, ExitCode> {
    build_elevated_worker_args_for(cli.output, cli, op)
}

#[cfg(feature = "provider-tarball")]
fn resolve_pkexec_worker_exe_from(
    mock_or_override: bool,
    system_rpmx_exists: bool,
    current_exe: std::io::Result<PathBuf>,
) -> Result<PathBuf, BackendError> {
    if !mock_or_override && system_rpmx_exists {
        return Ok(PathBuf::from("/usr/bin/rpmx"));
    }
    current_exe
        .map_err(|e| BackendError::Io(format!("failed locating rpmx binary for elevation: {e}")))
}

#[cfg(feature = "provider-tarball")]
fn is_pkexec_mock_or_override(
    mock_backend: Option<&std::ffi::OsStr>,
    rpmx_pkexec: Option<&std::ffi::OsStr>,
) -> bool {
    mock_backend.is_some_and(|v| !v.is_empty()) || rpmx_pkexec.is_some_and(|v| !v.is_empty())
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn resolve_pkexec_worker_exe() -> Result<PathBuf, BackendError> {
    let mock_or_override = is_pkexec_mock_or_override(
        env::var_os("MOCK_BACKEND").as_deref(),
        env::var_os("RPMX_PKEXEC").as_deref(),
    );
    resolve_pkexec_worker_exe_from(
        mock_or_override,
        Path::new("/usr/bin/rpmx").is_file(),
        std::fs::read_link("/proc/self/exe"),
    )
}

#[cfg(feature = "provider-tarball")]
fn is_missing_worker_output(
    format: OutputFormat,
    out: &rpmx_core::adapter::CommandOutput,
    streamed: bool,
) -> bool {
    match format {
        OutputFormat::Json => !streamed && out.stdout.trim().is_empty(),
        OutputFormat::Text => out.stdout.trim().is_empty() && out.stderr.trim().is_empty(),
    }
}

#[cfg(feature = "provider-tarball")]
fn finalize_pkexec_worker_output(
    cli: &Cli,
    out: &rpmx_core::adapter::CommandOutput,
    streamed: bool,
) -> ExitCode {
    for line in out.stdout.lines() {
        if !write_stdout_line(line) {
            return ExitCode::Ok;
        }
    }
    if !out.stderr.trim().is_empty() {
        eprint!("{}", out.stderr);
    }
    if out.exit_code != 0 && is_missing_worker_output(cli.output, out, streamed) {
        return fail_backend(
            cli.output,
            &BackendError::CommandFailed {
                program: "rpmx".to_owned(),
                exit_code: out.exit_code,
                stderr: out.stderr.trim().to_owned(),
            },
        );
    }
    exit_code_from_i32(out.exit_code)
}

#[cfg(feature = "provider-tarball")]
fn elevate_self_single_pkexec(cli: &Cli, op: &MutatingOp, runner: &SystemRunner) -> ExitCode {
    let exe = match resolve_pkexec_worker_exe() {
        Ok(p) => p,
        Err(err) => return fail_backend(cli.output, &err),
    };
    let args = match build_elevated_worker_args(cli, op) {
        Ok(a) => a,
        Err(code) => return code,
    };

    let streamed_v1 = Arc::new(AtomicBool::new(false));
    let streamed_ref = Arc::clone(&streamed_v1);
    let mut child_runner = runner.clone();
    child_runner.progress_sink = None;
    child_runner.raw_v1_sink = Some(Arc::new(move |line: &str| {
        streamed_ref.store(true, Ordering::Relaxed);
        write_stdout_line(line)
    }));

    match child_runner.run(&CommandRequest {
        program: exe.to_string_lossy().into_owned(),
        args,
        elevate: true,
    }) {
        Ok(out) => finalize_pkexec_worker_output(cli, &out, streamed_v1.load(Ordering::Relaxed)),
        Err(err) => fail_backend(cli.output, &err),
    }
}

#[cfg(not(feature = "provider-tarball"))]
fn elevate_self_single_pkexec(cli: &Cli, _op: &MutatingOp, _runner: &SystemRunner) -> ExitCode {
    emit_failure(
        cli.output,
        ExitCode::CliUsage,
        "tarball_disabled",
        "Tarball provider is disabled in this build.",
        None,
    )
}

#[cfg(feature = "provider-tarball")]
const fn exit_code_from_i32(code: i32) -> ExitCode {
    match code {
        0 => ExitCode::Ok,
        2 => ExitCode::CliUsage,
        10 => ExitCode::ConfirmRequired,
        11 => ExitCode::UnsupportedDistro,
        12 => ExitCode::ElevationFailed,
        13 => ExitCode::BackendError,
        14 => ExitCode::Cancelled,
        15 => ExitCode::NotFound,
        _ => ExitCode::GeneralError,
    }
}

pub(crate) struct DispatchCtx<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) info: &'a DistroInfo,
    pub(crate) config: &'a RpmxConfig,
    pub(crate) native_adapter: &'a dyn DistroAdapter,
    pub(crate) ordered: &'a [&'a dyn SourceProvider],
    pub(crate) registry: &'a [ProviderEntry<'a>],
    pub(crate) runner: &'a SystemRunner,
    pub(crate) stream_progress: &'a AtomicBool,
}

impl DispatchCtx<'_> {
    pub(crate) fn collect_updates(&self) -> Result<Vec<PackageSummary>, BackendError> {
        collect_from_providers(self.ordered, |p| p.list(ListFilter::Updates))
    }
}

fn make_log_sink(logger: Arc<DiagnosticLogger>) -> LogSink {
    Arc::new(move |level: &str, msg: &str| {
        let _ = logger.append(level, msg);
    })
}

fn make_progress_sink(output: OutputFormat, gate: Arc<AtomicBool>) -> ProgressSink {
    Arc::new(
        move |stage: &str, message: &str, percent: Option<f32>, cancellable: Option<bool>| {
            if gate.load(Ordering::Relaxed) {
                let _ = emit_event(
                    output,
                    Event::Progress {
                        stage: stage.to_owned(),
                        message: message.to_owned(),
                        percent,
                        cancellable,
                    },
                );
            }
        },
    )
}

/// Builds the [`BackendError::UnsupportedOp`] returned when `--system` targets `homebrew`.
pub(crate) fn homebrew_system_scope_error() -> BackendError {
    BackendError::UnsupportedOp(
        "`homebrew` manages a user-scoped prefix only and does not support `--system`; omit `--system` or pass `--user`."
            .to_owned(),
    )
}

/// Runs Phase-1 `plan()` for `--dry-run` and emits the completion summary.
fn run_mutating_dry_run(
    output: OutputFormat,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
) -> ExitCode {
    match provider.plan(op) {
        Ok(outcome) => emit_done(
            output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(format!("[dry-run] {}", outcome.summary)),
        ),
        Err(err) => fail_backend(output, &err),
    }
}

/// Runs Phase-1 `plan()` without `--yes` and emits [`Event::ConfirmRequired`].
fn run_mutating_confirm(
    output: OutputFormat,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
    action_label: &str,
) -> ExitCode {
    match provider.plan(op) {
        Ok(outcome) => {
            emit_event(
                output,
                Event::ConfirmRequired {
                    action: action_label.to_owned(),
                    source: provider.id().to_owned(),
                    requires_elevation: provider.requires_elevation_for(op) && !is_effective_root(),
                    reboot_required: outcome.reboot_required,
                    summary: outcome.summary.clone(),
                    changes: outcome.changes,
                },
            );
            emit_done(
                output,
                ExitCode::ConfirmRequired,
                false,
                outcome.reboot_required,
                None,
            )
        }
        Err(err) => fail_backend(output, &err),
    }
}

/// Rejects `--yes` without explicit `--user` or `--system` when the provider scope is `"ask"`.
pub(crate) fn check_ambiguous_scope(
    cli: &Cli,
    config: &RpmxConfig,
    provider_id: &str,
) -> Option<ExitCode> {
    if cli.user || cli.system {
        return None;
    }
    let ask_source = match provider_id {
        "flatpak" if config.flatpak_scope_setting == ScopeSetting::Ask => {
            Some(("flatpak", "flatpak.scope"))
        }
        "tarball" if config.tarball_scope_setting == ScopeSetting::Ask => {
            Some(("tarball", "tarball.scope"))
        }
        _ => None,
    }?;
    Some(emit_failure(
        cli.output,
        ExitCode::CliUsage,
        "ambiguous_scope",
        &format!(
            "`{}` is set to \"ask\"; pass `--user` or `--system` explicitly when running `{}` with `--yes`.",
            ask_source.1, ask_source.0
        ),
        Some(
            "Re-run with `--user` or `--system`, or change the config setting with `rpmx config set`."
                .to_owned(),
        ),
    ))
}

/// Enforces `security.require_sha256` before applying or elevating a tarball install.
fn check_tarball_sha256_policy(
    cli: &Cli,
    config: &RpmxConfig,
    provider_id: &str,
) -> Option<ExitCode> {
    if config.security.require_sha256
        && provider_id == "tarball"
        && matches!(cli.command, Command::Install { sha256: None, .. })
    {
        return Some(emit_failure(
            cli.output,
            ExitCode::CliUsage,
            "checksum_required",
            "The security.require_sha256 setting requires a checksum for tarball installs.",
            Some("Pass --sha256 with the SHA-256 digest from a trusted source.".to_owned()),
        ));
    }
    None
}

/// Applies `op` via `provider` (or delegates privileged tarball ops to `pkexec`) and emits completion.
fn execute_mutating_apply(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
) -> ExitCode {
    let cli = ctx.cli;
    if provider.id() == "tarball" && provider.requires_elevation_for(op) && !is_effective_root() {
        return elevate_self_single_pkexec(cli, op, ctx.runner);
    }
    ctx.stream_progress.store(true, Ordering::SeqCst);
    let result = provider.apply(op);
    ctx.stream_progress.store(false, Ordering::SeqCst);
    match result {
        Ok(outcome) => emit_done(
            cli.output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(outcome.summary),
        ),
        Err(err) => fail_backend(cli.output, &err),
    }
}

/// Executes the scope-checked two-phase or immediate mutating flow for `provider`.
fn run_mutating(
    ctx: &DispatchCtx<'_>,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
    action_label: &str,
) -> ExitCode {
    let cli = ctx.cli;
    if cli.system && provider.id() == "homebrew" {
        return fail_backend(cli.output, &homebrew_system_scope_error());
    }
    if cli.dry_run {
        return run_mutating_dry_run(cli.output, provider, op);
    }
    if !cli.yes {
        return run_mutating_confirm(cli.output, provider, op, action_label);
    }
    if let Some(code) = check_ambiguous_scope(cli, ctx.config, provider.id())
        .or_else(|| check_tarball_sha256_policy(cli, ctx.config, provider.id()))
    {
        return code;
    }
    execute_mutating_apply(ctx, provider, op)
}

fn merge_provider_results<T, I>(provider_count: usize, results: I) -> Result<Vec<T>, BackendError>
where
    I: IntoIterator<Item = Result<Vec<T>, BackendError>>,
{
    let mut all = Vec::new();
    let mut any_ok = false;
    let mut first_err = None;
    for res in results {
        match res {
            Ok(items) => {
                any_ok = true;
                all.extend(items);
            }
            Err(BackendError::UnsupportedOp(_)) if provider_count > 1 => {}
            Err(err) if first_err.is_none() => first_err = Some(err),
            Err(_) => {}
        }
    }
    if any_ok {
        return Ok(all);
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(all),
    }
}

#[cfg(any(feature = "provider-flatpak", feature = "provider-tarball"))]
fn merge_scoped_list_results<T, const N: usize>(
    output: OutputFormat,
    source: &str,
    scoped_results: [(&str, Result<Vec<T>, BackendError>); N],
) -> Result<Vec<T>, BackendError> {
    let mut all = Vec::new();
    let mut any_ok = false;
    let mut failures: Vec<(&str, BackendError)> = Vec::new();
    for (scope, res) in scoped_results {
        match res {
            Ok(items) => {
                any_ok = true;
                all.extend(items);
            }
            Err(BackendError::UnsupportedOp(_)) => {}
            Err(err) => failures.push((scope, err)),
        }
    }
    if any_ok {
        for (scope, err) in &failures {
            let (_exit_code, err_code) = err.exit_info();
            let _ = emit_event(
                output,
                Event::Warning {
                    code: err_code.to_owned(),
                    message: format!("{source} ({scope}) list failed: {err}"),
                },
            );
        }
        return Ok(all);
    }
    match failures.into_iter().next() {
        Some((_, err)) => Err(err),
        None => Ok(all),
    }
}

pub(crate) fn list_installed_packages(
    ctx: &DispatchCtx<'_>,
) -> Result<Vec<PackageSummary>, BackendError> {
    if ctx.cli.user || ctx.cli.system {
        return collect_from_providers(ctx.ordered, |p| p.list(ListFilter::Installed));
    }

    let mut results = Vec::with_capacity(ctx.ordered.len());
    for provider in ctx.ordered {
        let res = match provider.id() {
            #[cfg(feature = "provider-flatpak")]
            "flatpak" => {
                let user_res = FlatpakProvider::new(FlatpakScope::User, ctx.runner)
                    .with_offline(ctx.config.offline)
                    .list(ListFilter::Installed);
                let sys_res = FlatpakProvider::new(FlatpakScope::System, ctx.runner)
                    .with_offline(ctx.config.offline)
                    .list(ListFilter::Installed);
                merge_scoped_list_results(
                    ctx.cli.output,
                    "flatpak",
                    [("user", user_res), ("system", sys_res)],
                )
            }
            #[cfg(feature = "provider-tarball")]
            "tarball" => {
                let user_res = TarballProvider::from_env(StateScope::User, None, ctx.runner)
                    .list(ListFilter::Installed);
                let sys_res = TarballProvider::from_env(StateScope::System, None, ctx.runner)
                    .list(ListFilter::Installed);
                merge_scoped_list_results(
                    ctx.cli.output,
                    "tarball",
                    [("user", user_res), ("system", sys_res)],
                )
            }
            _ => provider.list(ListFilter::Installed),
        };
        results.push(res);
    }
    merge_provider_results(results.len(), results)
}

fn collect_from_providers<T, F>(
    providers: &[&dyn SourceProvider],
    mut fetch: F,
) -> Result<Vec<T>, BackendError>
where
    F: FnMut(&dyn SourceProvider) -> Result<Vec<T>, BackendError>,
{
    let count = providers.len();
    merge_provider_results(count, providers.iter().map(|p| fetch(*p)))
}

fn concurrent_search(
    ctx: &DispatchCtx<'_>,
    providers: &[&dyn SourceProvider],
    query: &str,
) -> Result<Vec<PackageSummary>, BackendError> {
    let chunk_size = usize::from(ctx.config.downloads.parallel).max(1);
    if chunk_size <= 1 || providers.len() <= 1 {
        return collect_from_providers(providers, |p| p.search(query));
    }

    let (info, config, cli, runner) = (ctx.info, ctx.config, ctx.cli, ctx.runner);
    let provider_ids: Vec<&'static str> = providers.iter().map(|p| p.id()).collect();
    let count = provider_ids.len();
    let mut chunk_results = Vec::with_capacity(count);

    for chunk in provider_ids.chunks(chunk_size) {
        let batch: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&id| {
                    scope.spawn(move || {
                        let adapter = adapter_for_settings(
                            info,
                            Some(config.downloads.parallel),
                            config.offline,
                            runner,
                        );
                        let registry = build_registry(&RegistryBuildContext {
                            info,
                            native_adapter: adapter.as_ref(),
                            config,
                            cli,
                            sha256: None,
                            runner,
                        });
                        registry.iter().find(|e| e.provider.id() == id).map_or_else(
                            || Err(BackendError::NotFound(id.to_owned())),
                            |e| e.provider.search(query),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(BackendError::Io("search worker panicked".into())))
                })
                .collect()
        });
        chunk_results.extend(batch);
    }

    merge_provider_results(count, chunk_results)
}

fn find_first_info(
    providers: &[&dyn SourceProvider],
    pkg: &str,
) -> Result<PackageDetails, BackendError> {
    let mut last_err = None;
    for provider in providers {
        match provider.info(pkg) {
            Ok(details) => return Ok(details),
            Err(err @ (BackendError::NotFound(_) | BackendError::UnsupportedOp(_))) => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| BackendError::NotFound(pkg.to_owned())))
}

fn looks_like_tarball_target(target: &str) -> bool {
    let clean = target
        .split('?')
        .next()
        .unwrap_or(target)
        .to_ascii_lowercase();
    [
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".tar",
    ]
    .iter()
    .any(|ext| clean.ends_with(ext))
}

fn find_provider_by_id<'a>(
    providers: &[&'a dyn SourceProvider],
    id: &str,
) -> Option<&'a dyn SourceProvider> {
    providers.iter().copied().find(|p| p.id() == id)
}

fn has_extension_ci(ext: Option<&std::ffi::OsStr>, expected: &[&str]) -> bool {
    ext.is_some_and(|e| expected.iter().any(|cand| e.eq_ignore_ascii_case(cand)))
}

fn resolve_install_target_provider<'a>(
    providers: &[&'a dyn SourceProvider],
    target: &str,
) -> Option<&'a dyn SourceProvider> {
    let no_query = target.split('?').next().unwrap_or(target);
    let ext = Path::new(no_query).extension();
    let is_tarball = looks_like_tarball_target(target);
    let is_local_or_rpm = has_extension_ci(ext, &["rpm"])
        || target.starts_with('/')
        || target.starts_with("./")
        || target.starts_with("../");
    [
        (has_extension_ci(ext, &["flatpak", "flatpakref"]), "flatpak"),
        (has_extension_ci(ext, &["appimage"]), "appimage"),
        (is_tarball, "tarball"),
        (
            !is_tarball && target.starts_with("https://github.com/"),
            "github-releases",
        ),
        (is_local_or_rpm, "native"),
    ]
    .into_iter()
    .filter(|(matched, _)| *matched)
    .find_map(|(_, id)| find_provider_by_id(providers, id))
}

fn provider_accepts_install_plan(provider: &dyn SourceProvider, op: &MutatingOp) -> bool {
    match provider.plan(op) {
        Ok(_) => true,
        Err(
            BackendError::CommandFailed { .. }
            | BackendError::ElevationFailed(_)
            | BackendError::Cancelled(_),
        ) => provider.id() == "native",
        Err(_) => false,
    }
}

fn provider_has_installed_target(provider: &dyn SourceProvider, pkg: &str, trimmed: &str) -> bool {
    match provider.info(pkg) {
        Ok(d) => d.installed,
        Err(_) if provider.id() != "native" => {
            provider.list(ListFilter::Installed).is_ok_and(|items| {
                items
                    .iter()
                    .any(|item| item.installed && item.name.eq_ignore_ascii_case(trimmed))
            })
        }
        Err(_) => false,
    }
}

pub(crate) fn probe_provider_by_state<'a>(
    providers: &[&'a dyn SourceProvider],
    op: &MutatingOp,
) -> Option<&'a dyn SourceProvider> {
    match op {
        MutatingOp::Install { .. } => providers
            .iter()
            .copied()
            .find(|&p| provider_accepts_install_plan(p, op)),
        MutatingOp::Remove { pkg, .. } | MutatingOp::Update { pkg: Some(pkg) } => {
            let trimmed = pkg.trim();
            providers
                .iter()
                .copied()
                .find(|&p| provider_has_installed_target(p, pkg, trimmed))
        }
        _ => None,
    }
}

fn resolve_mutating_provider<'a>(
    providers: &[&'a dyn SourceProvider],
    op: &MutatingOp,
) -> &'a dyn SourceProvider {
    if let MutatingOp::Install { target } = op
        && let Some(hit) = resolve_install_target_provider(providers, target)
    {
        return hit;
    }
    if providers.len() > 1
        && let Some(hit) = probe_provider_by_state(providers, op)
    {
        return hit;
    }
    providers[0]
}

pub(crate) fn emit_query_result<T: Serialize>(
    output: OutputFormat,
    kind: &str,
    result: Result<Vec<T>, BackendError>,
    noun: &str,
) -> ExitCode {
    match result {
        Ok(items) => {
            if let Err(code) = emit_items(output, kind, &items) {
                return code;
            }
            emit_done(
                output,
                ExitCode::Ok,
                false,
                false,
                Some(format!("Listed {} {noun}", items.len())),
            )
        }
        Err(err) => fail_backend(output, &err),
    }
}

/// Excludes user-scoped `homebrew` from auto-routing when `--system` is active without `--from`.
pub(crate) fn exclude_homebrew_system_auto(
    cli: &Cli,
    from: Option<&str>,
    targets: &mut Vec<&dyn SourceProvider>,
) -> Result<(), ExitCode> {
    if cli.system && from.is_none() {
        targets.retain(|p| p.id() != "homebrew");
        if targets.is_empty() {
            return Err(fail_backend(cli.output, &homebrew_system_scope_error()));
        }
    }
    Ok(())
}

/// Filters removal candidate providers to match explicit `--user` or `--system` scope flags.
pub(crate) fn filter_remove_scope_targets(
    cli: &Cli,
    op: &MutatingOp,
    targets: &mut Vec<&dyn SourceProvider>,
) -> Result<(), ExitCode> {
    // Restrict discovery as well as execution when the same package exists in both scopes.
    if matches!(op, MutatingOp::Remove { .. }) && (cli.user || cli.system) {
        targets.retain(|provider| provider.requires_elevation_for(op) == cli.system);
        if targets.is_empty() {
            let scope = if cli.system { "--system" } else { "--user" };
            return Err(fail_backend(
                cli.output,
                &BackendError::UnsupportedOp(format!(
                    "The selected sources do not support {scope} removal."
                )),
            ));
        }
    }
    Ok(())
}

/// Rejects `--sha256` when routing resolved to a provider other than `tarball` or `github-releases`.
fn validate_sha256_flag(cli: &Cli, provider_id: &str) -> Result<(), ExitCode> {
    if let Command::Install {
        sha256: Some(_), ..
    } = &cli.command
        && !matches!(provider_id, "tarball" | "github-releases")
    {
        return Err(fail_backend(
            cli.output,
            &BackendError::UnsupportedOp(format!(
                "--sha256 checksum verification applies to tarball and github-releases installs (resolved `{provider_id}`)"
            )),
        ));
    }
    Ok(())
}

/// Rejects `--delete-data` when unsupported by the selected provider or combined with `--system`.
pub(crate) fn validate_delete_data_flag(
    cli: &Cli,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
) -> Result<(), ExitCode> {
    if !matches!(
        op,
        MutatingOp::Remove {
            delete_data: true,
            ..
        }
    ) {
        return Ok(());
    }
    if !provider.supports_delete_data() {
        return Err(fail_backend(
            cli.output,
            &BackendError::UnsupportedOp(format!(
                "source `{}` does not support `--delete-data` in this scope",
                provider.id()
            )),
        ));
    }
    if cli.system && provider.id() != "flatpak" {
        return Err(fail_backend(
            cli.output,
            &BackendError::UnsupportedOp(format!(
                "`--delete-data` cannot be used with `--system` for `{}`",
                provider.id()
            )),
        ));
    }
    Ok(())
}

/// Routes a mutating operation to its target provider, validates flags, and executes `run_mutating`.
fn run_routed_mutation(
    ctx: &DispatchCtx<'_>,
    from: Option<&str>,
    op: &MutatingOp,
    action: &str,
) -> ExitCode {
    let mut targets = match select_providers(ctx.cli.output, from, ctx.ordered, ctx.registry) {
        Ok(t) => t,
        Err(code) => return code,
    };
    if let Err(code) = exclude_homebrew_system_auto(ctx.cli, from, &mut targets)
        .and_then(|()| filter_remove_scope_targets(ctx.cli, op, &mut targets))
    {
        return code;
    }
    let provider = if from.is_some() {
        targets[0]
    } else {
        resolve_mutating_provider(&targets, op)
    };
    if let Err(code) = validate_sha256_flag(ctx.cli, provider.id())
        .and_then(|()| validate_delete_data_flag(ctx.cli, provider, op))
    {
        return code;
    }
    run_mutating(ctx, provider, op, action)
}

fn dispatch_sources(ctx: &DispatchCtx<'_>, action: &SourcesAction) -> ExitCode {
    match action {
        SourcesAction::List { from } => {
            match select_providers(ctx.cli.output, from.as_deref(), ctx.ordered, ctx.registry) {
                Ok(targets) => emit_query_result(
                    ctx.cli.output,
                    "source",
                    collect_from_providers(&targets, |p| p.sources_list()),
                    "source(s)",
                ),
                Err(code) => code,
            }
        }
        SourcesAction::Add { name, uri, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                ctx,
                Some(src),
                &MutatingOp::SourceAdd {
                    name: name.clone(),
                    uri: uri.clone(),
                },
                "sources-add",
            )
        }
        SourcesAction::Disable { name, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                ctx,
                Some(src),
                &MutatingOp::SourceDisable { name: name.clone() },
                "sources-disable",
            )
        }
        SourcesAction::Remove { name, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                ctx,
                Some(src),
                &MutatingOp::SourceRemove { name: name.clone() },
                "sources-remove",
            )
        }
    }
}

fn collect_merged_history(
    ordered: &[&dyn SourceProvider],
) -> Result<Vec<HistoryRecord>, BackendError> {
    collect_merged_history_with_store(ordered, &StateStore::from_env())
}

/// Merges native backend transaction history with user and system `SQLite` state stores without duplicates.
fn collect_merged_history_with_store(
    ordered: &[&dyn SourceProvider],
    store: &StateStore,
) -> Result<Vec<HistoryRecord>, BackendError> {
    let backend_providers: Vec<&dyn SourceProvider> = ordered
        .iter()
        .copied()
        .filter(|p| {
            !matches!(
                p.id(),
                "homebrew" | "appimage" | "tarball" | "cargo-binstall" | "github-releases"
            )
        })
        .collect();
    let mut records = if backend_providers.is_empty() {
        Vec::new()
    } else {
        merge_provider_results(
            ordered.len().max(2),
            backend_providers.iter().map(|p| p.history()),
        )?
    };
    for src in ["appimage", "tarball", "github-releases"] {
        records.extend(store.history_from_journal(None, Some(src))?);
    }
    records.extend(store.read_merged_history()?);
    Ok(records)
}

fn dispatch_info_command(ctx: &DispatchCtx<'_>, pkg: &str, from: Option<&str>) -> ExitCode {
    let output = ctx.cli.output;
    let targets = match select_providers(output, from, ctx.ordered, ctx.registry) {
        Ok(t) => t,
        Err(code) => return code,
    };
    match find_first_info(&targets, pkg) {
        Ok(details) => {
            if let Err(code) = emit_items(output, "package-info", &[details]) {
                return code;
            }
            emit_done(output, ExitCode::Ok, false, false, None)
        }
        Err(err) => fail_backend(output, &err),
    }
}

fn dispatch_search_command(
    ctx: &DispatchCtx<'_>,
    query: &str,
    from: Option<&str>,
    provides: bool,
) -> ExitCode {
    let output = ctx.cli.output;
    let targets = match select_providers(output, from, ctx.ordered, ctx.registry) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let result = if provides {
        collect_from_providers(&targets, |p| p.search_provides(query))
    } else {
        concurrent_search(ctx, &targets, query)
    };
    emit_query_result(output, "package", result, "result(s)")
}

fn command_to_routed_mutation(cmd: &Command) -> Option<(&'static str, Option<&str>, MutatingOp)> {
    match cmd {
        Command::Install { target, from, .. } => Some((
            "install",
            from.as_deref(),
            MutatingOp::Install {
                target: target.clone(),
            },
        )),
        Command::Remove {
            pkgs,
            from,
            target_specs,
            delete_data,
        } if target_specs.is_empty() && pkgs.len() == 1 => Some((
            "remove",
            from.as_deref(),
            MutatingOp::Remove {
                pkg: pkgs[0].clone(),
                delete_data: *delete_data,
            },
        )),
        Command::Update { pkg, from } => Some((
            "update",
            from.as_deref(),
            MutatingOp::Update { pkg: pkg.clone() },
        )),
        Command::Rollback { tx_id, from } => Some((
            "rollback",
            from.as_deref(),
            MutatingOp::Rollback {
                tx_id: tx_id.clone(),
            },
        )),
        _ => None,
    }
}

fn dispatch_query_command(ctx: &DispatchCtx<'_>) -> Option<ExitCode> {
    let cli = ctx.cli;
    match &cli.command {
        Command::List {
            installed: _,
            updates,
            include_meta,
        } => Some(dispatch_list_command(ctx, *updates, *include_meta)),
        Command::Info { pkg, from } => Some(dispatch_info_command(ctx, pkg, from.as_deref())),
        Command::Search {
            query,
            from,
            provides,
        } => Some(dispatch_search_command(
            ctx,
            query,
            from.as_deref(),
            *provides,
        )),
        Command::History => Some(emit_query_result(
            cli.output,
            "history-entry",
            collect_merged_history(ctx.ordered),
            "history entry/entries",
        )),
        _ => None,
    }
}

fn dispatch_provider_command(ctx: &DispatchCtx<'_>) -> ExitCode {
    if let Some(code) = dispatch_query_command(ctx) {
        return code;
    }
    if let Some((action, from, op)) = command_to_routed_mutation(&ctx.cli.command) {
        return run_routed_mutation(ctx, from, &op, action);
    }
    let native = ctx.registry[0].provider.as_ref();
    match &ctx.cli.command {
        Command::Upgrade => run_mutating(ctx, native, &MutatingOp::Upgrade, "upgrade"),
        Command::Sources { action } => dispatch_sources(ctx, action),
        Command::Remove { .. }
        | Command::Adopt { .. }
        | Command::Cleanup { .. }
        | Command::OstreeOverride { .. } => dispatch_lifecycle_command(ctx),
        _ => unreachable!("command handled prior to provider dispatch"),
    }
}

fn worker_usage_err(output: OutputFormat, msg: &str) -> ExitCode {
    emit_failure(
        output,
        ExitCode::CliUsage,
        "invalid_elevated_worker",
        msg,
        None,
    )
}

fn parse_worker_install_op<'a>(
    target: &str,
    from: Option<&'a str>,
    sha256: Option<&str>,
) -> Result<(MutatingOp, Option<&'a str>, Option<String>), String> {
    validate_non_flag(target, "install target").map_err(|e| e.to_string())?;
    if let Some(hex) = sha256 {
        let trimmed = hex.trim();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid `--sha256` checksum supplied to `--elevated-worker`.".to_owned());
        }
    }
    Ok((
        MutatingOp::Install {
            target: target.to_owned(),
        },
        from,
        sha256.map(str::to_owned),
    ))
}

fn parse_worker_remove_op<'a>(
    pkg: &str,
    from: Option<&'a str>,
    delete_data: bool,
) -> Result<(MutatingOp, Option<&'a str>, Option<String>), String> {
    if delete_data {
        return Err("`--elevated-worker` forbids `--delete-data`.".to_owned());
    }
    validate_non_flag(pkg, "package name").map_err(|e| e.to_string())?;
    Ok((
        MutatingOp::Remove {
            pkg: pkg.to_owned(),
            delete_data: false,
        },
        from,
        None,
    ))
}

fn check_elevated_worker_flags(cli: &Cli) -> Result<(), String> {
    if cli.yes && !cli.dry_run && !cli.user && cli.system {
        Ok(())
    } else {
        Err(
            "`--elevated-worker` requires `--system --yes` and forbids `--user` or `--dry-run`."
                .to_owned(),
        )
    }
}

fn parse_worker_rollback_op<'a>(
    tx_id: Option<&str>,
    from: Option<&'a str>,
) -> Result<(MutatingOp, Option<&'a str>, Option<String>), String> {
    if let Some(id) = tx_id {
        validate_non_flag(id, "transaction ID").map_err(|e| e.to_string())?;
    }
    Ok((
        MutatingOp::Rollback {
            tx_id: tx_id.map(str::to_owned),
        },
        from,
        None,
    ))
}

fn dispatch_worker_subcommand(
    command: &Command,
) -> Result<(MutatingOp, Option<&str>, Option<String>), String> {
    match command {
        Command::Install {
            target,
            from,
            sha256,
        } => parse_worker_install_op(target, from.as_deref(), sha256.as_deref()),
        Command::Remove {
            pkgs,
            from,
            target_specs,
            delete_data,
        } => {
            if !target_specs.is_empty() {
                return Err("`--elevated-worker` does not support `--target-spec`.".to_owned());
            }
            if pkgs.len() > 1 {
                return Err(
                    "`--elevated-worker` does not support batch multi-package removal.".to_owned(),
                );
            }
            parse_worker_remove_op(&pkgs[0], from.as_deref(), *delete_data)
        }
        Command::Rollback { tx_id, from } => {
            parse_worker_rollback_op(tx_id.as_deref(), from.as_deref())
        }
        _ => Err(
            "`--elevated-worker` permits only `install`, `remove`, and `rollback` operations."
                .to_owned(),
        ),
    }
}

fn parse_elevated_worker_op(cli: &Cli) -> Result<(MutatingOp, Option<String>), String> {
    check_elevated_worker_flags(cli)?;
    let (operation, source_from, sha256) = dispatch_worker_subcommand(&cli.command)?;
    if !source_from.is_some_and(|source_name| source_name.eq_ignore_ascii_case("tarball")) {
        return Err("`--elevated-worker` strictly requires `--from tarball`.".to_owned());
    }
    Ok((operation, sha256))
}

fn validate_elevated_worker(cli: &Cli) -> Result<(MutatingOp, Option<String>), ExitCode> {
    parse_elevated_worker_op(cli).map_err(|msg| worker_usage_err(cli.output, &msg))
}

#[cfg(feature = "provider-tarball")]
fn run_elevated_worker(cli: &Cli, cancel_flag: Arc<AtomicBool>) -> ExitCode {
    let (op, sha256) = match validate_elevated_worker(cli) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let system_worker = match rpmx_core::adapter::effective_uid() {
        Some(0) => true,
        // Only unprivileged test processes may use mock tools and temporary state.
        Some(_)
            if is_effective_root()
                && env::var_os("MOCK_BACKEND").is_some_and(|v| !v.is_empty()) =>
        {
            false
        }
        _ => {
            return fail_backend(
                cli.output,
                &BackendError::ElevationFailed(
                    "The system tarball worker requires administrator authorization.".to_owned(),
                ),
            );
        }
    };
    let defaults = RpmxConfig::default();
    let logger = Arc::new(DiagnosticLogger::from_env(defaults.logs.retention));
    let gate = Arc::new(AtomicBool::new(true));
    let runner = SystemRunner {
        verbose: cli.verbose,
        system_tarball_worker: system_worker,
        cancel_flag: Some(cancel_flag),
        timeout: None,
        progress_sink: Some(make_progress_sink(cli.output, gate)),
        raw_v1_sink: None,
        log_sink: Some(make_log_sink(logger)),
    };
    let provider = if system_worker {
        let paths = rpmx_core::source::TarballPaths {
            prefix: PathBuf::from("/usr/local"),
            state: rpmx_core::state::resolve_state_paths_with(None, None, None, None),
        };
        TarballProvider::with_paths(StateScope::System, paths, sha256, &runner)
    } else {
        TarballProvider::from_env(StateScope::System, sha256, &runner)
    }
    .with_backup_policy(
        defaults.rollback.backup_on_overwrite,
        defaults.rollback.max_backups as usize,
    );
    match provider.apply(&op) {
        Ok(outcome) => emit_done(
            cli.output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(outcome.summary),
        ),
        Err(err) => fail_backend(cli.output, &err),
    }
}

#[cfg(not(feature = "provider-tarball"))]
fn run_elevated_worker(cli: &Cli, _cancel_flag: Arc<AtomicBool>) -> ExitCode {
    if let Err(code) = validate_elevated_worker(cli) {
        return code;
    }
    emit_failure(
        cli.output,
        ExitCode::CliUsage,
        "tarball_disabled",
        "Tarball provider is disabled in this build.",
        None,
    )
}

fn load_for_config_cmd() -> Result<RpmxConfig, String> {
    if let Some(explicit) = std::env::var_os("RPMX_CONFIG").filter(|v| !v.is_empty())
        && !Path::new(&explicit).exists()
    {
        return Ok(RpmxConfig::default());
    }
    RpmxConfig::load()
}

const ZYPP_MAX_CONN_KEY: &str = "system.zypp.max_concurrent_connections";

fn is_zypp_max_conn_key(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case(ZYPP_MAX_CONN_KEY)
}

fn config_fail(output: OutputFormat, exit_code: ExitCode, code: &str, msg: &str) -> ExitCode {
    emit_failure(output, exit_code, code, msg, None)
}

fn emit_single_config_entry(
    output: OutputFormat,
    entry: &ConfigEntry,
    summary: Option<String>,
) -> ExitCode {
    if let Err(code) = emit_items(output, "config-entry", std::slice::from_ref(entry)) {
        return code;
    }
    emit_done(output, ExitCode::Ok, false, false, summary)
}

fn run_config_command(cli: &Cli, action: &ConfigAction) -> ExitCode {
    let mut cfg = match load_for_config_cmd() {
        Ok(c) => c,
        Err(msg) => return config_fail(cli.output, ExitCode::GeneralError, "config_error", &msg),
    };

    match action {
        ConfigAction::List => run_config_list(cli, &cfg),
        ConfigAction::Get { key } => run_config_get(cli, &cfg, key),
        ConfigAction::Set { key, value } => run_config_set(cli, &mut cfg, key, value),
        ConfigAction::Reset { key } => run_config_reset(cli, &mut cfg, key.as_deref()),
        ConfigAction::Export { path } => run_config_export(cli, &cfg, path.as_deref()),
        ConfigAction::Import { path } => run_config_import(cli, path),
    }
}

fn run_config_list(cli: &Cli, cfg: &RpmxConfig) -> ExitCode {
    let mut items: Vec<ConfigEntry> = cfg
        .entries()
        .into_iter()
        .map(|(key, value)| ConfigEntry::writable(key, value))
        .collect();
    if let Some(zypp_conn) = read_host_zypp_max_concurrent_connections() {
        items.push(ConfigEntry::read_only(
            ZYPP_MAX_CONN_KEY.to_owned(),
            zypp_conn.to_string(),
        ));
    }
    if let Err(code) = emit_items(cli.output, "config-entry", &items) {
        return code;
    }
    emit_done(
        cli.output,
        ExitCode::Ok,
        false,
        false,
        Some(format!("Listed {} config entries", items.len())),
    )
}

fn run_config_get(cli: &Cli, cfg: &RpmxConfig, key: &str) -> ExitCode {
    let entry = if is_zypp_max_conn_key(key) {
        let Some(n) = read_host_zypp_max_concurrent_connections() else {
            return config_fail(
                cli.output,
                ExitCode::NotFound,
                "config_key_not_found",
                "No openSUSE zypp download.max_concurrent_connections setting found.",
            );
        };
        ConfigEntry::read_only(ZYPP_MAX_CONN_KEY.to_owned(), n.to_string())
    } else {
        match cfg.get(key) {
            Ok(value) => ConfigEntry::writable(key.trim().to_ascii_lowercase(), value),
            Err(msg) => {
                return config_fail(cli.output, ExitCode::CliUsage, "invalid_config_key", &msg);
            }
        }
    };
    emit_single_config_entry(cli.output, &entry, None)
}

fn save_config_or_fail(cli: &Cli, cfg: &RpmxConfig) -> Result<(), ExitCode> {
    cfg.save().map(|_| ()).map_err(|msg| {
        config_fail(
            cli.output,
            ExitCode::GeneralError,
            "config_save_failed",
            &msg,
        )
    })
}

fn save_and_finish_config(cli: &Cli, cfg: &RpmxConfig, summary: String) -> ExitCode {
    if let Err(code) = save_config_or_fail(cli, cfg) {
        return code;
    }
    emit_done(cli.output, ExitCode::Ok, false, false, Some(summary))
}

fn run_config_set(cli: &Cli, cfg: &mut RpmxConfig, key: &str, value: &str) -> ExitCode {
    if is_zypp_max_conn_key(key) {
        return config_fail(
            cli.output,
            ExitCode::CliUsage,
            "read_only_setting",
            "`system.zypp.max_concurrent_connections` is host-managed in zypp.conf.",
        );
    }
    if let Err(msg) = cfg.set(key, value) {
        return config_fail(cli.output, ExitCode::CliUsage, "invalid_config_value", &msg);
    }
    if let Err(code) = save_config_or_fail(cli, cfg) {
        return code;
    }
    let norm_key = key.trim().to_ascii_lowercase();
    let entry = ConfigEntry::writable(
        norm_key.clone(),
        cfg.get(key).unwrap_or_else(|_| value.to_owned()),
    );
    emit_single_config_entry(cli.output, &entry, Some(format!("Updated {norm_key}")))
}

fn run_config_reset(cli: &Cli, cfg: &mut RpmxConfig, key: Option<&str>) -> ExitCode {
    if let Err(msg) = cfg.reset(key) {
        return config_fail(cli.output, ExitCode::CliUsage, "invalid_config_key", &msg);
    }
    save_and_finish_config(cli, cfg, "Reset configuration defaults".to_owned())
}

fn run_config_export(cli: &Cli, cfg: &RpmxConfig, path: Option<&Path>) -> ExitCode {
    let toml_text = cfg.to_toml();
    if let Some(target) = path {
        if let Err(err) = fs::write(target, toml_text) {
            return config_fail(
                cli.output,
                ExitCode::GeneralError,
                "config_export_failed",
                &format!("failed writing {}: {err}", target.display()),
            );
        }
        return emit_done(
            cli.output,
            ExitCode::Ok,
            false,
            false,
            Some(format!("Exported configuration to {}", target.display())),
        );
    }
    let _ = write_stdout_line(&toml_text);
    emit_done(cli.output, ExitCode::Ok, false, false, None)
}

fn run_config_import(cli: &Cli, path: &Path) -> ExitCode {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            return config_fail(
                cli.output,
                ExitCode::GeneralError,
                "config_import_failed",
                &format!("failed reading {}: {err}", path.display()),
            );
        }
    };
    let imported = match RpmxConfig::parse(&raw) {
        Ok(parsed) => parsed,
        Err(msg) => {
            return config_fail(cli.output, ExitCode::CliUsage, "invalid_config_file", &msg);
        }
    };
    save_and_finish_config(
        cli,
        &imported,
        format!("Imported configuration from {}", path.display()),
    )
}

#[derive(Serialize)]
struct DiagnosticsBundle<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    exported_path: Option<String>,
    issue_url: String,
    report: &'a DiagnosticReport,
}

fn write_diagnostics_stdout(output: OutputFormat, report: &DiagnosticReport) -> ExitCode {
    let mut out = io::stdout().lock();
    write_diagnostics_to(&mut out, output, report)
}

fn write_diagnostics_to<W: io::Write>(
    mut out: W,
    output: OutputFormat,
    report: &DiagnosticReport,
) -> ExitCode {
    let md = report.to_markdown();
    match out.write_all(md.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::Ok,
        Err(err) if err.kind() == ErrorKind::BrokenPipe => ExitCode::Ok,
        Err(err) => emit_failure(
            output,
            ExitCode::GeneralError,
            "diagnostics_export_failed",
            &format!("failed writing diagnostics to stdout: {err}"),
            None,
        ),
    }
}

fn run_diagnostics_command(
    cli: &Cli,
    export: Option<&Path>,
    template: &str,
    tail: usize,
) -> ExitCode {
    let export_stdout = export.is_some_and(|p| p == Path::new("-"));
    if export_stdout && cli.output == OutputFormat::Json {
        return emit_failure(
            cli.output,
            ExitCode::CliUsage,
            "invalid_export_target",
            "`--export -` cannot be combined with `--output json`; omit `--output json` or pass a file path.",
            None,
        );
    }

    let tmpl = match IssueTemplate::parse(template) {
        Ok(t) => t,
        Err(msg) => {
            return emit_failure(
                cli.output,
                ExitCode::CliUsage,
                "invalid_template",
                &msg,
                None,
            );
        }
    };
    let cfg = load_for_config_cmd().unwrap_or_default();
    let logger = DiagnosticLogger::from_env(cfg.logs.retention);
    let report = collect_diagnostics(&cfg, &logger, tail);

    if export_stdout {
        return write_diagnostics_stdout(cli.output, &report);
    }

    let exported_path = match export
        .map(|path| export_report(path, &report).map(|()| path.to_string_lossy().into_owned()))
    {
        Some(Ok(saved)) => Some(saved),
        Some(Err(msg)) => {
            return emit_failure(
                cli.output,
                ExitCode::GeneralError,
                "diagnostics_export_failed",
                &msg,
                None,
            );
        }
        None => None,
    };

    let issue_url = build_github_issue_url(DEFAULT_REPO_URL, tmpl, &report);
    let bundle = DiagnosticsBundle {
        exported_path,
        issue_url,
        report: &report,
    };
    if let Err(code) = emit_items(cli.output, "diagnostics", &[bundle]) {
        return code;
    }
    emit_done(
        cli.output,
        ExitCode::Ok,
        false,
        false,
        Some("Collected redacted diagnostics.".to_owned()),
    )
}

fn cli_install_sha256(cli: &Cli) -> Option<&str> {
    match &cli.command {
        Command::Install { sha256, .. } => sha256.as_deref(),
        _ => None,
    }
}

fn dispatch_with_config_and_info(
    cli: &Cli,
    config: &RpmxConfig,
    info: &DistroInfo,
    cancel_flag: Arc<AtomicBool>,
) -> ExitCode {
    let logger = Arc::new(DiagnosticLogger::from_env(config.logs.retention));
    let start_msg = format!(
        "start command={} dry_run={}",
        cli.command.name(),
        cli.dry_run
    );
    let _ = logger.append("INFO", &start_msg);
    let stream_progress = Arc::new(AtomicBool::new(false));
    let runner = build_cli_system_runner(cli, config, cancel_flag, &stream_progress, &logger);
    let adapter = adapter_for_settings(
        info,
        Some(config.downloads.parallel),
        config.offline,
        &runner,
    );
    let registry = build_registry(&RegistryBuildContext {
        info,
        native_adapter: adapter.as_ref(),
        config,
        cli,
        sha256: cli_install_sha256(cli),
        runner: &runner,
    });
    let ordered = ordered_available_providers(config, &registry);
    let ctx = DispatchCtx {
        cli,
        info,
        config,
        native_adapter: adapter.as_ref(),
        ordered: &ordered,
        registry: &registry,
        runner: &runner,
        stream_progress: &stream_progress,
    };
    let code = dispatch_provider_command(&ctx);
    let done_msg = format!(
        "done command={} exit_code={}",
        cli.command.name(),
        code.code()
    );
    let _ = logger.append(dispatch_done_log_level(code), &done_msg);
    code
}

fn run_provider_dispatch_main(cli: &Cli, cancel_flag: Arc<AtomicBool>) -> ExitCode {
    match (RpmxConfig::load(), detect_host()) {
        (Err(msg), _) => emit_failure(
            cli.output,
            ExitCode::GeneralError,
            "config_error",
            &msg,
            None,
        ),
        (_, Err(err)) => fail_detect(cli.output, &err),
        (Ok(config), Ok(info)) => dispatch_with_config_and_info(cli, &config, &info, cancel_flag),
    }
}

fn build_cli_system_runner(
    cli: &Cli,
    config: &RpmxConfig,
    cancel_flag: Arc<AtomicBool>,
    stream_progress: &Arc<AtomicBool>,
    logger: &Arc<DiagnosticLogger>,
) -> SystemRunner {
    SystemRunner {
        verbose: cli.verbose || config.logs.verbose,
        cancel_flag: Some(cancel_flag),
        timeout: Some(std::time::Duration::from_secs(u64::from(
            config.network.timeout_secs,
        ))),
        progress_sink: Some(make_progress_sink(cli.output, Arc::clone(stream_progress))),
        log_sink: Some(make_log_sink(Arc::clone(logger))),
        ..SystemRunner::default()
    }
}

const fn dispatch_done_log_level(code: ExitCode) -> &'static str {
    if matches!(code, ExitCode::Ok | ExitCode::ConfirmRequired) {
        "INFO"
    } else {
        "WARN"
    }
}

fn main() -> ProcessExitCode {
    let cli = Cli::parse();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let signal_flag = Arc::clone(&cancel_flag);
    let _ = ctrlc::set_handler(move || {
        signal_flag.store(true, Ordering::SeqCst);
    });

    if cli.elevated_worker {
        let exit_code = run_elevated_worker(&cli, cancel_flag);
        return ProcessExitCode::from(u8::try_from(exit_code.code()).unwrap_or(1));
    }

    emit_event(
        cli.output,
        Event::Start {
            command: cli.command.name().to_owned(),
            dry_run: cli.dry_run,
            elevated: is_effective_root(),
        },
    );

    let exit_code = match &cli.command {
        Command::Detect => run_detect(cli.output),
        Command::Config { action } => run_config_command(&cli, action),
        Command::Diagnostics {
            export,
            template,
            tail,
        } => run_diagnostics_command(&cli, export.as_deref(), template, *tail),
        _ => run_provider_dispatch_main(&cli, cancel_flag),
    };

    ProcessExitCode::from(u8::try_from(exit_code.code()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_install_with_json_and_yes() {
        let cli = Cli::try_parse_from(["rpmx", "--output", "json", "--yes", "install", "ripgrep"])
            .expect("parse");
        assert_eq!(cli.output, OutputFormat::Json);
        assert!(cli.yes);
        assert!(matches!(cli.command, Command::Install { .. }));
    }

    #[test]
    fn parses_remove_with_and_without_delete_data_only_on_remove() {
        let default_rm =
            Cli::try_parse_from(["rpmx", "remove", "DemoApp"]).expect("parse default remove");
        assert!(matches!(
            default_rm.command,
            Command::Remove {
                pkgs,
                from: None,
                target_specs,
                delete_data: false
            } if pkgs == ["DemoApp"] && target_specs.is_empty()
        ));

        let optin_rm = Cli::try_parse_from(["rpmx", "remove", "--delete-data", "DemoApp"])
            .expect("parse --delete-data remove");
        assert!(matches!(
            optin_rm.command,
            Command::Remove {
                pkgs,
                from: None,
                target_specs,
                delete_data: true
            } if pkgs == ["DemoApp"] && target_specs.is_empty()
        ));

        assert!(
            Cli::try_parse_from(["rpmx", "install", "--delete-data", "DemoApp"]).is_err(),
            "--delete-data must only be valid on `remove`"
        );
    }

    fn cli_test_dir(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-cli-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir test dir");
        dir
    }

    struct StubProvider {
        id: &'static str,
        elevate: bool,
        info_res: Result<PackageDetails, BackendError>,
        list_items: Vec<(&'static str, bool)>,
        history_res: Result<Vec<HistoryRecord>, BackendError>,
        plan_res: Result<(), BackendError>,
        panic_on_plan: bool,
    }

    impl StubProvider {
        fn new(id: &'static str) -> Self {
            Self {
                id,
                elevate: false,
                info_res: Err(BackendError::NotFound(id.to_owned())),
                list_items: Vec::new(),
                history_res: Ok(Vec::new()),
                plan_res: Err(BackendError::NotFound("stub".to_owned())),
                panic_on_plan: false,
            }
        }
        fn elevate(mut self) -> Self {
            self.elevate = true;
            self
        }
        fn info_res(mut self, res: Result<PackageDetails, BackendError>) -> Self {
            self.info_res = res;
            self
        }
        fn info_ok(self, installed: bool) -> Self {
            let id = self.id;
            self.info_res(Ok(PackageDetails {
                name: "demo".to_owned(),
                version: "1".to_owned(),
                source: id.to_owned(),
                installed,
                summary: None,
                description: None,
                arch: None,
                repo: None,
                license: None,
            }))
        }
        fn list_names(mut self, names: &[&'static str]) -> Self {
            self.list_items = names.iter().map(|&n| (n, true)).collect();
            self
        }
        fn list_flags(mut self, items: &[(&'static str, bool)]) -> Self {
            self.list_items = items.to_vec();
            self
        }
        fn history(mut self, res: Result<Vec<HistoryRecord>, BackendError>) -> Self {
            self.history_res = res;
            self
        }
        fn plan_ok(mut self) -> Self {
            self.plan_res = Ok(());
            self
        }
        fn plan_err(mut self, err: BackendError) -> Self {
            self.plan_res = Err(err);
            self
        }
        fn panic_on_plan(mut self) -> Self {
            self.panic_on_plan = true;
            self
        }
    }

    impl SourceProvider for StubProvider {
        fn id(&self) -> &'static str {
            self.id
        }
        fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
            self.elevate
        }
        fn supports_delete_data(&self) -> bool {
            matches!(self.id, "flatpak" | "tarball")
        }
        fn search(&self, _q: &str) -> Result<Vec<PackageSummary>, BackendError> {
            Ok(Vec::new())
        }
        fn info(&self, _pkg: &str) -> Result<PackageDetails, BackendError> {
            self.info_res.clone()
        }
        fn list(&self, _f: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
            Ok(self
                .list_items
                .iter()
                .map(|&(name, installed)| PackageSummary {
                    name: name.to_owned(),
                    version: Some("1.0".to_owned()),
                    source: self.id.to_owned(),
                    installed,
                    summary: None,
                    verified: None,
                    scope: None,
                })
                .collect())
        }
        fn sources_list(&self) -> Result<Vec<rpmx_core::adapter::RepoSource>, BackendError> {
            Ok(Vec::new())
        }
        fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
            self.history_res.clone()
        }
        fn plan(
            &self,
            _op: &MutatingOp,
        ) -> Result<rpmx_core::adapter::ActionOutcome, BackendError> {
            assert!(
                !self.panic_on_plan,
                "single-provider resolve_mutating_provider must not probe plan()"
            );
            self.plan_res.as_ref().map_err(Clone::clone).map(|()| {
                rpmx_core::adapter::ActionOutcome {
                    staged: false,
                    reboot_required: false,
                    summary: "ok".to_owned(),
                    changes: Vec::new(),
                }
            })
        }
        fn apply(
            &self,
            _op: &MutatingOp,
        ) -> Result<rpmx_core::adapter::ActionOutcome, BackendError> {
            Err(BackendError::NotFound("stub".to_owned()))
        }
    }

    #[test]
    fn resolve_mutating_provider_falls_back_to_installed_list_when_info_fails_offline() {
        let native = StubProvider::new("native")
            .elevate()
            .info_res(Err(BackendError::NotFound("acme/demo".to_owned())))
            .list_names(&["acme/demo"]);
        let gh = StubProvider::new("github-releases")
            .info_res(Err(BackendError::Io("curl offline".to_owned())))
            .list_names(&["acme/demo"]);
        let providers: Vec<&dyn SourceProvider> = vec![&native, &gh];
        let op = MutatingOp::Remove {
            pkg: "acme/demo".to_owned(),
            delete_data: false,
        };
        assert_eq!(
            resolve_mutating_provider(&providers, &op).id(),
            "github-releases"
        );
    }

    fn seed_history_store(tmp: &std::path::Path) -> StateStore {
        use rpmx_core::state::{NewJournalEntry, StateScope};

        let store = StateStore::with_paths(tmp.join("user.db"), tmp.join("sys.db"));
        for (src, cmd) in [
            ("appimage", "install DemoApp"),
            ("tarball", "install demotool"),
            ("cargo-binstall", "install bat"),
            ("github-releases", "install acme/demo"),
        ] {
            store
                .record_history(StateScope::User, src, 1000, cmd, Some("ok"))
                .expect("seed history");
        }
        for (src, target) in [
            ("appimage", "DemoApp"),
            ("tarball", "demotool"),
            ("github-releases", "acme/demo"),
        ] {
            let jid = store
                .record_journal(
                    StateScope::User,
                    &NewJournalEntry {
                        source: src,
                        op: "remove",
                        target,
                        previous_ref: Some("1.0"),
                        backup_dir: None,
                        metadata_json: None,
                        ts: 1001,
                    },
                )
                .expect("seed journal");
            store
                .update_journal_backup(StateScope::User, jid, Some("/tmp/b"), Some("{}"))
                .expect("update journal");
        }
        store
    }

    fn hist_record(id: &str, cmd: &str, source: &str) -> HistoryRecord {
        HistoryRecord {
            id: id.to_owned(),
            timestamp: Some("2026-12-05T00:00:00Z".to_owned()),
            command: cmd.to_owned(),
            summary: None,
            source: Some(source.to_owned()),
            rollback_id: None,
        }
    }

    #[test]
    fn collect_merged_history_does_not_duplicate_sqlite_providers_when_enabled() {
        let tmp = cli_test_dir("hist-unit");
        let store = seed_history_store(&tmp);
        let native = StubProvider::new("native").history(Ok(vec![hist_record(
            "dnf-1",
            "install ripgrep",
            "native",
        )]));
        let flatpak = StubProvider::new("flatpak").history(Ok(vec![hist_record(
            "fp-1",
            "install org.example.App",
            "flatpak",
        )]));
        let appimage = StubProvider::new("appimage").history(Err(BackendError::Io("skip".into())));
        let tarball = StubProvider::new("tarball").history(Err(BackendError::Io("skip".into())));
        let cargo = StubProvider::new("cargo-binstall")
            .history(store.read_source_history("cargo-binstall"));
        let gh = StubProvider::new("github-releases")
            .history(store.read_source_history("github-releases"));
        let ordered: Vec<&dyn SourceProvider> =
            vec![&native, &flatpak, &appimage, &tarball, &cargo, &gh];
        let records = collect_merged_history_with_store(&ordered, &store).expect("merged history");

        assert_eq!(records.len(), 9, "unexpected records: {records:#?}");
        for expected_id in [
            "dnf-1",
            "fp-1",
            "appimage-1",
            "tarball-2",
            "cargo-binstall-3",
            "github-releases-4",
        ] {
            assert_eq!(records.iter().filter(|r| r.id == expected_id).count(), 1);
        }
        assert_eq!(
            records.iter().filter(|r| r.rollback_id.is_some()).count(),
            3
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_merged_history_handles_copr_only_with_sqlite_store() {
        use rpmx_core::state::StateScope;

        let tmp = cli_test_dir("hist-copr");
        let store = StateStore::with_paths(tmp.join("user.db"), tmp.join("sys.db"));
        store
            .record_history(
                StateScope::User,
                "github-releases",
                1000,
                "install acme/demo",
                Some("ok"),
            )
            .expect("seed history");
        let copr = StubProvider::new("copr").history(Err(BackendError::UnsupportedOp(
            "COPR repository transactions appear in native dnf history".to_owned(),
        )));
        let records = collect_merged_history_with_store(&[&copr], &store).expect("copr ignored");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "github-releases-1");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Verifies `check_ambiguous_scope` enforces `flatpak.scope` and `tarball.scope` `"ask"` rules.
    #[test]
    fn check_ambiguous_scope_enforces_flatpak_and_tarball_ask_rules() {
        let mut cfg = RpmxConfig {
            flatpak_scope_setting: ScopeSetting::User,
            tarball_scope_setting: ScopeSetting::User,
            ..RpmxConfig::default()
        };
        let cli_plain = Cli::try_parse_from(["rpmx", "--yes", "install", "pkg"]).unwrap();
        assert_eq!(check_ambiguous_scope(&cli_plain, &cfg, "tarball"), None);
        assert_eq!(check_ambiguous_scope(&cli_plain, &cfg, "flatpak"), None);
        cfg.tarball_scope_setting = ScopeSetting::Ask;
        assert_eq!(
            check_ambiguous_scope(&cli_plain, &cfg, "tarball"),
            Some(ExitCode::CliUsage)
        );
    }

    /// Verifies `--delete-data` scope rules and `--system` `homebrew` auto-routing exclusion.
    #[test]
    fn delete_data_and_homebrew_auto_route_guards_enforce_scope_rules() {
        let cli_plain = Cli::try_parse_from(["rpmx", "--yes", "install", "pkg"]).unwrap();
        let cli_sys = Cli::try_parse_from([
            "rpmx",
            "--system",
            "--yes",
            "remove",
            "--delete-data",
            "app",
        ])
        .unwrap();
        let (fp, tb, hb) = (
            StubProvider::new("flatpak"),
            StubProvider::new("tarball"),
            StubProvider::new("homebrew"),
        );
        let rm_del = MutatingOp::Remove {
            pkg: "app".to_owned(),
            delete_data: true,
        };
        assert!(validate_delete_data_flag(&cli_sys, &fp, &rm_del).is_ok());
        assert!(validate_delete_data_flag(&cli_sys, &tb, &rm_del).is_err());

        let mut targets: Vec<&dyn SourceProvider> = vec![&hb, &fp];
        assert!(exclude_homebrew_system_auto(&cli_plain, None, &mut targets).is_ok());
        assert_eq!(targets.len(), 2);
        assert!(exclude_homebrew_system_auto(&cli_sys, Some("homebrew"), &mut targets).is_ok());
        assert_eq!(targets.len(), 2);
        assert!(exclude_homebrew_system_auto(&cli_sys, None, &mut targets).is_ok());
        assert_eq!(
            targets.iter().map(|p| p.id()).collect::<Vec<_>>(),
            vec!["flatpak"]
        );
    }

    #[test]
    fn text_event_renderers_cover_all_item_kinds_and_events() {
        for (kind, data) in [
            (
                "package",
                serde_json::json!({"name": "bat", "version": "0.24", "verified": true, "summary": "cat"}),
            ),
            (
                "package",
                serde_json::json!({"name": "fd", "version": "9.0", "verified": false, "summary": "find"}),
            ),
            (
                "source",
                serde_json::json!({"id": "flathub", "enabled": true, "name": "Flathub"}),
            ),
            (
                "history-entry",
                serde_json::json!({"id": "7", "timestamp": "2026-01-01", "command": "install bat"}),
            ),
            ("package-info", serde_json::json!({"name": "bat"})),
            (
                "config-entry",
                serde_json::json!({"key": "offline", "value": "false"}),
            ),
            (
                "diagnostics",
                serde_json::json!({
                    "report": {"distro": "fedora", "package_manager": "dnf5", "log_dir": "/tmp/logs"},
                    "issue_url": "https://example.invalid/issue",
                    "exported_path": "/tmp/out.txt"
                }),
            ),
            ("unknown-kind", serde_json::json!({})),
        ] {
            assert!(print_text_item(kind, &data));
            assert!(emit_event(
                OutputFormat::Text,
                Event::Item {
                    kind: kind.to_owned(),
                    data
                }
            ));
        }
    }

    #[test]
    fn text_event_renderers_cover_progress_confirm_warning_error_and_done() {
        for ev in [
            Event::Progress {
                stage: "download".into(),
                message: "step".into(),
                percent: Some(42.0),
                cancellable: Some(true),
            },
            Event::Progress {
                stage: "download".into(),
                message: "wait".into(),
                percent: None,
                cancellable: Some(false),
            },
            Event::ConfirmRequired {
                action: "install".into(),
                source: "flatpak".into(),
                requires_elevation: false,
                reboot_required: false,
                summary: "apply?".into(),
                changes: Vec::new(),
            },
            Event::Warning {
                code: "warn".into(),
                message: "careful".into(),
            },
            Event::Error {
                code: "err".into(),
                message: "boom".into(),
                hint: Some("retry".into()),
            },
            Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("done".into()),
            },
        ] {
            assert!(emit_event(OutputFormat::Text, ev));
        }
    }

    #[test]
    fn mutating_probe_respects_installed_false_and_non_native_install() {
        let native_ok = StubProvider::new("native")
            .info_ok(false)
            .list_names(&["demo"]);
        let flatpak = StubProvider::new("flatpak")
            .plan_ok()
            .info_ok(false)
            .list_names(&["demo"]);
        let list_refs: Vec<&dyn SourceProvider> = vec![&native_ok, &flatpak];
        assert_eq!(
            resolve_mutating_provider(
                &list_refs,
                &MutatingOp::Install {
                    target: "demo".into()
                }
            )
            .id(),
            "flatpak"
        );
        assert_eq!(
            resolve_mutating_provider(
                &list_refs,
                &MutatingOp::Remove {
                    pkg: "demo".into(),
                    delete_data: false
                }
            )
            .id(),
            "native"
        );
    }

    struct StubWriter(Option<io::ErrorKind>);
    impl io::Write for StubWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self.0 {
                Some(k) => Err(io::Error::new(k, "stub")),
                None => Ok(buf.len()),
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn mutant_killer_routing_worker_and_diagnostics_edge_cases() {
        let cmd_fail_nat = StubProvider::new("native").plan_err(BackendError::CommandFailed {
            program: "dnf".to_owned(),
            exit_code: 1,
            stderr: "fail".to_owned(),
        });
        let fp_ok = StubProvider::new("flatpak").plan_ok();
        let panic_single = StubProvider::new("single").panic_on_plan();
        let providers: Vec<&dyn SourceProvider> = vec![&fp_ok, &cmd_fail_nat];
        for target in ["app.rpm", "/opt/app", "./app", "../app"] {
            assert_eq!(
                resolve_install_target_provider(&providers, target)
                    .expect("native target")
                    .id(),
                "native"
            );
        }
        let nat_first: Vec<&dyn SourceProvider> = vec![&cmd_fail_nat, &fp_ok];
        assert_eq!(
            resolve_mutating_provider(
                &nat_first,
                &MutatingOp::Install {
                    target: "demo".into()
                }
            )
            .id(),
            "native"
        );
        assert_eq!(
            resolve_mutating_provider(
                &[&panic_single],
                &MutatingOp::Install {
                    target: "demo".into()
                }
            )
            .id(),
            "single"
        );
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn mutant_killer_pkexec_and_elevated_worker_validation() {
        assert_eq!(
            resolve_pkexec_worker_exe_from(false, true, Ok(PathBuf::from("/custom/rpmx"))).unwrap(),
            PathBuf::from("/usr/bin/rpmx")
        );
        assert_eq!(
            resolve_pkexec_worker_exe_from(true, true, Ok(PathBuf::from("/custom/rpmx"))).unwrap(),
            PathBuf::from("/custom/rpmx")
        );
        assert_eq!(
            resolve_pkexec_worker_exe_from(false, false, Ok(PathBuf::from("/custom/rpmx")))
                .unwrap(),
            PathBuf::from("/custom/rpmx")
        );

        let cli_json = Cli::try_parse_from(["rpmx", "--output", "json", "detect"]).unwrap();
        let cli_text = Cli::try_parse_from(["rpmx", "--output", "text", "detect"]).unwrap();
        assert!(is_pkexec_mock_or_override(
            Some(std::ffi::OsStr::new("/tmp/m")),
            None
        ));
        assert!(is_pkexec_mock_or_override(
            None,
            Some(std::ffi::OsStr::new("/bin/pk"))
        ));
        assert!(!is_pkexec_mock_or_override(
            Some(std::ffi::OsStr::new("")),
            Some(std::ffi::OsStr::new(""))
        ));
        assert!(!is_pkexec_mock_or_override(None, None));
        let _ = (&cli_json, &cli_text);
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn finalize_pkexec_worker_output_covers_json_text_and_exit_codes() {
        let cli_json = Cli::try_parse_from(["rpmx", "--output", "json", "detect"]).unwrap();
        let cli_text = Cli::try_parse_from(["rpmx", "--output", "text", "detect"]).unwrap();
        let empty_fail = rpmx_core::adapter::CommandOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(
            finalize_pkexec_worker_output(&cli_json, &empty_fail, false),
            ExitCode::BackendError
        );
        assert_eq!(
            finalize_pkexec_worker_output(&cli_json, &empty_fail, true),
            ExitCode::GeneralError
        );
        assert_eq!(
            finalize_pkexec_worker_output(&cli_text, &empty_fail, false),
            ExitCode::BackendError
        );
        let text_out = rpmx_core::adapter::CommandOutput {
            exit_code: 2,
            stdout: "hi\n".to_owned(),
            stderr: String::new(),
        };
        assert_eq!(
            finalize_pkexec_worker_output(&cli_text, &text_out, false),
            ExitCode::CliUsage
        );
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn mutant_killer_elevated_worker_op_and_diagnostics() {
        let good_hex = "a".repeat(64);
        let valid_worker = Cli::try_parse_from([
            "rpmx", "--system", "--yes", "install", "--from", "tarball", "--sha256", &good_hex,
            "pkg",
        ])
        .unwrap();
        assert!(parse_elevated_worker_op(&valid_worker).is_ok());

        let mut user_and_system = Cli::try_parse_from([
            "rpmx", "--system", "--yes", "install", "--from", "tarball", "--sha256", &good_hex,
            "pkg",
        ])
        .unwrap();
        user_and_system.user = true;
        assert!(parse_elevated_worker_op(&user_and_system).is_err());
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn elevated_worker_op_rejects_bad_flags_and_invalid_sha256() {
        let short_hex = "a".repeat(63);
        let non_hex = format!("{}z", "a".repeat(63));
        for bad_args in [
            ["rpmx", "--system", "install", "--from", "tarball", "pkg"].as_slice(),
            [
                "rpmx",
                "--system",
                "--yes",
                "--dry-run",
                "install",
                "--from",
                "tarball",
                "pkg",
            ]
            .as_slice(),
            [
                "rpmx", "--user", "--yes", "install", "--from", "tarball", "pkg",
            ]
            .as_slice(),
            ["rpmx", "--yes", "install", "--from", "tarball", "pkg"].as_slice(),
            [
                "rpmx", "--system", "--yes", "install", "--from", "tarball", "--sha256",
                &short_hex, "pkg",
            ]
            .as_slice(),
            [
                "rpmx", "--system", "--yes", "install", "--from", "tarball", "--sha256", &non_hex,
                "pkg",
            ]
            .as_slice(),
        ] {
            let parsed = Cli::try_parse_from(bad_args).unwrap();
            assert!(parse_elevated_worker_op(&parsed).is_err(), "{bad_args:?}");
        }
    }

    #[test]
    fn mutant_killer_diagnostics_stdout_errors() {
        let rep = rpmx_core::diagnostics::DiagnosticReport {
            app_version: "0.1.5".to_owned(),
            distro: "Fedora Linux 42".to_owned(),
            package_manager: "dnf5".to_owned(),
            upgrade_mode: "Transactional".to_owned(),
            is_immutable: false,
            enabled_sources: Vec::new(),
            priority: Vec::new(),
            parallel_downloads: 4,
            download_accelerator: "None".to_owned(),
            zypp_max_concurrent_connections: None,
            log_dir: "/tmp/logs".to_owned(),
            log_files: Vec::new(),
            recent_logs: Vec::new(),
            redacted_config: String::new(),
        };
        assert_eq!(
            write_diagnostics_to(StubWriter(None), OutputFormat::Text, &rep),
            ExitCode::Ok
        );
        assert_eq!(
            write_diagnostics_to(
                StubWriter(Some(ErrorKind::BrokenPipe)),
                OutputFormat::Text,
                &rep
            ),
            ExitCode::Ok
        );
        assert_eq!(
            write_diagnostics_to(
                StubWriter(Some(ErrorKind::PermissionDenied)),
                OutputFormat::Json,
                &rep
            ),
            ExitCode::GeneralError
        );
    }

    #[test]
    fn install_target_provider_falls_through_when_preferred_provider_absent() {
        let (appimage, gh, native) = (
            StubProvider::new("appimage"),
            StubProvider::new("github-releases"),
            StubProvider::new("native"),
        );
        let url_ai = "https://github.com/org/repo/releases/download/v1/app.AppImage";
        assert_eq!(
            resolve_install_target_provider(&[&appimage, &gh], url_ai).map(SourceProvider::id),
            Some("appimage")
        );
        assert_eq!(
            resolve_install_target_provider(&[&gh], url_ai).map(SourceProvider::id),
            Some("github-releases")
        );
        let url_tgz = "https://github.com/org/repo/releases/download/v1/app.tar.gz";
        assert_eq!(
            resolve_install_target_provider(&[&gh], url_tgz).map(SourceProvider::id),
            None
        );
        assert_eq!(
            resolve_install_target_provider(&[&native], "./foo.flatpak").map(SourceProvider::id),
            Some("native")
        );
    }

    #[test]
    fn mutant_killer_cli_system_runner_and_log_level() {
        let dir = cli_test_dir("runner");
        let logger = Arc::new(DiagnosticLogger::new(
            dir.clone(),
            3,
            1024 * 1024,
            rpmx_core::diagnostics::RedactionContext::from_env(),
        ));
        let mut cli = Cli::try_parse_from(["rpmx", "--output", "json", "detect"]).unwrap();
        let mut cfg = RpmxConfig::default();
        cfg.network.timeout_secs = 42;
        cfg.logs.verbose = true;
        let stream_progress = Arc::new(AtomicBool::new(false));
        let runner = build_cli_system_runner(
            &cli,
            &cfg,
            Arc::new(AtomicBool::new(false)),
            &stream_progress,
            &logger,
        );
        assert!(runner.verbose && runner.timeout == Some(std::time::Duration::from_secs(42)));
        assert!(runner.cancel_flag.is_some() && runner.progress_sink.is_some());
        runner.log_sink.as_ref().unwrap()("INFO", "cli-log-probe");
        assert!(
            logger
                .read_recent_lines(5)
                .iter()
                .any(|l| l.contains("cli-log-probe"))
        );

        cfg.logs.verbose = false;
        cli.verbose = true;
        assert!(
            build_cli_system_runner(
                &cli,
                &cfg,
                Arc::new(AtomicBool::new(false)),
                &stream_progress,
                &logger
            )
            .verbose
        );
        assert_eq!(dispatch_done_log_level(ExitCode::Ok), "INFO");
        assert_eq!(dispatch_done_log_level(ExitCode::ConfirmRequired), "INFO");
        assert_eq!(dispatch_done_log_level(ExitCode::GeneralError), "WARN");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_has_installed_target_requires_installed_flag_and_name_match() {
        let mixed = StubProvider::new("flatpak").list_flags(&[("other", true), ("demo", false)]);
        assert!(!provider_has_installed_target(&mixed, "demo", "demo"));

        let case_match = StubProvider::new("flatpak").list_flags(&[("DEMO", true)]);
        assert!(provider_has_installed_target(&case_match, "demo", "demo"));

        let native = StubProvider::new("native").list_flags(&[("demo", true)]);
        assert!(!provider_has_installed_target(&native, "demo", "demo"));
    }

    #[cfg(feature = "provider-copr")]
    #[test]
    fn copr_provider_registration_and_ostree_usability_guard() {
        assert!(copr_auto_usable(PackageManager::Dnf5, true));
        assert!(!copr_auto_usable(PackageManager::Dnf5, false));
        assert!(!copr_auto_usable(PackageManager::RpmOstree, true));
        assert!(!copr_auto_usable(PackageManager::RpmOstree, false));

        let cli = Cli::try_parse_from(["rpmx", "detect"]).unwrap();
        let cfg = RpmxConfig::default();
        let runner = SystemRunner::default();
        let ostree = DistroInfo {
            id: "silverblue".into(),
            family: DistroFamily::Fedora,
            variant: None,
            version_id: None,
            pretty_name: "Silverblue".into(),
            logo: None,
            is_immutable: true,
            package_manager: PackageManager::RpmOstree,
            upgrade_mode: rpmx_core::distro::UpgradeMode::Upgrade,
            supports_rollback: true,
        };
        let adapter = adapter_for_settings(&ostree, None, false, &runner);
        let mut entries = Vec::new();
        let ctx = RegistryBuildContext {
            info: &ostree,
            native_adapter: adapter.as_ref(),
            config: &cfg,
            cli: &cli,
            sha256: None,
            runner: &runner,
        };
        push_copr_provider(&mut entries, &ctx);
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].auto_usable);

        let mut suse = ostree.clone();
        suse.family = DistroFamily::OpenSuse;
        let mut suse_entries = Vec::new();
        push_copr_provider(
            &mut suse_entries,
            &RegistryBuildContext { info: &suse, ..ctx },
        );
        assert!(suse_entries.is_empty());
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn build_elevated_worker_args_install_and_target_resolution() {
        assert_eq!(
            resolve_elevated_install_target("https://example.org/demo.tar.gz"),
            "https://example.org/demo.tar.gz"
        );
        let missing = "/nonexistent-rpmx-path/demo.tar.gz";
        assert_eq!(resolve_elevated_install_target(missing), missing);

        let hex = "a".repeat(64);
        let cli_install = Cli::try_parse_from([
            "rpmx",
            "--output",
            "text",
            "--system",
            "install",
            "--from",
            "tarball",
            "--sha256",
            &hex,
            "https://example.org/demo.tar.gz",
        ])
        .unwrap();
        let args = build_elevated_worker_args(
            &cli_install,
            &MutatingOp::Install {
                target: "https://example.org/demo.tar.gz".into(),
            },
        )
        .expect("install args");
        assert!(args.windows(2).any(|w| w == ["--output", "text"]));
        assert!(args.windows(2).any(|w| w == ["--sha256", hex.as_str()]));
    }

    #[cfg(feature = "provider-tarball")]
    #[test]
    fn build_elevated_worker_args_remove_rollback_and_rejects() {
        let cli_json = Cli::try_parse_from(["rpmx", "--output", "json", "detect"]).unwrap();
        let rm_args = build_elevated_worker_args(
            &cli_json,
            &MutatingOp::Remove {
                pkg: "demo".into(),
                delete_data: false,
            },
        )
        .expect("remove args");
        assert!(rm_args.contains(&"demo".to_owned()));
        assert_eq!(
            elevated_worker_op_error_msg(&MutatingOp::Remove {
                pkg: "demo".into(),
                delete_data: true,
            }),
            "`--delete-data` cannot be forwarded to an elevated worker."
        );
        assert_eq!(
            build_elevated_worker_args(
                &cli_json,
                &MutatingOp::Remove {
                    pkg: "demo".into(),
                    delete_data: true
                }
            ),
            Err(ExitCode::CliUsage)
        );
        let rb_args = build_elevated_worker_args(
            &cli_json,
            &MutatingOp::Rollback {
                tx_id: Some("42".into()),
            },
        )
        .expect("rollback args");
        assert_eq!(rb_args.last().map(String::as_str), Some("42"));
        assert_eq!(
            elevated_worker_op_error_msg(&MutatingOp::Upgrade),
            "Only tarball install, remove, and rollback operations support self-elevation."
        );
        assert_eq!(
            build_elevated_worker_args(&cli_json, &MutatingOp::Upgrade),
            Err(ExitCode::CliUsage)
        );
    }

    #[test]
    fn config_entry_serialization_and_provider_selection_cover_variants() {
        let ro_json =
            serde_json::to_value(ConfigEntry::read_only(ZYPP_MAX_CONN_KEY.into(), "4".into()))
                .expect("ro");
        assert_eq!(ro_json["read_only"], serde_json::json!(true));
        let wr_json = serde_json::to_value(ConfigEntry::writable(
            "downloads.accelerator".into(),
            "auto".into(),
        ))
        .expect("wr");
        assert!(wr_json.get("read_only").is_none());
        assert!(print_text_item("unknown-kind", &serde_json::json!({})));

        let stub = StubProvider::new("native");
        let ordered: [&dyn SourceProvider; 1] = [&stub];
        let entry = [ProviderEntry {
            provider: Box::new(StubProvider::new("native")),
            auto_usable: true,
        }];
        assert_eq!(
            select_providers(OutputFormat::Json, Some("missing"), &ordered, &entry).err(),
            Some(ExitCode::NotFound)
        );
    }

    #[test]
    fn format_text_item_and_diagnostics_lines_render_expected_strings() {
        assert_eq!(
            format_text_item(
                "source",
                &serde_json::json!({"id": "obs", "name": "OBS", "enabled": false})
            )
            .as_deref(),
            Some("obs [disabled]  OBS")
        );
        assert_eq!(
            format_text_item(
                "source",
                &serde_json::json!({"id": "fedora", "name": "Fedora", "enabled": true})
            )
            .as_deref(),
            Some("fedora [enabled]  Fedora")
        );
        assert_eq!(format_text_item("history-entry", &serde_json::json!({"id": "h1", "timestamp": "2026-12-01", "command": "rpmx install bat"})).as_deref(), Some("h1  2026-12-01  rpmx install bat"));
        assert!(
            format_text_item("package-info", &serde_json::json!({"name": "bat"}))
                .is_some_and(|s| s.contains("\"name\": \"bat\""))
        );
        assert_eq!(
            format_text_item(
                "config-entry",
                &serde_json::json!({"key": "downloads.accelerator", "value": "auto"})
            )
            .as_deref(),
            Some("downloads.accelerator = auto")
        );
        assert_eq!(
            diagnostics_text_lines(&serde_json::json!({
                "issue_url": "https://example.invalid/new",
                "exported_path": "/tmp/diag.md",
                "report": {"distro": "Fedora", "package_manager": "dnf5", "log_dir": "/tmp/log"}
            })),
            vec![
                "Distro: Fedora (dnf5)",
                "Log dir: /tmp/log",
                "Issue URL: https://example.invalid/new",
                "Exported: /tmp/diag.md"
            ]
        );
    }

    #[test]
    fn parses_wave2_lifecycle_flags_and_rejects_invalid_combos() {
        let meta = Cli::try_parse_from(["rpmx", "list", "--installed", "--include-meta"])
            .expect("parse --installed --include-meta");
        assert!(matches!(
            meta.command,
            Command::List {
                installed: true,
                updates: false,
                include_meta: true
            }
        ));
        assert!(Cli::try_parse_from(["rpmx", "list", "--include-meta"]).is_err());
        assert!(
            Cli::try_parse_from(["rpmx", "--output", "json", "list", "--include-meta"]).is_err()
        );
        assert!(Cli::try_parse_from(["rpmx", "list", "--updates", "--include-meta"]).is_err());

        let batch = Cli::try_parse_from(["rpmx", "remove", "ripgrep", "bat", "--from", "native"])
            .expect("parse multi remove");
        assert!(matches!(
            batch.command,
            Command::Remove { pkgs, from: Some(src), target_specs, delete_data: false }
            if pkgs == ["ripgrep", "bat"] && src == "native" && target_specs.is_empty()
        ));
        assert!(Cli::try_parse_from(["rpmx", "remove"]).is_err());

        let spec_rm = Cli::try_parse_from([
            "rpmx",
            "remove",
            "--target-spec",
            "cargo-binstall=ripgrep",
            "--target-spec",
            "native=ripgrep",
        ])
        .expect("parse --target-spec");
        assert!(matches!(
            spec_rm.command,
            Command::Remove { pkgs, target_specs, .. }
            if pkgs.is_empty()
                && target_specs == ["cargo-binstall=ripgrep", "native=ripgrep"]
        ));

        assert!(
            Cli::try_parse_from(["rpmx", "adopt", "/tmp/App.AppImage", "--name", "app"]).is_ok()
        );
        assert!(Cli::try_parse_from(["rpmx", "cleanup", "--from", "flatpak"]).is_ok());
        assert!(Cli::try_parse_from(["rpmx", "cleanup", "--flatpak-scope", "user"]).is_ok());
        assert!(Cli::try_parse_from(["rpmx", "ostree-override", "remove", "nano", "vim"]).is_ok());
        assert!(Cli::try_parse_from(["rpmx", "ostree-override", "replace", "/tmp/a.rpm"]).is_ok());
        assert!(Cli::try_parse_from(["rpmx", "ostree-override", "reset", "nano"]).is_ok());
    }

    #[test]
    fn elevated_worker_rejects_wave2_commands_and_multi_remove() {
        for argv in [
            &[
                "rpmx",
                "--elevated-worker",
                "--system",
                "--yes",
                "remove",
                "--from",
                "tarball",
                "a",
                "b",
            ][..],
            &[
                "rpmx",
                "--elevated-worker",
                "--system",
                "--yes",
                "adopt",
                "/tmp/a.AppImage",
            ][..],
            &["rpmx", "--elevated-worker", "--system", "--yes", "cleanup"][..],
            &[
                "rpmx",
                "--elevated-worker",
                "--system",
                "--yes",
                "ostree-override",
                "remove",
                "nano",
            ][..],
        ] {
            let cli = Cli::try_parse_from(argv).expect("parse worker cmd");
            assert_eq!(validate_elevated_worker(&cli), Err(ExitCode::CliUsage));
        }
    }

    #[test]
    fn installed_meta_text_renders_only_when_overrides_or_external_present() {
        let empty = serde_json::json!({
            "user_installed_known": true,
            "user_installed_native": ["ripgrep"],
            "protected_native": ["systemd"],
            "external_appimages": [],
            "ostree_overrides": null
        });
        assert_eq!(format_text_item("installed-meta", &empty), None);

        let populated = serde_json::json!({
            "user_installed_known": false,
            "user_installed_native": [],
            "protected_native": ["systemd"],
            "external_appimages": [{"id": "Demo", "binary_path": "/home/u/Applications/Demo.AppImage", "desktop_paths": []}],
            "ostree_overrides": {
                "layered_packages": ["vim"],
                "base_removals": ["nano"],
                "base_local_replacements": [],
                "base_remote_replacements": [],
                "staged_pending": true,
                "staged_summary": "Pending staged deployment 41.2 (reboot required)",
                "rollback_available": true
            }
        });
        let rendered = format_text_item("installed-meta", &populated).expect("meta text");
        assert!(rendered.contains("External AppImages (1):"));
        assert!(rendered.contains("Demo"));
        assert!(rendered.contains("Ostree overrides:"));
        assert!(rendered.contains("Layered: vim"));
        assert!(rendered.contains("Base removals: nano"));
        assert!(rendered.contains("Staged: Pending staged deployment 41.2"));
    }

    #[test]
    fn lifecycle_command_names_and_single_vs_batch_remove_routing() {
        for (argv, expected) in [
            (vec!["rpmx", "adopt", "/tmp/App.AppImage"], "adopt"),
            (vec!["rpmx", "cleanup"], "cleanup"),
            (
                vec!["rpmx", "ostree-override", "remove", "firefox"],
                "ostree-override",
            ),
        ] {
            let cli = Cli::try_parse_from(argv).expect("parse lifecycle command");
            assert_eq!(cli.command.name(), expected);
        }

        let single = Cli::try_parse_from(["rpmx", "remove", "ripgrep"]).expect("parse single");
        assert!(command_to_routed_mutation(&single.command).is_some());
        let batch = Cli::try_parse_from(["rpmx", "remove", "ripgrep", "bat"]).expect("parse batch");
        assert!(command_to_routed_mutation(&batch.command).is_none());
    }

    #[test]
    fn text_status_lines_format_progress_confirm_and_done() {
        let with_pct = Event::Progress {
            stage: "install".to_owned(),
            message: "Downloading".to_owned(),
            percent: Some(42.0),
            cancellable: Some(true),
        };
        assert_eq!(
            format_text_status_lines(&with_pct),
            vec!["[install 42%] Downloading"]
        );

        let no_pct = Event::Progress {
            stage: "cleanup".to_owned(),
            message: "Working".to_owned(),
            percent: None,
            cancellable: Some(false),
        };
        assert_eq!(format_text_status_lines(&no_pct), vec!["[cleanup] Working"]);

        let confirm = Event::ConfirmRequired {
            action: "remove".to_owned(),
            source: "native".to_owned(),
            requires_elevation: true,
            reboot_required: false,
            summary: "Remove pkg".to_owned(),
            changes: Vec::new(),
        };
        assert_eq!(
            format_text_status_lines(&confirm),
            vec![
                "Confirmation required: Remove pkg",
                "Re-run with --yes to apply.",
            ]
        );
    }
}
