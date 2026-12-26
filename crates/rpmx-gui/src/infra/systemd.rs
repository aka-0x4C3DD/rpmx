//! Packaging-aware `systemd --user` update timer management and display-free notifications.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rpmx_core::APP_ID;

use crate::bridge::is_executable_file;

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
        resolve_flatpak_timer_target(&fp)
    } else {
        resolve_native_timer_target(probe)
    }
}

fn resolve_flatpak_timer_target(fp: &FlatpakHostProbe) -> Result<TimerTarget, String> {
    let host_flatpak = fp.host_flatpak_bin.as_ref().ok_or_else(|| {
        "Scheduled timers are unsupported here: host `flatpak` binary is unreachable from the sandbox."
            .to_owned()
    })?;
    if !fp.host_systemd_available {
        return Err(
            "Scheduled timers are unsupported in this Flatpak sandbox: `org.freedesktop.Flatpak` host `systemd --user` access is unavailable."
                .to_owned(),
        );
    }
    let host_cfg = fp.host_xdg_config_home.as_ref().ok_or_else(|| {
        "Scheduled timers are unsupported here: host XDG config directory could not be resolved."
            .to_owned()
    })?;
    Ok(TimerTarget::FlatpakHost {
        exec_start: format!(
            "{} run --command=rpmx-gui {APP_ID} --check-updates",
            host_flatpak.display()
        ),
        host_unit_dir: host_cfg.join("systemd/user"),
    })
}

fn resolve_native_timer_target(probe: TimerProbe) -> Result<TimerTarget, String> {
    if !probe.local_systemd_available {
        return Err("`systemctl --user` is not available in this session.".to_owned());
    }
    let cfg_dir = probe.user_xdg_config_home.ok_or_else(|| {
        "Cannot determine user config directory (`XDG_CONFIG_HOME` / `HOME`).".to_owned()
    })?;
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
    detect_timer_probe_with(&TimerProbeEnv {
        flatpak_info_exists,
        current_exe,
        current_exe_is_executable,
        user_xdg_config_home: resolve_local_config_dir(),
        host_stdout: &|args| spawn_host_stdout(args),
        cmd_ok: &|prog, args| {
            Command::new(prog)
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        },
        rpm_bin_executable: is_executable_file(Path::new("/usr/bin/rpmx-gui")),
    })
}

struct TimerProbeEnv<'a> {
    flatpak_info_exists: bool,
    current_exe: Option<PathBuf>,
    current_exe_is_executable: bool,
    user_xdg_config_home: Option<PathBuf>,
    host_stdout: &'a dyn Fn(&[&str]) -> Option<String>,
    cmd_ok: &'a dyn Fn(&str, &[&str]) -> bool,
    rpm_bin_executable: bool,
}

fn detect_timer_probe_with(env_ctx: &TimerProbeEnv<'_>) -> TimerProbe {
    if env_ctx.flatpak_info_exists {
        let host_flatpak_bin = (env_ctx.host_stdout)(&["sh", "-c", "command -v flatpak"])
            .map(|s| PathBuf::from(s.trim().to_owned()))
            .filter(|p| p.is_absolute());
        let host_xdg_config_home = (env_ctx.host_stdout)(&["printenv", "XDG_CONFIG_HOME"])
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                (env_ctx.host_stdout)(&["printenv", "HOME"])
                    .map(|h| PathBuf::from(h.trim()).join(".config"))
                    .filter(|p| p.is_absolute())
            });
        let host_systemd_available =
            (env_ctx.host_stdout)(&["systemctl", "--user", "--version"]).is_some();

        return TimerProbe {
            flatpak_host: Some(FlatpakHostProbe {
                host_flatpak_bin,
                host_xdg_config_home,
                host_systemd_available,
            }),
            current_exe: env_ctx.current_exe.clone(),
            current_exe_is_executable: env_ctx.current_exe_is_executable,
            rpm_binary_valid: false,
            user_xdg_config_home: env_ctx.user_xdg_config_home.clone(),
            local_systemd_available: false,
        };
    }

    let rpm_binary_valid =
        env_ctx.rpm_bin_executable && (env_ctx.cmd_ok)("rpm", &["-qf", "/usr/bin/rpmx-gui"]);
    let local_systemd_available = (env_ctx.cmd_ok)("systemctl", &["--user", "--version"]);

    TimerProbe {
        flatpak_host: None,
        current_exe: env_ctx.current_exe.clone(),
        current_exe_is_executable: env_ctx.current_exe_is_executable,
        rpm_binary_valid,
        user_xdg_config_home: env_ctx.user_xdg_config_home.clone(),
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
    query_timer_status_with(
        target,
        |p| {
            let s = p.to_string_lossy().into_owned();
            run_host_command(&["test", "-f", &s]).is_ok()
        },
        run_systemctl_local,
        run_systemctl_flatpak_host,
    )
}

fn query_timer_status_with<C, L, H>(
    target: &TimerTarget,
    check_host_unit: C,
    mut run_local: L,
    mut run_host: H,
) -> TimerStatus
where
    C: FnOnce(&Path) -> bool,
    L: FnMut(&[&str]) -> Result<String, String>,
    H: FnMut(&[&str]) -> Result<String, String>,
{
    let unit_exists = match target {
        TimerTarget::Native { unit_dir, .. } => unit_dir.join(TIMER_UNIT_NAME).is_file(),
        TimerTarget::FlatpakHost { host_unit_dir, .. } => {
            check_host_unit(&host_unit_dir.join(TIMER_UNIT_NAME))
        }
    };
    if !unit_exists {
        return TimerStatus::NotInstalled;
    }

    let check = match target {
        TimerTarget::Native { .. } => run_local(&["is-enabled", TIMER_UNIT_NAME]),
        TimerTarget::FlatpakHost { .. } => run_host(&["is-enabled", TIMER_UNIT_NAME]),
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
    apply_flatpak_host_op_with(
        op,
        exec_start,
        host_unit_dir,
        &mut run_host_command,
        &mut run_systemctl_flatpak_host,
    )
}

fn install_flatpak_host_units_with(
    interval_minutes: u32,
    exec_start: &str,
    host_unit_dir: &Path,
    run_host: &mut dyn FnMut(&[&str]) -> Result<String, String>,
    run_host_ctl: &mut dyn FnMut(&[&str]) -> Result<String, String>,
) -> Result<TimerStatus, String> {
    let unit_dir_s = host_unit_dir.to_string_lossy().into_owned();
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
    run_host(&["sh", "-eu", "-c", script, "sh", &unit_dir_s, &svc, &tmr])?;
    run_host_ctl(&["daemon-reload"])?;
    if let Err(err) = run_host_ctl(&["enable", "--now", TIMER_UNIT_NAME]) {
        let _ = run_host(&[
            "rm",
            "-f",
            &host_unit_dir.join(SERVICE_UNIT_NAME).to_string_lossy(),
            &host_unit_dir.join(TIMER_UNIT_NAME).to_string_lossy(),
        ]);
        let _ = run_host_ctl(&["daemon-reload"]);
        return Err(err);
    }
    Ok(TimerStatus::Enabled)
}

fn apply_flatpak_host_op_with(
    op: TimerOperation,
    exec_start: &str,
    host_unit_dir: &Path,
    run_host: &mut dyn FnMut(&[&str]) -> Result<String, String>,
    run_host_ctl: &mut dyn FnMut(&[&str]) -> Result<String, String>,
) -> Result<TimerStatus, String> {
    match op {
        TimerOperation::Install { interval_minutes } => install_flatpak_host_units_with(
            interval_minutes,
            exec_start,
            host_unit_dir,
            run_host,
            run_host_ctl,
        ),
        TimerOperation::Disable => {
            run_host_ctl(&["disable", "--now", TIMER_UNIT_NAME])?;
            Ok(TimerStatus::Disabled)
        }
        TimerOperation::Remove => {
            let _ = run_host_ctl(&["disable", "--now", TIMER_UNIT_NAME]);
            run_host(&[
                "rm",
                "-f",
                &host_unit_dir.join(SERVICE_UNIT_NAME).to_string_lossy(),
                &host_unit_dir.join(TIMER_UNIT_NAME).to_string_lossy(),
            ])?;
            run_host_ctl(&["daemon-reload"])?;
            Ok(TimerStatus::NotInstalled)
        }
    }
}

/// Sends a display-free session D-Bus notification when `count > 0` updates are found.
/// Never initializes GTK/Wayland/X11.
pub fn send_headless_update_notification(count: usize) {
    send_headless_update_notification_with("gdbus", count);
}

fn send_headless_update_notification_with(program: &str, count: usize) -> bool {
    if count == 0 {
        return false;
    }
    let body = format!("{count} software update(s) ready in YAPA.");
    // nosemgrep: AIK_Rust-command-injection
    Command::new(program)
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
        .output()
        .is_ok_and(|o| o.status.success())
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

fn run_command_capture(program: &str, args: &[&str], label: &str) -> Result<String, String> {
    // nosemgrep: AIK_Rust-command-injection
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("failed invoking `{label}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        Ok(stdout)
    } else if stderr.is_empty() {
        Err(format!("`{label}` exited with {}", output.status))
    } else {
        Err(format!("`{label}` failed: {stderr}"))
    }
}

/// Runs the real `systemctl` binary with explicit arguments (including `--user`).
///
/// # Errors
/// Returns an explicit error string including exit status or captured `stderr`.
pub fn run_systemctl_user(args: &[String]) -> Result<String, String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let label = format!("systemctl {}", refs.join(" "));
    run_command_capture("systemctl", &refs, &label)
}

fn run_systemctl_flatpak_host(sub_args: &[&str]) -> Result<String, String> {
    let mut args = vec!["systemctl", "--user"];
    args.extend_from_slice(sub_args);
    run_host_command(&args)
}

fn run_host_command(host_args: &[&str]) -> Result<String, String> {
    let mut full_args = Vec::with_capacity(1 + host_args.len());
    full_args.push("--host");
    full_args.extend_from_slice(host_args);
    let label = format!("host {}", host_args.join(" "));
    run_command_capture("flatpak-spawn", &full_args, &label)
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
    resolve_local_config_dir_from(
        env::var("XDG_CONFIG_HOME").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
    )
}

fn resolve_local_config_dir_from(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = xdg.map(str::trim).filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home.map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

fn s_args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flatpak_probe() -> TimerProbe {
        TimerProbe {
            flatpak_host: Some(FlatpakHostProbe {
                host_flatpak_bin: Some(PathBuf::from("/usr/bin/flatpak")),
                host_xdg_config_home: Some(PathBuf::from("/home/u/.config")),
                host_systemd_available: true,
            }),
            current_exe: None,
            current_exe_is_executable: false,
            rpm_binary_valid: false,
            user_xdg_config_home: None,
            local_systemd_available: false,
        }
    }

    fn native_probe() -> TimerProbe {
        TimerProbe {
            flatpak_host: None,
            current_exe: Some(PathBuf::from("/tmp/target/debug/rpmx-gui")),
            current_exe_is_executable: true,
            rpm_binary_valid: true,
            user_xdg_config_home: Some(PathBuf::from("/tmp/cfg")),
            local_systemd_available: true,
        }
    }

    #[test]
    fn resolve_timer_target_and_config_dir_cover_all_error_and_success_branches() {
        assert_eq!(
            resolve_local_config_dir_from(Some("/tmp/xdg"), Some("/home/u")),
            Some(PathBuf::from("/tmp/xdg"))
        );
        assert_eq!(
            resolve_local_config_dir_from(Some("  "), Some("/home/u")),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(resolve_local_config_dir_from(None, Some(" ")), None);

        let mut p = flatpak_probe();
        p.flatpak_host.as_mut().unwrap().host_flatpak_bin = None;
        assert!(
            resolve_timer_target_with(p)
                .unwrap_err()
                .contains("flatpak")
        );

        let mut p = flatpak_probe();
        p.flatpak_host.as_mut().unwrap().host_systemd_available = false;
        assert!(
            resolve_timer_target_with(p)
                .unwrap_err()
                .contains("systemd --user")
        );

        let mut p = flatpak_probe();
        p.flatpak_host.as_mut().unwrap().host_xdg_config_home = None;
        assert!(
            resolve_timer_target_with(p)
                .unwrap_err()
                .contains("XDG config")
        );

        let mut n = native_probe();
        n.local_systemd_available = false;
        assert!(resolve_timer_target_with(n).is_err());

        let mut n = native_probe();
        n.user_xdg_config_home = None;
        assert!(resolve_timer_target_with(n).is_err());

        assert!(matches!(
            resolve_timer_target_with(native_probe()),
            Ok(TimerTarget::Native { .. })
        ));
    }

    #[test]
    fn native_timer_query_covers_not_installed_enabled_and_disabled() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-sd-nat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let native_target = TimerTarget::Native {
            exec_start: "/usr/bin/rpmx-gui --check-updates".to_owned(),
            unit_dir: dir.clone(),
        };
        assert_eq!(
            query_timer_status_with(
                &native_target,
                |_| false,
                |_| Ok(String::new()),
                |_| Ok(String::new())
            ),
            TimerStatus::NotInstalled
        );

        fs::write(dir.join(TIMER_UNIT_NAME), "old-tmr").expect("write tmr");
        fs::write(dir.join(SERVICE_UNIT_NAME), "old-svc").expect("write svc");
        assert_eq!(
            query_timer_status_with(
                &native_target,
                |_| false,
                |_| Ok("enabled-runtime\n".into()),
                |_| Ok(String::new())
            ),
            TimerStatus::Enabled
        );
        assert_eq!(
            query_timer_status_with(
                &native_target,
                |_| false,
                |_| Err("disabled".into()),
                |_| Ok(String::new())
            ),
            TimerStatus::Disabled
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_timer_rollback_and_atomic_write_handle_errors() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-sd-rb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let native_target = TimerTarget::Native {
            exec_start: "/usr/bin/rpmx-gui --check-updates".to_owned(),
            unit_dir: dir.clone(),
        };
        let svc_path = dir.join(SERVICE_UNIT_NAME);
        let tmr_path = dir.join(TIMER_UNIT_NAME);
        fs::write(&tmr_path, "old-tmr").expect("write tmr");
        fs::write(&svc_path, "old-svc").expect("write svc");

        let err_reload = apply_native_timer_op_with(
            TimerOperation::Install {
                interval_minutes: 60,
            },
            &native_target,
            |args| {
                if args.iter().any(|a| a == "daemon-reload") {
                    Err("reload failed".to_owned())
                } else {
                    Ok(String::new())
                }
            },
        )
        .unwrap_err();
        assert!(err_reload.contains("reload failed"));
        assert_eq!(fs::read_to_string(&svc_path).unwrap(), "old-svc");
        assert_eq!(fs::read_to_string(&tmr_path).unwrap(), "old-tmr");
        assert!(write_file_atomic(Path::new("/"), b"x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flatpak_host_timer_ops_cover_query_install_rollback_disable_and_remove() {
        let fp_target = TimerTarget::FlatpakHost {
            exec_start: "/usr/bin/flatpak run rpmx-gui --check-updates".to_owned(),
            host_unit_dir: PathBuf::from("/tmp/host-units"),
        };
        assert!(
            apply_native_timer_op_with(TimerOperation::Disable, &fp_target, |_| Ok(String::new()))
                .is_err()
        );
        assert_eq!(
            query_timer_status_with(
                &fp_target,
                |_| false,
                |_| Ok(String::new()),
                |_| Ok(String::new())
            ),
            TimerStatus::NotInstalled
        );
        assert_eq!(
            query_timer_status_with(
                &fp_target,
                |_| true,
                |_| Ok(String::new()),
                |_| Ok("enabled\n".into())
            ),
            TimerStatus::Enabled
        );

        let mut host_cmds: Vec<String> = Vec::new();
        assert_eq!(
            apply_flatpak_host_op_with(
                TimerOperation::Install {
                    interval_minutes: 15,
                },
                "exec",
                Path::new("/tmp/hu"),
                &mut |a| {
                    host_cmds.push(a[0].to_owned());
                    Ok(String::new())
                },
                &mut |_| Ok(String::new()),
            )
            .expect("fp install"),
            TimerStatus::Enabled
        );
        assert_eq!(host_cmds, vec!["sh"]);
    }

    #[test]
    fn flatpak_host_timer_ops_handle_rollback_disable_and_remove() {
        let mut host_cmds: Vec<String> = Vec::new();
        assert!(
            apply_flatpak_host_op_with(
                TimerOperation::Install {
                    interval_minutes: 30,
                },
                "exec",
                Path::new("/tmp/hu"),
                &mut |a| {
                    host_cmds.push(a[0].to_owned());
                    Ok(String::new())
                },
                &mut |a| {
                    if a.contains(&"enable") {
                        Err("enable denied".into())
                    } else {
                        Ok(String::new())
                    }
                },
            )
            .is_err()
        );
        assert!(host_cmds.contains(&"rm".to_owned()));
        assert_eq!(
            apply_flatpak_host_op_with(
                TimerOperation::Disable,
                "exec",
                Path::new("/tmp/hu"),
                &mut |_| Ok(String::new()),
                &mut |_| Ok(String::new()),
            )
            .unwrap(),
            TimerStatus::Disabled
        );
        assert_eq!(
            apply_flatpak_host_op_with(
                TimerOperation::Remove,
                "exec",
                Path::new("/tmp/hu"),
                &mut |_| Ok(String::new()),
                &mut |_| Ok(String::new()),
            )
            .unwrap(),
            TimerStatus::NotInstalled
        );
    }

    #[test]
    fn probe_and_local_config_dir_do_not_panic() {
        let _ = detect_timer_probe();
        let _ = query_timer_status();
        assert!(resolve_local_config_dir().is_some_and(|p| p.is_absolute()));
    }

    #[test]
    fn detect_timer_probe_flatpak_host_resolves_paths_and_home_fallback() {
        let explicit = detect_timer_probe_with(&TimerProbeEnv {
            flatpak_info_exists: true,
            current_exe: Some(PathBuf::from("/app/bin/rpmx-gui")),
            current_exe_is_executable: true,
            user_xdg_config_home: Some(PathBuf::from("/tmp/user-cfg")),
            host_stdout: &|args| match args {
                ["sh", "-c", "command -v flatpak"] => Some("/usr/bin/flatpak\n".to_owned()),
                ["printenv", "XDG_CONFIG_HOME"] => Some("/var/home/tester/.config".to_owned()),
                ["systemctl", "--user", "--version"] => Some("systemd 256".to_owned()),
                _ => None,
            },
            cmd_ok: &|_, _| false,
            rpm_bin_executable: false,
        });
        let fp = explicit.flatpak_host.expect("flatpak host probe");
        assert_eq!(fp.host_flatpak_bin, Some(PathBuf::from("/usr/bin/flatpak")));
        assert_eq!(
            fp.host_xdg_config_home,
            Some(PathBuf::from("/var/home/tester/.config"))
        );
        assert!(fp.host_systemd_available);

        let fallback = detect_timer_probe_with(&TimerProbeEnv {
            flatpak_info_exists: true,
            current_exe: None,
            current_exe_is_executable: false,
            user_xdg_config_home: None,
            host_stdout: &|args| match args {
                ["sh", "-c", "command -v flatpak"] => Some("relative-ignored".to_owned()),
                ["printenv", "HOME"] => Some("/home/tester\n".to_owned()),
                _ => None,
            },
            cmd_ok: &|_, _| false,
            rpm_bin_executable: false,
        });
        let fp2 = fallback.flatpak_host.expect("flatpak host fallback");
        assert_eq!(fp2.host_flatpak_bin, None);
        assert_eq!(
            fp2.host_xdg_config_home,
            Some(PathBuf::from("/home/tester/.config"))
        );
        assert!(!fp2.host_systemd_available);
    }

    #[test]
    fn headless_notification_and_command_capture_handle_status_and_stderr() {
        assert!(!send_headless_update_notification_with("true", 0));
        assert!(send_headless_update_notification_with("true", 3));
        assert!(!send_headless_update_notification_with("false", 2));

        assert_eq!(
            run_command_capture("sh", &["-c", "printf 'hello'"], "sh-ok").as_deref(),
            Ok("hello")
        );
        let quiet_err =
            run_command_capture("sh", &["-c", "exit 7"], "sh-quiet").expect_err("quiet fail");
        assert!(quiet_err.contains("exited with"));

        let stderr_err = run_command_capture("sh", &["-c", "printf 'boom' >&2; exit 2"], "sh-msg")
            .expect_err("stderr fail");
        assert!(stderr_err.contains("failed: boom"));

        let spawn_err = run_command_capture("/nonexistent/rpmx-missing-tool", &[], "missing")
            .expect_err("missing bin");
        assert!(spawn_err.contains("failed invoking"));
    }

    #[test]
    fn detect_timer_probe_native_distinguishes_rpm_exec_and_cmd_ok() {
        let false_then_true = detect_timer_probe_with(&TimerProbeEnv {
            flatpak_info_exists: false,
            current_exe: Some(PathBuf::from("/tmp/target/debug/rpmx-gui")),
            current_exe_is_executable: true,
            user_xdg_config_home: Some(PathBuf::from("/tmp/cfg")),
            host_stdout: &|_| None,
            cmd_ok: &|prog, _| prog == "rpm" || prog == "systemctl",
            rpm_bin_executable: false,
        });
        assert!(!false_then_true.rpm_binary_valid);
        assert!(false_then_true.local_systemd_available);

        let true_then_false = detect_timer_probe_with(&TimerProbeEnv {
            flatpak_info_exists: false,
            current_exe: None,
            current_exe_is_executable: false,
            user_xdg_config_home: None,
            host_stdout: &|_| None,
            cmd_ok: &|_, _| false,
            rpm_bin_executable: true,
        });
        assert!(!true_then_false.rpm_binary_valid);
        assert!(!true_then_false.local_systemd_available);

        let both_true = detect_timer_probe_with(&TimerProbeEnv {
            flatpak_info_exists: false,
            current_exe: None,
            current_exe_is_executable: false,
            user_xdg_config_home: None,
            host_stdout: &|_| None,
            cmd_ok: &|prog, _| prog == "rpm",
            rpm_bin_executable: true,
        });
        assert!(both_true.rpm_binary_valid);
        assert!(!both_true.local_systemd_available);
    }

    #[cfg(unix)]
    fn write_mock_script(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write mock script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod mock script");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child helper for fake_path_covers_notification_systemctl_and_host_command"]
    fn fake_path_child_helper() {
        if env::var_os("RPMX_SD_FAKE_PATH_CHILD").is_none() {
            return;
        }
        send_headless_update_notification(0);
        send_headless_update_notification(4);

        let ctl_ok = run_systemctl_user(&s_args(&["--user", "is-enabled", TIMER_UNIT_NAME]))
            .expect("mock systemctl ok");
        assert_eq!(
            ctl_ok,
            "mock-systemctl:--user is-enabled rpmx-update-check.timer\n"
        );
        let ctl_err =
            run_systemctl_user(&s_args(&["--user", "fail-now"])).expect_err("mock systemctl err");
        assert!(ctl_err.contains("mock-ctl-err"));

        let host_ok = run_host_command(&["echo", "probe"]).expect("mock flatpak-spawn ok");
        assert_eq!(host_ok, "mock-flatpak-spawn:--host echo probe\n");
        let host_err = run_host_command(&["fail-host"]).expect_err("mock flatpak-spawn err");
        assert!(host_err.contains("mock-host-err"));
    }

    #[cfg(unix)]
    #[test]
    fn fake_path_covers_notification_systemctl_and_host_command() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-sd-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir fake bin");

        write_mock_script(
            &dir,
            "gdbus",
            "printf '%s\\n' \"$*\" >> \"${0%/*}/gdbus.log\"",
        );
        write_mock_script(
            &dir,
            "systemctl",
            "case \"$*\" in *fail-now*) printf 'mock-ctl-err\\n' >&2; exit 3;; esac\nprintf 'mock-systemctl:%s\\n' \"$*\"",
        );
        write_mock_script(
            &dir,
            "flatpak-spawn",
            "case \"$*\" in *fail-host*) printf 'mock-host-err\\n' >&2; exit 4;; esac\nprintf 'mock-flatpak-spawn:%s\\n' \"$*\"",
        );

        let exe = env::current_exe().expect("current_exe");
        let out = Command::new(exe)
            .args([
                "--exact",
                "systemd::tests::fake_path_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("RPMX_SD_FAKE_PATH_CHILD", "1")
            .env("PATH", &dir)
            .output()
            .expect("spawn child test");
        let gdbus_log = fs::read_to_string(dir.join("gdbus.log")).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            out.status.success(),
            "child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            gdbus_log.lines().count(),
            1,
            "count=0 must not call gdbus: {gdbus_log}"
        );
        assert!(gdbus_log.contains("org.freedesktop.Notifications.Notify"));
        assert!(gdbus_log.contains("4 software update(s) ready in YAPA."));
    }
}
