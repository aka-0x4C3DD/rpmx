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
    let (exit_code, summary) = match detect_host() {
        Ok(info) => match serde_json::to_value(&info) {
            Ok(data) => {
                emit_event(
                    output,
                    Event::Item {
                        kind: "distro".to_owned(),
                        data,
                    },
                );
                (ExitCode::Ok, Some(format_distro_summary(&info)))
            }
            Err(err) => {
                emit_event(
                    output,
                    Event::Error {
                        code: "serialization_error".to_owned(),
                        message: err.to_string(),
                        hint: None,
                    },
                );
                (ExitCode::GeneralError, None)
            }
        },
        Err(err) => {
            let (code_exit, code, hint) = match &err {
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
            (code_exit, None)
        }
    };

    emit_event(
        output,
        Event::Done {
            ok: exit_code == ExitCode::Ok,
            exit_code: exit_code.code(),
            staged: false,
            reboot_required: false,
            summary,
        },
    );
    exit_code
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

    emit_event(
        cli.output,
        Event::Start {
            command: "detect".to_owned(),
            dry_run: false,
            elevated: false,
        },
    );

    let exit_code = match cli.command {
        Command::Detect => run_detect(cli.output),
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
    fn parses_detect_with_json_output() {
        let cli = Cli::try_parse_from(["rpmx", "--output", "json", "detect"]).expect("parse");
        assert_eq!(cli.output, OutputFormat::Json);
        assert!(matches!(cli.command, Command::Detect));
    }
}
