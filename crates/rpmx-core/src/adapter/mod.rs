//! Distro package-manager adapters (`dnf`/`dnf5`, `rpm-ostree`, `zypper`, `transactional-update`)
//! and child-process execution with `MOCK_BACKEND` and `pkexec` elevation support.

mod dnf;
mod rpm_ostree;
mod transactional_update;
pub(crate) mod zypper;

use std::env;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::distro::{DistroInfo, PackageManager, UpgradeMode, is_executable};
use crate::events::{ExitCode, PlannedChange};

pub use dnf::DnfAdapter;
pub use rpm_ostree::RpmOstreeAdapter;
pub use transactional_update::TransactionalUpdateAdapter;
pub use zypper::ZypperAdapter;

/// Command invocation descriptor passed to a [`CommandRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub elevate: bool,
}

/// Captured child-process output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over spawning backend CLI tools (real host or `MOCK_BACKEND` / unit stubs).
pub trait CommandRunner {
    /// Executes the requested command and returns its exit code, stdout, and stderr.
    ///
    /// # Errors
    /// Returns [`BackendError`] on spawn failure or elevation cancellation/denial.
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError>;
}

/// Default [`CommandRunner`] using `std::process::Command` with `MOCK_BACKEND` and `pkexec`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner {
    pub verbose: bool,
}

impl CommandRunner for SystemRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        let mock_dir = env::var_os("MOCK_BACKEND")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let needs_pkexec = req.elevate && !is_effective_root();

        let target_program = resolve_program(&req.program, needs_pkexec, mock_dir.as_deref())?;
        let (exec_bin, exec_args, via_pkexec) =
            build_invocation(&target_program, &req.args, req.elevate, mock_dir.as_deref());

        if self.verbose {
            eprintln!(
                "[rpmx] exec: {} {}",
                exec_bin.display(),
                exec_args.join(" ")
            );
        }

        let output = Command::new(&exec_bin)
            .args(&exec_args)
            .output()
            .map_err(|e| {
                if e.kind() == ErrorKind::NotFound {
                    if via_pkexec {
                        return BackendError::ElevationFailed(format!(
                            "pkexec executable not found: {}",
                            exec_bin.display()
                        ));
                    }
                    return BackendError::NotFound(format!(
                        "backend executable not found: {}",
                        exec_bin.display()
                    ));
                }
                BackendError::Io(format!("failed to run {}: {e}", exec_bin.display()))
            })?;

        let exit_code = output.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

        if via_pkexec && matches!(exit_code, 126 | 127) {
            let msg = if stderr.trim().is_empty() {
                "polkit authentication dismissed or unavailable".to_owned()
            } else {
                stderr.trim().to_owned()
            };
            return Err(BackendError::ElevationFailed(msg));
        }

        Ok(CommandOutput {
            exit_code,
            stdout,
            stderr,
        })
    }
}

/// Lightweight package item returned by `search` and `list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub source: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Detailed package metadata returned by `info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageDetails {
    pub name: String,
    pub version: String,
    pub source: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
}

/// Configured package repository/source entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSource {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}

/// Transaction/deployment history entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Filter for `rpmx list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListFilter {
    Installed,
    Updates,
}

/// Mutating operation handled via two-phase `plan` -> `apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutatingOp {
    Install { target: String },
    Remove { pkg: String },
    Update { pkg: Option<String> },
    Upgrade,
    SourceAdd { name: String, uri: Option<String> },
    SourceDisable { name: String },
    SourceRemove { name: String },
    Rollback { tx_id: Option<String> },
}

/// Outcome of planning (`dry_run` / `confirm-required`) or applying a [`MutatingOp`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub staged: bool,
    pub reboot_required: bool,
    pub summary: String,
    pub changes: Vec<PlannedChange>,
}

/// Structured backend errors mapped to documented CLI exit codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    NotFound(String),
    ElevationFailed(String),
    UnsupportedOp(String),
    CommandFailed {
        program: String,
        exit_code: i32,
        stderr: String,
    },
    Io(String),
}

impl BackendError {
    /// Maps this error to its documented CLI [`ExitCode`] and NDJSON error code.
    #[must_use]
    pub const fn exit_info(&self) -> (ExitCode, &'static str) {
        match self {
            Self::NotFound(_) => (ExitCode::NotFound, "not_found"),
            Self::ElevationFailed(_) => (ExitCode::ElevationFailed, "elevation_failed"),
            Self::UnsupportedOp(_) => (ExitCode::GeneralError, "unsupported_operation"),
            Self::CommandFailed { .. } => (ExitCode::BackendError, "backend_error"),
            Self::Io(_) => (ExitCode::GeneralError, "io_error"),
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::ElevationFailed(msg) => write!(f, "elevation failed: {msg}"),
            Self::UnsupportedOp(msg) => write!(f, "unsupported operation: {msg}"),
            Self::CommandFailed {
                program,
                exit_code,
                stderr,
            } => {
                let detail = stderr.trim();
                if detail.is_empty() {
                    write!(f, "{program} exited with status {exit_code}")
                } else {
                    write!(f, "{program} failed ({exit_code}): {detail}")
                }
            }
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Uniform contract for Fedora and openSUSE distro package managers.
pub trait DistroAdapter {
    fn backend(&self) -> PackageManager;
    fn is_immutable(&self) -> bool;

    /// Searches native packages matching `query`.
    ///
    /// # Errors
    /// Returns [`BackendError`] if the backend fails or does not support searching.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError>;

    /// Inspects metadata for a package.
    ///
    /// # Errors
    /// Returns [`BackendError::NotFound`] or [`BackendError`] on failure.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError>;

    /// Lists installed packages or available updates.
    ///
    /// # Errors
    /// Returns [`BackendError`] if listing fails.
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError>;

    /// Lists configured native repositories/sources.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError>;

    /// Lists package/deployment transaction history.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError>;

    /// Plans a mutating operation (dry-run when supported) without mutating state.
    ///
    /// # Errors
    /// Returns [`BackendError`] if planning or validation fails.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;

    /// Applies a mutating operation (elevating if required).
    ///
    /// # Errors
    /// Returns [`BackendError`] if execution or elevation fails.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;
}

/// Builds the matching [`DistroAdapter`] for a detected [`DistroInfo`].
#[must_use]
pub fn adapter_for<'r>(
    info: &DistroInfo,
    runner: &'r dyn CommandRunner,
) -> Box<dyn DistroAdapter + 'r> {
    match info.package_manager {
        PackageManager::Dnf => Box::new(DnfAdapter::new(false, runner)),
        PackageManager::Dnf5 => Box::new(DnfAdapter::new(true, runner)),
        PackageManager::RpmOstree => Box::new(RpmOstreeAdapter::new(runner)),
        PackageManager::Zypper => Box::new(ZypperAdapter::new(info.upgrade_mode, runner)),
        PackageManager::TransactionalUpdate => {
            Box::new(TransactionalUpdateAdapter::new(info.upgrade_mode, runner))
        }
    }
}

/// Allowlisted package/source binaries permitted to elevate via `pkexec`.
const ELEVATED_BACKENDS: &[&str] = &[
    "dnf",
    "dnf5",
    "zypper",
    "rpm-ostree",
    "transactional-update",
    "flatpak",
];

const FIXED_SYSTEM_DIRS: &[&str] = &["/usr/bin", "/usr/sbin", "/bin", "/sbin"];

/// Validates that a non-empty CLI operand does not start with `-` or contain control chars.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on empty input, control bytes, or leading `-` flags.
pub fn validate_non_flag(raw: &str, field: &str) -> Result<(), BackendError> {
    if raw.trim().is_empty() {
        return Err(BackendError::UnsupportedOp(format!(
            "{field} must not be empty"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(BackendError::UnsupportedOp(format!(
            "{field} must not contain control characters"
        )));
    }
    if raw.trim_start().starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid {field} `{raw}`: leading `-` is rejected to prevent flag injection"
        )));
    }
    Ok(())
}

/// Validates a search query string (allows empty query; rejects control chars and leading `-`).
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] on control bytes or leading `-`.
pub fn validate_query(query: &str) -> Result<(), BackendError> {
    if query.is_empty() {
        return Ok(());
    }
    if query.chars().any(char::is_control) {
        return Err(BackendError::UnsupportedOp(
            "search query must not contain control characters".to_owned(),
        ));
    }
    if query.trim_start().starts_with('-') {
        return Err(BackendError::UnsupportedOp(format!(
            "invalid search query `{query}`: leading `-` is rejected"
        )));
    }
    Ok(())
}

/// Resolves an allowlisted elevated backend executable exclusively inside `fixed_dirs`.
///
/// # Errors
/// Returns [`BackendError::UnsupportedOp`] for non-allowlisted names or paths, and
/// [`BackendError::NotFound`] if the executable is absent from `fixed_dirs`.
pub fn resolve_elevated_backend_in(
    program: &str,
    fixed_dirs: &[&Path],
) -> Result<PathBuf, BackendError> {
    if Path::new(program).components().count() != 1 || !ELEVATED_BACKENDS.contains(&program) {
        return Err(BackendError::UnsupportedOp(format!(
            "program `{program}` is not allowlisted for privilege elevation"
        )));
    }
    for dir in fixed_dirs {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(BackendError::NotFound(format!(
        "elevated backend binary `{program}` not found in fixed system directories"
    )))
}

pub(crate) fn validate_op(op: &MutatingOp) -> Result<(), BackendError> {
    match op {
        MutatingOp::Install { target } => {
            validate_non_flag(target, "install target")?;
            let looks_like_path = Path::new(target)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rpm"))
                || target.starts_with('/')
                || target.starts_with("./")
                || target.starts_with("../");
            if looks_like_path && !Path::new(target).is_file() {
                return Err(BackendError::NotFound(format!(
                    "local package file not found: {target}"
                )));
            }
        }
        MutatingOp::Remove { pkg } => validate_non_flag(pkg, "package name")?,
        MutatingOp::Update { pkg: Some(pkg) } => validate_non_flag(pkg, "package name")?,
        MutatingOp::Update { pkg: None }
        | MutatingOp::Upgrade
        | MutatingOp::Rollback { tx_id: None } => {}
        MutatingOp::SourceAdd { name, uri } => {
            validate_non_flag(name, "source name")?;
            if let Some(u) = uri.as_deref() {
                validate_non_flag(u, "source URI")?;
            }
        }
        MutatingOp::SourceDisable { name } | MutatingOp::SourceRemove { name } => {
            validate_non_flag(name, "source name")?;
        }
        MutatingOp::Rollback { tx_id: Some(id) } => {
            validate_non_flag(id, "transaction ID")?;
        }
    }
    Ok(())
}

pub(crate) fn run_checked(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[String],
    elevate: bool,
) -> Result<CommandOutput, BackendError> {
    let out = runner.run(&CommandRequest {
        program: program.to_owned(),
        args: args.to_vec(),
        elevate,
    })?;
    if out.exit_code == 0 {
        return Ok(out);
    }
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    if looks_like_not_found(&combined) {
        return Err(BackendError::NotFound(first_non_empty(
            &out.stderr,
            &out.stdout,
        )));
    }
    Err(BackendError::CommandFailed {
        program: program.to_owned(),
        exit_code: out.exit_code,
        stderr: first_non_empty(&out.stderr, &out.stdout),
    })
}

pub(crate) fn looks_like_not_found(lower_text: &str) -> bool {
    [
        "no match",
        "no matching packages",
        "not found",
        "package not installed",
        "no provider of",
    ]
    .iter()
    .any(|needle| lower_text.contains(needle))
}

pub(crate) fn first_non_empty(primary: &str, fallback: &str) -> String {
    let trimmed = primary.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    fallback.trim().to_owned()
}

pub(crate) fn strip_rpm_arch(token: &str) -> String {
    const ARCHES: &[&str] = &[
        ".x86_64", ".aarch64", ".noarch", ".i686", ".armv7hl", ".ppc64le", ".s390x", ".riscv64",
    ];
    for arch in ARCHES {
        if let Some(stripped) = token.strip_suffix(arch) {
            return stripped.to_owned();
        }
    }
    token.to_owned()
}

pub(crate) fn op_action_and_changes(
    op: &MutatingOp,
    source: &str,
) -> (String, String, Vec<PlannedChange>) {
    match op {
        MutatingOp::Install { target } => (
            "install".to_owned(),
            format!("Install {target}"),
            vec![PlannedChange {
                action: "install".to_owned(),
                name: target.clone(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::Remove { pkg } => (
            "remove".to_owned(),
            format!("Remove {pkg}"),
            vec![PlannedChange {
                action: "remove".to_owned(),
                name: pkg.clone(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::Update { pkg } => {
            let target = pkg.clone().unwrap_or_else(|| "all packages".to_owned());
            (
                "update".to_owned(),
                format!("Update {target}"),
                vec![PlannedChange {
                    action: "update".to_owned(),
                    name: target,
                    version: None,
                    source: source.to_owned(),
                }],
            )
        }
        MutatingOp::Upgrade => (
            "upgrade".to_owned(),
            "Upgrade all system packages".to_owned(),
            vec![PlannedChange {
                action: "upgrade".to_owned(),
                name: "system".to_owned(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::SourceAdd { name, .. } => (
            "sources-add".to_owned(),
            format!("Add source {name}"),
            vec![PlannedChange {
                action: "source-add".to_owned(),
                name: name.clone(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::SourceDisable { name } => (
            "sources-disable".to_owned(),
            format!("Disable source {name}"),
            vec![PlannedChange {
                action: "source-disable".to_owned(),
                name: name.clone(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::SourceRemove { name } => (
            "sources-remove".to_owned(),
            format!("Remove source {name}"),
            vec![PlannedChange {
                action: "source-remove".to_owned(),
                name: name.clone(),
                version: None,
                source: source.to_owned(),
            }],
        ),
        MutatingOp::Rollback { tx_id } => {
            let target = tx_id.clone().unwrap_or_else(|| "previous".to_owned());
            (
                "rollback".to_owned(),
                format!("Roll back transaction {target}"),
                vec![PlannedChange {
                    action: "rollback".to_owned(),
                    name: target,
                    version: None,
                    source: source.to_owned(),
                }],
            )
        }
    }
}

pub(crate) fn upgrade_summary(mode: UpgradeMode, imm: bool) -> &'static str {
    if imm {
        "Staged system upgrade (reboot required)"
    } else {
        match mode {
            UpgradeMode::Dup => "System distribution upgrade complete",
            UpgradeMode::Up | UpgradeMode::Upgrade => "System upgrade complete",
        }
    }
}

fn resolve_program(
    program: &str,
    needs_pkexec: bool,
    mock_dir: Option<&Path>,
) -> Result<PathBuf, BackendError> {
    if let Some(dir) = mock_dir {
        if Path::new(program).is_absolute() {
            return Ok(PathBuf::from(program));
        }
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(BackendError::NotFound(format!(
            "mock backend binary not found: {}",
            candidate.display()
        )));
    }
    if needs_pkexec {
        let req_path = Path::new(program);
        if req_path.is_absolute() {
            let is_installed_self = req_path == Path::new("/usr/bin/rpmx");
            let is_current_self = env::current_exe().ok().is_some_and(|exe| exe == req_path);
            if is_installed_self || is_current_self {
                return Ok(req_path.to_path_buf());
            }
            return Err(BackendError::UnsupportedOp(format!(
                "refusing privilege elevation for untrusted path `{program}`"
            )));
        }
        let dirs: Vec<&Path> = FIXED_SYSTEM_DIRS.iter().map(Path::new).collect();
        return resolve_elevated_backend_in(program, &dirs);
    }
    if Path::new(program).is_absolute() {
        return Ok(PathBuf::from(program));
    }
    Ok(PathBuf::from(program))
}

fn build_invocation(
    target_program: &Path,
    args: &[String],
    elevate: bool,
    mock_dir: Option<&Path>,
) -> (PathBuf, Vec<String>, bool) {
    if !elevate || is_effective_root() {
        return (target_program.to_path_buf(), args.to_vec(), false);
    }

    if let Some(pkexec_override) = env::var_os("RPMX_PKEXEC").filter(|v| !v.is_empty()) {
        let mut full = Vec::with_capacity(1 + args.len());
        full.push(target_program.to_string_lossy().into_owned());
        full.extend(args.iter().cloned());
        return (PathBuf::from(pkexec_override), full, true);
    }

    if let Some(dir) = mock_dir {
        let mock_pkexec = dir.join("pkexec");
        if mock_pkexec.is_file() {
            let mut full = Vec::with_capacity(1 + args.len());
            full.push(target_program.to_string_lossy().into_owned());
            full.extend(args.iter().cloned());
            return (mock_pkexec, full, true);
        }
        return (target_program.to_path_buf(), args.to_vec(), false);
    }

    let mut full = Vec::with_capacity(1 + args.len());
    full.push(target_program.to_string_lossy().into_owned());
    full.extend(args.iter().cloned());
    (PathBuf::from("/usr/bin/pkexec"), full, true)
}

/// Returns `true` if the process is running with effective UID `0` (or `RPMX_ASSUME_ROOT=1`).
#[must_use]
pub fn is_effective_root() -> bool {
    if let Ok(val) = env::var("RPMX_ASSUME_ROOT") {
        return matches!(val.trim(), "1" | "true" | "TRUE");
    }
    fs::read_to_string("/proc/self/status")
        .is_ok_and(|content| parse_effective_uid(&content) == Some(0))
}

fn parse_effective_uid(proc_status: &str) -> Option<u32> {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut cols = rest.split_whitespace();
            let _real = cols.next()?;
            let effective = cols.next()?;
            return effective.parse::<u32>().ok();
        }
    }
    None
}
