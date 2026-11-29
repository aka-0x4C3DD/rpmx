//! `rpmx` CLI entry point.

use std::process::ExitCode as ProcessExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use rpmx_core::distro::{DetectError, DistroInfo, detect_host};
use rpmx_core::events::{Event, EventEnvelope, ExitCode};

/// Universal software manager CLI for Fedora and openSUSE.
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

    #[command(subcommand)]
    command: Command,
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
        #[arg(long)]
        installed: bool,
        /// Show available updates.
        #[arg(long)]
        updates: bool,
    },
    /// Show metadata for a package.
    Info {
        /// Package name or identifier.
        pkg: String,
        /// Override source priority routing.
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
    /// Install a package or local .rpm file.
    Install {
        /// Package name or path to local .rpm file.
        target: String,
        /// Override source priority routing.
        #[arg(long)]
        from: Option<String>,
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
    /// Perform a full system and all-source upgrade.
    Upgrade,
    /// Manage package sources and priority order.
    Sources {
        #[command(subcommand)]
        action: SourcesAction,
    },
    /// Show merged system and user transaction history.
    History,
    /// Roll back a previous transaction where supported.
    Rollback {
        /// Optional transaction ID.
        tx_id: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SourcesAction {
    /// List configured sources and priority order.
    List,
    /// Add or enable a source.
    Add { name: String, uri: Option<String> },
    /// Remove or disable a source.
    Remove { name: String },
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

fn emit_event(format: OutputFormat, event: Event) {
    match format {
        OutputFormat::Json => {
            if let Ok(line) = EventEnvelope::now(event).to_json_line() {
                println!("{line}");
            }
        }
        OutputFormat::Text => match event {
            Event::Warning { message, .. } => eprintln!("warning: {message}"),
            Event::Error { message, hint, .. } => {
                eprintln!("error: {message}");
                if let Some(h) = hint {
                    eprintln!("hint: {h}");
                }
            }
            Event::Done {
                summary: Some(text),
                ..
            } => println!("{text}"),
            _ => {}
        },
    }
}

fn run_detect(output: OutputFormat) -> ExitCode {
    match detect_host() {
        Ok(info) => {
            let summary = format_distro_summary(&info);
            match serde_json::to_value(&info) {
                Ok(data) => emit_event(
                    output,
                    Event::Item {
                        kind: "distro".to_owned(),
                        data,
                    },
                ),
                Err(err) => {
                    emit_event(
                        output,
                        Event::Error {
                            code: "serialization_error".to_owned(),
                            message: err.to_string(),
                            hint: None,
                        },
                    );
                    return ExitCode::GeneralError;
                }
            }
            emit_event(
                output,
                Event::Done {
                    ok: true,
                    exit_code: ExitCode::Ok.code(),
                    staged: false,
                    reboot_required: false,
                    summary: Some(summary),
                },
            );
            ExitCode::Ok
        }
        Err(err) => {
            let (exit_code, code, hint) = match &err {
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
            emit_event(
                output,
                Event::Error {
                    code: code.to_owned(),
                    message: err.to_string(),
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
    }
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

fn main() -> ProcessExitCode {
    let cli = Cli::parse();
    let cmd_name = cli.command.name().to_owned();

    emit_event(
        cli.output,
        Event::Start {
            command: cmd_name.clone(),
            dry_run: cli.dry_run,
            elevated: false,
        },
    );

    let exit_code = if matches!(cli.command, Command::Detect) {
        run_detect(cli.output)
    } else {
        let code = ExitCode::GeneralError;
        emit_event(
            cli.output,
            Event::Error {
                code: "not_implemented".to_owned(),
                message: format!("Subcommand `{cmd_name}` is not yet implemented (Phase 1)."),
                hint: Some("See PLAN.md for upcoming Phase 1 milestones.".to_owned()),
            },
        );
        emit_event(
            cli.output,
            Event::Done {
                ok: false,
                exit_code: code.code(),
                staged: false,
                reboot_required: false,
                summary: None,
            },
        );
        code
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
