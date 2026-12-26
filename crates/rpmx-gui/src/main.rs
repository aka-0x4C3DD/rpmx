//! `rpmx-gui` entry point (Relm4 / GTK4 + libadwaita behind `--features gtk`).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
#[cfg(any(not(feature = "gtk"), test))]
use rpmx_core::APP_ID;
use rpmx_core::config::RpmxConfig;
use rpmx_core::scheduler::{
    ExecutionScheduler, SchedulerConfig, SchedulerEvent, SubprocessExecutor, TaskRequest,
};
use rpmx_gui::bridge::detect_cli_bridge;
#[cfg(feature = "gtk")]
use rpmx_gui::model::GuiLaunchOptions;
use rpmx_gui::model::{GuiModel, ViewTab, clear_local_caches, record_updates_cache_now};
use rpmx_gui::systemd::send_headless_update_notification;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GuiTabArg {
    Dashboard,
    Browse,
    Installed,
    Updates,
    Sources,
    Activity,
}

impl From<GuiTabArg> for ViewTab {
    fn from(arg: GuiTabArg) -> Self {
        match arg {
            GuiTabArg::Dashboard => Self::Dashboard,
            GuiTabArg::Browse => Self::Browse,
            GuiTabArg::Installed => Self::Installed,
            GuiTabArg::Updates => Self::Updates,
            GuiTabArg::Sources => Self::Sources,
            GuiTabArg::Activity => Self::Activity,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "rpmx-gui", version, about)]
#[allow(clippy::struct_excessive_bools)]
struct GuiArgs {
    /// Perform a quiet one-shot update check suitable for `systemd --user` timers.
    #[arg(long)]
    check_updates: bool,

    /// Realize the GTK window inside an Xvfb/Wayland smoke test and exit immediately.
    #[arg(long)]
    headless_smoke: bool,

    /// Open directly to the Preferences dialog on launch.
    #[arg(long = "settings")]
    open_settings: bool,

    /// Launch the GUI in transient Offline Mode without mutating config.toml.
    #[arg(long)]
    offline: bool,

    /// Open directly onto a specific sidebar view (`dashboard`, `browse`, `installed`, `updates`, `sources`, `activity`).
    #[arg(long, value_enum)]
    tab: Option<GuiTabArg>,

    /// Clear cached update timestamps and downloaded `AppStream` icons before startup.
    #[arg(long)]
    reset_cache: bool,

    /// Optional local package file (`.rpm`, `.AppImage`, `.tar.*`, `.flatpak`) to open.
    file: Option<PathBuf>,
}

fn run_check_updates(force_offline: bool) -> i32 {
    let config = RpmxConfig::load().unwrap_or_default();
    let bridge = detect_cli_bridge();
    let mut model = GuiModel::new_with_startup(config, bridge, None, force_offline);
    let Some(inv) = model.invocation(&["list", "--updates"]) else {
        eprintln!("rpmx host binary unavailable; skipping update check.");
        return 1;
    };

    let scheduler =
        ExecutionScheduler::new(Arc::new(SubprocessExecutor), SchedulerConfig::default());
    let rx = scheduler.subscribe();
    let task_id = scheduler.submit(TaskRequest::direct(
        "Check updates".to_owned(),
        inv,
        Vec::new(),
        false,
    ));
    model.set_active_updates_task(Some(task_id));

    let mut events = Vec::new();
    let exit_code = loop {
        let Ok(ev) = rx.recv_timeout(Duration::from_secs(30)) else {
            let _ = scheduler.cancel(task_id);
            eprintln!("Update check ended without a result.");
            return 1;
        };
        if let SchedulerEvent::Finished {
            task_id: id,
            exit_code: code,
            ..
        } = ev
            && id == task_id
        {
            events.push(ev);
            break code;
        }
        events.push(ev);
    };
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
        println!(
            "{count} {} available.",
            if count == 1 { "update" } else { "updates" }
        );
    } else {
        println!("System is up to date.");
    }
    0
}

fn main() -> ExitCode {
    let args = GuiArgs::parse();
    if rpmx_core::adapter::effective_uid().is_none_or(|uid| uid == 0) {
        eprintln!(
            "Run rpmx-gui as a regular desktop user. System operations request authorization separately."
        );
        return ExitCode::FAILURE;
    }
    if args.reset_cache
        && let Err(err) = clear_local_caches()
    {
        eprintln!("Warning: {err}");
    }
    if args.check_updates {
        let code = run_check_updates(args.offline);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    #[cfg(feature = "gtk")]
    {
        let opts = GuiLaunchOptions {
            headless_smoke: args.headless_smoke,
            open_file: args.file,
            open_settings: args.open_settings,
            force_offline: args.offline,
            initial_tab: args.tab.map(ViewTab::from),
        };
        let code = rpmx_gui::ui::launch_gtk_with(opts);
        ExitCode::from(u8::try_from(code).unwrap_or(1))
    }

    #[cfg(not(feature = "gtk"))]
    {
        let _ = (
            args.headless_smoke,
            args.file,
            args.open_settings,
            args.offline,
            args.tab,
        );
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

        let power = GuiArgs::try_parse_from([
            "rpmx-gui",
            "--settings",
            "--offline",
            "--tab",
            "updates",
            "--reset-cache",
        ])
        .expect("parse power-user flags");
        assert!(power.open_settings);
        assert!(power.offline);
        assert_eq!(power.tab, Some(GuiTabArg::Updates));
        assert!(power.reset_cache);
    }

    #[test]
    fn maps_all_gui_tab_args_and_rejects_invalid_tab() {
        assert_eq!(ViewTab::from(GuiTabArg::Dashboard), ViewTab::Dashboard);
        assert_eq!(ViewTab::from(GuiTabArg::Browse), ViewTab::Browse);
        assert_eq!(ViewTab::from(GuiTabArg::Installed), ViewTab::Installed);
        assert_eq!(ViewTab::from(GuiTabArg::Updates), ViewTab::Updates);
        assert_eq!(ViewTab::from(GuiTabArg::Sources), ViewTab::Sources);
        assert_eq!(ViewTab::from(GuiTabArg::Activity), ViewTab::Activity);
        assert!(GuiArgs::try_parse_from(["rpmx-gui", "--tab", "invalid"]).is_err());
    }
}
