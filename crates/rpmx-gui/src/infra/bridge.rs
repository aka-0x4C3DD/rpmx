//! Resolution of the `rpmx` CLI executor (native host vs Flatpak `flatpak-spawn --host`).

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rpmx_core::config::ScopeSetting;
use rpmx_core::scheduler::{CommandInvocation, ResourceLock};

/// Inputs probed from the host environment for testable bridge resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeProbe {
    pub env_cli_bin: Option<String>,
    pub flatpak_info_exists: bool,
    pub sibling_cli: Option<PathBuf>,
    pub path_has_rpmx: bool,
    pub host_rpmx_reachable: bool,
}

/// Strategy used by `rpmx-gui` to invoke `rpmx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliBridge {
    /// Invoke `program` directly on the host (`$RPMX_CLI_BIN`, sibling, or `PATH`).
    Direct { program: String },
    /// Invoke `flatpak-spawn --host rpmx` from inside a Flatpak sandbox.
    FlatpakHost,
    /// Host `rpmx` CLI is unavailable (neither `$RPMX_CLI_BIN`, sibling, `PATH`, nor Flatpak host).
    MissingHostCli,
}

impl CliBridge {
    /// Builds a JSON-streaming [`CommandInvocation`] appending `--output json` before `cli_args`.
    #[must_use]
    pub fn invocation(&self, cli_args: &[&str]) -> Option<CommandInvocation> {
        let owned: Vec<String> = cli_args.iter().map(|s| (*s).to_owned()).collect();
        self.invocation_strings(&owned)
    }

    /// Builds a JSON-streaming [`CommandInvocation`] from owned CLI argument strings.
    #[must_use]
    pub fn invocation_strings(&self, cli_args: &[String]) -> Option<CommandInvocation> {
        match self {
            Self::Direct { program } => {
                let mut args = vec!["--output".to_owned(), "json".to_owned()];
                args.extend(cli_args.iter().cloned());
                Some(CommandInvocation {
                    program: program.clone(),
                    args,
                    env: Vec::new(),
                })
            }
            Self::FlatpakHost => {
                let mut args = vec![
                    "--host".to_owned(),
                    "rpmx".to_owned(),
                    "--output".to_owned(),
                    "json".to_owned(),
                ];
                args.extend(cli_args.iter().cloned());
                Some(CommandInvocation {
                    program: "flatpak-spawn".to_owned(),
                    args,
                    env: Vec::new(),
                })
            }
            Self::MissingHostCli => None,
        }
    }

    /// Returns `true` when the CLI executor is ready to launch commands.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        !matches!(self, Self::MissingHostCli)
    }
}

/// Resolves the [`CliBridge`] deterministically from probed inputs.
#[must_use]
pub fn resolve_bridge_with(probe: BridgeProbe) -> CliBridge {
    if let Some(bin) = probe
        .env_cli_bin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && is_executable_file(Path::new(bin))
    {
        return CliBridge::Direct {
            program: bin.to_owned(),
        };
    }

    if probe.flatpak_info_exists {
        return if probe.host_rpmx_reachable {
            CliBridge::FlatpakHost
        } else {
            CliBridge::MissingHostCli
        };
    }

    if let Some(sibling) = probe.sibling_cli.filter(|path| is_executable_file(path)) {
        return CliBridge::Direct {
            program: sibling.to_string_lossy().into_owned(),
        };
    }

    if probe.path_has_rpmx {
        return CliBridge::Direct {
            program: "rpmx".to_owned(),
        };
    }

    CliBridge::MissingHostCli
}

/// Returns `true` when running inside a Flatpak sandbox without `RPMX_CLI_BIN` and `probe_host` succeeds.
fn is_flatpak_host_reachable(
    flatpak_info_exists: bool,
    env_cli_bin: Option<&str>,
    probe_host: impl FnOnce() -> bool,
) -> bool {
    flatpak_info_exists && env_cli_bin.is_none() && probe_host()
}

/// Probes whether a `Command` exits successfully when given `--host rpmx --version`.
fn probe_host_cli_cmd(cmd: &mut Command) -> bool {
    cmd.args(["--host", "rpmx", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Probes the live runtime environment (`$RPMX_CLI_BIN`, `/.flatpak-info`, sibling, `PATH`).
#[must_use]
pub fn detect_cli_bridge() -> CliBridge {
    let env_cli_bin = env::var("RPMX_CLI_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let flatpak_info_exists = Path::new("/.flatpak-info").is_file();
    let sibling_cli = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("rpmx")));
    let path_has_rpmx = find_in_path("rpmx").is_some();
    let host_rpmx_reachable =
        is_flatpak_host_reachable(flatpak_info_exists, env_cli_bin.as_deref(), || {
            probe_host_cli_cmd(&mut Command::new("flatpak-spawn"))
        });

    resolve_bridge_with(BridgeProbe {
        env_cli_bin,
        flatpak_info_exists,
        sibling_cli,
        path_has_rpmx,
        host_rpmx_reachable,
    })
}

/// Maps an operation source and configuration scope to scheduler [`ResourceLock`] entries.
#[must_use]
pub fn infer_locks_for_action(
    source: &str,
    flatpak_scope: ScopeSetting,
    tarball_scope: ScopeSetting,
    target: &str,
) -> Vec<ResourceLock> {
    let clean = target.trim();
    match source.to_ascii_lowercase().as_str() {
        "flatpak" => match flatpak_scope {
            ScopeSetting::System => vec![ResourceLock::NativeSystem],
            ScopeSetting::User | ScopeSetting::Ask => vec![ResourceLock::FlatpakUser],
        },
        "appimage" => vec![ResourceLock::AppImageTarget(normalize_target_key(clean))],
        "tarball" => {
            let key = normalize_target_key(clean);
            match tarball_scope {
                ScopeSetting::System => {
                    vec![ResourceLock::NativeSystem, ResourceLock::TarballTarget(key)]
                }
                ScopeSetting::User | ScopeSetting::Ask => vec![ResourceLock::TarballTarget(key)],
            }
        }
        "github-releases" => {
            let key = normalize_target_key(clean);
            vec![
                ResourceLock::TarballTarget(key.clone()),
                ResourceLock::AppImageTarget(key),
            ]
        }
        "cargo-binstall" => vec![ResourceLock::TarballTarget("cargo-binstall".to_owned())],
        "homebrew" | "brew" => vec![ResourceLock::TarballTarget("homebrew".to_owned())],
        _ => vec![ResourceLock::NativeSystem],
    }
}

fn normalize_target_key(target: &str) -> String {
    Path::new(target)
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| target.to_ascii_lowercase(), str::to_ascii_lowercase)
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    find_in_path_in(binary, env::var_os("PATH").as_deref())
}

fn find_in_path_in(binary: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in env::split_paths(path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Returns `true` when `path` is a regular file with any executable permission bit set on Unix.
pub(crate) fn is_executable_file(path: &Path) -> bool {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process;

    use super::*;

    #[test]
    fn native_bridge_resolves_present_and_missing_cli_probes() {
        let dir = env::temp_dir().join(format!("rpmx-bridge-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let exe = dir.join("rpmx-mock");
        fs::write(&exe, "#!/bin/sh\nexit 0\n").expect("write mock exe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod mock exe");
        }
        let exe_str = exe.to_string_lossy().into_owned();

        let env_override = resolve_bridge_with(BridgeProbe {
            env_cli_bin: Some(exe_str.clone()),
            flatpak_info_exists: false,
            sibling_cli: None,
            path_has_rpmx: false,
            host_rpmx_reachable: false,
        });
        assert_eq!(
            env_override,
            CliBridge::Direct {
                program: exe_str.clone()
            }
        );

        let sibling_present = resolve_bridge_with(BridgeProbe {
            env_cli_bin: None,
            flatpak_info_exists: false,
            sibling_cli: Some(exe),
            path_has_rpmx: false,
            host_rpmx_reachable: false,
        });
        assert_eq!(sibling_present, CliBridge::Direct { program: exe_str });

        let path_present = resolve_bridge_with(BridgeProbe {
            env_cli_bin: None,
            flatpak_info_exists: false,
            sibling_cli: None,
            path_has_rpmx: true,
            host_rpmx_reachable: false,
        });
        assert_eq!(
            path_present,
            CliBridge::Direct {
                program: "rpmx".to_owned()
            }
        );
        assert!(path_present.is_ready());

        let native_missing = resolve_bridge_with(BridgeProbe {
            env_cli_bin: None,
            flatpak_info_exists: false,
            sibling_cli: Some(dir.join("missing-rpmx")),
            path_has_rpmx: false,
            host_rpmx_reachable: false,
        });
        assert_eq!(native_missing, CliBridge::MissingHostCli);
        assert!(!native_missing.is_ready());
        assert!(native_missing.invocation(&["detect"]).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Verifies `is_flatpak_host_reachable` and `probe_host_cli_cmd` short-circuit and exit-status checks.
    #[test]
    fn probes_flatpak_host_reachability_and_spawn_status() {
        assert!(is_flatpak_host_reachable(true, None, || true));
        assert!(!is_flatpak_host_reachable(true, None, || false));
        assert!(!is_flatpak_host_reachable(false, None, || {
            panic!("must not probe outside flatpak")
        }));
        assert!(!is_flatpak_host_reachable(true, Some("/bin/true"), || {
            panic!("must not probe with RPMX_CLI_BIN")
        }));
        assert!(probe_host_cli_cmd(&mut Command::new("/bin/true")));
        assert!(!probe_host_cli_cmd(&mut Command::new("/bin/false")));
        assert!(!probe_host_cli_cmd(&mut Command::new(
            "/nonexistent-rpmx-flatpak-spawn"
        )));
    }

    /// Verifies `github-releases`, `cargo-binstall`, and `homebrew` map to unprivileged locks.
    #[test]
    fn infer_locks_maps_github_releases_and_cargo_binstall_to_unprivileged_locks() {
        let gh_locks = infer_locks_for_action(
            "github-releases",
            ScopeSetting::System,
            ScopeSetting::System,
            "acme/demo",
        );
        assert!(!gh_locks.contains(&ResourceLock::NativeSystem));
        assert!(gh_locks.contains(&ResourceLock::TarballTarget("demo".to_owned())));
        assert!(gh_locks.contains(&ResourceLock::AppImageTarget("demo".to_owned())));

        let cargo_locks = infer_locks_for_action(
            "cargo-binstall",
            ScopeSetting::System,
            ScopeSetting::System,
            "ripgrep",
        );
        assert!(!cargo_locks.contains(&ResourceLock::NativeSystem));
        assert_eq!(
            cargo_locks,
            vec![ResourceLock::TarballTarget("cargo-binstall".to_owned())]
        );

        let brew_locks =
            infer_locks_for_action("homebrew", ScopeSetting::System, ScopeSetting::System, "jq");
        assert!(!brew_locks.contains(&ResourceLock::NativeSystem));
        assert_eq!(
            brew_locks,
            vec![ResourceLock::TarballTarget("homebrew".to_owned())]
        );

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/rpmx-test-tmp")
            .join(format!("rpmx-bridge-path-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir path");
        let exec_bin = dir.join("fake-rpmx");
        fs::write(&exec_bin, "#!/bin/sh\n").expect("write fake bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exec_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let joined = env::join_paths([&dir]).expect("join paths");
        assert_eq!(find_in_path_in("fake-rpmx", Some(&joined)), Some(exec_bin));
        assert_eq!(find_in_path_in("missing-rpmx", Some(&joined)), None);
        assert!(find_in_path("sh").is_some_and(|p| p.is_file()));
        assert_eq!(find_in_path("__rpmx_nonexistent_test_bin__"), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
