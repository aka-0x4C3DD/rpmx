//! `rpmx` CLI entry point.

use std::io::{self, ErrorKind, Write};
use std::process::ExitCode as ProcessExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use rpmx_core::adapter::{
    BackendError, ListFilter, MutatingOp, SystemRunner, adapter_for, is_effective_root,
};
use rpmx_core::config::{FlatpakScope, RpmxConfig};
use rpmx_core::distro::{DetectError, DistroInfo, detect_host, is_binary_available};
use rpmx_core::events::{Event, EventEnvelope, ExitCode};
#[cfg(feature = "provider-flatpak")]
use rpmx_core::source::FlatpakProvider;
use rpmx_core::source::{NativeSourceProvider, SourceProvider};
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

    /// Use user-scoped installations when supported (default for Flatpak).
    #[arg(long, global = true, conflicts_with = "system")]
    user: bool,

    /// Use system-scoped installations when supported (triggers privilege elevation).
    #[arg(long, global = true)]
    system: bool,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    const fn scope_override(&self) -> Option<FlatpakScope> {
        if self.system {
            Some(FlatpakScope::System)
        } else if self.user {
            Some(FlatpakScope::User)
        } else {
            None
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
        /// Override source routing (`native` in Phase 1).
        #[arg(long)]
        from: Option<String>,
    },
    /// Search enabled sources for packages.
    Search {
        /// Search query.
        query: String,
        /// Limit search to a specific source (`native` in Phase 1).
        #[arg(long)]
        from: Option<String>,
    },
    /// Install a package or local `.rpm` file.
    Install {
        /// Package name or path to local `.rpm` file.
        target: String,
        /// Override source routing (`native` in Phase 1).
        #[arg(long)]
        from: Option<String>,
    },
    /// Remove an installed package.
    Remove {
        /// Package name.
        pkg: String,
        /// Limit removal to a specific source (`native` in Phase 1).
        #[arg(long)]
        from: Option<String>,
    },
    /// Update specific package(s) or refresh metadata and update.
    Update {
        /// Optional package name.
        pkg: Option<String>,
        /// Limit update to a specific source (`native` in Phase 1).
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
    /// Show backend transaction or deployment history.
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
        /// Limit listing to a specific source (`native`, `flatpak`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Add or enable a repository/source.
    Add {
        name: String,
        uri: Option<String>,
        /// Target source provider (`native`, `flatpak`).
        #[arg(long)]
        from: Option<String>,
    },
    /// Disable or remove a repository/source.
    Remove {
        name: String,
        /// Target source provider (`native`, `flatpak`).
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

fn run_mutating(
    output: OutputFormat,
    provider: &dyn SourceProvider,
    op: &MutatingOp,
    action_label: &str,
    cli: &Cli,
) -> ExitCode {
    if cli.dry_run {
        return match provider.plan(op) {
            Ok(outcome) => emit_done(
                output,
                ExitCode::Ok,
                outcome.staged,
                outcome.reboot_required,
                Some(format!("[dry-run] {}", outcome.summary)),
            ),
            Err(err) => fail_backend(output, &err),
        };
    }

    if !cli.yes {
        return match provider.plan(op) {
            Ok(outcome) => {
                emit_event(
                    output,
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
                    output,
                    ExitCode::ConfirmRequired,
                    false,
                    outcome.reboot_required,
                    None,
                )
            }
            Err(err) => fail_backend(output, &err),
        };
    }

    match provider.apply(op) {
        Ok(outcome) => emit_done(
            output,
            ExitCode::Ok,
            outcome.staged,
            outcome.reboot_required,
            Some(outcome.summary),
        ),
        Err(err) => fail_backend(output, &err),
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
) -> Result<rpmx_core::adapter::PackageDetails, BackendError> {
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

fn resolve_mutating_provider<'a>(
    providers: &[&'a dyn SourceProvider],
    op: &MutatingOp,
) -> &'a dyn SourceProvider {
    if let MutatingOp::Install { target } = op {
        let ext = std::path::Path::new(target).extension();
        if ext.is_some_and(|e| {
            e.eq_ignore_ascii_case("flatpak") || e.eq_ignore_ascii_case("flatpakref")
        }) {
            if let Some(fp) = providers.iter().find(|p| p.id() == "flatpak") {
                return *fp;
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

fn ordered_available_providers<'a>(
    config: &RpmxConfig,
    native: &'a dyn SourceProvider,
    flatpak: Option<&'a dyn SourceProvider>,
) -> Vec<&'a dyn SourceProvider> {
    let mut out: Vec<&'a dyn SourceProvider> = Vec::new();
    for id in config.ordered_enabled_sources() {
        match id {
            "native" => out.push(native),
            "flatpak" => {
                if let Some(fp) = flatpak {
                    if is_binary_available("flatpak") {
                        out.push(fp);
                    }
                }
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(native);
    }
    out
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

fn select_providers<'a>(
    output: OutputFormat,
    from: Option<&str>,
    ordered: &[&'a dyn SourceProvider],
    native: &'a dyn SourceProvider,
    flatpak: Option<&'a dyn SourceProvider>,
) -> Result<Vec<&'a dyn SourceProvider>, ExitCode> {
    let Some(src) = from else {
        return Ok(ordered.to_vec());
    };
    if src.eq_ignore_ascii_case("native") {
        return Ok(vec![native]);
    }
    if src.eq_ignore_ascii_case("flatpak") {
        if let Some(fp) = flatpak {
            return Ok(vec![fp]);
        }
    }
    Err(emit_failure(
        output,
        ExitCode::NotFound,
        "unknown_source",
        &format!("Source `{src}` is not available."),
        Some(
            "Available sources in this build: `native`, `flatpak` (COPR/OBS/AppImage arrive later in Phase 2)."
                .to_owned(),
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_routed_mutation(
    cli: &Cli,
    ordered: &[&dyn SourceProvider],
    native: &dyn SourceProvider,
    flatpak: Option<&dyn SourceProvider>,
    from: Option<&str>,
    op: &MutatingOp,
    action: &str,
) -> ExitCode {
    let targets = match select_providers(cli.output, from, ordered, native, flatpak) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let provider = if from.is_some() {
        targets[0]
    } else {
        resolve_mutating_provider(&targets, op)
    };
    run_mutating(cli.output, provider, op, action, cli)
}

fn dispatch_sources(
    cli: &Cli,
    action: &SourcesAction,
    ordered: &[&dyn SourceProvider],
    native: &dyn SourceProvider,
    flatpak: Option<&dyn SourceProvider>,
) -> ExitCode {
    match action {
        SourcesAction::List { from } => {
            match select_providers(cli.output, from.as_deref(), ordered, native, flatpak) {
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
                native,
                flatpak,
                Some(src),
                &MutatingOp::SourceAdd {
                    name: name.clone(),
                    uri: uri.clone(),
                },
                "sources-add",
            )
        }
        SourcesAction::Remove { name, from } => {
            let src = from.as_deref().unwrap_or("native");
            run_routed_mutation(
                cli,
                ordered,
                native,
                flatpak,
                Some(src),
                &MutatingOp::SourceRemove { name: name.clone() },
                "sources-remove",
            )
        }
    }
}

fn dispatch_provider_command(
    cli: &Cli,
    ordered: &[&dyn SourceProvider],
    native: &dyn SourceProvider,
    flatpak: Option<&dyn SourceProvider>,
) -> ExitCode {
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
            let targets =
                match select_providers(cli.output, from.as_deref(), ordered, native, flatpak) {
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
            let targets =
                match select_providers(cli.output, from.as_deref(), ordered, native, flatpak) {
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
        Command::Install { target, from } => run_routed_mutation(
            cli,
            ordered,
            native,
            flatpak,
            from.as_deref(),
            &MutatingOp::Install {
                target: target.clone(),
            },
            "install",
        ),
        Command::Remove { pkg, from } => run_routed_mutation(
            cli,
            ordered,
            native,
            flatpak,
            from.as_deref(),
            &MutatingOp::Remove { pkg: pkg.clone() },
            "remove",
        ),
        Command::Update { pkg, from } => run_routed_mutation(
            cli,
            ordered,
            native,
            flatpak,
            from.as_deref(),
            &MutatingOp::Update { pkg: pkg.clone() },
            "update",
        ),
        Command::Upgrade => run_mutating(cli.output, native, &MutatingOp::Upgrade, "upgrade", cli),
        Command::Sources { action } => dispatch_sources(cli, action, ordered, native, flatpak),
        Command::History => emit_query_result(
            cli.output,
            "history-entry",
            collect_from_providers(ordered, |p| p.history()),
            "history entry/entries",
        ),
        Command::Rollback { tx_id } => run_mutating(
            cli.output,
            native,
            &MutatingOp::Rollback {
                tx_id: tx_id.clone(),
            },
            "rollback",
            cli,
        ),
    }
}

fn main() -> ProcessExitCode {
    let cli = Cli::parse();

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
                let native = NativeSourceProvider(adapter.as_ref());
                let flatpak_scope = cli.scope_override().unwrap_or(config.flatpak_scope);
                #[cfg(feature = "provider-flatpak")]
                let flatpak_impl = FlatpakProvider::new(flatpak_scope, &runner);
                #[cfg(feature = "provider-flatpak")]
                let flatpak: Option<&dyn SourceProvider> = Some(&flatpak_impl);
                #[cfg(not(feature = "provider-flatpak"))]
                let flatpak: Option<&dyn SourceProvider> = {
                    let _ = flatpak_scope;
                    None
                };

                let ordered = ordered_available_providers(&config, &native, flatpak);
                dispatch_provider_command(&cli, &ordered, &native, flatpak)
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
