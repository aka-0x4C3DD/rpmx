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
    /// Running inside a Flatpak sandbox (`/.flatpak-info` present) but host `rpmx` is missing.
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

    CliBridge::Direct {
        program: "rpmx".to_owned(),
    }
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
    let host_rpmx_reachable = if flatpak_info_exists && env_cli_bin.is_none() {
        Command::new("flatpak-spawn")
            .args(["--host", "rpmx", "--version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
    };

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
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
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
