//! `rpmx-gui` entry point (Relm4 / GTK4 + libadwaita behind `--features gtk`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
#[cfg(any(not(feature = "gtk"), test))]
use rpmx_core::APP_ID;
use rpmx_core::config::RpmxConfig;
use rpmx_core::scheduler::{
    ExecutionScheduler, SchedulerConfig, SchedulerEvent, SubprocessExecutor, TaskRequest,
};
use rpmx_gui::bridge::detect_cli_bridge;
use rpmx_gui::model::{GuiModel, record_updates_cache_now};
use rpmx_gui::systemd::send_headless_update_notification;

#[derive(Debug, Parser)]
#[command(name = "rpmx-gui", version, about)]
struct GuiArgs {
    /// Perform a quiet one-shot update check suitable for `systemd --user` timers.
    #[arg(long)]
    check_updates: bool,

    /// Realize the GTK window inside an Xvfb/Wayland smoke test and exit immediately.
    #[arg(long)]
    headless_smoke: bool,

    /// Optional local package file (`.rpm`, `.AppImage`, `.tar.*`, `.flatpak`) to open.
    file: Option<PathBuf>,
}

fn run_check_updates() -> i32 {
    let config = RpmxConfig::load().unwrap_or_default();
    let bridge = detect_cli_bridge();
    let Some(inv) = bridge.invocation(&["list", "--updates"]) else {
        eprintln!("rpmx host binary unavailable; skipping update check.");
        return 1;
    };

    let scheduler =
        ExecutionScheduler::new(Arc::new(SubprocessExecutor), SchedulerConfig::default());
    let rx = scheduler.subscribe();
    let mut model = GuiModel::new(config, bridge);
    let task_id = scheduler.submit(TaskRequest::direct(
        "Check updates".to_owned(),
        inv,
        Vec::new(),
        false,
    ));
    model.set_active_updates_task(Some(task_id));

    let mut exit_code = 0;
    let mut events = Vec::new();
    while let Ok(ev) = rx.recv_timeout(Duration::from_secs(30)) {
        let done = matches!(
            ev,
            SchedulerEvent::Finished {
                task_id: id,
                ..
            } if id == task_id
        );
        if let SchedulerEvent::Finished {
            task_id: id,
            exit_code: code,
            ..
        } = &ev
            && *id == task_id
        {
            exit_code = *code;
        }
        events.push(ev);
        if done {
            break;
        }
    }
    model.ingest_events(&events);
    if exit_code != 0 {
        let err = events
            .iter()
            .rev()
            .find_map(|ev| match ev {
                SchedulerEvent::Error { message, .. } => Some(message.as_str()),
                SchedulerEvent::Finished {
                    summary: Some(msg), ..
                } => Some(msg.as_str()),
                _ => None,
            })
            .unwrap_or("Update check failed.");
        eprintln!("{err}");
        return exit_code;
    }

    record_updates_cache_now();
    let count = model.updates_items().len();
    if count > 0 {
        if model.config().updates.notifications {
            send_headless_update_notification(count);
        }
        println!("{count} update(s) available.");
    } else {
        println!("System is up to date.");
    }
    0
}

fn main() -> ExitCode {
    let args = GuiArgs::parse();
    if args.check_updates {
        let code = run_check_updates();
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    #[cfg(feature = "gtk")]
    {
        let code = rpmx_gui::ui::launch_gtk(args.headless_smoke, args.file.as_ref());
        ExitCode::from(u8::try_from(code).unwrap_or(1))
    }

    #[cfg(not(feature = "gtk"))]
    {
        let _ = (args.headless_smoke, args.file);
        println!(
            "rpmx-gui ({APP_ID}) built without `--features gtk`; rebuild with `-p rpmx-gui --features gtk` to launch the Relm4 desktop app."
        );
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn gui_cli_definition_is_valid() {
        GuiArgs::command().debug_assert();
        assert_eq!(APP_ID, "io.github.aka_0x4C3DD.rpmx");
    }

    #[test]
    fn parses_check_updates_and_file_args() {
        let parsed = GuiArgs::try_parse_from(["rpmx-gui", "--check-updates"]).expect("parse");
        assert!(parsed.check_updates);
        let smoke = GuiArgs::try_parse_from(["rpmx-gui", "--headless-smoke", "/tmp/a.rpm"])
            .expect("parse smoke");
        assert!(smoke.headless_smoke);
        assert_eq!(smoke.file, Some(PathBuf::from("/tmp/a.rpm")));
    }
}
