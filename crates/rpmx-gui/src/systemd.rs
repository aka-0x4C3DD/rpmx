//! Packaging-aware `systemd --user` update timer management and display-free notifications.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rpmx_core::APP_ID;

const SERVICE_UNIT_NAME: &str = "rpmx-update-check.service";
const TIMER_UNIT_NAME: &str = "rpmx-update-check.timer";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Host environment inputs probed when running inside a Flatpak sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatpakHostProbe {
    pub host_flatpak_bin: Option<PathBuf>,
    pub host_xdg_config_home: Option<PathBuf>,
    pub host_systemd_available: bool,
}

/// Inputs inspected from the runtime environment to classify packaging and timer capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerProbe {
    pub flatpak_host: Option<FlatpakHostProbe>,
    pub current_exe: Option<PathBuf>,
    pub current_exe_is_executable: bool,
    pub rpm_binary_valid: bool,
    pub user_xdg_config_home: Option<PathBuf>,
    pub local_systemd_available: bool,
}

/// Resolved execution context for `systemd --user` background update checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerTarget {
    /// Installed directly on the host (RPM `/usr/bin/rpmx-gui` or another non-dev installed prefix).
    Native {
        exec_start: String,
        unit_dir: PathBuf,
    },
    /// Running inside Flatpak (`/.flatpak-info`), targeting the host user's `systemd --user`.
    FlatpakHost {
        exec_start: String,
        host_unit_dir: PathBuf,
    },
}

/// Requested mutation on the background update-check timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerOperation {
    Install { interval_minutes: u32 },
    Disable,
    Remove,
}

/// Live status of `rpmx-update-check.timer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerStatus {
    Enabled,
    Disabled,
    NotInstalled,
    Unsupported(String),
}

/// Returns `true` when `path` points to a temporary directory or Cargo build output directory.
#[must_use]
pub fn is_dev_or_temp_binary(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("/tmp/")
        || s.starts_with("/var/tmp/")
        || s.contains("/target/debug/")
        || s.contains("/target/release/")
}

/// Resolves whether and how `systemd --user` update timers can be configured safely.
///
/// # Errors
/// Returns an explicit user-facing explanation when running from a dev build without an RPM
/// install, when inside a sandbox lacking host Flatpak/systemd integration, or when `systemd --user`
/// is unavailable.
pub fn resolve_timer_target_with(probe: TimerProbe) -> Result<TimerTarget, String> {
    if let Some(fp) = probe.flatpak_host {
        let Some(host_flatpak) = fp.host_flatpak_bin else {
            return Err(
                "Scheduled timers are unsupported here: host `flatpak` binary is unreachable from the sandbox."
                    .to_owned(),
            );
        };
        if !fp.host_systemd_available {
            return Err(
                "Scheduled timers are unsupported in this Flatpak sandbox: `org.freedesktop.Flatpak` host `systemd --user` access is unavailable."
                    .to_owned(),
            );
        }
        let Some(host_cfg) = fp.host_xdg_config_home else {
            return Err(
                "Scheduled timers are unsupported here: host XDG config directory could not be resolved."
                    .to_owned(),
            );
        };
        return Ok(TimerTarget::FlatpakHost {
            exec_start: format!(
                "{} run --command=rpmx-gui {APP_ID} --check-updates",
                host_flatpak.display()
            ),
            host_unit_dir: host_cfg.join("systemd/user"),
        });
    }

    if !probe.local_systemd_available {
        return Err("`systemctl --user` is not available in this session.".to_owned());
    }

    let Some(cfg_dir) = probe.user_xdg_config_home else {
        return Err(
            "Cannot determine user config directory (`XDG_CONFIG_HOME` / `HOME`).".to_owned(),
        );
    };
    let unit_dir = cfg_dir.join("systemd/user");

    if let Some(exe) = probe.current_exe
        && probe.current_exe_is_executable
        && !is_dev_or_temp_binary(&exe)
    {
        return Ok(TimerTarget::Native {
            exec_start: format!("{} --check-updates", exe.display()),
            unit_dir,
        });
    }

    if probe.rpm_binary_valid {
        return Ok(TimerTarget::Native {
            exec_start: "/usr/bin/rpmx-gui --check-updates".to_owned(),
            unit_dir,
        });
    }

    Err(
        "Timer installation is blocked for temporary or development target builds without a verified system installation."
            .to_owned(),
    )
}

/// Probes the live host or Flatpak sandbox environment for timer support.
#[must_use]
pub fn detect_timer_probe() -> TimerProbe {
    let flatpak_info_exists = Path::new("/.flatpak-info").is_file();
    let current_exe = env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)));
    let current_exe_is_executable = current_exe.as_deref().is_some_and(is_executable_file);

    if flatpak_info_exists {
        let host_flatpak_bin = spawn_host_stdout(&["sh", "-c", "command -v flatpak"])
            .map(|s| PathBuf::from(s.trim().to_owned()))
            .filter(|p| p.is_absolute());
        let host_xdg_config_home = spawn_host_stdout(&["printenv", "XDG_CONFIG_HOME"])
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                spawn_host_stdout(&["printenv", "HOME"])
                    .map(|h| PathBuf::from(h.trim()).join(".config"))
                    .filter(|p| p.is_absolute())
            });
        let host_systemd_available =
            spawn_host_stdout(&["systemctl", "--user", "--version"]).is_some();

        return TimerProbe {
            flatpak_host: Some(FlatpakHostProbe {
                host_flatpak_bin,
                host_xdg_config_home,
                host_systemd_available,
            }),
            current_exe,
            current_exe_is_executable,
            rpm_binary_valid: false,
            user_xdg_config_home: resolve_local_config_dir(),
            local_systemd_available: false,
        };
    }

    let rpm_path = Path::new("/usr/bin/rpmx-gui");
    let rpm_binary_valid = is_executable_file(rpm_path)
        && Command::new("rpm")
            .args(["-qf", "/usr/bin/rpmx-gui"])
            .output()
            .is_ok_and(|o| o.status.success());
    let local_systemd_available = Command::new("systemctl")
        .args(["--user", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());

    TimerProbe {
        flatpak_host: None,
        current_exe,
        current_exe_is_executable,
        rpm_binary_valid,
        user_xdg_config_home: resolve_local_config_dir(),
        local_systemd_available,
    }
}

/// Renders paired `rpmx-update-check.service` and `rpmx-update-check.timer` unit strings.
#[must_use]
pub fn render_systemd_units(exec_start: &str, interval_minutes: u32) -> (String, String) {
    let mins = interval_minutes.max(15);
    let service = format!(
        "[Unit]\n\
Description=YAPA Background Update Check\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart={exec_start}\n"
    );
    let timer = format!(
        "[Unit]\n\
Description=YAPA Periodic Update Check Timer\n\
\n\
[Timer]\n\
OnStartupSec=2m\n\
OnUnitActiveSec={mins}m\n\
Persistent=true\n\
\n\
[Install]\n\
WantedBy=timers.target\n"
    );
    (service, timer)
}

/// Queries live timer status without blocking GTK startup when called from a worker thread.
#[must_use]
pub fn query_timer_status() -> TimerStatus {
    let target = match resolve_timer_target_with(detect_timer_probe()) {
        Ok(t) => t,
        Err(reason) => return TimerStatus::Unsupported(reason),
    };
    query_timer_status_for(&target)
}

fn query_timer_status_for(target: &TimerTarget) -> TimerStatus {
    let unit_exists = match target {
        TimerTarget::Native { unit_dir, .. } => unit_dir.join(TIMER_UNIT_NAME).is_file(),
        TimerTarget::FlatpakHost { host_unit_dir, .. } => {
            let arg = host_unit_dir.join(TIMER_UNIT_NAME);
            let s = arg.to_string_lossy().into_owned();
            run_host_command(&["test", "-f", &s]).is_ok()
        }
    };
    if !unit_exists {
        return TimerStatus::NotInstalled;
    }

    let check = match target {
        TimerTarget::Native { .. } => run_systemctl_local(&["is-enabled", TIMER_UNIT_NAME]),
        TimerTarget::FlatpakHost { .. } => {
            run_systemctl_flatpak_host(&["is-enabled", TIMER_UNIT_NAME])
        }
    };
    match check {
        Ok(out) if out.trim() == "enabled" || out.trim() == "enabled-runtime" => {
            TimerStatus::Enabled
        }
        _ => TimerStatus::Disabled,
    }
}

/// Applies an install/disable/remove operation atomically against host/local `systemd --user`.
///
/// # Errors
/// Returns an explicit error capturing validation, I/O, or `systemctl` stderr output.
pub fn apply_timer_operation(op: TimerOperation) -> Result<TimerStatus, String> {
    let target = resolve_timer_target_with(detect_timer_probe())?;
    match &target {
        TimerTarget::Native { .. } => apply_native_timer_op_with(op, &target, run_systemctl_user),
        TimerTarget::FlatpakHost {
            exec_start,
            host_unit_dir,
        } => apply_flatpak_host_op(op, exec_start, host_unit_dir),
    }
}

/// Applies a [`TimerOperation`] on [`TimerTarget::Native`] using atomic file replacement and an
/// injected `systemctl` runner (`systemctl` args already include `--user`).
///
/// # Errors
/// Rolls back newly written files on failure and returns captured command errors.
pub fn apply_native_timer_op_with<F>(
    op: TimerOperation,
    target: &TimerTarget,
    mut run_systemctl: F,
) -> Result<TimerStatus, String>
where
    F: FnMut(&[String]) -> Result<String, String>,
{
    let (exec_start, unit_dir) = match target {
        TimerTarget::Native {
            exec_start,
            unit_dir,
        } => (exec_start.as_str(), unit_dir.as_path()),
        TimerTarget::FlatpakHost { .. } => {
            return Err("Flatpak host target requires host bridge execution.".to_owned());
        }
    };
    let svc_path = unit_dir.join(SERVICE_UNIT_NAME);
    let tmr_path = unit_dir.join(TIMER_UNIT_NAME);

    match op {
        TimerOperation::Install { interval_minutes } => {
            fs::create_dir_all(unit_dir).map_err(|e| {
                format!(
                    "failed creating systemd unit dir {}: {e}",
                    unit_dir.display()
                )
            })?;
            let prev_svc = fs::read(&svc_path).ok();
            let prev_tmr = fs::read(&tmr_path).ok();
            let (svc, tmr) = render_systemd_units(exec_start, interval_minutes);

            write_file_atomic(&svc_path, svc.as_bytes())?;
            if let Err(err) = write_file_atomic(&tmr_path, tmr.as_bytes()) {
                restore_file_state(&svc_path, prev_svc.as_deref());
                return Err(err);
            }

            if let Err(err) = run_systemctl(&s_args(&["--user", "daemon-reload"])) {
                restore_file_state(&svc_path, prev_svc.as_deref());
                restore_file_state(&tmr_path, prev_tmr.as_deref());
                return Err(err);
            }
            if let Err(err) =
                run_systemctl(&s_args(&["--user", "enable", "--now", TIMER_UNIT_NAME]))
            {
                restore_file_state(&svc_path, prev_svc.as_deref());
                restore_file_state(&tmr_path, prev_tmr.as_deref());
                let _ = run_systemctl(&s_args(&["--user", "daemon-reload"]));
                return Err(err);
            }
            Ok(TimerStatus::Enabled)
        }
        TimerOperation::Disable => {
            run_systemctl(&s_args(&["--user", "disable", "--now", TIMER_UNIT_NAME]))?;
            Ok(TimerStatus::Disabled)
        }
        TimerOperation::Remove => {
            let _ = run_systemctl(&s_args(&["--user", "disable", "--now", TIMER_UNIT_NAME]));
            if svc_path.exists() {
                fs::remove_file(&svc_path).map_err(|e| {
                    format!("failed removing service unit {}: {e}", svc_path.display())
                })?;
            }
            if tmr_path.exists() {
                fs::remove_file(&tmr_path).map_err(|e| {
                    format!("failed removing timer unit {}: {e}", tmr_path.display())
                })?;
            }
            run_systemctl(&s_args(&["--user", "daemon-reload"]))?;
            Ok(TimerStatus::NotInstalled)
        }
    }
}

fn apply_flatpak_host_op(
    op: TimerOperation,
    exec_start: &str,
    host_unit_dir: &Path,
) -> Result<TimerStatus, String> {
    let unit_dir_s = host_unit_dir.to_string_lossy().into_owned();
    match op {
        TimerOperation::Install { interval_minutes } => {
            let (svc, tmr) = render_systemd_units(exec_start, interval_minutes);
            let script = r#"
dir="$1"
svc="$2"
tmr="$3"
mkdir -p "$dir"
tmp_svc=$(mktemp "$dir/.rpmx-tmp.XXXXXX")
tmp_tmr=$(mktemp "$dir/.rpmx-tmp.XXXXXX")
trap 'rm -f "$tmp_svc" "$tmp_tmr"' EXIT
printf '%s' "$svc" > "$tmp_svc"
printf '%s' "$tmr" > "$tmp_tmr"
mv -f "$tmp_svc" "$dir/rpmx-update-check.service"
mv -f "$tmp_tmr" "$dir/rpmx-update-check.timer"
"#;
            run_host_command(&["sh", "-eu", "-c", script, "sh", &unit_dir_s, &svc, &tmr])?;
            run_systemctl_flatpak_host(&["daemon-reload"])?;
            if let Err(err) = run_systemctl_flatpak_host(&["enable", "--now", TIMER_UNIT_NAME]) {
                let _ = run_host_command(&[
                    "rm",
                    "-f",
                    &host_unit_dir.join(SERVICE_UNIT_NAME).to_string_lossy(),
                    &host_unit_dir.join(TIMER_UNIT_NAME).to_string_lossy(),
                ]);
                let _ = run_systemctl_flatpak_host(&["daemon-reload"]);
                return Err(err);
            }
            Ok(TimerStatus::Enabled)
        }
        TimerOperation::Disable => {
            run_systemctl_flatpak_host(&["disable", "--now", TIMER_UNIT_NAME])?;
            Ok(TimerStatus::Disabled)
        }
        TimerOperation::Remove => {
            let _ = run_systemctl_flatpak_host(&["disable", "--now", TIMER_UNIT_NAME]);
            run_host_command(&[
                "rm",
                "-f",
                &host_unit_dir.join(SERVICE_UNIT_NAME).to_string_lossy(),
                &host_unit_dir.join(TIMER_UNIT_NAME).to_string_lossy(),
            ])?;
            run_systemctl_flatpak_host(&["daemon-reload"])?;
            Ok(TimerStatus::NotInstalled)
        }
    }
}

/// Sends a display-free session D-Bus notification when `count > 0` updates are found.
/// Never initializes GTK/Wayland/X11.
pub fn send_headless_update_notification(count: usize) {
    if count == 0 {
        return;
    }
    let body = format!("{count} software update(s) ready in YAPA.");
    let _ = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "YAPA",
            "0",
            "system-software-update-symbolic",
            "Updates Available",
            &body,
            "[]",
            "{}",
            "5000",
        ])
        .output();
}

fn write_file_atomic(dest: &Path, content: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", dest.display()))?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".rpmx-tmp.{}.{seq}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("failed creating temp unit {}: {e}", tmp.display()))?;
    if let Err(err) = file.write_all(content).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed writing temp unit {}: {err}", tmp.display()));
    }
    drop(file);
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed installing unit {}: {e}", dest.display())
    })
}

fn restore_file_state(path: &Path, prev: Option<&[u8]>) {
    match prev {
        Some(bytes) => {
            let _ = write_file_atomic(path, bytes);
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

fn run_systemctl_local(sub_args: &[&str]) -> Result<String, String> {
    let mut args = vec!["--user".to_owned()];
    args.extend(sub_args.iter().map(|s| (*s).to_owned()));
    run_systemctl_user(&args)
}

/// Runs the real `systemctl` binary with explicit arguments (including `--user`).
///
/// # Errors
/// Returns an explicit error string including exit status or captured `stderr`.
pub fn run_systemctl_user(args: &[String]) -> Result<String, String> {
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed invoking `systemctl {}`: {e}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        Ok(stdout)
    } else if stderr.is_empty() {
        Err(format!(
            "`systemctl {}` exited with {}",
            args.join(" "),
            output.status
        ))
    } else {
        Err(format!("`systemctl {}` failed: {stderr}", args.join(" ")))
    }
}

fn run_systemctl_flatpak_host(sub_args: &[&str]) -> Result<String, String> {
    let mut args = vec!["systemctl", "--user"];
    args.extend_from_slice(sub_args);
    run_host_command(&args)
}

fn run_host_command(host_args: &[&str]) -> Result<String, String> {
    let output = Command::new("flatpak-spawn")
        .arg("--host")
        .args(host_args)
        .output()
        .map_err(|e| format!("failed invoking `flatpak-spawn --host`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        Ok(stdout)
    } else if stderr.is_empty() {
        Err(format!(
            "host command `{}` exited with {}",
            host_args.join(" "),
            output.status
        ))
    } else {
        Err(stderr)
    }
}

fn spawn_host_stdout(host_args: &[&str]) -> Option<String> {
    let output = Command::new("flatpak-spawn")
        .arg("--host")
        .args(host_args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn resolve_local_config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn s_args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}
