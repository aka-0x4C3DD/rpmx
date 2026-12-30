//! Distro package-manager adapters (`dnf`/`dnf5`, `rpm-ostree`, `zypper`, `transactional-update`)
//! and child-process execution with `MOCK_BACKEND` and `pkexec` elevation support.

#[path = "fedora/dnf.rs"]
mod dnf;
#[path = "fedora/dnf_solver.rs"]
pub mod dnf_solver;
#[path = "fedora/ostree_overrides.rs"]
pub mod ostree_overrides;
#[path = "fedora/ostree_query.rs"]
mod ostree_query;
pub mod protection;
#[path = "fedora/rpm_ostree.rs"]
mod rpm_ostree;
#[path = "opensuse/transactional_update.rs"]
mod transactional_update;
#[path = "opensuse/zypper.rs"]
pub(crate) mod zypper;
#[path = "opensuse/zypper_solver.rs"]
pub mod zypper_solver;

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::diagnostics::{RedactionContext, find_url_scheme_start, is_url_boundary, redact_text};
use crate::distro::{DistroInfo, PackageManager, UpgradeMode, is_executable};
use crate::events::{ExitCode, PlannedChange};

pub use dnf::DnfAdapter;
pub use ostree_overrides::{OstreeOverrideOp, OstreeOverridesSummary};
pub use protection::{ensure_not_protected_package, is_protected_system_package};
pub use rpm_ostree::RpmOstreeAdapter;
pub use transactional_update::{TransactionalUpdateAdapter, has_pending_unbooted_snapshot};
pub use zypper::ZypperAdapter;

/// Command invocation descriptor passed to a [`CommandRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub elevate: bool,
}

/// Per-invocation execution options passed to [`CommandRunner::run_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOptions {
    /// Additional environment variable pairs injected when not running in `system_tarball_worker` mode.
    pub extra_env: Vec<(String, String)>,
    /// Allows `stdout` payloads without newline-delimited `1 MiB` line caps (up to `32 MiB` total).
    pub allow_long_stdout_lines: bool,
    /// Optional raw bytes written to the child's `stdin` pipe (default `Stdio::null()`).
    pub stdin_bytes: Option<Vec<u8>>,
}

/// Captured child-process output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Callback invoked per streamed progress line (`stage`, `message`, `percent`, `cancellable`).
pub type ProgressSink = Arc<dyn Fn(&str, &str, Option<f32>, Option<bool>) + Send + Sync>;

/// Callback invoked for raw `v1` NDJSON child lines during elevated self-invocation.
pub type RawLineSink = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Callback invoked for diagnostic log lines (`level`, `message`).
pub type LogSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Abstraction over spawning backend CLI tools (real host or `MOCK_BACKEND` / unit stubs).
pub trait CommandRunner {
    /// Executes the requested command and returns its exit code, stdout, and stderr.
    ///
    /// # Errors
    /// Returns [`BackendError`] on spawn failure, cancellation, or elevation denial.
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError>;

    /// Executes the requested command with explicit [`CommandOptions`].
    ///
    /// # Errors
    /// Returns [`BackendError`] on spawn failure, cancellation, or elevation denial.
    fn run_with_options(
        &self,
        req: &CommandRequest,
        opts: &CommandOptions,
    ) -> Result<CommandOutput, BackendError> {
        let _ = opts;
        self.run(req)
    }

    /// Executes the requested command feeding `stdin_bytes` to its `stdin` pipe.
    ///
    /// # Errors
    /// Returns [`BackendError`] on spawn failure, cancellation, or elevation denial.
    fn run_with_stdin(
        &self,
        req: &CommandRequest,
        stdin_bytes: &[u8],
    ) -> Result<CommandOutput, BackendError> {
        let _ = stdin_bytes;
        self.run(req)
    }

    /// Emits a structured progress update directly (used for in-process commit phases).
    fn emit_progress(
        &self,
        _stage: &str,
        _message: &str,
        _percent: Option<f32>,
        _cancellable: Option<bool>,
    ) {
    }
}

/// Default [`CommandRunner`] supporting live streaming, `SIGINT`/`SIGTERM` cancellation,
/// `MOCK_BACKEND`, and `pkexec`.
#[derive(Default, Clone)]
pub struct SystemRunner {
    pub verbose: bool,
    /// Only permit fixed-path archive tools with a clean environment in the system worker.
    pub system_tarball_worker: bool,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
    pub progress_sink: Option<ProgressSink>,
    pub raw_v1_sink: Option<RawLineSink>,
    pub log_sink: Option<LogSink>,
}

impl fmt::Debug for SystemRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemRunner")
            .field("verbose", &self.verbose)
            .field("has_cancel_flag", &self.cancel_flag.is_some())
            .field("has_progress_sink", &self.progress_sink.is_some())
            .finish_non_exhaustive()
    }
}

impl SystemRunner {
    fn is_cancelled(&self) -> bool {
        self.cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

fn is_usable_ctype_locale(val: &std::ffi::OsStr) -> bool {
    !val.is_empty() && val != std::ffi::OsStr::new("C") && val != std::ffi::OsStr::new("POSIX")
}

impl CommandRunner for SystemRunner {
    /// Executes `req` via [`Command`] with default [`CommandOptions`].
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.run_with_options(req, &CommandOptions::default())
    }

    /// Executes `req` via [`Command`], optionally elevating via `pkexec`, with explicit `opts`.
    fn run_with_options(
        &self,
        req: &CommandRequest,
        opts: &CommandOptions,
    ) -> Result<CommandOutput, BackendError> {
        if self.is_cancelled() {
            return Err(BackendError::Cancelled("interrupted by signal".to_owned()));
        }
        let (exec_bin, exec_args, via_pkexec) = self.resolve_runner_exec(req)?;
        self.log_exec_start(&exec_bin, &exec_args);
        if !is_valid_exec_bin(&exec_bin) {
            return Err(BackendError::UnsupportedOp(
                "invalid executable path".to_owned(),
            ));
        }

        // nosemgrep: AIK_Rust-command-injection
        let mut command = Command::new(&exec_bin);
        self.apply_runner_env(&mut command, opts);
        let mut child = spawn_command_child(
            &exec_bin,
            &exec_args,
            command,
            via_pkexec,
            opts.stdin_bytes.is_some(),
        )?;
        let stdin_rx = write_child_stdin(
            &mut child,
            opts.stdin_bytes.as_deref(),
            self.log_sink.as_ref(),
        );
        let out = collect_child_output(
            child,
            &req.program,
            via_pkexec,
            self,
            opts.allow_long_stdout_lines,
        )?;
        finish_child_stdin_writer(stdin_rx)?;
        log_child_completion(self.log_sink.as_ref(), &req.program, &out);
        Ok(out)
    }

    fn run_with_stdin(
        &self,
        req: &CommandRequest,
        stdin_bytes: &[u8],
    ) -> Result<CommandOutput, BackendError> {
        self.run_with_options(
            req,
            &CommandOptions {
                stdin_bytes: Some(stdin_bytes.to_vec()),
                ..CommandOptions::default()
            },
        )
    }

    fn emit_progress(
        &self,
        stage: &str,
        message: &str,
        percent: Option<f32>,
        cancellable: Option<bool>,
    ) {
        if let Some(ref sink) = self.progress_sink {
            sink(stage, message, percent, cancellable);
        }
    }
}

impl SystemRunner {
    /// Resolves an allowlisted `tarball` helper binary from `FIXED_SYSTEM_DIRS` without elevation.
    fn resolve_tarball_worker_exec(
        req: &CommandRequest,
    ) -> Result<(PathBuf, Vec<String>, bool), BackendError> {
        if req.elevate
            || !matches!(
                req.program.as_str(),
                "tar" | "sha256sum" | "curl" | "aria2c"
            )
        {
            return Err(BackendError::UnsupportedOp(
                "unexpected command in system tarball worker".to_owned(),
            ));
        }
        let dirs: Vec<_> = FIXED_SYSTEM_DIRS.iter().map(Path::new).collect();
        Ok((
            resolve_fixed_program(&req.program, &dirs)?,
            req.args.clone(),
            false,
        ))
    }

    /// Resolves the target executable, final arguments, and whether `pkexec` elevation is active.
    fn resolve_runner_exec(
        &self,
        req: &CommandRequest,
    ) -> Result<(PathBuf, Vec<String>, bool), BackendError> {
        if self.system_tarball_worker {
            return Self::resolve_tarball_worker_exec(req);
        }
        let mock_dir = env::var_os("MOCK_BACKEND")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let needs_pkexec = req.elevate && !is_effective_root();
        let target_program = resolve_program(&req.program, needs_pkexec, mock_dir.as_deref())?;
        Ok(build_invocation(
            &target_program,
            &req.args,
            req.elevate,
            mock_dir.as_deref(),
        ))
    }

    /// Emits a redacted execution summary to stderr and the optional debug log sink.
    fn log_exec_start(&self, exec_bin: &Path, exec_args: &[String]) {
        let exec_summary = format_exec_summary(exec_bin, exec_args);
        if self.verbose {
            eprintln!("[rpmx] {exec_summary}");
        }
        if let Some(ref sink) = self.log_sink {
            sink("DEBUG", &exec_summary);
        }
    }

    /// Configures locale and caller-supplied subprocess environment variables.
    fn apply_runner_env(&self, command: &mut Command, opts: &CommandOptions) {
        if self.system_tarball_worker {
            command
                .env_clear()
                .env("PATH", FIXED_SYSTEM_DIRS.join(":"))
                .env("LC_ALL", "C");
            return;
        }
        // Force English/C diagnostics without discarding UTF-8 filename/text handling
        // (`LC_CTYPE`) or wrapping `pkexec` with `/usr/bin/env`.
        if env::var_os("LC_CTYPE").is_none_or(|v| !is_usable_ctype_locale(&v)) {
            let ctype = env::var_os("LC_ALL")
                .filter(|v| is_usable_ctype_locale(v))
                .or_else(|| env::var_os("LANG").filter(|v| is_usable_ctype_locale(v)))
                .unwrap_or_else(|| OsString::from("C.UTF-8"));
            command.env("LC_CTYPE", ctype);
        }
        command
            .env_remove("LC_ALL")
            .env("LC_MESSAGES", "C")
            .env("LANGUAGE", "C");
        for (key, value) in &opts.extra_env {
            command.env(key, value);
        }
    }
}

fn write_stdin_bytes<W: std::io::Write>(
    mut writer: W,
    bytes: &[u8],
    sink: Option<&LogSink>,
) -> Result<(), String> {
    match writer.write_all(bytes) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => {
            let msg = format!("child stdin write error: {err}");
            eprintln!("[rpmx] {msg}");
            if let Some(log) = sink {
                log("WARN", &msg);
            }
            Err(msg)
        }
    }
}

fn write_child_stdin(
    child: &mut std::process::Child,
    stdin_bytes: Option<&[u8]>,
    log_sink: Option<&LogSink>,
) -> Option<std::sync::mpsc::Receiver<Result<(), String>>> {
    let bytes = stdin_bytes?.to_vec();
    let stdin = child.stdin.take()?;
    let sink = log_sink.cloned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        let res = write_stdin_bytes(stdin, &bytes, sink.as_ref());
        let _ = tx.send(res);
    });
    Some(rx)
}

fn finish_child_stdin_writer(
    rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
) -> Result<(), BackendError> {
    let Some(rx) = rx else {
        return Ok(());
    };
    match rx.recv_timeout(Duration::from_millis(250)) {
        Ok(Ok(())) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(()),
        Ok(Err(msg)) => Err(BackendError::Io(msg)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(BackendError::Io(
            "child stdin writer thread failed".to_owned(),
        )),
    }
}

/// Spawns `command` with closed/piped `stdin` and piped `stdout`/`stderr`, mapping `NotFound` or `I/O` errors to [`BackendError`].
fn spawn_command_child(
    exec_bin: &Path,
    exec_args: &[String],
    mut command: Command,
    via_pkexec: bool,
    pipe_stdin: bool,
) -> Result<std::process::Child, BackendError> {
    let stdin_cfg = if pipe_stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    command
        .args(exec_args)
        .stdin(stdin_cfg)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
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
        })
}

fn is_valid_exec_bin(exec_bin: &Path) -> bool {
    !exec_bin.as_os_str().is_empty() && !exec_bin.to_string_lossy().chars().any(char::is_control)
}

fn log_child_completion(log_sink: Option<&LogSink>, program: &str, out: &CommandOutput) {
    let Some(sink) = log_sink else {
        return;
    };
    if !out.stderr.trim().is_empty() {
        let level = if out.exit_code == 0 { "DEBUG" } else { "WARN" };
        let scrubbed_stderr = redact_text(out.stderr.trim(), &RedactionContext::from_env());
        sink(level, &format!("{program} stderr: {scrubbed_stderr}"));
    }
    if out.exit_code != 0 {
        sink(
            "WARN",
            &format!("{program} exited with status {}", out.exit_code),
        );
    }
}

const MAX_CAPTURE_LINE_BYTES: u64 = 1_048_576;
const MAX_CAPTURED_OUTPUT_BYTES: usize = 33_554_432;

fn append_bounded_with_limit(acc: &mut String, chunk: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(acc.len());
    if chunk.len() <= remaining {
        acc.push_str(chunk);
        false
    } else {
        let end = chunk.floor_char_boundary(remaining);
        acc.push_str(&chunk[..end]);
        true
    }
}

fn append_bounded(acc: &mut String, chunk: &str) -> bool {
    append_bounded_with_limit(acc, chunk, MAX_CAPTURED_OUTPUT_BYTES)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Complete,
    Truncated,
}

/// Drains bytes from `reader` up to and including the next newline or `EOF`.
fn drain_until_newline<R: std::io::BufRead>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            break;
        }
        let len = avail.len();
        reader.consume(len);
    }
    Ok(())
}

/// Distinguishes an exact-limit line (at `EOF` or followed by `\n`) from an overlong line.
fn finish_boundary_check<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<BoundedLine> {
    let avail = reader.fill_buf()?;
    if avail.is_empty() {
        return Ok(BoundedLine::Complete);
    }
    if avail[0] == b'\n' {
        buf.push(b'\n');
        reader.consume(1);
        return Ok(BoundedLine::Complete);
    }
    drain_until_newline(reader)?;
    Ok(BoundedLine::Truncated)
}

fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line_bytes: u64,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let n = reader
        .by_ref()
        .take(max_line_bytes)
        .read_until(b'\n', buf)?;
    let Some(&last) = buf.last() else {
        return Ok(BoundedLine::Eof);
    };
    if last == b'\n' || (n as u64) < max_line_bytes {
        return Ok(BoundedLine::Complete);
    }
    finish_boundary_check(reader, buf)
}

struct StdoutReaderConfig {
    stage: String,
    cancel_flag: Option<Arc<AtomicBool>>,
    in_critical_commit: Arc<AtomicBool>,
    progress_sink: Option<ProgressSink>,
    raw_v1_sink: Option<RawLineSink>,
}

fn try_forward_raw_v1(trimmed: &str, cfg: &StdoutReaderConfig) -> bool {
    let Some(ref raw_sink) = cfg.raw_v1_sink else {
        return false;
    };
    if !trimmed.starts_with('{')
        || (!trimmed.contains("\"event\":\"v1\"") && !trimmed.contains("\"event\": \"v1\""))
    {
        return false;
    }
    if trimmed.contains("\"cancellable\":false") || trimmed.contains("\"cancellable\": false") {
        cfg.in_critical_commit.store(true, Ordering::SeqCst);
    }
    let _ = raw_sink(trimmed);
    true
}

fn should_emit_stdout_progress(cfg: &StdoutReaderConfig, trimmed: &str, is_locked: bool) -> bool {
    !trimmed.is_empty()
        && (is_locked
            || !cfg
                .cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed)))
}

fn handle_stdout_line(
    line_lossy: &str,
    cfg: &StdoutReaderConfig,
    acc: &mut String,
    overflowed: &mut bool,
) {
    let trimmed = line_lossy.trim();
    if try_forward_raw_v1(trimmed, cfg) {
        return;
    }
    if !trimmed.is_empty() && !parse_progress_cancellable(&cfg.stage, trimmed) {
        cfg.in_critical_commit.store(true, Ordering::SeqCst);
    }
    let is_locked = cfg.in_critical_commit.load(Ordering::SeqCst);
    if let Some(ref sink) = cfg.progress_sink
        && should_emit_stdout_progress(cfg, trimmed, is_locked)
    {
        sink(
            &cfg.stage,
            trimmed,
            parse_progress_percent(trimmed),
            Some(!is_locked),
        );
    }
    if append_bounded(acc, line_lossy) {
        *overflowed = true;
    }
}

fn spawn_stdout_reader(
    pipe: Option<std::process::ChildStdout>,
    cfg: StdoutReaderConfig,
) -> thread::JoinHandle<(String, bool)> {
    thread::spawn(move || {
        let mut acc = String::new();
        let mut overflowed = false;
        let Some(pipe) = pipe else {
            return (acc, overflowed);
        };
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            let locked = cfg.in_critical_commit.load(Ordering::SeqCst);
            if !locked
                && cfg
                    .cancel_flag
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                break;
            }
            match read_bounded_line(&mut reader, &mut buf, MAX_CAPTURE_LINE_BYTES) {
                Ok(BoundedLine::Eof) | Err(_) => break,
                Ok(BoundedLine::Truncated) => overflowed = true,
                Ok(BoundedLine::Complete) => {
                    let line_lossy = String::from_utf8_lossy(&buf);
                    handle_stdout_line(&line_lossy, &cfg, &mut acc, &mut overflowed);
                }
            }
        }
        (acc, overflowed)
    })
}

fn spawn_stderr_reader(pipe: Option<std::process::ChildStderr>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut acc = String::new();
        let Some(pipe) = pipe else {
            return acc;
        };
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            match read_bounded_line(&mut reader, &mut buf, MAX_CAPTURE_LINE_BYTES) {
                Ok(BoundedLine::Eof) | Err(_) => break,
                Ok(BoundedLine::Truncated) => {
                    let _ = append_bounded(&mut acc, &String::from_utf8_lossy(&buf));
                    let _ = append_bounded(&mut acc, "\n");
                }
                Ok(BoundedLine::Complete) => {
                    let _ = append_bounded(&mut acc, &String::from_utf8_lossy(&buf));
                }
            }
        }
        acc
    })
}

/// Reads at most `max_bytes` from `reader`, returning `(text, failed_or_overflowed)`.
fn read_bounded_blob<R: std::io::Read>(reader: R, max_bytes: usize) -> (String, bool) {
    let mut raw = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    if reader.take(limit).read_to_end(&mut raw).is_err() || raw.len() > max_bytes {
        return (String::new(), true);
    }
    (String::from_utf8_lossy(&raw).into_owned(), false)
}

/// Spawns a thread draining `pipe` via [`read_bounded_blob`] up to `max_bytes`.
fn spawn_blob_stdout_reader(
    pipe: Option<std::process::ChildStdout>,
    max_bytes: usize,
) -> thread::JoinHandle<(String, bool)> {
    thread::spawn(move || {
        pipe.map_or_else(
            || (String::new(), false),
            |p| read_bounded_blob(p, max_bytes),
        )
    })
}

/// Result of polling a spawned child process until exit, cancellation, or timeout.
enum ChildWaitStatus {
    /// Process exited normally with optional exit status.
    Exited(Option<std::process::ExitStatus>),
    /// Process was terminated because `cancel_flag` triggered outside a critical commit.
    Cancelled,
    /// Process exceeded `timeout` outside a critical commit.
    TimedOut(Duration),
}

/// Checks whether an unguarded child should abort due to cancellation or timeout.
fn check_child_abort(
    cancel_flag: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
    started: Instant,
) -> Option<ChildWaitStatus> {
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Some(ChildWaitStatus::Cancelled);
    }
    timeout
        .filter(|limit| started.elapsed() >= *limit)
        .map(ChildWaitStatus::TimedOut)
}

/// Polls `child` until it exits, hits `timeout`, or observes `cancel_flag`.
fn wait_child_exit(
    child: &mut std::process::Child,
    cancel_flag: Option<&Arc<AtomicBool>>,
    timeout: Option<Duration>,
    in_critical_commit: &Arc<AtomicBool>,
) -> ChildWaitStatus {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return ChildWaitStatus::Exited(Some(st)),
            Ok(None) => {
                if !in_critical_commit.load(Ordering::SeqCst)
                    && let Some(abort) = check_child_abort(cancel_flag, timeout, started)
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return abort;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                return ChildWaitStatus::Exited(child.wait().ok());
            }
        }
    }
}

/// Background reader handles capturing a child process's `stdout` and `stderr` pipes.
struct ChildPipes {
    /// Reader thread returning `(stdout, overflowed)`.
    out: thread::JoinHandle<(String, bool)>,
    /// Reader thread returning captured `stderr`.
    err: thread::JoinHandle<String>,
}

/// Joins reader threads and constructs [`CommandOutput`] or maps `pkexec` / overflow errors.
fn build_command_output(
    status: Option<std::process::ExitStatus>,
    stage: &str,
    via_pkexec: bool,
    pipes: ChildPipes,
) -> Result<CommandOutput, BackendError> {
    let (stdout, stdout_overflowed) = pipes.out.join().unwrap_or_default();
    let stderr = pipes.err.join().unwrap_or_default();
    let exit_code = status.and_then(|s| s.code()).unwrap_or(1);
    if via_pkexec && matches!(exit_code, 126 | 127) {
        let msg = if stderr.trim().is_empty() {
            "polkit authentication dismissed or unavailable".to_owned()
        } else {
            redact_text(stderr.trim(), &RedactionContext::from_env())
        };
        return Err(BackendError::ElevationFailed(msg));
    }
    if stdout_overflowed {
        return Err(BackendError::Io(format!(
            "{stage} stdout exceeded bounded capture limit"
        )));
    }
    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
    })
}

/// Finalizes child exit status, cancellation/timeout errors, and captured output bounds.
fn finish_child_output(
    wait_status: &ChildWaitStatus,
    stage: &str,
    via_pkexec: bool,
    cancelled: bool,
    pipes: ChildPipes,
) -> Result<CommandOutput, BackendError> {
    let status = match wait_status {
        ChildWaitStatus::TimedOut(limit) => {
            drop(pipes);
            return Err(BackendError::CommandFailed {
                program: stage.to_owned(),
                exit_code: 124,
                stderr: format!("operation timed out after {}s", limit.as_secs()),
            });
        }
        ChildWaitStatus::Cancelled => {
            drop(pipes);
            return Err(BackendError::Cancelled(
                "operation cancelled by signal".to_owned(),
            ));
        }
        ChildWaitStatus::Exited(st) => *st,
    };
    if cancelled {
        // Detach pipe readers on signal cancellation so orphaned child processes
        // holding open stdout/stderr descriptors cannot delay shutdown.
        drop(pipes);
        return Err(BackendError::Cancelled(
            "operation cancelled by signal".to_owned(),
        ));
    }
    build_command_output(status, stage, via_pkexec, pipes)
}

/// Collects `stdout` and `stderr` from `child` while honoring cancellation, timeout, and output bounds.
fn collect_child_output(
    mut child: std::process::Child,
    stage: &str,
    via_pkexec: bool,
    runner: &SystemRunner,
    allow_long_stdout_lines: bool,
) -> Result<CommandOutput, BackendError> {
    let in_critical_commit = Arc::new(AtomicBool::new(false));
    let out = if allow_long_stdout_lines {
        spawn_blob_stdout_reader(child.stdout.take(), MAX_CAPTURED_OUTPUT_BYTES)
    } else {
        spawn_stdout_reader(
            child.stdout.take(),
            StdoutReaderConfig {
                stage: stage.to_owned(),
                cancel_flag: runner.cancel_flag.clone(),
                in_critical_commit: Arc::clone(&in_critical_commit),
                progress_sink: runner.progress_sink.clone(),
                raw_v1_sink: runner.raw_v1_sink.clone(),
            },
        )
    };
    let err = spawn_stderr_reader(child.stderr.take());
    let wait_status = wait_child_exit(
        &mut child,
        runner.cancel_flag.as_ref(),
        runner.timeout,
        &in_critical_commit,
    );
    let cancelled = !in_critical_commit.load(Ordering::SeqCst)
        && runner
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed));
    finish_child_output(
        &wait_status,
        stage,
        via_pkexec,
        cancelled,
        ChildPipes { out, err },
    )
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
    /// Upstream publisher/repository verification status (`Some(true)` = verified,
    /// `Some(false)` = explicitly unverified/third-party, `None` = unknown/offline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// Install scope when applicable (`"user"`, `"system"`, or `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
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
    /// Optional owning provider ID (`"native"`, `"flatpak"`, `"copr"`, `"obs"`, `"appimage"`, `"tarball"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Transaction/deployment history entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_id: Option<String>,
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
    Remove { pkg: String, delete_data: bool },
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
    Cancelled(String),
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
            Self::Cancelled(_) => (ExitCode::Cancelled, "cancelled"),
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
            Self::Cancelled(msg) => write!(f, "cancelled: {msg}"),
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
    /// Returns the underlying package-manager backend kind.
    fn backend(&self) -> PackageManager;
    /// Returns `true` for image-based/transactional immutable backends.
    fn is_immutable(&self) -> bool;

    /// Searches native packages matching `query`.
    ///
    /// # Errors
    /// Returns [`BackendError`] if the backend fails or does not support searching.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError>;

    /// Searches native packages providing a file path or capability.
    ///
    /// # Errors
    /// Returns [`BackendError`] if unsupported or execution fails.
    fn search_provides(&self, target: &str) -> Result<Vec<PackageSummary>, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support `--provides` file search for `{target}`",
            self.backend().as_str()
        )))
    }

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

    /// Returns the set of explicitly user-installed package names when supported by the backend.
    fn user_installed_packages(&self) -> Option<HashSet<String>> {
        None
    }

    /// Plans removal of multiple packages in a single backend transaction.
    ///
    /// # Errors
    /// Returns [`BackendError`] if planning, validation, or protection checks fail.
    fn plan_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        if pkgs.len() == 1 {
            return self.plan(&MutatingOp::Remove {
                pkg: pkgs[0].clone(),
                delete_data: false,
            });
        }
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support batch package removal",
            self.backend().as_str()
        )))
    }

    /// Applies removal of multiple packages in a single backend transaction.
    ///
    /// # Errors
    /// Returns [`BackendError`] if execution, elevation, or protection checks fail.
    fn apply_remove_many(&self, pkgs: &[String]) -> Result<ActionOutcome, BackendError> {
        if pkgs.len() == 1 {
            return self.apply(&MutatingOp::Remove {
                pkg: pkgs[0].clone(),
                delete_data: false,
            });
        }
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support batch package removal",
            self.backend().as_str()
        )))
    }

    /// Plans cleanup of unused/orphan dependencies (`autoremove` / `--unneeded`).
    ///
    /// # Errors
    /// Returns [`BackendError`] if unsupported or if planning/protection checks fail.
    fn plan_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support orphan package cleanup",
            self.backend().as_str()
        )))
    }

    /// Applies cleanup of unused/orphan dependencies (`autoremove` / `--unneeded`).
    ///
    /// # Errors
    /// Returns [`BackendError`] if unsupported or if execution/protection checks fail.
    fn apply_autoremove(&self) -> Result<ActionOutcome, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support orphan package cleanup",
            self.backend().as_str()
        )))
    }

    /// Returns active `rpm-ostree` layered/override deployment status when applicable.
    fn ostree_overrides_summary(&self) -> Option<OstreeOverridesSummary> {
        None
    }

    /// Plans a Fedora Atomic `rpm-ostree override` operation without mutating state.
    ///
    /// # Errors
    /// Returns [`BackendError`] if unsupported or validation/protection checks fail.
    fn plan_ostree_override(&self, _op: &OstreeOverrideOp) -> Result<ActionOutcome, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support `rpm-ostree override`",
            self.backend().as_str()
        )))
    }

    /// Applies a Fedora Atomic `rpm-ostree override` operation.
    ///
    /// # Errors
    /// Returns [`BackendError`] if unsupported or execution/protection checks fail.
    fn apply_ostree_override(&self, _op: &OstreeOverrideOp) -> Result<ActionOutcome, BackendError> {
        Err(BackendError::UnsupportedOp(format!(
            "backend `{}` does not support `rpm-ostree override`",
            self.backend().as_str()
        )))
    }
}

/// Builds the matching [`DistroAdapter`] for a detected [`DistroInfo`].
#[must_use]
pub fn adapter_for<'r>(
    info: &DistroInfo,
    runner: &'r dyn CommandRunner,
) -> Box<dyn DistroAdapter + 'r> {
    adapter_for_config(info, None, runner)
}

/// Builds the matching [`DistroAdapter`] configured with optional parallel download concurrency.
#[must_use]
pub fn adapter_for_config<'r>(
    info: &DistroInfo,
    parallel_downloads: Option<u8>,
    runner: &'r dyn CommandRunner,
) -> Box<dyn DistroAdapter + 'r> {
    adapter_for_settings(info, parallel_downloads, false, runner)
}

/// Builds the matching [`DistroAdapter`] configured with parallel concurrency and offline mode.
#[must_use]
pub fn adapter_for_settings<'r>(
    info: &DistroInfo,
    parallel_downloads: Option<u8>,
    offline: bool,
    runner: &'r dyn CommandRunner,
) -> Box<dyn DistroAdapter + 'r> {
    match info.package_manager {
        PackageManager::Dnf => {
            let mut adapter = DnfAdapter::new(false, runner).with_offline(offline);
            if let Some(n) = parallel_downloads {
                adapter = adapter.with_parallel_downloads(n);
            }
            Box::new(adapter)
        }
        PackageManager::Dnf5 => {
            let mut adapter = DnfAdapter::new(true, runner).with_offline(offline);
            if let Some(n) = parallel_downloads {
                adapter = adapter.with_parallel_downloads(n);
            }
            Box::new(adapter)
        }
        PackageManager::RpmOstree => Box::new(RpmOstreeAdapter::new(runner).with_offline(offline)),
        PackageManager::Zypper => {
            Box::new(ZypperAdapter::new(info.upgrade_mode, runner).with_offline(offline))
        }
        PackageManager::TransactionalUpdate => Box::new(
            TransactionalUpdateAdapter::new(info.upgrade_mode, runner).with_offline(offline),
        ),
    }
}

/// Allowlisted package/source binaries permitted to elevate via `pkexec`.
const ELEVATED_BACKENDS: &[&str] = &[
    "dnf",
    "dnf5",
    "zypper",
    "snapper",
    "rpm-ostree",
    "transactional-update",
    "flatpak",
];

pub(crate) const FIXED_SYSTEM_DIRS: &[&str] = &["/usr/bin", "/usr/sbin", "/bin", "/sbin"];

fn parse_percent_before(line: &str, pct_idx: usize) -> Option<f32> {
    let prefix = &line.as_bytes()[..pct_idx];
    let num_len = prefix
        .iter()
        .rev()
        .take_while(|b| b.is_ascii_digit() || **b == b'.')
        .count();
    let start = pct_idx - num_len;
    if num_len == 0 || start.checked_sub(1).is_some_and(|i| prefix[i] == b'-') {
        return None;
    }
    let num_str = &line[start..pct_idx];
    if num_str.starts_with('.') || num_str.ends_with('.') {
        return None;
    }
    num_str
        .parse::<f32>()
        .ok()
        .filter(|val| (0.0..=100.0).contains(val) && val.is_finite())
}

/// Extracts a percentage `0.0..=100.0` from standard package manager/downloader progress output.
#[must_use]
pub fn parse_progress_percent(line: &str) -> Option<f32> {
    line.as_bytes()
        .iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'%')
        .find_map(|(pct_idx, _)| parse_percent_before(line, pct_idx))
}

/// Returns `false` when package manager progress enters an atomic/non-interruptible commit phase.
#[must_use]
pub fn parse_progress_cancellable(stage: &str, line: &str) -> bool {
    let stage_lc = stage.to_ascii_lowercase();
    let lower = line.to_ascii_lowercase();
    let trimmed = lower.trim();

    if stage_lc.contains("tarball-commit") {
        return false;
    }

    let rpm_db_step = ["installing", "upgrading", "erasing", "cleanup", "verifying"]
        .iter()
        .any(|verb| {
            trimmed.starts_with(verb) && trimmed[verb.len()..].trim_start().starts_with(':')
        });
    if rpm_db_step {
        return false;
    }

    ![
        "running transaction",
        "preparing transaction",
        "transaction test succeeded",
        "committing",
        "staging deployment",
        "writing ostree",
        "creating new snapshot",
        "closing snapshot",
        "deploying ",
        "updating ostree",
    ]
    .iter()
    .any(|marker| trimmed.contains(marker))
}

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
    resolve_fixed_program(program, fixed_dirs)
}

fn resolve_fixed_program(program: &str, fixed_dirs: &[&Path]) -> Result<PathBuf, BackendError> {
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

pub(crate) fn reject_delete_data_if_requested(
    op: &MutatingOp,
    backend: &str,
) -> Result<(), BackendError> {
    if matches!(
        op,
        MutatingOp::Remove {
            delete_data: true,
            ..
        }
    ) {
        return Err(BackendError::UnsupportedOp(format!(
            "`{backend}` does not support `--delete-data` user data/cache removal"
        )));
    }
    Ok(())
}

fn validate_install_target(target: &str) -> Result<(), BackendError> {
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
    Ok(())
}

fn validate_source_add(name: &str, uri: Option<&str>) -> Result<(), BackendError> {
    validate_non_flag(name, "source name")?;
    if let Some(u) = uri {
        validate_non_flag(u, "source URI")?;
    }
    Ok(())
}

fn validate_source_or_rollback_op(op: &MutatingOp) -> Result<(), BackendError> {
    match op {
        MutatingOp::SourceAdd { name, uri } => validate_source_add(name, uri.as_deref()),
        MutatingOp::SourceDisable { name } | MutatingOp::SourceRemove { name } => {
            validate_non_flag(name, "source name")
        }
        MutatingOp::Rollback { tx_id: Some(id) } => validate_non_flag(id, "transaction ID"),
        _ => Ok(()),
    }
}

pub(crate) fn validate_op(op: &MutatingOp) -> Result<(), BackendError> {
    match op {
        MutatingOp::Install { target } => validate_install_target(target),
        MutatingOp::Remove { pkg, .. } | MutatingOp::Update { pkg: Some(pkg) } => {
            validate_non_flag(pkg, "package name")
        }
        _ => validate_source_or_rollback_op(op),
    }
}

/// Executes `program` with `opts` via `runner`, returning `stdout`/`stderr` or mapping non-zero exit codes.
pub(crate) fn run_checked_with_options(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[String],
    elevate: bool,
    opts: &CommandOptions,
) -> Result<CommandOutput, BackendError> {
    let out = runner.run_with_options(
        &CommandRequest {
            program: program.to_owned(),
            args: args.to_vec(),
            elevate,
        },
        opts,
    )?;
    if out.exit_code == 0 {
        return Ok(out);
    }
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    if looks_like_not_found(&combined) {
        return Err(BackendError::NotFound(redacted_first_non_empty(
            &out.stderr,
            &out.stdout,
        )));
    }
    Err(BackendError::CommandFailed {
        program: program.to_owned(),
        exit_code: out.exit_code,
        stderr: redacted_first_non_empty(&out.stderr, &out.stdout),
    })
}

/// Executes `program` with default [`CommandOptions`] via `runner` and validates a zero exit code.
pub(crate) fn run_checked(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[String],
    elevate: bool,
) -> Result<CommandOutput, BackendError> {
    run_checked_with_options(runner, program, args, elevate, &CommandOptions::default())
}

pub(crate) fn query_rpm_whatprovides(
    runner: &dyn CommandRunner,
    target: &str,
) -> Option<Vec<PackageSummary>> {
    let rpm_out = runner
        .run(&CommandRequest {
            program: "rpm".to_owned(),
            args: vec![
                "-q".to_owned(),
                "--whatprovides".to_owned(),
                "--qf".to_owned(),
                "%{NAME}\t%{VERSION}-%{RELEASE}\t%{SUMMARY}\n".to_owned(),
                "--".to_owned(),
                target.to_owned(),
            ],
            elevate: false,
        })
        .ok()?;
    if rpm_out.exit_code == 0 {
        return Some(parse_rpm_whatprovides(&rpm_out.stdout));
    }
    let combined = format!("{}\n{}", rpm_out.stderr, rpm_out.stdout).to_ascii_lowercase();
    if combined.contains("not owned by any package") || combined.contains("no package provides") {
        return Some(Vec::new());
    }
    None
}

fn parse_rpm_whatprovides(stdout: &str) -> Vec<PackageSummary> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut cols = trimmed.splitn(3, '\t');
        let Some(name) = cols.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let version = cols
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let summary = cols
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if seen.insert(name.to_owned()) {
            out.push(PackageSummary {
                name: name.to_owned(),
                version,
                source: "native".to_owned(),
                installed: true,
                summary,
                verified: None,
                scope: None,
            });
        }
    }
    out
}

pub(crate) fn looks_like_not_found(lower_text: &str) -> bool {
    [
        "no match",
        "no matching packages",
        "no packages to remove",
        "not found",
        "not currently requested",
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

pub(crate) fn redacted_first_non_empty(primary: &str, fallback: &str) -> String {
    redact_text(
        &first_non_empty(primary, fallback),
        &RedactionContext::from_env(),
    )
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

fn is_separated_digits(token: &str, sep: char, widths: &[usize]) -> bool {
    let mut parts = token.split(sep);
    widths.iter().all(|&w| {
        parts
            .next()
            .is_some_and(|p| p.len() == w && p.bytes().all(|b| b.is_ascii_digit()))
    }) && parts.next().is_none()
}

pub(crate) fn is_iso_date(token: &str) -> bool {
    is_separated_digits(token, '-', &[4, 2, 2])
}

pub(crate) fn is_hms_time(token: &str) -> bool {
    is_separated_digits(token, ':', &[2, 2, 2])
}

#[cfg(feature = "provider-tarball")]
pub(crate) fn is_hm_time(token: &str) -> bool {
    is_separated_digits(token, ':', &[2, 2])
}

fn describe_source_or_rollback_op(op: &MutatingOp) -> (&'static str, &'static str, String, String) {
    match op {
        MutatingOp::SourceAdd { name, .. } => (
            "sources-add",
            "source-add",
            format!("Add source {name}"),
            name.clone(),
        ),
        MutatingOp::SourceDisable { name } => (
            "sources-disable",
            "source-disable",
            format!("Disable source {name}"),
            name.clone(),
        ),
        MutatingOp::SourceRemove { name } => (
            "sources-remove",
            "source-remove",
            format!("Remove source {name}"),
            name.clone(),
        ),
        MutatingOp::Rollback { tx_id } => {
            let target = tx_id.clone().unwrap_or_else(|| "previous".to_owned());
            (
                "rollback",
                "rollback",
                format!("Roll back transaction {target}"),
                target,
            )
        }
        _ => unreachable!("non-source/rollback op"),
    }
}

pub(crate) fn op_action_and_changes(
    op: &MutatingOp,
    source: &str,
) -> (String, String, Vec<PlannedChange>) {
    let (action, change_action, summary, name) = match op {
        MutatingOp::Install { target } => (
            "install",
            "install",
            format!("Install {target}"),
            target.clone(),
        ),
        MutatingOp::Remove { pkg, delete_data } => {
            let summary = if *delete_data {
                format!("Remove {pkg} and user data/cache")
            } else {
                format!("Remove {pkg}")
            };
            ("remove", "remove", summary, pkg.clone())
        }
        MutatingOp::Update { pkg } => {
            let target = pkg.clone().unwrap_or_else(|| "all packages".to_owned());
            ("update", "update", format!("Update {target}"), target)
        }
        MutatingOp::Upgrade => (
            "upgrade",
            "upgrade",
            "Upgrade all system packages".to_owned(),
            "system".to_owned(),
        ),
        _ => describe_source_or_rollback_op(op),
    };
    (
        action.to_owned(),
        summary,
        vec![PlannedChange {
            action: change_action.to_owned(),
            name,
            version: None,
            source: source.to_owned(),
        }],
    )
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

fn resolve_mock_program(program: &str, dir: &Path) -> Result<PathBuf, BackendError> {
    if Path::new(program).is_absolute() {
        return Ok(PathBuf::from(program));
    }
    let candidate = dir.join(program);
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(BackendError::NotFound(format!(
        "mock backend binary not found: {}",
        candidate.display()
    )))
}

fn resolve_elevated_program(program: &str) -> Result<PathBuf, BackendError> {
    let req_path = Path::new(program);
    if req_path.is_absolute() {
        let is_installed_self = req_path == Path::new("/usr/bin/rpmx");
        let is_current_self = fs::read_link("/proc/self/exe").is_ok_and(|exe| exe == req_path);
        return if is_installed_self || is_current_self {
            Ok(req_path.to_path_buf())
        } else {
            Err(BackendError::UnsupportedOp(format!(
                "refusing privilege elevation for untrusted path `{program}`"
            )))
        };
    }
    let dirs: Vec<&Path> = FIXED_SYSTEM_DIRS.iter().map(Path::new).collect();
    resolve_elevated_backend_in(program, &dirs)
}

fn resolve_fallback_system_program(program: &str, in_path: bool, fixed_dirs: &[&str]) -> PathBuf {
    let mut comps = Path::new(program).components();
    let is_bare_name = matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !in_path
        && is_bare_name
        && let Some(found) = fixed_dirs
            .iter()
            .map(|dir| Path::new(dir).join(program))
            .find(|cand| is_executable(cand))
    {
        return found;
    }
    PathBuf::from(program)
}

fn resolve_program(
    program: &str,
    needs_pkexec: bool,
    mock_dir: Option<&Path>,
) -> Result<PathBuf, BackendError> {
    if let Some(dir) = mock_dir {
        return resolve_mock_program(program, dir);
    }
    if needs_pkexec {
        return resolve_elevated_program(program);
    }
    Ok(resolve_fallback_system_program(
        program,
        crate::distro::is_binary_available(program),
        FIXED_SYSTEM_DIRS,
    ))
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

fn format_exec_summary(exec_bin: &Path, exec_args: &[String]) -> String {
    let sanitized_args: Vec<String> = exec_args
        .iter()
        .map(|arg| sanitize_exec_arg_for_log(arg))
        .collect();
    let raw_exec_summary = format!("exec: {} {}", exec_bin.display(), sanitized_args.join(" "));
    redact_text(&raw_exec_summary, &RedactionContext::from_env())
}

fn append_sanitized_url_tail(out: &mut String, url_tail: &str) {
    let (before_frag, frag_opt) = url_tail
        .split_once('#')
        .map_or((url_tail, None), |(h, f)| (h, Some(f)));
    let (before_query, query_opt) = before_frag
        .split_once('?')
        .map_or((before_frag, None), |(h, q)| (h, Some(q)));
    let authority_end = before_query.find('/').unwrap_or(before_query.len());
    let (authority, path_part) = before_query.split_at(authority_end);
    if let Some(at_pos) = authority.rfind('@') {
        out.push_str("<REDACTED>");
        out.push_str(&authority[at_pos..]);
    } else {
        out.push_str(authority);
    }
    out.push_str(path_part);
    for (prefix, part) in [('?', query_opt), ('#', frag_opt)] {
        if let Some(val) = part {
            out.push(prefix);
            if !val.is_empty() {
                out.push_str("<REDACTED>");
            }
        }
    }
}

fn sanitize_exec_arg_for_log(arg: &str) -> String {
    let lower = arg.to_ascii_lowercase();
    let mut out = String::with_capacity(arg.len());
    let mut cursor = 0usize;

    while let Some(rel) = lower[cursor..].find("://") {
        let sep_pos = cursor + rel;
        let scheme_end = sep_pos + 3;
        out.push_str(&arg[cursor..scheme_end]);
        if find_url_scheme_start(&lower, sep_pos).is_none() {
            cursor = scheme_end;
            continue;
        }
        let after = &arg[scheme_end..];
        let url_end_rel = after.find(is_url_boundary).unwrap_or(after.len());
        append_sanitized_url_tail(&mut out, &after[..url_end_rel]);
        cursor = scheme_end + url_end_rel;
    }
    out.push_str(&arg[cursor..]);
    out
}

/// Kernel-reported effective UID, independent of test overrides.
#[must_use]
pub fn effective_uid() -> Option<u32> {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| parse_effective_uid(&s))
}

/// Test fixtures may simulate elevation, but cannot hide a real root process.
#[must_use]
pub fn is_effective_root() -> bool {
    effective_uid() == Some(0)
        || env::var("RPMX_ASSUME_ROOT").is_ok_and(|val| matches!(val.trim(), "1" | "true" | "TRUE"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn is_valid_exec_bin_and_system_runner_reject_empty_and_control_chars() {
        assert!(!is_valid_exec_bin(Path::new("")));
        assert!(!is_valid_exec_bin(Path::new("/usr/bin/dnf\n")));
        assert!(!is_valid_exec_bin(Path::new("/usr/bin/dnf\0")));
        assert!(is_valid_exec_bin(Path::new("/usr/bin/dnf")));

        let res = SystemRunner::default().run(&CommandRequest {
            program: "/usr/bin/true\nbad".to_owned(),
            args: Vec::new(),
            elevate: false,
        });
        assert!(
            matches!(res, Err(BackendError::UnsupportedOp(ref msg)) if msg == "invalid executable path"),
            "expected invalid executable rejection, got {res:?}"
        );
    }

    type RecordedLogs = Arc<Mutex<Vec<(String, String)>>>;

    fn make_recording_sink() -> (RecordedLogs, LogSink) {
        let events: RecordedLogs = Arc::new(Mutex::new(Vec::new()));
        let sink: LogSink = Arc::new({
            let events = Arc::clone(&events);
            move |level, msg| {
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((level.to_owned(), msg.to_owned()));
            }
        });
        (events, sink)
    }

    #[test]
    fn log_child_completion_skips_empty_stderr_and_redacts_debug_stderr() {
        let (events, sink) = make_recording_sink();
        let secret = ["prox", "pass", "98765"].join("_");
        let ok_empty = CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: "   \n".to_owned(),
        };
        let fail_out = CommandOutput {
            exit_code: 2,
            stdout: String::new(),
            stderr: "boom".to_owned(),
        };
        log_child_completion(None, "dnf", &fail_out);
        log_child_completion(Some(&sink), "dnf", &ok_empty);
        assert!(
            events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        log_child_completion(
            Some(&sink),
            "dnf",
            &CommandOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: format!("proxy_password={secret}"),
            },
        );
        let recorded = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "DEBUG");
        assert!(!recorded[0].1.contains(&secret), "{:?}", recorded[0].1);
        assert!(recorded[0].1.contains("<REDACTED>"), "{:?}", recorded[0].1);
    }

    #[test]
    fn log_child_completion_logs_warn_stderr_and_exit_status() {
        let (events, sink) = make_recording_sink();
        log_child_completion(
            Some(&sink),
            "dnf",
            &CommandOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "failure detail".to_owned(),
            },
        );
        let recorded = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "WARN");
        assert!(recorded[0].1.contains("dnf stderr: failure detail"));
        assert_eq!(recorded[1].0, "WARN");
        assert_eq!(recorded[1].1, "dnf exited with status 2");
    }

    #[test]
    fn append_bounded_respects_limits_and_utf8_boundaries() {
        assert_eq!(MAX_CAPTURE_LINE_BYTES, 1_048_576);
        assert_eq!(MAX_CAPTURED_OUTPUT_BYTES, 33_554_432);

        let mut smoke = String::new();
        assert!(!append_bounded(&mut smoke, "ok"));
        assert_eq!(smoke, "ok");

        let mut exact = "ab".to_owned();
        assert!(!append_bounded_with_limit(&mut exact, "cd", 4));
        assert_eq!(exact, "abcd");
        assert!(append_bounded_with_limit(&mut exact, "ef", 4));
        assert_eq!(exact, "abcd");

        let mut ascii = "ab".to_owned();
        assert!(append_bounded_with_limit(&mut ascii, "cdef", 4));
        assert_eq!(ascii, "abcd");

        let mut euro_drop = "ab".to_owned();
        assert!(append_bounded_with_limit(&mut euro_drop, "€x", 4));
        assert_eq!(euro_drop, "ab");

        let mut euro_keep = "ab".to_owned();
        assert!(append_bounded_with_limit(&mut euro_keep, "€x", 5));
        assert_eq!(euro_keep, "ab€");

        let mut acute_drop = "ab".to_owned();
        assert!(append_bounded_with_limit(&mut acute_drop, "éx", 3));
        assert_eq!(acute_drop, "ab");
    }

    #[test]
    fn read_bounded_line_handles_exact_limit_and_drains_overlong_lines() {
        let mut buf = Vec::new();

        let mut exact_nl = BufReader::with_capacity(3, &b"abcd\nef\n"[..]);
        assert_eq!(
            read_bounded_line(&mut exact_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Complete)
        );
        assert_eq!(buf, b"abcd\n");
        assert_eq!(
            read_bounded_line(&mut exact_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Complete)
        );
        assert_eq!(buf, b"ef\n");

        let mut exact_eof = BufReader::with_capacity(3, &b"abcd"[..]);
        assert_eq!(
            read_bounded_line(&mut exact_eof, &mut buf, 4).ok(),
            Some(BoundedLine::Complete)
        );
        assert_eq!(buf, b"abcd");
        assert_eq!(
            read_bounded_line(&mut exact_eof, &mut buf, 4).ok(),
            Some(BoundedLine::Eof)
        );

        let mut overlong = BufReader::with_capacity(3, &b"abcdefghij\nxy\n"[..]);
        assert_eq!(
            read_bounded_line(&mut overlong, &mut buf, 4).ok(),
            Some(BoundedLine::Truncated)
        );
        assert_eq!(buf, b"abcd");
        assert_eq!(
            read_bounded_line(&mut overlong, &mut buf, 4).ok(),
            Some(BoundedLine::Complete)
        );
        assert_eq!(buf, b"xy\n");

        let mut no_nl = BufReader::with_capacity(3, &b"abcdefgh"[..]);
        assert_eq!(
            read_bounded_line(&mut no_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Truncated)
        );
        assert_eq!(
            read_bounded_line(&mut no_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Eof)
        );
    }

    #[test]
    fn read_bounded_line_handles_short_eof_without_newline() {
        let mut buf = Vec::new();
        let mut short_no_nl = BufReader::with_capacity(3, &b"ab"[..]);
        assert_eq!(
            read_bounded_line(&mut short_no_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Complete)
        );
        assert_eq!(buf, b"ab");
        assert_eq!(
            read_bounded_line(&mut short_no_nl, &mut buf, 4).ok(),
            Some(BoundedLine::Eof)
        );
    }

    fn run_sh_cmd(
        runner: &SystemRunner,
        script: &str,
        opts: &CommandOptions,
    ) -> Result<CommandOutput, BackendError> {
        runner.run_with_options(
            &CommandRequest {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), script.to_owned()],
                elevate: false,
            },
            opts,
        )
    }

    #[test]
    fn system_runner_accepts_exact_limit_stdout_and_preserves_truncated_stderr_prefix() {
        let runner = SystemRunner::default();
        let default_opts = CommandOptions::default();
        let exact = run_sh_cmd(
            &runner,
            "head -c 1048576 /dev/zero | tr '\\0' a",
            &default_opts,
        )
        .expect("exact 1 MiB line at EOF must succeed");
        assert_eq!(exact.stdout.len(), 1_048_576);

        let stderr_out = run_sh_cmd(
            &runner,
            "{ printf 'Failed to download metadata '; head -c 1048600 /dev/zero | tr '\\0' x; printf '\\nnext\\n'; } >&2",
            &default_opts,
        )
        .expect("overlong stderr line must preserve prefix and continue");
        assert!(stderr_out.stderr.contains("Failed to download metadata"));
        assert!(stderr_out.stderr.contains("\nnext\n"));
    }

    #[test]
    fn system_runner_fails_closed_on_stdout_overflow() {
        let runner = SystemRunner::default();
        let default_opts = CommandOptions::default();
        for script in [
            "head -c 1048580 /dev/zero",
            "awk 'BEGIN { s = sprintf(\"%1000000s\", \"\"); for (i = 0; i < 35; i++) print s }'",
        ] {
            let res = run_sh_cmd(&runner, script, &default_opts);
            assert!(
                matches!(res, Err(BackendError::Io(ref msg)) if msg.contains("stdout exceeded bounded capture limit")),
                "expected overflow error for {script}, got {res:?}"
            );
        }
    }

    /// Returns a clean per-test scratch directory under workspace `target/rpmx-test-tmp`.
    fn test_scratch_dir(tag: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .join("target")
            .join("rpmx-test-tmp")
            .join(format!("rpmx-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch dir");
        root
    }

    /// Verifies [`SystemRunner`] applies caller-supplied `extra_env` unless `system_tarball_worker` is set.
    #[test]
    fn system_runner_applies_extra_env_from_command_options() {
        use std::ffi::OsStr;

        let brew_opts = CommandOptions {
            extra_env: Vec::from([("HOMEBREW_NO_ANALYTICS".to_owned(), "1".to_owned())]),
            ..CommandOptions::default()
        };
        let has_analytics = |cmd: &Command| {
            cmd.get_envs()
                .any(|(k, v)| k == "HOMEBREW_NO_ANALYTICS" && v == Some(OsStr::new("1")))
        };
        let runner = SystemRunner::default();
        let worker = SystemRunner {
            system_tarball_worker: true,
            ..Default::default()
        };
        for (r, opts, want) in [
            (&runner, &brew_opts, true),
            (&runner, &CommandOptions::default(), false),
            (&worker, &brew_opts, false),
        ] {
            let mut cmd = Command::new("/bin/true");
            cmd.env_remove("HOMEBREW_NO_ANALYTICS");
            r.apply_runner_env(&mut cmd, opts);
            assert_eq!(has_analytics(&cmd), want);
        }

        assert_eq!(
            run_sh_cmd(
                &runner,
                "printf '%s' \"${HOMEBREW_NO_ANALYTICS:-unset}\"",
                &brew_opts
            )
            .unwrap()
            .stdout
            .trim(),
            "1"
        );
        assert_eq!(
            run_sh_cmd(
                &runner,
                "printf '%s' \"${HOMEBREW_NO_ANALYTICS:-unset}\"",
                &CommandOptions::default()
            )
            .unwrap()
            .stdout
            .trim(),
            "unset"
        );
    }

    /// Verifies [`CommandRunner::run_with_options`] default implementation delegates to `run`.
    #[test]
    fn command_runner_default_run_with_options_delegates_to_run() {
        struct RunOnlyStub;
        impl CommandRunner for RunOnlyStub {
            fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: req.program.clone(),
                    stderr: String::new(),
                })
            }
        }
        let req = CommandRequest {
            program: "probe".to_owned(),
            args: Vec::new(),
            elevate: false,
        };
        let opts = CommandOptions {
            extra_env: vec![("K".to_owned(), "V".to_owned())],
            allow_long_stdout_lines: true,
            stdin_bytes: None,
        };
        let out = RunOnlyStub.run_with_options(&req, &opts).unwrap();
        assert_eq!(out.stdout, "probe");
    }

    /// Verifies [`read_bounded_blob`] bounds and `allow_long_stdout_lines` for single-line `> 1 MiB` output.
    #[test]
    fn read_bounded_blob_and_long_stdout_lines_respect_limits() {
        struct ErrReader;
        impl std::io::Read for ErrReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("boom"))
            }
        }
        assert_eq!(read_bounded_blob(&b""[..], 8), (String::new(), false));
        assert_eq!(
            read_bounded_blob(&b"12345678"[..], 8),
            ("12345678".to_owned(), false)
        );
        assert_eq!(
            read_bounded_blob(&b"123456789"[..], 8),
            (String::new(), true)
        );
        assert_eq!(read_bounded_blob(ErrReader, 8), (String::new(), true));
        assert_eq!(
            spawn_blob_stdout_reader(None, 8).join().unwrap(),
            (String::new(), false)
        );

        let opts = CommandOptions {
            allow_long_stdout_lines: true,
            ..CommandOptions::default()
        };
        let out = run_sh_cmd(
            &SystemRunner::default(),
            "head -c 1100000 /dev/zero | tr '\\0' a",
            &opts,
        )
        .expect("long single-line stdout must succeed with allow_long_stdout_lines");
        assert_eq!(out.stdout.len(), 1_100_000);
    }

    /// Verifies `run_checked_with_options` forwards options and maps exit status cleanly.
    #[test]
    fn run_checked_with_options_forwards_options_and_maps_exit_codes() {
        struct OptStub(i32, &'static str);
        impl CommandRunner for OptStub {
            fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, BackendError> {
                unreachable!()
            }
            fn run_with_options(
                &self,
                req: &CommandRequest,
                opts: &CommandOptions,
            ) -> Result<CommandOutput, BackendError> {
                assert_eq!(req.program, "tool");
                assert!(opts.allow_long_stdout_lines);
                assert_eq!(opts.extra_env, vec![("A".to_owned(), "B".to_owned())]);
                Ok(CommandOutput {
                    exit_code: self.0,
                    stdout: String::new(),
                    stderr: self.1.to_owned(),
                })
            }
        }
        let opts = CommandOptions {
            extra_env: vec![("A".to_owned(), "B".to_owned())],
            allow_long_stdout_lines: true,
            stdin_bytes: None,
        };
        assert!(run_checked_with_options(&OptStub(0, ""), "tool", &[], false, &opts).is_ok());
        assert!(matches!(
            run_checked_with_options(&OptStub(1, "package not found"), "tool", &[], false, &opts),
            Err(BackendError::NotFound(_))
        ));
        assert!(matches!(
            run_checked_with_options(&OptStub(22, "server error"), "tool", &[], false, &opts),
            Err(BackendError::CommandFailed { exit_code: 22, .. })
        ));
    }

    /// Verifies [`SystemRunner`] honors non-expired timeouts and ignores cancel/timeout inside critical commits.
    #[test]
    fn system_runner_honors_timeout_and_critical_commit_cancellation() {
        let sh = |script: &str| CommandRequest {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            elevate: false,
        };
        let fast_ok = SystemRunner {
            timeout: Some(Duration::from_secs(5)),
            ..SystemRunner::default()
        }
        .run(&sh("exit 0"));
        assert!(
            fast_ok.is_ok(),
            "fast command must not time out: {fast_ok:?}"
        );

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let sink: ProgressSink = Arc::new({
            let flag = Arc::clone(&cancel_flag);
            move |_stage, msg, _pct, _canc| {
                if msg.contains("Running transaction") || msg.contains("Downloading") {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        });
        let runner = SystemRunner {
            cancel_flag: Some(Arc::clone(&cancel_flag)),
            timeout: Some(Duration::from_millis(20)),
            progress_sink: Some(sink),
            ..SystemRunner::default()
        };
        let critical_ok = runner.run(&sh("printf 'Running transaction\\n'; sleep 0.06"));
        assert!(
            critical_ok.is_ok(),
            "critical commit failed: {critical_ok:?}"
        );
        cancel_flag.store(false, Ordering::Relaxed);
        let non_critical = runner.run(&sh("printf 'Downloading\\n'; sleep 2"));
        assert!(matches!(non_critical, Err(BackendError::Cancelled(_))));
    }

    /// Verifies `system_tarball_worker` allows safe archive binaries and rejects elevation or other tools.
    #[test]
    fn system_tarball_worker_exec_allows_safe_tools_and_rejects_elevation_or_other_bins() {
        let runner = SystemRunner {
            system_tarball_worker: true,
            ..SystemRunner::default()
        };
        assert!(matches!(
            runner.resolve_runner_exec(&CommandRequest {
                program: "tar".to_owned(),
                args: vec!["--version".to_owned()],
                elevate: true,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        assert!(matches!(
            runner.resolve_runner_exec(&CommandRequest {
                program: "dnf".to_owned(),
                args: Vec::new(),
                elevate: false,
            }),
            Err(BackendError::UnsupportedOp(_))
        ));
        let (bin, args, via_pkexec) = runner
            .resolve_runner_exec(&CommandRequest {
                program: "tar".to_owned(),
                args: vec!["--version".to_owned()],
                elevate: false,
            })
            .expect("tar allowed in tarball worker");
        assert_eq!(bin.file_name().and_then(|n| n.to_str()), Some("tar"));
        assert_eq!(args, vec!["--version"]);
        assert!(!via_pkexec);
    }

    /// Verifies [`SystemRunner`] maps spawn failures cleanly and rejects untrusted elevated paths.
    #[test]
    fn system_runner_maps_spawn_errors_and_rejects_untrusted_elevated_path() {
        use std::os::unix::fs::PermissionsExt;

        let runner = SystemRunner::default();
        if !is_effective_root() {
            assert!(matches!(
                resolve_program("/tmp/untrusted-tool", true, None),
                Err(BackendError::UnsupportedOp(_))
            ));
            if env::var_os("MOCK_BACKEND").is_none_or(|v| v.is_empty()) {
                assert!(matches!(
                    runner.resolve_runner_exec(&CommandRequest {
                        program: "/tmp/untrusted-tool".to_owned(),
                        args: Vec::new(),
                        elevate: true,
                    }),
                    Err(BackendError::UnsupportedOp(_))
                ));
            }
        }
        let root = test_scratch_dir("adapter-err");
        let nonexec = root.join("nonexec");
        fs::write(&nonexec, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&nonexec, fs::Permissions::from_mode(0o644)).unwrap();
        let missing_res = runner.run(&CommandRequest {
            program: root.join("missing").to_string_lossy().into_owned(),
            args: Vec::new(),
            elevate: false,
        });
        let nonexec_res = runner.run(&CommandRequest {
            program: nonexec.to_string_lossy().into_owned(),
            args: Vec::new(),
            elevate: false,
        });
        let _ = fs::remove_dir_all(&root);
        assert!(matches!(missing_res, Err(BackendError::NotFound(_))));
        assert!(matches!(nonexec_res, Err(BackendError::Io(_))));
    }

    #[test]
    fn debug_error_formatting_default_trait_validation_and_url_sanitizer_branches() {
        struct MinimalAdapter;
        impl DistroAdapter for MinimalAdapter {
            fn backend(&self) -> PackageManager {
                PackageManager::Dnf
            }
            fn is_immutable(&self) -> bool {
                false
            }
            fn search(&self, _q: &str) -> Result<Vec<PackageSummary>, BackendError> {
                Ok(Vec::new())
            }
            fn info(&self, _p: &str) -> Result<PackageDetails, BackendError> {
                Err(BackendError::NotFound("m".into()))
            }
            fn list(&self, _f: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
                Ok(Vec::new())
            }
            fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
                Ok(Vec::new())
            }
            fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
                Ok(Vec::new())
            }
            fn plan(&self, _op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
                Err(BackendError::NotFound("m".into()))
            }
            fn apply(&self, _op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
                Err(BackendError::NotFound("m".into()))
            }
        }

        let runner = SystemRunner::default();
        assert!(format!("{runner:?}").contains("SystemRunner"));

        assert_eq!(
            BackendError::Io("disk".to_owned()).exit_info(),
            (ExitCode::GeneralError, "io_error")
        );
        let empty_cmd_err = BackendError::CommandFailed {
            program: "dnf".to_owned(),
            exit_code: 42,
            stderr: "   ".to_owned(),
        };
        assert_eq!(empty_cmd_err.to_string(), "dnf exited with status 42");

        assert!(matches!(
            MinimalAdapter.search_provides("/usr/bin/sh"),
            Err(BackendError::UnsupportedOp(_))
        ));

        assert!(validate_non_flag("   ", "pkg").is_err());
        assert!(validate_non_flag("bad\npkg", "pkg").is_err());
        assert!(validate_query("bad\0query").is_err());
        assert_eq!(
            parse_progress_percent(".5% 5.% -5% eta -10% 101% % 120% 42.5% 50%"),
            Some(42.5)
        );
        assert_eq!(parse_percent_before("eta -10%", 7), None);
        assert_eq!(parse_percent_before("100%", 3), Some(100.0));
        assert_eq!(parse_percent_before("%", 0), None);
        let scrubbed = format_exec_summary(
            Path::new("/usr/bin/curl"),
            &[
                "noturlhttps://".to_owned(),
                "https://u:p@example.com/a?tok=1 http://u:p@b.example/c#frag".to_owned(),
            ],
        );
        assert!(!scrubbed.contains("tok=1"));
        assert!(!scrubbed.contains("frag"));
        assert!(!scrubbed.contains("u:p@"));
    }

    #[test]
    fn handle_stdout_line_and_program_resolution_kill_branch_edge_cases() {
        let saw_raw = Arc::new(AtomicBool::new(false));
        let saw_raw_c = Arc::clone(&saw_raw);
        let saw_cancellable = Arc::new(Mutex::new(Vec::<Option<bool>>::new()));
        let saw_cancel_c = Arc::clone(&saw_cancellable);
        let in_crit = Arc::new(AtomicBool::new(false));
        let cfg = StdoutReaderConfig {
            stage: "install".to_owned(),
            cancel_flag: None,
            in_critical_commit: Arc::clone(&in_crit),
            progress_sink: Some(Arc::new(move |_stage, _msg, _pct, canc| {
                saw_cancel_c.lock().expect("lock").push(canc);
            })),
            raw_v1_sink: Some(Arc::new(move |_line| {
                saw_raw_c.store(true, Ordering::SeqCst);
                true
            })),
        };
        let mut acc = String::new();
        let mut overflow = false;
        handle_stdout_line(
            "{\"event\": \"v1\", \"cancellable\": false}\n",
            &cfg,
            &mut acc,
            &mut overflow,
        );
        assert!(saw_raw.load(Ordering::SeqCst));
        assert!(in_crit.load(Ordering::SeqCst));

        in_crit.store(false, Ordering::SeqCst);
        handle_stdout_line("Downloading 50%\n", &cfg, &mut acc, &mut overflow);
        handle_stdout_line("Installing: demo\n", &cfg, &mut acc, &mut overflow);
        assert_eq!(
            *saw_cancellable.lock().expect("lock"),
            vec![Some(true), Some(false)]
        );
    }

    #[test]
    fn program_resolution_covers_installed_and_relative_paths() {
        assert_eq!(
            resolve_elevated_program("/usr/bin/rpmx").expect("usr/bin/rpmx allowed"),
            PathBuf::from("/usr/bin/rpmx")
        );
        let self_exe = fs::read_link("/proc/self/exe").expect("self exe");
        assert_eq!(
            resolve_elevated_program(&self_exe.to_string_lossy()).expect("self exe allowed"),
            self_exe
        );
        assert_eq!(
            resolve_program("/bin/sh", false, None).unwrap(),
            PathBuf::from("/bin/sh")
        );
        assert_eq!(
            resolve_program("bin/sh", false, None).unwrap(),
            PathBuf::from("bin/sh")
        );
        assert_eq!(
            resolve_program("sh", false, None).unwrap(),
            PathBuf::from("sh")
        );
    }

    #[test]
    fn resolve_fallback_system_program_handles_path_lookup_modes() {
        let dir = test_scratch_dir("adapter-mod-ut");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let tool = dir.join("fake-tool");
        fs::write(&tool, "#!/bin/sh\nexit 0\n").expect("write tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let dir_s = dir.to_string_lossy().into_owned();
        assert_eq!(
            resolve_fallback_system_program("fake-tool", false, &[dir_s.as_str()]),
            tool
        );
        assert_eq!(
            resolve_fallback_system_program("fake-tool", true, &[dir_s.as_str()]),
            PathBuf::from("fake-tool")
        );
        assert_eq!(
            resolve_fallback_system_program("sub/fake-tool", false, &[dir_s.as_str()]),
            PathBuf::from("sub/fake-tool")
        );
        assert_eq!(
            resolve_fallback_system_program("/abs/fake-tool", false, &[dir_s.as_str()]),
            PathBuf::from("/abs/fake-tool")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_stdout_reader_honors_cancel_before_and_during_stream() {
        let cancel_abort = Arc::new(AtomicBool::new(true));
        let mut child_abort = Command::new("/bin/sh")
            .args(["-c", "printf 'commit-line\\n'"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let handle_abort = spawn_stdout_reader(
            child_abort.stdout.take(),
            StdoutReaderConfig {
                stage: "install".to_owned(),
                cancel_flag: Some(cancel_abort),
                in_critical_commit: Arc::new(AtomicBool::new(false)),
                progress_sink: None,
                raw_v1_sink: None,
            },
        );
        let _ = child_abort.wait();
        let (acc_abort, _) = handle_abort.join().expect("join abort");
        assert_eq!(acc_abort, "");

        let cancel_commit = Arc::new(AtomicBool::new(true));
        let mut child_commit = Command::new("/bin/sh")
            .args(["-c", "printf 'commit-line\\n'"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let handle_commit = spawn_stdout_reader(
            child_commit.stdout.take(),
            StdoutReaderConfig {
                stage: "install".to_owned(),
                cancel_flag: Some(cancel_commit),
                in_critical_commit: Arc::new(AtomicBool::new(true)),
                progress_sink: None,
                raw_v1_sink: None,
            },
        );
        let _ = child_commit.wait();
        let (acc_commit, _) = handle_commit.join().expect("join commit");
        assert_eq!(acc_commit, "commit-line\n");
    }

    #[test]
    fn raw_v1_forwarding_and_progress_emission_helpers_kill_boolean_mutants() {
        let forwarded = Arc::new(AtomicBool::new(false));
        let forwarded_c = Arc::clone(&forwarded);
        let in_crit = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut cfg = StdoutReaderConfig {
            stage: "install".to_owned(),
            cancel_flag: Some(Arc::clone(&cancel_flag)),
            in_critical_commit: Arc::clone(&in_crit),
            progress_sink: None,
            raw_v1_sink: None,
        };
        assert!(!try_forward_raw_v1("{\"event\":\"v1\"}", &cfg));

        cfg.raw_v1_sink = Some(Arc::new(move |_| {
            forwarded_c.store(true, Ordering::SeqCst);
            true
        }));
        assert!(!try_forward_raw_v1("{\"other\":1}", &cfg));
        assert!(!try_forward_raw_v1("prefix {\"event\":\"v1\"}", &cfg));
        assert!(!forwarded.load(Ordering::SeqCst));
        assert!(try_forward_raw_v1(
            "{\"event\": \"v1\", \"cancellable\": true}",
            &cfg
        ));
        assert!(forwarded.load(Ordering::SeqCst));
        assert!(!in_crit.load(Ordering::SeqCst));
        assert!(try_forward_raw_v1(
            "{\"event\":\"v1\",\"cancellable\":false}",
            &cfg
        ));
        assert!(in_crit.load(Ordering::SeqCst));

        assert!(!should_emit_stdout_progress(&cfg, "", true));
        assert!(should_emit_stdout_progress(&cfg, "Downloading 10%", false));
        cancel_flag.store(true, Ordering::Relaxed);
        assert!(!should_emit_stdout_progress(&cfg, "Downloading 10%", false));
        assert!(should_emit_stdout_progress(&cfg, "Installing", true));
    }

    #[test]
    fn is_iso_date_and_is_hms_time_validate_exact_digit_segments() {
        assert!(is_iso_date("2026-12-26"));
        assert!(!is_iso_date("abcd-ef-gh"));
        assert!(!is_iso_date("202-12-26"));
        assert!(!is_iso_date("2026-12-26-01"));
        assert!(is_hms_time("12:34:56"));
        assert!(!is_hms_time("ab:cd:ef"));
        assert!(!is_hms_time("1:23:45"));
    }

    #[test]
    fn validate_op_checks_local_paths_source_names_uris_and_rollback_ids() {
        for bad_target in [
            "/no/such/pkg",
            "./no_such_pkg",
            "../no_such_pkg",
            "missing.rpm",
        ] {
            assert!(matches!(
                validate_op(&MutatingOp::Install {
                    target: bad_target.into()
                }),
                Err(BackendError::NotFound(_))
            ));
        }
        for bad_op in [
            MutatingOp::SourceAdd {
                name: "-bad".into(),
                uri: None,
            },
            MutatingOp::SourceAdd {
                name: "ok".into(),
                uri: Some("-bad".into()),
            },
            MutatingOp::SourceDisable {
                name: "-bad".into(),
            },
            MutatingOp::SourceRemove {
                name: "-bad".into(),
            },
            MutatingOp::Rollback {
                tx_id: Some("-bad".into()),
            },
        ] {
            assert!(matches!(
                validate_op(&bad_op),
                Err(BackendError::UnsupportedOp(_))
            ));
        }
        assert!(validate_op(&MutatingOp::Upgrade).is_ok());
        assert!(
            validate_op(&MutatingOp::SourceAdd {
                name: "ok".into(),
                uri: Some("https://e.org".into())
            })
            .is_ok()
        );
    }

    #[test]
    fn op_action_and_changes_describes_source_ops() {
        let check = |op: MutatingOp, act: &str, c_act: &str, sum: &str| {
            let (got_act, got_sum, changes) = op_action_and_changes(&op, "native");
            assert_eq!((got_act.as_str(), got_sum.as_str()), (act, sum));
            assert_eq!(
                (changes[0].action.as_str(), changes[0].name.as_str()),
                (c_act, "copr")
            );
        };
        let n = || "copr".to_owned();
        check(
            MutatingOp::SourceAdd {
                name: n(),
                uri: None,
            },
            "sources-add",
            "source-add",
            "Add source copr",
        );
        check(
            MutatingOp::SourceDisable { name: n() },
            "sources-disable",
            "source-disable",
            "Disable source copr",
        );
        check(
            MutatingOp::SourceRemove { name: n() },
            "sources-remove",
            "source-remove",
            "Remove source copr",
        );
    }

    #[test]
    fn op_action_and_changes_describes_rollback_ops() {
        for (tx, sum, target) in [
            (Some("42".to_owned()), "Roll back transaction 42", "42"),
            (None, "Roll back transaction previous", "previous"),
        ] {
            let (got_act, got_sum, changes) =
                op_action_and_changes(&MutatingOp::Rollback { tx_id: tx }, "native");
            assert_eq!((got_act.as_str(), got_sum.as_str()), ("rollback", sum));
            assert_eq!(
                (changes[0].action.as_str(), changes[0].name.as_str()),
                ("rollback", target)
            );
        }
    }

    #[test]
    fn system_runner_closes_default_stdin_and_writes_explicit_stdin_bytes() {
        let runner = SystemRunner {
            timeout: Some(Duration::from_secs(2)),
            ..SystemRunner::default()
        };
        let null_out = runner
            .run(&CommandRequest {
                program: "sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "if IFS= read -r line; then printf 'GOT:%s' \"$line\"; else printf 'EOF'; fi"
                        .to_owned(),
                ],
                elevate: false,
            })
            .expect("sh stdin null check");
        assert_eq!(null_out.exit_code, 0);
        assert_eq!(null_out.stdout, "EOF");

        let piped_out = runner
            .run_with_stdin(
                &CommandRequest {
                    program: "sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "IFS= read -r line; printf '%s' \"$line\"".to_owned(),
                    ],
                    elevate: false,
                },
                b"n\n",
            )
            .expect("sh stdin pipe check");
        assert_eq!(piped_out.exit_code, 0);
        assert_eq!(piped_out.stdout, "n");
    }

    #[test]
    fn system_runner_stdin_writer_tolerates_broken_pipe() {
        let logs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_logs = Arc::clone(&logs);
        let logged_runner = SystemRunner {
            timeout: Some(Duration::from_secs(2)),
            log_sink: Some(Arc::new(move |_lvl, msg| {
                sink_logs.lock().expect("logs").push(msg.to_owned());
            })),
            ..SystemRunner::default()
        };
        let big_stdin = vec![b'y'; 256 * 1024];
        let bp_out = logged_runner
            .run_with_stdin(
                &CommandRequest {
                    program: "sh".to_owned(),
                    args: vec!["-c".to_owned(), "true".to_owned()],
                    elevate: false,
                },
                &big_stdin,
            )
            .expect("broken pipe child exits cleanly");
        assert_eq!(bp_out.exit_code, 0);
        assert!(
            !logs
                .lock()
                .expect("logs")
                .iter()
                .any(|m| m.contains("child stdin write error"))
        );
    }

    #[test]
    fn finish_child_stdin_writer_handles_errors_disconnect_and_grandchild_timeout() {
        assert!(finish_child_stdin_writer(None).is_ok());
        let (tx_ok, rx_ok) = std::sync::mpsc::sync_channel(1);
        tx_ok.send(Ok(())).unwrap();
        assert!(finish_child_stdin_writer(Some(rx_ok)).is_ok());
        let (tx_err, rx_err) = std::sync::mpsc::sync_channel(1);
        tx_err.send(Err("write failed".to_owned())).unwrap();
        assert!(matches!(
            finish_child_stdin_writer(Some(rx_err)),
            Err(BackendError::Io(m)) if m == "write failed"
        ));
        let (tx_drop, rx_drop) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        drop(tx_drop);
        assert!(matches!(
            finish_child_stdin_writer(Some(rx_drop)),
            Err(BackendError::Io(m)) if m.contains("writer thread failed")
        ));
        let runner = SystemRunner {
            timeout: Some(Duration::from_secs(3)),
            ..SystemRunner::default()
        };
        let big_stdin = vec![b'z'; 256 * 1024];
        let started = Instant::now();
        let out = runner
            .run_with_stdin(
                &CommandRequest {
                    program: "sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "sleep 1 </dev/stdin >/dev/null 2>&1 &".to_owned(),
                    ],
                    elevate: false,
                },
                &big_stdin,
            )
            .expect("grandchild holding stdin must not hang");
        assert_eq!(out.exit_code, 0);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn write_stdin_bytes_distinguishes_broken_pipe_from_io_error() {
        struct FailWriter(ErrorKind);
        impl std::io::Write for FailWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "boom"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let logs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink_logs = Arc::clone(&logs);
        let sink: LogSink = Arc::new(move |_lvl, msg| {
            sink_logs.lock().expect("logs").push(msg.to_owned());
        });
        assert!(write_stdin_bytes(FailWriter(ErrorKind::BrokenPipe), b"x", Some(&sink)).is_ok());
        assert_eq!(logs.lock().expect("logs").len(), 0);
        let err = write_stdin_bytes(FailWriter(ErrorKind::Other), b"x", Some(&sink))
            .expect_err("non-broken-pipe error must propagate");
        assert!(err.contains("child stdin write error"));
        assert!(
            logs.lock()
                .expect("logs")
                .iter()
                .any(|m| m.contains("boom"))
        );
    }
}
