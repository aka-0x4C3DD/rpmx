//! `rpmx` CLI entry point.

#[cfg(feature = "provider-tarball")]
use std::env;
#[cfg(feature = "provider-tarball")]
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::Path;
#[cfg(feature = "provider-tarball")]
use std::path::PathBuf;
use std::process::ExitCode as ProcessExitCode;

use clap::{Parser, Subcommand, ValueEnum};
#[cfg(feature = "provider-tarball")]
use rpmx_core::adapter::CommandRequest;
use rpmx_core::adapter::{
    BackendError, CommandRunner, HistoryRecord, ListFilter, MutatingOp, PackageDetails,
    SystemRunner, adapter_for, is_effective_root, validate_non_flag,
};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::config::FlatpakScope;
use rpmx_core::config::RpmxConfig;
#[cfg(any(feature = "provider-copr", feature = "provider-obs"))]
use rpmx_core::distro::DistroFamily;
#[cfg(feature = "provider-copr")]
use rpmx_core::distro::PackageManager;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::distro::is_binary_available;
use rpmx_core::distro::{DetectError, DistroInfo, detect_host};
use rpmx_core::events::{Event, EventEnvelope, ExitCode};
#[cfg(feature = "provider-appimage")]
use rpmx_core::source::AppImageProvider;
#[cfg(feature = "provider-copr")]
use rpmx_core::source::CoprProvider;
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;
#[cfg(feature = "provider-tarball")]
use rpmx_core::source::TarballProvider;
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
struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    output: OutputFormat,

    /// Confirm mutating actions without prompting (triggers elevation if needed).
    #[arg(short = 'y', long, global = true)]
    yes: bool,

    /// Plan the operation without applying changes.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Enable verbose diagnostic logging on stderr.
    #[arg(short = 'v', long, global = true)]
    verbose: bool,

    /// Use user-scoped installations when supported (default for Flatpak/tarballs).
    #[arg(long, global = true, conflicts_with = "system")]
    user: bool,

    /// Use system-scoped installations when supported (triggers privilege elevation).
    #[arg(long, global = true)]
    system: bool,

    /// Internal flag used when re-invoked via `pkexec` so the `start` event is not duplicated.
    #[arg(long, hide = true)]
    elevated_worker: bool,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    #[cfg(feature = "provider-flatpak")]
    const fn scope_override(&self) -> Option<FlatpakScope> {
        if self.system {
            Some(FlatpakScope::System)
        } else if self.user {
            Some(FlatpakScope::User)
        } else {
            None
        }
    }

    #[cfg(feature = "provider-tarball")]
    const fn tarball_scope(&self) -> StateScope {
        if self.system {
            StateScope::System
        } else {
            StateScope::User
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Subcommand)]
enum Command {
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
    },
    /// Show metadata for a package.
    Info {
        /// Package name or identifier.
        pkg: String,
        /// Override source routing (`native`, `flatpak`, `copr`, `obs`, `appimage`, `tarball`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Search enabled sources for packages.
    Search {
        /// Search query.
        query: String,
        /// Limit search to a specific source.
        #[arg(long)]
        from: Option<String>,
    },
    /// Install a package, `.rpm`, `.flatpak`, `.AppImage`, or prebuilt tarball.
    Install {
        /// Package name, local file path, or supported URL.
        target: String,
        /// Override source routing.
        #[arg(long)]
        from: Option<String>,
        /// Optional expected SHA256 hex checksum (verified on tarball installs).
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Remove an installed package.
    Remove {
        /// Package name.
        pkg: String,
        /// Limit removal to a specific source.
        #[arg(long)]
        from: Option<String>,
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
    /// Show merged system and user transaction history.
    History,
    /// Roll back a previous transaction or deployment where supported.
    Rollback {
        /// Optional transaction or deployment ID.
        tx_id: Option<String>,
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
        /// Target source provider (`native`, `flatpak`, `copr`, `obs`).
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
        /// Target source provider (`native`, `flatpak`, `copr`, `obs`).
        #[arg(long)]
        from: Option<String>,
    },
}

impl Command {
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
            Self::History => "history",
            Self::Rollback { .. } => "rollback",
        }
    }
}

struct ProviderEntry<'a> {
    provider: Box<dyn SourceProvider + 'a>,
    auto_usable: bool,
}

fn write_stdout_line(line: &str) -> bool {
    match writeln!(io::stdout(), "{line}") {
        Ok(()) => true,
        Err(err) if err.kind() == ErrorKind::BrokenPipe => false,
        Err(err) => {
            eprintln!("error: failed writing stdout: {err}");
            false
        }
    }
}

fn emit_event(format: OutputFormat, event: Event) -> bool {
    match format {
        OutputFormat::Json => {
            if let Ok(line) = EventEnvelope::now(event).to_json_line() {
                return write_stdout_line(&line);
            }
            true
        }
        OutputFormat::Text => match event {
            Event::Item { kind, data } => print_text_item(&kind, &data),
            Event::ConfirmRequired { summary, .. } => {
                write_stdout_line(&format!("Confirmation required: {summary}"))
                    && write_stdout_line("Re-run with --yes to apply.")
            }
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
            Event::Done {
                summary: Some(text),
                ..
            } => write_stdout_line(&text),
            _ => true,
        },
    }
}

fn print_text_item(kind: &str, data: &serde_json::Value) -> bool {
    match kind {
        "package" => {
            let name = data["name"].as_str().unwrap_or("");
            let version = data["version"].as_str().unwrap_or("");
            let summary = data["summary"].as_str().unwrap_or("");
            write_stdout_line(&format!("{name}  {version}  {summary}"))
        }
        "source" => {
            let id = data["id"].as_str().unwrap_or("");
            let enabled = data["enabled"].as_bool().unwrap_or(false);
            let state = if enabled { "enabled" } else { "disabled" };
            let name = data["name"].as_str().unwrap_or("");
            write_stdout_line(&format!("{id} [{state}]  {name}"))
        }
        "history-entry" => {
            let id = data["id"].as_str().unwrap_or("");
            let cmd = data["command"].as_str().unwrap_or("");
            let ts = data["timestamp"].as_str().unwrap_or("");
            write_stdout_line(&format!("{id}  {ts}  {cmd}"))
        }
        "package-info" => {
            serde_json::to_string_pretty(data).map_or(true, |pretty| write_stdout_line(&pretty))
        }
        _ => true,
    }
}

fn emit_items<T: Serialize>(output: OutputFormat, kind: &str, items: &[T]) -> Result<(), ExitCode> {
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

fn emit_done(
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

fn emit_failure(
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

fn fail_backend(output: OutputFormat, err: &BackendError) -> ExitCode {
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

fn build_registry<'a>(
    info: &'a DistroInfo,
    native_adapter: &'a dyn rpmx_core::adapter::DistroAdapter,
    config: &RpmxConfig,
    cli: &Cli,
    sha256: Option<&str>,
    runner: &'a SystemRunner,
) -> Vec<ProviderEntry<'a>> {
    #[allow(unused_mut)]
    let mut entries = vec![ProviderEntry {
        provider: Box::new(NativeSourceProvider(native_adapter)),
        auto_usable: true,
    }];
    let _ = (info, config, cli, sha256, runner);

    #[cfg(feature = "provider-flatpak")]
    {
        let flatpak_scope = cli.scope_override().unwrap_or(config.flatpak_scope);
        entries.push(ProviderEntry {
            provider: Box::new(FlatpakProvider::new(flatpak_scope, runner)),
            auto_usable: is_binary_available("flatpak"),
        });
    }
    #[cfg(not(feature = "provider-flatpak"))]
    let _ = config;

    #[cfg(feature = "provider-copr")]
    if info.family == DistroFamily::Fedora {
        let use_dnf5 = info.package_manager == PackageManager::Dnf5;
        entries.push(ProviderEntry {
            provider: Box::new(CoprProvider::new(use_dnf5, runner)),
            auto_usable: true,
        });
    }

    #[cfg(feature = "provider-obs")]
    if info.family == DistroFamily::OpenSuse {
        entries.push(ProviderEntry {
            provider: Box::new(ObsProvider::new(obs_distro_target(info), runner)),
            auto_usable: true,
        });
    }

    #[cfg(feature = "provider-appimage")]
    entries.push(ProviderEntry {
        provider: Box::new(AppImageProvider::from_env(runner)),
        auto_usable: true,
    });

    #[cfg(feature = "provider-tarball")]
    entries.push(ProviderEntry {
        provider: Box::new(TarballProvider::from_env(
            cli.tarball_scope(),
            sha256.map(str::to_owned),
            runner,
        )),
        auto_usable: true,
    });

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

fn select_providers<'a>(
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
fn elevate_self_single_pkexec(cli: &Cli, op: &MutatingOp, runner: &dyn CommandRunner) -> ExitCode {
    let mock_or_override = env::var_os("MOCK_BACKEND").is_some_and(|v| !v.is_empty())
        || env::var_os("RPMX_PKEXEC").is_some_and(|v| !v.is_empty());
    let exe = if !mock_or_override && Path::new("/usr/bin/rpmx").is_file() {
        PathBuf::from("/usr/bin/rpmx")
    } else {
        match env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                return fail_backend(
                    cli.output,
                    &BackendError::Io(format!("failed locating rpmx binary for elevation: {e}")),
                );
            }
        }
    };

    let mut args = vec![
        "--elevated-worker".to_owned(),
        "--output".to_owned(),
        match cli.output {
            OutputFormat::Json => "json",
            OutputFormat::Text => "text",
        }
        .to_owned(),
        "--system".to_owned(),
        "--yes".to_owned(),
    ];
    if cli.verbose {
        args.push("--verbose".to_owned());
    }
    match op {
        MutatingOp::Install { target } => {
            args.extend([
                "install".to_owned(),
                "--from".to_owned(),
                "tarball".to_owned(),
            ]);
            if let Command::Install {
                sha256: Some(hex), ..
            } = &cli.command
            {
                args.push("--sha256".to_owned());
                args.push(hex.clone());
            }
            let forwarded_target =
                if target.starts_with("http://") || target.starts_with("https://") {
                    target.clone()
                } else {
                    fs::canonicalize(target).map_or_else(
                        |_| target.clone(),
                        |canon| canon.to_string_lossy().into_owned(),
                    )
                };
            args.push(forwarded_target);
        }
        MutatingOp::Remove { pkg } => {
            args.extend([
                "remove".to_owned(),
                "--from".to_owned(),
                "tarball".to_owned(),
                pkg.clone(),
            ]);
        }
        _ => {
            return emit_failure(
                cli.output,
                ExitCode::CliUsage,
                "invalid_elevation_op",
                "Only tarball install and remove operations support self-elevation.",
                None,
            );
        }
    }

    match runner.run(&CommandRequest {
        program: exe.to_string_lossy().into_owned(),
        args,
        elevate: true,
    }) {
        Ok(out) => {
            for line in out.stdout.lines() {
                if !write_stdout_line(line) {
                    return ExitCode::Ok;
                }
            }
            if !out.stderr.trim().is_empty() {
                eprint!("{}", out.stderr);
            }
            if out.exit_code != 0 && out.stdout.trim().is_empty() {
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
        Err(err) => fail_backend(cli.output, &err),
    }
}

#[cfg(not(feature = "provider-tarball"))]
fn elevate_self_single_pkexec(
    cli: &Cli,
    _op: &MutatingOp,
    _runner: &dyn CommandRunner,
) -> ExitCode {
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

fn run_mutating(
    cli: &Cli,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
    action_label: &str,
    runner: &dyn CommandRunner,
) -> ExitCode {
    if cli.dry_run {
        return match provider.plan(op) {
            Ok(outcome) => emit_done(
                cli.output,
                ExitCode::Ok,
                outcome.staged,
                outcome.reboot_required,
                Some(format!("[dry-run] {}", outcome.summary)),
            ),
            Err(err) => fail_backend(cli.output, &err),
        };
    }

    if !cli.yes {
        return match provider.plan(op) {
            Ok(outcome) => {
                emit_event(
                    cli.output,
                    Event::ConfirmRequired {
                        action: action_label.to_owned(),
                        source: provider.id().to_owned(),
                        requires_elevation: provider.requires_elevation_for(op)
                            && !is_effective_root(),
                        reboot_required: outcome.reboot_required,
                        summary: outcome.summary.clone(),
                        changes: outcome.changes,
                    },
                );
                emit_done(
                    cli.output,
                    ExitCode::ConfirmRequired,
                    false,
                    outcome.reboot_required,
                    None,
                )
            }
            Err(err) => fail_backend(cli.output, &err),
        };
    }

    if provider.id() == "tarball" && provider.requires_elevation_for(op) && !is_effective_root() {
        return elevate_self_single_pkexec(cli, op, runner);
    }

    match provider.apply(op) {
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

fn collect_from_providers<T, F>(
    providers: &[&dyn SourceProvider],
    mut fetch: F,
) -> Result<Vec<T>, BackendError>
where
    F: FnMut(&dyn SourceProvider) -> Result<Vec<T>, BackendError>,
{
    let mut all = Vec::new();
    let mut any_ok = false;
    let mut first_err = None;
    for provider in providers {
        match fetch(*provider) {
            Ok(items) => {
                any_ok = true;
                all.extend(items);
            }
            Err(BackendError::UnsupportedOp(_)) if providers.len() > 1 => {}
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

fn resolve_mutating_provider<'a>(
    providers: &[&'a dyn SourceProvider],
    op: &MutatingOp,
) -> &'a dyn SourceProvider {
    if let MutatingOp::Install { target } = op {
        let no_query = target.split('?').next().unwrap_or(target);
        let ext = Path::new(no_query).extension();
        if ext.is_some_and(|e| {
            e.eq_ignore_ascii_case("flatpak") || e.eq_ignore_ascii_case("flatpakref")
        }) {
            if let Some(fp) = providers.iter().find(|p| p.id() == "flatpak") {
                return *fp;
            }
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("appimage")) {
            if let Some(ai) = providers.iter().find(|p| p.id() == "appimage") {
                return *ai;
            }
        }
        if looks_like_tarball_target(target) {
            if let Some(tb) = providers.iter().find(|p| p.id() == "tarball") {
                return *tb;
            }
        }
        if ext.is_some_and(|e| e.eq_ignore_ascii_case("rpm"))
            || target.starts_with('/')
            || target.starts_with("./")
            || target.starts_with("../")
        {
            if let Some(native) = providers.iter().find(|p| p.id() == "native") {
                return *native;
            }
        }
    }

    if providers.len() <= 1 {
        return providers[0];
    }

    match op {
        MutatingOp::Install { .. } => {
            for provider in providers {
                if provider.plan(op).is_ok() {
                    return *provider;
                }
            }
        }
        MutatingOp::Remove { pkg } | MutatingOp::Update { pkg: Some(pkg) } => {
            for provider in providers {
                if provider.info(pkg).is_ok_and(|d| d.installed) {
                    return *provider;
                }
            }
        }
        _ => {}
    }

    providers[0]
}

fn emit_query_result<T: Serialize>(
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

fn run_routed_mutation(
    cli: &Cli,
    ordered: &[&dyn SourceProvider],
    registry: &[ProviderEntry<'_>],
    from: Option<&str>,
    op: &MutatingOp,
    action: &str,
    runner: &dyn CommandRunner,
) -> ExitCode {
    let targets = match select_providers(cli.output, from, ordered, registry) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let provider = if from.is_some() {
        targets[0]
    } else {
        resolve_mutating_provider(&targets, op)
    };
    if let Command::Install {
        sha256: Some(_), ..
    } = &cli.command
    {
        if provider.id() != "tarball" {
            return fail_backend(
                cli.output,
                &BackendError::UnsupportedOp(format!(
                    "--sha256 checksum verification applies to tarball installs (resolved `{}`)",
                    provider.id()
                )),
            );
        }
    }
    run_mutating(cli, provider, op, action, runner)
}

fn dispatch_sources(
    cli: &Cli,
    action: &SourcesAction,
    ordered: &[&dyn SourceProvider],
    registry: &[ProviderEntry<'_>],
    runner: &dyn CommandRunner,
) -> ExitCode {
    match action {
        SourcesAction::List { from } => {
            match select_providers(cli.output, from.as_deref(), ordered, registry) {
                Ok(targets) => emit_query_result(
                    cli.output,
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
                cli,
                ordered,
                registry,
                Some(src),
                &MutatingOp::SourceAdd {
                    name: name.clone(),
                    uri: uri.clone(),
                },
                "sources-add",
                runner,
            )
        }
        SourcesAction::Disable { name, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                cli,
                ordered,
                registry,
                Some(src),
                &MutatingOp::SourceDisable { name: name.clone() },
                "sources-disable",
                runner,
            )
        }
        SourcesAction::Remove { name, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                cli,
                ordered,
                registry,
                Some(src),
                &MutatingOp::SourceRemove { name: name.clone() },
                "sources-remove",
                runner,
            )
        }
    }
}

fn collect_merged_history(
    ordered: &[&dyn SourceProvider],
) -> Result<Vec<HistoryRecord>, BackendError> {
    let backend_providers: Vec<&dyn SourceProvider> = ordered
        .iter()
        .copied()
        .filter(|p| !matches!(p.id(), "appimage" | "tarball"))
        .collect();
    let mut records = if backend_providers.is_empty() {
        Vec::new()
    } else {
        collect_from_providers(&backend_providers, |p| p.history())?
    };
    records.extend(StateStore::from_env().read_merged_history()?);
    Ok(records)
}

fn dispatch_provider_command(
    cli: &Cli,
    ordered: &[&dyn SourceProvider],
    registry: &[ProviderEntry<'_>],
    runner: &dyn CommandRunner,
) -> ExitCode {
    let native = registry[0].provider.as_ref();
    match &cli.command {
        Command::Detect => unreachable!("handled prior to adapter dispatch"),
        Command::List { updates, .. } => {
            let filter = if *updates {
                ListFilter::Updates
            } else {
                ListFilter::Installed
            };
            emit_query_result(
                cli.output,
                "package",
                collect_from_providers(ordered, |p| p.list(filter)),
                "package(s)",
            )
        }
        Command::Info { pkg, from } => {
            let targets = match select_providers(cli.output, from.as_deref(), ordered, registry) {
                Ok(t) => t,
                Err(code) => return code,
            };
            match find_first_info(&targets, pkg) {
                Ok(details) => {
                    if let Err(code) = emit_items(cli.output, "package-info", &[details]) {
                        return code;
                    }
                    emit_done(cli.output, ExitCode::Ok, false, false, None)
                }
                Err(err) => fail_backend(cli.output, &err),
            }
        }
        Command::Search { query, from } => {
            let targets = match select_providers(cli.output, from.as_deref(), ordered, registry) {
                Ok(t) => t,
                Err(code) => return code,
            };
            emit_query_result(
                cli.output,
                "package",
                collect_from_providers(&targets, |p| p.search(query)),
                "result(s)",
            )
        }
        Command::Install { target, from, .. } => run_routed_mutation(
            cli,
            ordered,
            registry,
            from.as_deref(),
            &MutatingOp::Install {
                target: target.clone(),
            },
            "install",
            runner,
        ),
        Command::Remove { pkg, from } => run_routed_mutation(
            cli,
            ordered,
            registry,
            from.as_deref(),
            &MutatingOp::Remove { pkg: pkg.clone() },
            "remove",
            runner,
        ),
        Command::Update { pkg, from } => run_routed_mutation(
            cli,
            ordered,
            registry,
            from.as_deref(),
            &MutatingOp::Update { pkg: pkg.clone() },
            "update",
            runner,
        ),
        Command::Upgrade => run_mutating(cli, native, &MutatingOp::Upgrade, "upgrade", runner),
        Command::Sources { action } => dispatch_sources(cli, action, ordered, registry, runner),
        Command::History => emit_query_result(
            cli.output,
            "history-entry",
            collect_merged_history(ordered),
            "history entry/entries",
        ),
        Command::Rollback { tx_id } => run_mutating(
            cli,
            native,
            &MutatingOp::Rollback {
                tx_id: tx_id.clone(),
            },
            "rollback",
            runner,
        ),
    }
}

fn validate_elevated_worker(cli: &Cli) -> Result<(MutatingOp, Option<String>), ExitCode> {
    if !cli.yes || cli.dry_run || cli.user || !cli.system {
        return Err(emit_failure(
            cli.output,
            ExitCode::CliUsage,
            "invalid_elevated_worker",
            "`--elevated-worker` requires `--system --yes` and forbids `--user` or `--dry-run`.",
            None,
        ));
    }
    let (op, from, sha256) = match &cli.command {
        Command::Install {
            target,
            from,
            sha256,
        } => {
            if let Err(err) = validate_non_flag(target, "install target") {
                return Err(emit_failure(
                    cli.output,
                    ExitCode::CliUsage,
                    "invalid_elevated_worker",
                    &err.to_string(),
                    None,
                ));
            }
            if let Some(hex) = sha256.as_deref() {
                let trimmed = hex.trim();
                if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(emit_failure(
                        cli.output,
                        ExitCode::CliUsage,
                        "invalid_elevated_worker",
                        "Invalid `--sha256` checksum supplied to `--elevated-worker`.",
                        None,
                    ));
                }
            }
            (
                MutatingOp::Install {
                    target: target.clone(),
                },
                from.as_deref(),
                sha256.clone(),
            )
        }
        Command::Remove { pkg, from } => {
            if let Err(err) = validate_non_flag(pkg, "package name") {
                return Err(emit_failure(
                    cli.output,
                    ExitCode::CliUsage,
                    "invalid_elevated_worker",
                    &err.to_string(),
                    None,
                ));
            }
            (
                MutatingOp::Remove { pkg: pkg.clone() },
                from.as_deref(),
                None,
            )
        }
        _ => {
            return Err(emit_failure(
                cli.output,
                ExitCode::CliUsage,
                "invalid_elevated_worker",
                "`--elevated-worker` permits only `install` and `remove` operations.",
                None,
            ));
        }
    };

    if !from.is_some_and(|s| s.eq_ignore_ascii_case("tarball")) {
        return Err(emit_failure(
            cli.output,
            ExitCode::CliUsage,
            "invalid_elevated_worker",
            "`--elevated-worker` strictly requires `--from tarball`.",
            None,
        ));
    }

    Ok((op, sha256))
}

#[cfg(feature = "provider-tarball")]
fn run_elevated_worker(cli: &Cli) -> ExitCode {
    let (op, sha256) = match validate_elevated_worker(cli) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let runner = SystemRunner {
        verbose: cli.verbose,
    };
    let provider = TarballProvider::from_env(StateScope::System, sha256, &runner);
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
fn run_elevated_worker(cli: &Cli) -> ExitCode {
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

fn main() -> ProcessExitCode {
    let cli = Cli::parse();

    if cli.elevated_worker {
        let exit_code = run_elevated_worker(&cli);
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

    let exit_code = if matches!(cli.command, Command::Detect) {
        run_detect(cli.output)
    } else {
        match (RpmxConfig::load(), detect_host()) {
            (Err(msg), _) => emit_failure(
                cli.output,
                ExitCode::GeneralError,
                "config_error",
                &msg,
                None,
            ),
            (_, Err(err)) => fail_detect(cli.output, &err),
            (Ok(config), Ok(info)) => {
                let runner = SystemRunner {
                    verbose: cli.verbose,
                };
                let adapter = adapter_for(&info, &runner);
                let sha256 = match &cli.command {
                    Command::Install { sha256, .. } => sha256.as_deref(),
                    _ => None,
                };
                let registry =
                    build_registry(&info, adapter.as_ref(), &config, &cli, sha256, &runner);
                let ordered = ordered_available_providers(&config, &registry);
                dispatch_provider_command(&cli, &ordered, &registry, &runner)
            }
        }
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
}
