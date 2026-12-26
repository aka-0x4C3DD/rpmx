//! Resource-aware headless task execution scheduler independent of UI toolkits.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{Event, EventEnvelope, PlannedChange, read_v1_stdout};

/// Exclusive resource domain used to serialize conflicting mutations safely.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "target", rename_all = "kebab-case")]
pub enum ResourceLock {
    /// System package managers (`dnf`, `dnf5`, `zypper`, `rpm-ostree`, `transactional-update`,
    /// `flatpak --system`, `tarball --system`, and repo/source mutations).
    NativeSystem,
    /// Unprivileged `flatpak --user` operations and remotes.
    FlatpakUser,
    /// Per-target lock for unprivileged `AppImage` install/remove/update flows.
    AppImageTarget(String),
    /// Per-target lock for tarball install/remove flows.
    TarballTarget(String),
}

/// Twelve-state lifecycle of a scheduled operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    Queued,
    ValidatingPlan,
    AwaitingConfirmation,
    AwaitingAuthorization,
    Running,
    RunningNonInterruptible,
    Cancelling,
    Succeeded,
    RebootRequired,
    Cancelled,
    ElevationDenied,
    Failed,
}

impl TaskState {
    /// Returns `true` when the task has reached a finished state and holds no locks.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::RebootRequired
                | Self::Cancelled
                | Self::ElevationDenied
                | Self::Failed
        )
    }

    /// Returns `true` when the task currently occupies a scheduler worker slot.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::ValidatingPlan
                | Self::AwaitingAuthorization
                | Self::Running
                | Self::RunningNonInterruptible
                | Self::Cancelling
        )
    }
}

/// Opaque identifier returned when submitting a task to [`ExecutionScheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskId(pub u64);

/// Process invocation payload executed by a [`CommandExecutor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

fn rpmx_arg_start(args: &[String]) -> usize {
    if args.first().map(String::as_str) != Some("--host") {
        return 0;
    }
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "--env" | "--directory" | "--forward-fd" | "--expose-fd" | "--env-fd"
        ) {
            if i + 1 < args.len() {
                i += 2;
            } else {
                return 0;
            }
        } else if arg.starts_with('-') {
            i += 1;
        } else if arg == "rpmx" || arg.ends_with("/rpmx") {
            return i + 1;
        } else {
            return 0;
        }
    }
    0
}

fn remove_subcommand_pos(args: &[String]) -> Option<usize> {
    let mut idx = rpmx_arg_start(args);
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--output" {
            idx += 2;
        } else if arg.starts_with("--output=")
            || arg.strip_prefix('-').is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|b| matches!(b, b'y' | b'v'))
            })
            || matches!(
                arg,
                "--yes" | "--dry-run" | "--verbose" | "--user" | "--system" | "--elevated-worker"
            )
        {
            idx += 1;
        } else if arg.starts_with('-') {
            return None;
        } else {
            return (arg == "remove").then_some(idx);
        }
    }
    None
}

fn apply_scope_override(args: &mut Vec<String>, scope: ScopeChoice) {
    let rpmx_start = rpmx_arg_start(args);
    if args.first().map(String::as_str) == Some("--host") && rpmx_start == 0 {
        return;
    }
    let tail_start = args[rpmx_start..]
        .iter()
        .position(|a| a == "--")
        .map_or(args.len(), |offset| rpmx_start + offset);
    let tail = args.split_off(tail_start);
    let mut head: Vec<String> = args
        .drain(rpmx_start..)
        .filter(|a| a != "--user" && a != "--system")
        .collect();
    let flag = match scope {
        ScopeChoice::User => "--user",
        ScopeChoice::System => "--system",
    };
    let insert_rel = head
        .iter()
        .position(|a| a == "--output" || a.starts_with("--output="))
        .map_or(0, |pos| {
            if head[pos].starts_with("--output=") {
                pos + 1
            } else if pos + 1 < head.len() {
                pos + 2
            } else {
                0
            }
        });
    head.insert(insert_rel, flag.to_owned());
    args.extend(head);
    args.extend(tail);
}

fn apply_sha256_override(args: &mut Vec<String>, hex: &str) {
    if crate::source::validate_sha256_hex(hex).is_err() {
        return;
    }
    let mut cleaned = Vec::with_capacity(args.len() + 2);
    {
        let mut iter = args.drain(..);
        while let Some(arg) = iter.next() {
            if arg == "--sha256" {
                let _ = iter.next();
            } else if !arg.starts_with("--sha256=") {
                cleaned.push(arg);
            }
        }
    }
    if let Some(pos) = cleaned.iter().position(|a| a == "install") {
        let insert_at = pos + 1;
        cleaned.splice(
            insert_at..insert_at,
            ["--sha256".to_owned(), hex.to_owned()],
        );
    } else {
        cleaned.push("--sha256".to_owned());
        cleaned.push(hex.to_owned());
    }
    *args = cleaned;
}

fn apply_delete_data_override(args: &mut Vec<String>, delete_data: bool) {
    let Some(pos) = remove_subcommand_pos(args) else {
        return;
    };
    let after_remove = args.split_off(pos + 1);
    let split_idx = after_remove
        .iter()
        .position(|a| a == "--")
        .unwrap_or(after_remove.len());
    let mut iter = after_remove.into_iter();
    let mut flags: Vec<String> = iter.by_ref().take(split_idx).collect();
    let passthrough: Vec<String> = iter.collect();
    if delete_data {
        if !flags
            .iter()
            .any(|a| a == "--delete-data" || a == "--purge-data")
        {
            flags.insert(0, "--delete-data".to_owned());
        }
    } else {
        flags.retain(|a| a != "--delete-data" && a != "--purge-data");
    }
    args.extend(flags);
    args.extend(passthrough);
}

impl CommandInvocation {
    fn apply_overrides(&self, overrides: &ConfirmOverrides, delete_data: bool) -> Self {
        let mut args = self.args.clone();
        if let Some(scope) = overrides.scope {
            apply_scope_override(&mut args, scope);
        }
        if let Some(ref hex) = overrides.sha256 {
            apply_sha256_override(&mut args, hex);
        }
        apply_delete_data_override(&mut args, delete_data);
        Self {
            program: self.program.clone(),
            args,
            env: self.env.clone(),
        }
    }
}

/// User-selected installation scope during confirmation (for `"ask"` scope prompts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeChoice {
    User,
    System,
}

/// Overrides supplied by the caller when confirming an `AwaitingConfirmation` task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmOverrides {
    pub scope: Option<ScopeChoice>,
    pub sha256: Option<String>,
    pub locks: Option<Vec<ResourceLock>>,
    pub requires_elevation: Option<bool>,
}

/// Captured phase-1 `confirm-required` transaction plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmPlan {
    pub action: String,
    pub source: String,
    pub requires_elevation: bool,
    pub reboot_required: bool,
    pub summary: String,
    pub changes: Vec<PlannedChange>,
}

/// Difference computed when pre-commit revalidation drifts from the user-confirmed plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDelta {
    pub added: Vec<PlannedChange>,
    pub removed: Vec<PlannedChange>,
    pub version_changed: Vec<(PlannedChange, PlannedChange)>,
    pub elevation_changed: bool,
    pub reboot_changed: bool,
}

impl PlanDelta {
    /// Computes changes between `original` and `updated`, returning `None` when identical.
    #[must_use]
    pub fn diff(original: &ConfirmPlan, updated: &ConfirmPlan) -> Option<Self> {
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut version_changed = Vec::new();

        for upd in &updated.changes {
            match original.changes.iter().find(|orig| {
                orig.action == upd.action && orig.name == upd.name && orig.source == upd.source
            }) {
                None => added.push(upd.clone()),
                Some(orig) if orig.version != upd.version => {
                    version_changed.push((orig.clone(), upd.clone()));
                }
                Some(_) => {}
            }
        }

        for orig in &original.changes {
            if !updated.changes.iter().any(|upd| {
                upd.action == orig.action && upd.name == orig.name && upd.source == orig.source
            }) {
                removed.push(orig.clone());
            }
        }

        let elevation_changed = original.requires_elevation != updated.requires_elevation;
        let reboot_changed = original.reboot_required != updated.reboot_required;
        let no_change_deltas = added.is_empty() && removed.is_empty() && version_changed.is_empty();
        let same_plan_meta = !elevation_changed
            && !reboot_changed
            && original.action == updated.action
            && original.source == updated.source;

        if no_change_deltas && same_plan_meta {
            None
        } else {
            Some(Self {
                added,
                removed,
                version_changed,
                elevation_changed,
                reboot_changed,
            })
        }
    }
}

/// Task submission specification.
#[derive(Debug, Clone)]
pub struct TaskRequest {
    pub label: String,
    pub locks: Vec<ResourceLock>,
    pub requires_elevation: bool,
    mode: RequestMode,
}

#[derive(Debug, Clone)]
enum RequestMode {
    Direct {
        invoke: CommandInvocation,
    },
    TwoPhase {
        plan: CommandInvocation,
        apply: CommandInvocation,
        revalidate_before_commit: bool,
    },
}

impl TaskRequest {
    /// Submits a single-phase invocation (queries or already-confirmed mutations).
    #[must_use]
    pub fn direct(
        label: String,
        invoke: CommandInvocation,
        locks: Vec<ResourceLock>,
        requires_elevation: bool,
    ) -> Self {
        Self {
            label,
            locks,
            requires_elevation,
            mode: RequestMode::Direct { invoke },
        }
    }

    /// Submits a two-phase plan (`confirm-required`) -> user approval -> apply workflow.
    #[must_use]
    pub fn two_phase(
        label: String,
        plan: CommandInvocation,
        apply: CommandInvocation,
        locks: Vec<ResourceLock>,
        revalidate_before_commit: bool,
    ) -> Self {
        Self {
            label,
            locks,
            requires_elevation: false,
            mode: RequestMode::TwoPhase {
                plan,
                apply,
                revalidate_before_commit,
            },
        }
    }
}

/// Scheduler configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Maximum concurrent non-conflicting unprivileged operations (queries + user-scope mutations).
    pub max_parallel_unprivileged: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_parallel_unprivileged: 4,
        }
    }
}

/// Result of calling [`ExecutionScheduler::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    CancelledImmediately,
    CancellationRequested,
    DeferredNonInterruptible,
    AlreadyTerminal,
}

/// Error returned on invalid scheduler operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulerError {
    UnknownTask(TaskId),
    InvalidState {
        task_id: TaskId,
        expected: TaskState,
        actual: TaskState,
    },
    InvalidOverride(String),
}

/// Events streamed from [`ExecutionScheduler`] to UI or headless subscribers.
#[derive(Debug, Clone)]
pub enum SchedulerEvent {
    TaskSubmitted {
        task_id: TaskId,
        label: String,
    },
    StateChanged {
        task_id: TaskId,
        from: TaskState,
        to: TaskState,
    },
    PlanReady {
        task_id: TaskId,
        plan: ConfirmPlan,
        delta: Option<PlanDelta>,
    },
    Progress {
        task_id: TaskId,
        stage: String,
        message: String,
        percent: Option<f32>,
        cancellable: Option<bool>,
    },
    Item {
        task_id: TaskId,
        kind: String,
        data: Value,
    },
    Warning {
        task_id: TaskId,
        code: String,
        message: String,
    },
    Error {
        task_id: TaskId,
        code: String,
        message: String,
        hint: Option<String>,
    },
    Finished {
        task_id: TaskId,
        state: TaskState,
        exit_code: i32,
        staged: bool,
        reboot_required: bool,
        summary: Option<String>,
    },
}

/// Point-in-time task descriptor returned inside [`SchedulerSnapshot`].
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub label: String,
    pub state: TaskState,
    pub locks: Vec<ResourceLock>,
    pub requires_elevation: bool,
    pub progress_message: Option<String>,
    pub progress_percent: Option<f32>,
    pub cancellable: bool,
}

/// Consistent snapshot of all tasks, held locks, and active Polkit elevation activity.
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulerSnapshot {
    pub tasks: Vec<TaskSnapshot>,
    pub held_locks: BTreeSet<ResourceLock>,
    pub auth_busy: bool,
}

impl SchedulerSnapshot {
    /// Returns `true` when any lock in `candidate` overlaps a currently held lock.
    #[must_use]
    pub fn conflicts_with(&self, candidate: &[ResourceLock]) -> bool {
        candidate.iter().any(|lock| self.held_locks.contains(lock))
    }
}

/// Cooperative cancellation handle valid for the lifetime of a spawned command.
pub trait CancelHandle: Send + Sync {
    /// Requests cooperative cancellation (`SIGTERM` / signal flag).
    fn cancel(&self);
}

/// Running child process / mock command handle managed by [`ExecutionScheduler`].
pub trait RunningCommand: Send {
    /// Returns a thread-safe handle to request cancellation while `wait()` runs.
    fn cancel_handle(&self) -> Arc<dyn CancelHandle>;

    /// Waits for process completion, reaping the child and returning its exit status code.
    ///
    /// # Errors
    /// Returns an error description if waiting or pipe collection fails.
    fn wait(self: Box<Self>) -> Result<i32, String>;
}

/// Spawns `rpmx --output json` invocations (or deterministic mocks in unit tests).
pub trait CommandExecutor: Send + Sync {
    /// Spawns `invocation`, forwarding parsed `v1` NDJSON events to `on_event`.
    ///
    /// # Errors
    /// Returns an error description if the process cannot be spawned.
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String>;
}

/// Default OS subprocess executor for [`ExecutionScheduler`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SubprocessExecutor;

struct SubprocessCancel {
    pid: u32,
    finished: Arc<AtomicBool>,
}

impl CancelHandle for SubprocessCancel {
    fn cancel(&self) {
        if self.finished.load(Ordering::SeqCst) {
            return;
        }
        let pid_str = self.pid.to_string();
        let _ = Command::new("kill")
            .args(["-TERM", &pid_str])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct SubprocessHandle {
    cancel: Arc<SubprocessCancel>,
    child: Child,
    stdout_join: JoinHandle<Option<i32>>,
    stderr_join: JoinHandle<()>,
}

impl RunningCommand for SubprocessHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::clone(&self.cancel) as Arc<dyn CancelHandle>
    }

    fn wait(mut self: Box<Self>) -> Result<i32, String> {
        let status = self
            .child
            .wait()
            .map_err(|e| format!("failed waiting for child process: {e}"))?;
        self.cancel.finished.store(true, Ordering::SeqCst);

        let terminal = self.stdout_join.join().ok().flatten();
        let _ = self.stderr_join.join();
        let code = status.code().unwrap_or(1);
        // Preserve real CLI failures, including early argument errors without NDJSON.
        if matches!(code, 0 | 10) && terminal != Some(code) {
            return Err("Incomplete or inconsistent rpmx v1 event stream. Check the installed state before retrying.".to_owned());
        }
        Ok(code)
    }
}

impl CommandExecutor for SubprocessExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        if invocation.program.trim().is_empty()
            || invocation.program.starts_with('-')
            || invocation.program.chars().any(char::is_control)
        {
            return Err("invalid subprocess executable".to_owned());
        }
        // nosemgrep: AIK_Rust-command-injection
        let mut cmd = Command::new(&invocation.program);
        cmd.args(&invocation.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &invocation.env {
            if k.is_empty() || k.contains('=') || k.contains('\0') {
                return Err(format!(
                    "invalid subprocess environment variable name `{k}`"
                ));
            }
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed spawning `{}`: {e}", invocation.program))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let shared_cb = Arc::new(Mutex::new(on_event));

        let cb_out = Arc::clone(&shared_cb);
        let stdout_join = thread::spawn(move || {
            read_v1_stdout(BufReader::new(stdout?), |env| {
                (lock_unpoisoned(&cb_out))(env);
            })
        });

        let cb_err = Arc::clone(&shared_cb);
        let stderr_join = thread::spawn(move || {
            let Some(pipe) = stderr else {
                return;
            };
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    (lock_unpoisoned(&cb_err))(EventEnvelope::now(Event::Warning {
                        code: "stderr".to_owned(),
                        message: trimmed.to_owned(),
                    }));
                }
                line.clear();
            }
        });

        Ok(Box::new(SubprocessHandle {
            cancel: Arc::new(SubprocessCancel {
                pid,
                finished: Arc::new(AtomicBool::new(false)),
            }),
            child,
            stdout_join,
            stderr_join,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskStep {
    DirectRun,
    InitialPlan,
    RevalidateAndApply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelMode {
    Normal,
    Requested,
    NonInterruptible,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_unpoisoned<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

struct TaskRecord {
    id: TaskId,
    label: String,
    locks: Vec<ResourceLock>,
    requires_elevation: bool,
    state: TaskState,
    step: TaskStep,
    plan_inv: Option<CommandInvocation>,
    apply_inv: CommandInvocation,
    revalidate_before_commit: bool,
    confirmed_plan: Option<ConfirmPlan>,
    active_cancel: Option<Arc<dyn CancelHandle>>,
    cancel_mode: CancelMode,
    progress_message: Option<String>,
    progress_percent: Option<f32>,
}

struct InnerState {
    next_id: u64,
    tasks: HashMap<TaskId, TaskRecord>,
    queue_order: Vec<TaskId>,
    held_locks: HashMap<ResourceLock, TaskId>,
    active_auth: Option<TaskId>,
    active_unprivileged_count: usize,
    max_parallel_unprivileged: usize,
    shutdown: bool,
}

impl InnerState {
    fn set_state(&mut self, id: TaskId, to: TaskState, events_out: &mut Vec<SchedulerEvent>) {
        if let Some(task) = self.tasks.get_mut(&id) {
            let from = task.state;
            if from != to {
                task.state = to;
                events_out.push(SchedulerEvent::StateChanged {
                    task_id: id,
                    from,
                    to,
                });
            }
        }
    }

    fn can_schedule(&self, task: &TaskRecord) -> bool {
        if self.shutdown || task.state != TaskState::Queued {
            return false;
        }
        if task
            .locks
            .iter()
            .any(|lock| self.held_locks.contains_key(lock))
        {
            return false;
        }
        let needs_auth_now = matches!(
            task.step,
            TaskStep::DirectRun | TaskStep::RevalidateAndApply
        ) && task.requires_elevation;
        if needs_auth_now && self.active_auth.is_some() {
            return false;
        }
        if !needs_auth_now && self.active_unprivileged_count >= self.max_parallel_unprivileged {
            return false;
        }
        true
    }

    fn pop_next_ready_grant(&mut self) -> Option<(DispatchGrant, SchedulerEvent)> {
        let idx = self.queue_order.iter().position(|id| {
            self.tasks
                .get(id)
                .is_some_and(|task| self.can_schedule(task))
        })?;
        let id = self.queue_order.remove(idx);
        let task = self.tasks.get_mut(&id)?;
        let locks = task.locks.clone();
        let step = task.step;
        let uses_auth = matches!(step, TaskStep::DirectRun | TaskStep::RevalidateAndApply)
            && task.requires_elevation;
        let next_state = match step {
            TaskStep::InitialPlan => TaskState::ValidatingPlan,
            TaskStep::RevalidateAndApply if task.revalidate_before_commit => {
                TaskState::ValidatingPlan
            }
            _ if uses_auth => TaskState::AwaitingAuthorization,
            _ => TaskState::Running,
        };
        let from = task.state;
        task.state = next_state;
        task.cancel_mode = CancelMode::Normal;
        let grant = DispatchGrant {
            id,
            step,
            locks: locks.clone(),
            uses_auth,
            requires_elevation: task.requires_elevation,
            plan_inv: task.plan_inv.clone(),
            apply_inv: task.apply_inv.clone(),
            revalidate: task.revalidate_before_commit,
            confirmed_plan: task.confirmed_plan.clone(),
        };
        for lock in locks {
            self.held_locks.insert(lock, id);
        }
        if uses_auth {
            self.active_auth = Some(id);
        } else {
            self.active_unprivileged_count += 1;
        }
        Some((
            grant,
            SchedulerEvent::StateChanged {
                task_id: id,
                from,
                to: next_state,
            },
        ))
    }
}

struct SharedEngine {
    inner: Mutex<InnerState>,
    subscribers: Mutex<Vec<mpsc::Sender<SchedulerEvent>>>,
    cv: Condvar,
    executor: Arc<dyn CommandExecutor>,
}

impl SharedEngine {
    fn broadcast(&self, events: Vec<SchedulerEvent>) {
        if events.is_empty() {
            return;
        }
        let mut subs = lock_unpoisoned(&self.subscribers);
        for ev in events {
            subs.retain(|tx| tx.send(ev.clone()).is_ok());
        }
    }

    fn acquire_ready_task(&self) -> Option<DispatchGrant> {
        let mut inner = lock_unpoisoned(&self.inner);
        loop {
            if inner.shutdown {
                return None;
            }
            if let Some((grant, ev)) = inner.pop_next_ready_grant() {
                drop(inner);
                self.broadcast(vec![ev]);
                return Some(grant);
            }
            inner = wait_unpoisoned(&self.cv, inner);
        }
    }
}

struct DispatchGrant {
    id: TaskId,
    step: TaskStep,
    locks: Vec<ResourceLock>,
    uses_auth: bool,
    requires_elevation: bool,
    plan_inv: Option<CommandInvocation>,
    apply_inv: CommandInvocation,
    revalidate: bool,
    confirmed_plan: Option<ConfirmPlan>,
}

struct LeaseGuard {
    engine: Arc<SharedEngine>,
    task_id: TaskId,
    locks: Vec<ResourceLock>,
    uses_auth: bool,
    released: bool,
}

impl LeaseGuard {
    fn release_now(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut inner = lock_unpoisoned(&self.engine.inner);
        for lock in &self.locks {
            if inner.held_locks.get(lock) == Some(&self.task_id) {
                inner.held_locks.remove(lock);
            }
        }
        if self.uses_auth && inner.active_auth == Some(self.task_id) {
            inner.active_auth = None;
        }
        if !self.uses_auth {
            inner.active_unprivileged_count = inner.active_unprivileged_count.saturating_sub(1);
        }
        if let Some(task) = inner.tasks.get_mut(&self.task_id) {
            task.active_cancel = None;
        }
        self.engine.cv.notify_all();
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.release_now();
    }
}

/// Headless concurrency scheduler serializing conflicting resources and single `pkexec` prompts.
pub struct ExecutionScheduler {
    engine: Arc<SharedEngine>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ExecutionScheduler {
    /// Creates and starts a new scheduler backed by `executor`.
    #[must_use]
    pub fn new(executor: Arc<dyn CommandExecutor>, config: SchedulerConfig) -> Self {
        let engine = Arc::new(SharedEngine {
            inner: Mutex::new(InnerState {
                next_id: 1,
                tasks: HashMap::new(),
                queue_order: Vec::new(),
                held_locks: HashMap::new(),
                active_auth: None,
                active_unprivileged_count: 0,
                max_parallel_unprivileged: config.max_parallel_unprivileged.max(1),
                shutdown: false,
            }),
            subscribers: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            executor,
        });
        let workers = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));

        let disp_engine = Arc::clone(&engine);
        let disp_workers = Arc::clone(&workers);
        let dispatcher = thread::spawn(move || {
            while let Some(grant) = disp_engine.acquire_ready_task() {
                let worker_engine = Arc::clone(&disp_engine);
                let handle = thread::spawn(move || run_worker_grant(&worker_engine, grant));
                if let Ok(mut list) = disp_workers.lock() {
                    list.retain(|h| !h.is_finished());
                    list.push(handle);
                }
            }
        });

        Self {
            engine,
            dispatcher: Mutex::new(Some(dispatcher)),
            workers,
        }
    }

    /// Subscribes to real-time [`SchedulerEvent`] notifications.
    #[must_use]
    pub fn subscribe(&self) -> mpsc::Receiver<SchedulerEvent> {
        let (tx, rx) = mpsc::channel();
        lock_unpoisoned(&self.engine.subscribers).push(tx);
        rx
    }

    /// Queues a task and returns its unique [`TaskId`].
    #[must_use]
    pub fn submit(&self, req: TaskRequest) -> TaskId {
        let (id, events) = {
            let mut inner = lock_unpoisoned(&self.engine.inner);
            let id = TaskId(inner.next_id);
            inner.next_id += 1;
            let (step, plan_inv, apply_inv, revalidate_before_commit) = match req.mode {
                RequestMode::Direct { invoke } => (TaskStep::DirectRun, None, invoke, false),
                RequestMode::TwoPhase {
                    plan,
                    apply,
                    revalidate_before_commit,
                } => (
                    TaskStep::InitialPlan,
                    Some(plan),
                    apply,
                    revalidate_before_commit,
                ),
            };
            let label = req.label.clone();
            inner.tasks.insert(
                id,
                TaskRecord {
                    id,
                    label: req.label,
                    locks: req.locks,
                    requires_elevation: req.requires_elevation,
                    state: TaskState::Queued,
                    step,
                    plan_inv,
                    apply_inv,
                    revalidate_before_commit,
                    confirmed_plan: None,
                    active_cancel: None,
                    cancel_mode: CancelMode::Normal,
                    progress_message: None,
                    progress_percent: None,
                },
            );
            inner.queue_order.push(id);
            self.engine.cv.notify_all();
            (
                id,
                vec![SchedulerEvent::TaskSubmitted { task_id: id, label }],
            )
        };
        self.engine.broadcast(events);
        id
    }

    /// Confirms an `AwaitingConfirmation` task, optionally applying scope/`--sha256` overrides.
    ///
    /// # Errors
    /// Returns [`SchedulerError`] if `task_id` does not exist or is not awaiting confirmation.
    pub fn confirm(
        &self,
        task_id: TaskId,
        overrides: &ConfirmOverrides,
    ) -> Result<(), SchedulerError> {
        self.confirm_with_options(task_id, overrides, false)
    }

    /// Confirms an `AwaitingConfirmation` task with optional scope/`--sha256` overrides and `--delete-data`.
    ///
    /// # Errors
    /// Returns [`SchedulerError`] if `task_id` does not exist or is not awaiting confirmation.
    pub fn confirm_with_options(
        &self,
        task_id: TaskId,
        overrides: &ConfirmOverrides,
        delete_data: bool,
    ) -> Result<(), SchedulerError> {
        if let Some(ref hex) = overrides.sha256 {
            crate::source::validate_sha256_hex(hex)
                .map_err(|e| SchedulerError::InvalidOverride(e.to_string()))?;
        }
        let events = {
            let mut inner = lock_unpoisoned(&self.engine.inner);
            let task = inner
                .tasks
                .get_mut(&task_id)
                .ok_or(SchedulerError::UnknownTask(task_id))?;
            if task.state != TaskState::AwaitingConfirmation {
                return Err(SchedulerError::InvalidState {
                    task_id,
                    expected: TaskState::AwaitingConfirmation,
                    actual: task.state,
                });
            }
            if let Some(locks) = overrides.locks.clone() {
                task.locks = locks;
            }
            if let Some(el) = overrides.requires_elevation {
                task.requires_elevation = el;
                if let Some(ref mut plan) = task.confirmed_plan {
                    plan.requires_elevation = el;
                }
            } else if let Some(ref mut plan) = task.confirmed_plan {
                if let Some(scope) = overrides.scope {
                    plan.requires_elevation = scope == ScopeChoice::System;
                }
                task.requires_elevation = plan.requires_elevation;
            }
            if let Some(ref mut p_inv) = task.plan_inv {
                *p_inv = p_inv.apply_overrides(overrides, delete_data);
            }
            task.apply_inv = task.apply_inv.apply_overrides(overrides, delete_data);
            task.step = TaskStep::RevalidateAndApply;
            task.state = TaskState::Queued;
            inner.queue_order.push(task_id);
            self.engine.cv.notify_all();
            vec![SchedulerEvent::StateChanged {
                task_id,
                from: TaskState::AwaitingConfirmation,
                to: TaskState::Queued,
            }]
        };
        self.engine.broadcast(events);
        Ok(())
    }

    /// Cancels a queued, awaiting, or safely-running task, deferring during commit stages.
    ///
    /// # Errors
    /// Returns [`SchedulerError::UnknownTask`] if `task_id` is not registered.
    pub fn cancel(&self, task_id: TaskId) -> Result<CancelOutcome, SchedulerError> {
        let mut cancel_handle: Option<Arc<dyn CancelHandle>> = None;
        let (outcome, events) = {
            let mut inner = lock_unpoisoned(&self.engine.inner);
            let state = inner
                .tasks
                .get(&task_id)
                .ok_or(SchedulerError::UnknownTask(task_id))?
                .state;

            if state.is_terminal() {
                return Ok(CancelOutcome::AlreadyTerminal);
            }
            if matches!(state, TaskState::Queued | TaskState::AwaitingConfirmation) {
                inner.queue_order.retain(|id| *id != task_id);
                let mut ev = Vec::new();
                inner.set_state(task_id, TaskState::Cancelled, &mut ev);
                ev.push(SchedulerEvent::Finished {
                    task_id,
                    state: TaskState::Cancelled,
                    exit_code: 14,
                    staged: false,
                    reboot_required: false,
                    summary: Some("Cancelled before execution".to_owned()),
                });
                (CancelOutcome::CancelledImmediately, ev)
            } else if state == TaskState::RunningNonInterruptible {
                (CancelOutcome::DeferredNonInterruptible, Vec::new())
            } else {
                let mut ev = Vec::new();
                if let Some(task) = inner.tasks.get_mut(&task_id) {
                    task.cancel_mode = CancelMode::Requested;
                    cancel_handle.clone_from(&task.active_cancel);
                }
                if state != TaskState::Cancelling {
                    inner.set_state(task_id, TaskState::Cancelling, &mut ev);
                }
                (CancelOutcome::CancellationRequested, ev)
            }
        };

        self.engine.broadcast(events);
        if let Some(handle) = cancel_handle {
            handle.cancel();
        }
        Ok(outcome)
    }

    /// Captures a consistent snapshot of all tasks, active locks, and Polkit elevation activity.
    #[must_use]
    pub fn snapshot(&self) -> SchedulerSnapshot {
        let inner = lock_unpoisoned(&self.engine.inner);
        let mut tasks: Vec<TaskSnapshot> = inner
            .tasks
            .values()
            .map(|t| TaskSnapshot {
                id: t.id,
                label: t.label.clone(),
                state: t.state,
                locks: t.locks.clone(),
                requires_elevation: t.requires_elevation,
                progress_message: t.progress_message.clone(),
                progress_percent: t.progress_percent,
                cancellable: t.cancel_mode != CancelMode::NonInterruptible
                    && !t.state.is_terminal(),
            })
            .collect();
        tasks.sort_by_key(|t| t.id);
        SchedulerSnapshot {
            tasks,
            held_locks: inner.held_locks.keys().cloned().collect(),
            auth_busy: inner.active_auth.is_some(),
        }
    }
}

impl Drop for ExecutionScheduler {
    fn drop(&mut self) {
        let handles_to_cancel: Vec<Arc<dyn CancelHandle>> = {
            let mut inner = lock_unpoisoned(&self.engine.inner);
            inner.shutdown = true;
            inner.queue_order.clear();
            let mut handles = Vec::new();
            for task in inner.tasks.values_mut() {
                if task.state.is_active() {
                    task.cancel_mode = CancelMode::Requested;
                    if let Some(ref h) = task.active_cancel {
                        handles.push(Arc::clone(h));
                    }
                } else if !task.state.is_terminal() {
                    task.state = TaskState::Cancelled;
                }
            }
            self.engine.cv.notify_all();
            handles
        };

        for handle in handles_to_cancel {
            handle.cancel();
        }
        if let Ok(mut disp) = self.dispatcher.lock()
            && let Some(h) = disp.take()
        {
            let _ = h.join();
        }
        if let Ok(mut workers) = self.workers.lock() {
            for h in workers.drain(..) {
                let _ = h.join();
            }
        }
    }
}

#[derive(Default)]
struct RunCapture {
    plan: Option<ConfirmPlan>,
    staged: bool,
    reboot_required: bool,
    summary: Option<String>,
}

struct ProgressUpdate<'a> {
    task_id: TaskId,
    message: &'a str,
    percent: Option<f32>,
    cancellable: Option<bool>,
    promote_from_auth: bool,
}

fn record_progress_event(
    engine: &SharedEngine,
    update: &ProgressUpdate<'_>,
    out_events: &mut Vec<SchedulerEvent>,
) {
    let mut inner = lock_unpoisoned(&engine.inner);
    let Some(task) = inner.tasks.get_mut(&update.task_id) else {
        return;
    };
    task.progress_message = Some(update.message.to_owned());
    task.progress_percent = update.percent;
    if update.cancellable == Some(false) {
        task.cancel_mode = CancelMode::NonInterruptible;
        if matches!(
            task.state,
            TaskState::AwaitingAuthorization | TaskState::Running | TaskState::Cancelling
        ) {
            inner.set_state(
                update.task_id,
                TaskState::RunningNonInterruptible,
                out_events,
            );
        }
    } else if update.promote_from_auth && task.state == TaskState::AwaitingAuthorization {
        inner.set_state(update.task_id, TaskState::Running, out_events);
    }
}

fn promote_task_from_auth(
    engine: &SharedEngine,
    task_id: TaskId,
    out_events: &mut Vec<SchedulerEvent>,
) {
    let mut inner = lock_unpoisoned(&engine.inner);
    if inner
        .tasks
        .get(&task_id)
        .is_some_and(|t| t.state == TaskState::AwaitingAuthorization)
    {
        inner.set_state(task_id, TaskState::Running, out_events);
    }
}

fn dispatch_envelope(
    eng_ref: &Arc<SharedEngine>,
    cap_ref: &Arc<Mutex<RunCapture>>,
    task_id: TaskId,
    promote_from_auth: bool,
    payload: Event,
) {
    let mut out_events = Vec::new();
    match payload {
        Event::Progress {
            stage,
            message,
            percent,
            cancellable,
        } => {
            record_progress_event(
                eng_ref,
                &ProgressUpdate {
                    task_id,
                    message: &message,
                    percent,
                    cancellable,
                    promote_from_auth,
                },
                &mut out_events,
            );
            out_events.push(SchedulerEvent::Progress {
                task_id,
                stage,
                message,
                percent,
                cancellable,
            });
        }
        Event::ConfirmRequired {
            action,
            source,
            requires_elevation,
            reboot_required,
            summary,
            changes,
        } => {
            if let Ok(mut c) = cap_ref.lock() {
                c.plan = Some(ConfirmPlan {
                    action,
                    source,
                    requires_elevation,
                    reboot_required,
                    summary,
                    changes,
                });
            }
        }
        Event::Item { kind, data } => {
            if promote_from_auth {
                promote_task_from_auth(eng_ref, task_id, &mut out_events);
            }
            out_events.push(SchedulerEvent::Item {
                task_id,
                kind,
                data,
            });
        }
        Event::Warning { code, message } => {
            out_events.push(SchedulerEvent::Warning {
                task_id,
                code,
                message,
            });
        }
        Event::Error {
            code,
            message,
            hint,
        } => {
            out_events.push(SchedulerEvent::Error {
                task_id,
                code,
                message,
                hint,
            });
        }
        Event::Done {
            staged,
            reboot_required,
            summary,
            ..
        } => {
            if let Ok(mut c) = cap_ref.lock() {
                c.staged = staged;
                c.reboot_required = reboot_required;
                if summary.is_some() {
                    c.summary = summary;
                }
            }
        }
        Event::Start { .. } => {}
    }
    eng_ref.broadcast(out_events);
}

fn build_event_callback(
    engine: &Arc<SharedEngine>,
    capture: &Arc<Mutex<RunCapture>>,
    task_id: TaskId,
    promote_from_auth_on_progress: bool,
) -> Box<dyn FnMut(EventEnvelope) + Send> {
    let cap_ref = Arc::clone(capture);
    let eng_ref = Arc::clone(engine);

    Box::new(move |env: EventEnvelope| {
        dispatch_envelope(
            &eng_ref,
            &cap_ref,
            task_id,
            promote_from_auth_on_progress,
            env.payload,
        );
    })
}

fn execute_invocation(
    engine: &Arc<SharedEngine>,
    task_id: TaskId,
    inv: &CommandInvocation,
    promote_from_auth_on_progress: bool,
) -> Result<(i32, RunCapture), String> {
    let capture = Arc::new(Mutex::new(RunCapture::default()));
    let on_event = build_event_callback(engine, &capture, task_id, promote_from_auth_on_progress);

    let running = engine.executor.spawn(inv, on_event)?;
    let cancel_handle = running.cancel_handle();
    let abort_early = {
        let mut inner = lock_unpoisoned(&engine.inner);
        if let Some(task) = inner.tasks.get_mut(&task_id) {
            let cancel_now = task.cancel_mode == CancelMode::Requested;
            task.active_cancel = Some(Arc::clone(&cancel_handle));
            cancel_now
        } else {
            false
        }
    };
    if abort_early {
        cancel_handle.cancel();
    }

    let exit_code = running.wait();

    {
        let mut inner = lock_unpoisoned(&engine.inner);
        if let Some(task) = inner.tasks.get_mut(&task_id) {
            task.active_cancel = None;
        }
    }

    let captured = capture
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default();
    Ok((exit_code?, captured))
}

struct TerminalOutcome {
    task_id: TaskId,
    exit_code: i32,
    capture: RunCapture,
    err_msg: Option<String>,
}

impl TerminalOutcome {
    fn from_result(task_id: TaskId, res: Result<(i32, RunCapture), String>) -> Self {
        match res {
            Ok((exit_code, capture)) => Self {
                task_id,
                exit_code,
                capture,
                err_msg: None,
            },
            Err(err) => Self {
                task_id,
                exit_code: 1,
                capture: RunCapture::default(),
                err_msg: Some(err),
            },
        }
    }
}

const fn resolve_terminal_task_state(
    cancelled_before_commit: bool,
    exit_code: i32,
    has_err: bool,
    reboot_required: bool,
) -> TaskState {
    if has_err {
        return if cancelled_before_commit {
            TaskState::Cancelled
        } else {
            TaskState::Failed
        };
    }
    if cancelled_before_commit || exit_code == 14 {
        return TaskState::Cancelled;
    }
    if exit_code == 12 {
        return TaskState::ElevationDenied;
    }
    if exit_code == 0 {
        return if reboot_required {
            TaskState::RebootRequired
        } else {
            TaskState::Succeeded
        };
    }
    TaskState::Failed
}

fn finalize_terminal(engine: &Arc<SharedEngine>, lease: &mut LeaseGuard, outcome: TerminalOutcome) {
    let mut events = Vec::new();
    {
        let mut inner = lock_unpoisoned(&engine.inner);
        let cancelled_before_commit = inner
            .tasks
            .get(&outcome.task_id)
            .is_some_and(|t| t.cancel_mode == CancelMode::Requested);
        let state = resolve_terminal_task_state(
            cancelled_before_commit,
            outcome.exit_code,
            outcome.err_msg.is_some(),
            outcome.capture.reboot_required,
        );
        if let Some(msg) = outcome.err_msg {
            events.push(SchedulerEvent::Error {
                task_id: outcome.task_id,
                code: "execution_error".to_owned(),
                message: msg,
                hint: None,
            });
        }
        inner.set_state(outcome.task_id, state, &mut events);
        events.push(SchedulerEvent::Finished {
            task_id: outcome.task_id,
            state,
            exit_code: outcome.exit_code,
            staged: outcome.capture.staged,
            reboot_required: outcome.capture.reboot_required,
            summary: outcome.capture.summary,
        });
    }
    lease.release_now();
    engine.broadcast(events);
}

fn pause_for_confirmation(
    engine: &Arc<SharedEngine>,
    lease: &mut LeaseGuard,
    task_id: TaskId,
    plan: ConfirmPlan,
    delta: Option<PlanDelta>,
) {
    let mut events = Vec::new();
    {
        let mut inner = lock_unpoisoned(&engine.inner);
        if let Some(task) = inner.tasks.get_mut(&task_id) {
            task.confirmed_plan = Some(plan.clone());
            task.requires_elevation = plan.requires_elevation;
        }
        inner.set_state(task_id, TaskState::AwaitingConfirmation, &mut events);
        events.push(SchedulerEvent::PlanReady {
            task_id,
            plan,
            delta,
        });
    }
    lease.release_now();
    engine.broadcast(events);
}

fn execute_plan(
    engine: &Arc<SharedEngine>,
    task_id: TaskId,
    invocation: &CommandInvocation,
) -> Result<(i32, RunCapture), String> {
    let (code, capture) = execute_invocation(engine, task_id, invocation, false)?;
    if code == 0 || (code == 10 && capture.plan.is_none()) {
        return Err("The package manager did not return a confirmation plan.".to_owned());
    }
    Ok((code, capture))
}

fn revalidate_before_apply(
    engine: &Arc<SharedEngine>,
    lease: &mut LeaseGuard,
    grant: &DispatchGrant,
) -> bool {
    let Some(ref plan_inv) = grant.plan_inv else {
        return true;
    };
    match execute_plan(engine, grant.id, plan_inv) {
        Ok((
            10,
            RunCapture {
                plan: Some(fresh_plan),
                ..
            },
        )) => {
            let delta = grant
                .confirmed_plan
                .as_ref()
                .and_then(|orig| PlanDelta::diff(orig, &fresh_plan));
            if delta.is_some() {
                pause_for_confirmation(engine, lease, grant.id, fresh_plan, delta);
                return false;
            }
            let next_state = if grant.requires_elevation {
                TaskState::AwaitingAuthorization
            } else {
                TaskState::Running
            };
            let mut ev = Vec::new();
            lock_unpoisoned(&engine.inner).set_state(grant.id, next_state, &mut ev);
            engine.broadcast(ev);
            true
        }
        Ok((code, cap)) => {
            finalize_terminal(
                engine,
                lease,
                TerminalOutcome::from_result(grant.id, Ok((code, cap))),
            );
            false
        }
        Err(e) => {
            finalize_terminal(
                engine,
                lease,
                TerminalOutcome::from_result(grant.id, Err(e)),
            );
            false
        }
    }
}

fn run_worker_grant(engine: &Arc<SharedEngine>, grant: DispatchGrant) {
    let task_id = grant.id;
    let mut lease = LeaseGuard {
        engine: Arc::clone(engine),
        task_id,
        locks: grant.locks.clone(),
        uses_auth: grant.uses_auth,
        released: false,
    };

    match grant.step {
        TaskStep::DirectRun => {
            let res = execute_invocation(engine, task_id, &grant.apply_inv, true);
            finalize_terminal(
                engine,
                &mut lease,
                TerminalOutcome::from_result(task_id, res),
            );
        }
        TaskStep::InitialPlan => {
            let Some(plan_inv) = grant.plan_inv else {
                finalize_terminal(
                    engine,
                    &mut lease,
                    TerminalOutcome::from_result(
                        task_id,
                        Err("missing plan invocation".to_owned()),
                    ),
                );
                return;
            };
            match execute_plan(engine, task_id, &plan_inv) {
                Ok((
                    10,
                    RunCapture {
                        plan: Some(plan), ..
                    },
                )) => {
                    pause_for_confirmation(engine, &mut lease, task_id, plan, None);
                }
                other => {
                    finalize_terminal(
                        engine,
                        &mut lease,
                        TerminalOutcome::from_result(task_id, other),
                    );
                }
            }
        }
        TaskStep::RevalidateAndApply => {
            if grant.revalidate && !revalidate_before_apply(engine, &mut lease, &grant) {
                return;
            }
            let res = execute_invocation(engine, task_id, &grant.apply_inv, true);
            finalize_terminal(
                engine,
                &mut lease,
                TerminalOutcome::from_result(task_id, res),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_overrides_appends_delete_data_only_on_remove_and_is_idempotent() {
        let base = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "rpmx".to_owned(),
                "--output".to_owned(),
                "json".to_owned(),
                "--yes".to_owned(),
                "remove".to_owned(),
                "--from".to_owned(),
                "flatpak".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let once = base.apply_overrides(&ConfirmOverrides::default(), true);
        let pos = once
            .args
            .iter()
            .position(|a| a == "remove")
            .expect("remove subcommand");
        assert_eq!(
            once.args.get(pos + 1).map(String::as_str),
            Some("--delete-data")
        );

        let twice = once.apply_overrides(&ConfirmOverrides::default(), true);
        assert_eq!(
            twice.args.iter().filter(|a| *a == "--delete-data").count(),
            1,
            "must not duplicate --delete-data: {:?}",
            twice.args
        );

        let sources_remove = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "sources".to_owned(),
                "remove".to_owned(),
                "--from".to_owned(),
                "copr".to_owned(),
                "foo/bar".to_owned(),
            ],
            env: Vec::new(),
        }
        .apply_overrides(&ConfirmOverrides::default(), true);
        assert!(
            !sources_remove.args.iter().any(|a| a == "--delete-data"),
            "must never insert --delete-data on `sources remove`: {:?}",
            sources_remove.args
        );

        let install = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "install".to_owned(),
                "ripgrep".to_owned(),
            ],
            env: Vec::new(),
        }
        .apply_overrides(&ConfirmOverrides::default(), true);
        assert!(!install.args.iter().any(|a| a == "--delete-data"));
    }

    #[test]
    fn apply_overrides_strips_delete_data_before_double_dash_and_handles_host_env_wrapper() {
        let base = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "remove".to_owned(),
                "--from".to_owned(),
                "flatpak".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let with_flag = base.apply_overrides(&ConfirmOverrides::default(), true);
        assert!(with_flag.args.iter().any(|a| a == "--delete-data"));

        let stripped = with_flag.apply_overrides(&ConfirmOverrides::default(), false);
        assert!(
            !stripped.args.iter().any(|a| a == "--delete-data"),
            "apply_overrides(..., false) must strip --delete-data: {:?}",
            stripped.args
        );

        let multi = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "remove".to_owned(),
                "--delete-data".to_owned(),
                "--from".to_owned(),
                "flatpak".to_owned(),
                "--delete-data".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        }
        .apply_overrides(&ConfirmOverrides::default(), false);
        assert!(
            !multi.args.iter().any(|a| a == "--delete-data"),
            "all --delete-data flags before `--` must be stripped: {:?}",
            multi.args
        );

        let double_dash = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "remove".to_owned(),
                "--".to_owned(),
                "--delete-data".to_owned(),
            ],
            env: Vec::new(),
        };
        let dd_false = double_dash.apply_overrides(&ConfirmOverrides::default(), false);
        assert_eq!(
            dd_false.args,
            vec!["--output", "json", "remove", "--", "--delete-data"],
            "positional `--delete-data` after `--` must be preserved when false"
        );
        let dd_true = double_dash.apply_overrides(&ConfirmOverrides::default(), true);
        assert_eq!(
            dd_true.args,
            vec![
                "--output",
                "json",
                "remove",
                "--delete-data",
                "--",
                "--delete-data"
            ],
            "flag `--delete-data` must be inserted before `--` when true"
        );

        let host_env_args = [
            "--host".to_owned(),
            "--env=RPMX_CONFIG=/tmp/c.toml".to_owned(),
            "rpmx".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
            "remove".to_owned(),
            "--from".to_owned(),
            "flatpak".to_owned(),
            "org.example.App".to_owned(),
        ];
        assert_eq!(remove_subcommand_pos(&host_env_args), Some(5));
        let host_env_inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: host_env_args.to_vec(),
            env: Vec::new(),
        }
        .apply_overrides(&ConfirmOverrides::default(), true);
        assert_eq!(
            host_env_inv.args.get(6).map(String::as_str),
            Some("--delete-data"),
            "expected --delete-data after `remove` under flatpak-spawn --host --env=...: {:?}",
            host_env_inv.args
        );
    }

    #[test]
    fn apply_overrides_scope_places_user_after_rpmx_with_equals_output_under_host_env() {
        let inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--env=RPMX_CONFIG=/tmp/c.toml".to_owned(),
                "rpmx".to_owned(),
                "--output=json".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let overrides = ConfirmOverrides {
            scope: Some(ScopeChoice::User),
            ..Default::default()
        };
        let updated = inv.apply_overrides(&overrides, true);
        assert_eq!(
            updated.args,
            vec![
                "--host",
                "--env=RPMX_CONFIG=/tmp/c.toml",
                "rpmx",
                "--output=json",
                "--user",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );
    }

    #[test]
    fn apply_overrides_scope_places_user_after_rpmx_without_output_under_host_env() {
        let inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--env=RPMX_CONFIG=/tmp/c.toml".to_owned(),
                "rpmx".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let overrides = ConfirmOverrides {
            scope: Some(ScopeChoice::User),
            ..Default::default()
        };
        let updated = inv.apply_overrides(&overrides, true);
        assert_eq!(
            updated.args,
            vec![
                "--host",
                "--env=RPMX_CONFIG=/tmp/c.toml",
                "rpmx",
                "--user",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );
    }

    #[test]
    fn remove_subcommand_pos_ignores_host_wrapper_flag_ending_in_rpmx() {
        let inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--env=PATH=/usr/bin/rpmx".to_owned(),
                "rpmx".to_owned(),
                "--output".to_owned(),
                "json".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let overrides = ConfirmOverrides {
            scope: Some(ScopeChoice::User),
            ..Default::default()
        };
        let updated = inv.apply_overrides(&overrides, true);
        assert_eq!(
            updated.args,
            vec![
                "--host",
                "--env=PATH=/usr/bin/rpmx",
                "rpmx",
                "--output",
                "json",
                "--user",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );

        let purge_inv = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "remove".to_owned(),
                "--purge-data".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let kept_purge = purge_inv.apply_overrides(&ConfirmOverrides::default(), true);
        assert_eq!(
            kept_purge.args,
            vec![
                "--output",
                "json",
                "remove",
                "--purge-data",
                "org.example.App"
            ]
        );
        let stripped_purge = purge_inv.apply_overrides(&ConfirmOverrides::default(), false);
        assert_eq!(
            stripped_purge.args,
            vec!["--output", "json", "remove", "org.example.App"]
        );
    }

    #[test]
    fn apply_overrides_handles_combined_short_flags_and_preserves_scope_flags_after_double_dash() {
        for cluster in ["-yv", "-vy"] {
            let inv = CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec![
                    "--output".to_owned(),
                    "json".to_owned(),
                    cluster.to_owned(),
                    "remove".to_owned(),
                    "org.example.App".to_owned(),
                ],
                env: Vec::new(),
            };
            let updated = inv.apply_overrides(&ConfirmOverrides::default(), true);
            assert_eq!(
                updated.args,
                vec![
                    "--output",
                    "json",
                    cluster,
                    "remove",
                    "--delete-data",
                    "org.example.App",
                ]
            );
        }

        let inv_double_dash_user = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "--yes".to_owned(),
                "remove".to_owned(),
                "--".to_owned(),
                "--user".to_owned(),
            ],
            env: Vec::new(),
        };
        let updated_sys = inv_double_dash_user.apply_overrides(
            &ConfirmOverrides {
                scope: Some(ScopeChoice::System),
                ..Default::default()
            },
            false,
        );
        assert_eq!(
            updated_sys.args,
            vec![
                "--output", "json", "--system", "--yes", "remove", "--", "--user",
            ]
        );

        let inv_double_dash_system = CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec![
                "--output".to_owned(),
                "json".to_owned(),
                "--user".to_owned(),
                "remove".to_owned(),
                "--".to_owned(),
                "--system".to_owned(),
            ],
            env: Vec::new(),
        };
        let updated_user = inv_double_dash_system.apply_overrides(
            &ConfirmOverrides {
                scope: Some(ScopeChoice::User),
                ..Default::default()
            },
            false,
        );
        assert_eq!(
            updated_user.args,
            vec!["--output", "json", "--user", "remove", "--", "--system"]
        );
    }

    #[test]
    fn apply_overrides_handles_two_token_host_wrapper_with_equals_output() {
        let inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--env".to_owned(),
                "RPMX_CONFIG=/tmp/c.toml".to_owned(),
                "rpmx".to_owned(),
                "--output=json".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let updated = inv.apply_overrides(
            &ConfirmOverrides {
                scope: Some(ScopeChoice::User),
                ..Default::default()
            },
            true,
        );
        assert_eq!(
            updated.args,
            vec![
                "--host",
                "--env",
                "RPMX_CONFIG=/tmp/c.toml",
                "rpmx",
                "--output=json",
                "--user",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );
    }

    #[test]
    fn apply_overrides_handles_two_token_host_wrapper_without_output() {
        let inv = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--env".to_owned(),
                "RPMX_CONFIG=/tmp/c.toml".to_owned(),
                "rpmx".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        let updated = inv.apply_overrides(
            &ConfirmOverrides {
                scope: Some(ScopeChoice::User),
                ..Default::default()
            },
            true,
        );
        assert_eq!(
            updated.args,
            vec![
                "--host",
                "--env",
                "RPMX_CONFIG=/tmp/c.toml",
                "rpmx",
                "--user",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );
    }

    #[test]
    fn apply_overrides_skips_scope_and_delete_data_when_host_wrapper_lacks_rpmx() {
        for pkg in ["org.example.App", "rpmx"] {
            let inv = CommandInvocation {
                program: "flatpak-spawn".to_owned(),
                args: vec![
                    "--host".to_owned(),
                    "--env=RPMX_CONFIG=/tmp/c.toml".to_owned(),
                    "remove".to_owned(),
                    pkg.to_owned(),
                ],
                env: Vec::new(),
            };
            let updated = inv.apply_overrides(
                &ConfirmOverrides {
                    scope: Some(ScopeChoice::User),
                    ..Default::default()
                },
                true,
            );
            assert_eq!(
                updated.args,
                vec!["--host", "--env=RPMX_CONFIG=/tmp/c.toml", "remove", pkg]
            );
        }

        let truncated_env = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec!["--host".to_owned(), "--env".to_owned()],
            env: Vec::new(),
        };
        assert_eq!(
            truncated_env
                .apply_overrides(
                    &ConfirmOverrides {
                        scope: Some(ScopeChoice::User),
                        ..Default::default()
                    },
                    true,
                )
                .args,
            vec!["--host", "--env"]
        );

        let with_dir = CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "--directory".to_owned(),
                "/tmp".to_owned(),
                "rpmx".to_owned(),
                "remove".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        };
        assert_eq!(
            with_dir
                .apply_overrides(
                    &ConfirmOverrides {
                        scope: Some(ScopeChoice::System),
                        ..Default::default()
                    },
                    true,
                )
                .args,
            vec![
                "--host",
                "--directory",
                "/tmp",
                "rpmx",
                "--system",
                "remove",
                "--delete-data",
                "org.example.App",
            ]
        );
    }

    struct NoopCancel;
    impl CancelHandle for NoopCancel {
        fn cancel(&self) {}
    }

    struct StaticExitHandle(i32);
    impl RunningCommand for StaticExitHandle {
        fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
            Arc::new(NoopCancel)
        }
        fn wait(self: Box<Self>) -> Result<i32, String> {
            Ok(self.0)
        }
    }

    struct ScopeEscalatingExecutor;
    impl CommandExecutor for ScopeEscalatingExecutor {
        fn spawn(
            &self,
            invocation: &CommandInvocation,
            mut on_event: Box<dyn FnMut(EventEnvelope) + Send>,
        ) -> Result<Box<dyn RunningCommand>, String> {
            let is_system = invocation.args.iter().any(|a| a == "--system");
            let is_yes = invocation.args.iter().any(|a| a == "--yes");
            if is_yes {
                on_event(EventEnvelope::now(Event::Done {
                    ok: true,
                    exit_code: 0,
                    staged: false,
                    reboot_required: false,
                    summary: Some("Installed".to_owned()),
                }));
                return Ok(Box::new(StaticExitHandle(0)));
            }
            on_event(EventEnvelope::now(Event::ConfirmRequired {
                action: "install".to_owned(),
                source: "tarball".to_owned(),
                requires_elevation: is_system,
                reboot_required: false,
                summary: "Install demo.tar.gz".to_owned(),
                changes: vec![PlannedChange {
                    action: "install".to_owned(),
                    name: "demo".to_owned(),
                    version: Some("1.0".to_owned()),
                    source: "tarball".to_owned(),
                }],
            }));
            on_event(EventEnvelope::now(Event::Done {
                ok: true,
                exit_code: 10,
                staged: false,
                reboot_required: false,
                summary: None,
            }));
            Ok(Box::new(StaticExitHandle(10)))
        }
    }

    fn two_phase_demo_install_request() -> TaskRequest {
        TaskRequest::two_phase(
            "Install demo".to_owned(),
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec![
                    "--output".into(),
                    "json".into(),
                    "install".into(),
                    "demo.tar.gz".into(),
                ],
                env: Vec::new(),
            },
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec![
                    "--output".into(),
                    "json".into(),
                    "--yes".into(),
                    "install".into(),
                    "demo.tar.gz".into(),
                ],
                env: Vec::new(),
            },
            vec![ResourceLock::TarballTarget("demo".to_owned())],
            true,
        )
    }

    #[test]
    fn confirm_with_explicit_elevation_override_syncs_confirmed_plan_without_reprompt() {
        let sched = ExecutionScheduler::new(
            Arc::new(ScopeEscalatingExecutor),
            SchedulerConfig::default(),
        );
        let rx = sched.subscribe();
        let id = sched.submit(two_phase_demo_install_request());
        let mut saw_first_confirm = false;
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(2)) {
            if matches!(ev, SchedulerEvent::PlanReady { task_id, .. } if task_id == id) {
                saw_first_confirm = true;
                break;
            }
        }
        assert!(saw_first_confirm, "expected initial PlanReady");

        sched
            .confirm(
                id,
                &ConfirmOverrides {
                    scope: Some(ScopeChoice::System),
                    sha256: None,
                    locks: Some(vec![
                        ResourceLock::NativeSystem,
                        ResourceLock::TarballTarget("demo".to_owned()),
                    ]),
                    requires_elevation: Some(true),
                },
            )
            .expect("confirm with System scope override");

        let mut finished_ok = false;
        while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_secs(2)) {
            assert!(
                !matches!(ev, SchedulerEvent::PlanReady { task_id, delta: Some(_), .. } if task_id == id),
                "unexpected duplicate PlanDelta reprompt after explicit System scope confirmation: {ev:?}"
            );
            if matches!(ev, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if task_id == id)
            {
                finished_ok = true;
                break;
            }
        }
        assert!(
            finished_ok,
            "expected task to complete without duplicate reprompt"
        );
    }

    #[test]
    fn confirm_with_options_rejects_invalid_sha256_override() {
        struct NoopExec;
        impl CommandExecutor for NoopExec {
            fn spawn(
                &self,
                _invocation: &CommandInvocation,
                _on_event: Box<dyn FnMut(EventEnvelope) + Send>,
            ) -> Result<Box<dyn RunningCommand>, String> {
                Err("unexpected spawn".to_owned())
            }
        }
        let sched = ExecutionScheduler::new(Arc::new(NoopExec), SchedulerConfig::default());
        let id = sched.submit(TaskRequest::direct(
            "noop".to_owned(),
            CommandInvocation {
                program: "rpmx".to_owned(),
                args: vec!["detect".to_owned()],
                env: Vec::new(),
            },
            Vec::new(),
            false,
        ));
        let err = sched
            .confirm_with_options(
                id,
                &ConfirmOverrides {
                    sha256: Some("--system".to_owned()),
                    ..Default::default()
                },
                false,
            )
            .expect_err("non-hex --sha256 override must be rejected");
        assert!(matches!(err, SchedulerError::InvalidOverride(_)), "{err:?}");
    }

    #[test]
    fn subprocess_executor_rejects_invalid_program_and_env_keys() {
        let exec = SubprocessExecutor;
        let noop_cb = || Box::new(|_ev: EventEnvelope| {}) as Box<dyn FnMut(EventEnvelope) + Send>;

        for bad_program in ["   ", "-bad", "rpmx\nbad"] {
            let res = exec.spawn(
                &CommandInvocation {
                    program: bad_program.to_owned(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                noop_cb(),
            );
            assert!(
                matches!(res, Err(ref msg) if msg == "invalid subprocess executable"),
                "expected invalid program rejection for {bad_program:?}, got {}",
                match res {
                    Ok(_) => "Ok(running)".to_owned(),
                    Err(e) => e,
                }
            );
        }

        for bad_key in ["", "BAD=KEY", "BAD\0KEY"] {
            let res = exec.spawn(
                &CommandInvocation {
                    program: "/bin/true".to_owned(),
                    args: Vec::new(),
                    env: vec![(bad_key.to_owned(), "1".to_owned())],
                },
                noop_cb(),
            );
            assert!(
                matches!(res, Err(ref msg) if msg.contains("invalid subprocess environment variable name")),
                "expected invalid env key rejection for {bad_key:?}"
            );
        }
    }

    #[test]
    fn invocation_overrides_cover_scope_positions_sha256_variants_and_delete_data() {
        let mut scope_args = vec![
            "--output".to_owned(),
            "json".to_owned(),
            "--user".to_owned(),
            "install".to_owned(),
            "pkg".to_owned(),
            "--".to_owned(),
            "--user".to_owned(),
        ];
        apply_scope_override(&mut scope_args, ScopeChoice::System);
        assert_eq!(
            scope_args,
            vec![
                "--output", "json", "--system", "install", "pkg", "--", "--user"
            ]
        );
    }

    #[test]
    fn scope_override_handles_host_wrapper_equals_and_dangling_output_flag() {
        let mut host_scope = vec![
            "--host".to_owned(),
            "rpmx".to_owned(),
            "--verbose".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
            "install".to_owned(),
            "pkg".to_owned(),
            "--".to_owned(),
            "--user".to_owned(),
        ];
        apply_scope_override(&mut host_scope, ScopeChoice::System);
        assert_eq!(
            host_scope,
            vec![
                "--host",
                "rpmx",
                "--verbose",
                "--output",
                "json",
                "--system",
                "install",
                "pkg",
                "--",
                "--user",
            ]
        );

        let mut eq_out = vec![
            "--verbose".to_owned(),
            "--output=json".to_owned(),
            "install".to_owned(),
            "pkg".to_owned(),
        ];
        apply_scope_override(&mut eq_out, ScopeChoice::User);
        assert_eq!(
            eq_out,
            vec!["--verbose", "--output=json", "--user", "install", "pkg"]
        );

        let mut dangling_out = vec!["--output".to_owned()];
        apply_scope_override(&mut dangling_out, ScopeChoice::User);
        assert_eq!(dangling_out, vec!["--user", "--output"]);
    }

    #[test]
    fn sha256_and_delete_data_overrides_cover_multi_flag_positions() {
        let valid_hex = "a".repeat(64);
        let mut sha_args = vec![
            "--output".to_owned(),
            "json".to_owned(),
            "install".to_owned(),
            "--sha256".to_owned(),
            "b".repeat(64),
            "--sha256=ccc".to_owned(),
            "pkg".to_owned(),
        ];
        apply_sha256_override(&mut sha_args, "invalid");
        assert_eq!(sha_args.len(), 7);
        apply_sha256_override(&mut sha_args, &valid_hex);
        assert_eq!(
            sha_args,
            vec!["--output", "json", "install", "--sha256", &valid_hex, "pkg"]
        );

        let mut no_install_sha = vec!["upgrade".to_owned()];
        apply_sha256_override(&mut no_install_sha, &valid_hex);
        assert_eq!(no_install_sha, vec!["upgrade", "--sha256", &valid_hex]);
    }

    #[test]
    fn delete_data_override_covers_multi_flag_and_double_dash_positions() {
        let mut del_args = vec![
            "--output".to_owned(),
            "json".to_owned(),
            "remove".to_owned(),
            "--purge-data".to_owned(),
            "app".to_owned(),
            "--".to_owned(),
            "--delete-data".to_owned(),
        ];
        apply_delete_data_override(&mut del_args, true);
        assert_eq!(del_args.len(), 7);
        apply_delete_data_override(&mut del_args, false);
        assert_eq!(
            del_args,
            vec!["--output", "json", "remove", "app", "--", "--delete-data"]
        );

        let mut insert_del = vec![
            "--output".to_owned(),
            "json".to_owned(),
            "remove".to_owned(),
            "app".to_owned(),
        ];
        apply_delete_data_override(&mut insert_del, true);
        assert_eq!(
            insert_del,
            vec!["--output", "json", "remove", "--delete-data", "app"]
        );
    }

    fn make_test_scheduler_engine(state: TaskState) -> Arc<SharedEngine> {
        let mut tasks = HashMap::new();
        tasks.insert(
            TaskId(1),
            TaskRecord {
                id: TaskId(1),
                label: "t".to_owned(),
                locks: Vec::new(),
                requires_elevation: false,
                state,
                step: TaskStep::DirectRun,
                plan_inv: None,
                apply_inv: CommandInvocation {
                    program: "true".to_owned(),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                revalidate_before_commit: false,
                confirmed_plan: None,
                active_cancel: None,
                cancel_mode: CancelMode::Normal,
                progress_message: None,
                progress_percent: None,
            },
        );
        Arc::new(SharedEngine {
            inner: Mutex::new(InnerState {
                next_id: 2,
                tasks,
                queue_order: Vec::new(),
                held_locks: HashMap::new(),
                active_auth: None,
                active_unprivileged_count: 0,
                max_parallel_unprivileged: 1,
                shutdown: true,
            }),
            subscribers: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            executor: Arc::new(SubprocessExecutor),
        })
    }

    #[test]
    fn record_progress_and_promote_cover_auth_and_queued_edges() {
        let engine = make_test_scheduler_engine(TaskState::AwaitingAuthorization);
        let mut ev = Vec::new();
        record_progress_event(
            &engine,
            &ProgressUpdate {
                task_id: TaskId(1),
                message: "auth",
                percent: Some(10.0),
                cancellable: Some(true),
                promote_from_auth: false,
            },
            &mut ev,
        );
        {
            let guard = lock_unpoisoned(&engine.inner);
            let rec = guard.tasks.get(&TaskId(1)).unwrap();
            assert_eq!(rec.state, TaskState::AwaitingAuthorization);
            assert_eq!(rec.progress_message.as_deref(), Some("auth"));
            assert_eq!(rec.progress_percent, Some(10.0));
        }

        record_progress_event(
            &engine,
            &ProgressUpdate {
                task_id: TaskId(1),
                message: "run",
                percent: Some(25.0),
                cancellable: None,
                promote_from_auth: true,
            },
            &mut ev,
        );
        assert_eq!(
            lock_unpoisoned(&engine.inner)
                .tasks
                .get(&TaskId(1))
                .unwrap()
                .state,
            TaskState::Running
        );
    }

    #[test]
    fn record_progress_does_not_promote_queued_task() {
        let engine = make_test_scheduler_engine(TaskState::Queued);
        let mut ev = Vec::new();
        record_progress_event(
            &engine,
            &ProgressUpdate {
                task_id: TaskId(1),
                message: "queued",
                percent: None,
                cancellable: None,
                promote_from_auth: true,
            },
            &mut ev,
        );
        assert_eq!(
            lock_unpoisoned(&engine.inner)
                .tasks
                .get(&TaskId(1))
                .unwrap()
                .state,
            TaskState::Queued
        );
    }

    #[test]
    fn record_progress_non_interruptible_and_resolve_terminal_state_edges() {
        let engine = make_test_scheduler_engine(TaskState::Running);
        let mut ev = Vec::new();
        record_progress_event(
            &engine,
            &ProgressUpdate {
                task_id: TaskId(1),
                message: "commit",
                percent: Some(90.0),
                cancellable: Some(false),
                promote_from_auth: false,
            },
            &mut ev,
        );
        {
            let guard = lock_unpoisoned(&engine.inner);
            let rec = guard.tasks.get(&TaskId(1)).unwrap();
            assert_eq!(rec.state, TaskState::RunningNonInterruptible);
            assert_eq!(rec.cancel_mode, CancelMode::NonInterruptible);
        }

        assert_eq!(
            resolve_terminal_task_state(true, 0, false, false),
            TaskState::Cancelled
        );
        assert_eq!(
            resolve_terminal_task_state(false, 14, false, false),
            TaskState::Cancelled
        );
        assert_eq!(
            resolve_terminal_task_state(false, 0, false, false),
            TaskState::Succeeded
        );
    }

    fn make_queue_task(
        id: u64,
        step: TaskStep,
        requires_elevation: bool,
        revalidate_before_commit: bool,
    ) -> TaskRecord {
        TaskRecord {
            id: TaskId(id),
            label: format!("t{id}"),
            locks: Vec::new(),
            requires_elevation,
            state: TaskState::Queued,
            step,
            plan_inv: None,
            apply_inv: CommandInvocation {
                program: "true".to_owned(),
                args: Vec::new(),
                env: Vec::new(),
            },
            revalidate_before_commit,
            confirmed_plan: None,
            active_cancel: None,
            cancel_mode: CancelMode::Normal,
            progress_message: None,
            progress_percent: None,
        }
    }

    #[test]
    fn pop_next_ready_grant_covers_steps_auth_revalidate_and_counters() {
        let mut tasks = HashMap::new();
        for (id, step, elev, reval) in [
            (1, TaskStep::InitialPlan, true, false),
            (2, TaskStep::RevalidateAndApply, true, true),
            (3, TaskStep::RevalidateAndApply, true, false),
            (4, TaskStep::DirectRun, false, false),
            (5, TaskStep::DirectRun, false, false),
        ] {
            tasks.insert(TaskId(id), make_queue_task(id, step, elev, reval));
        }
        let mut state = InnerState {
            next_id: 6,
            tasks,
            queue_order: vec![TaskId(1), TaskId(2), TaskId(3), TaskId(4), TaskId(5)],
            held_locks: HashMap::new(),
            active_auth: None,
            active_unprivileged_count: 0,
            max_parallel_unprivileged: 5,
            shutdown: false,
        };

        let (g1, ev1) = state.pop_next_ready_grant().expect("pop initial plan");
        assert_eq!(g1.id, TaskId(1));
        assert!(!g1.uses_auth);
        assert!(matches!(
            ev1,
            SchedulerEvent::StateChanged {
                to: TaskState::ValidatingPlan,
                ..
            }
        ));
        assert_eq!(state.active_auth, None);
        assert_eq!(state.active_unprivileged_count, 1);

        let (g2, ev2) = state.pop_next_ready_grant().expect("pop revalidate=true");
        assert_eq!(g2.id, TaskId(2));
        assert!(g2.uses_auth);
        assert!(matches!(
            ev2,
            SchedulerEvent::StateChanged {
                to: TaskState::ValidatingPlan,
                ..
            }
        ));
        assert_eq!(state.active_auth, Some(TaskId(2)));

        state.active_auth = None;
        let (g3, ev3) = state.pop_next_ready_grant().expect("pop revalidate=false");
        assert_eq!(g3.id, TaskId(3));
        assert!(g3.uses_auth);
        assert!(matches!(
            ev3,
            SchedulerEvent::StateChanged {
                to: TaskState::AwaitingAuthorization,
                ..
            }
        ));
        assert_eq!(state.active_auth, Some(TaskId(3)));

        state.active_auth = None;
        let (g4, ev4) = state.pop_next_ready_grant().expect("pop direct unpriv 1");
        assert_eq!(g4.id, TaskId(4));
        assert!(!g4.uses_auth);
        assert!(matches!(
            ev4,
            SchedulerEvent::StateChanged {
                to: TaskState::Running,
                ..
            }
        ));
        assert_eq!(state.active_unprivileged_count, 2);

        let (g5, _) = state.pop_next_ready_grant().expect("pop direct unpriv 2");
        assert_eq!(g5.id, TaskId(5));
        assert_eq!(state.active_unprivileged_count, 3);
    }

    #[test]
    fn promote_task_from_auth_transitions_only_awaiting_authorization() {
        let engine_auth = make_test_scheduler_engine(TaskState::AwaitingAuthorization);
        let mut ev = Vec::new();
        promote_task_from_auth(&engine_auth, TaskId(1), &mut ev);
        assert_eq!(
            lock_unpoisoned(&engine_auth.inner)
                .tasks
                .get(&TaskId(1))
                .unwrap()
                .state,
            TaskState::Running
        );
        assert!(matches!(
            ev.as_slice(),
            [SchedulerEvent::StateChanged {
                task_id: TaskId(1),
                from: TaskState::AwaitingAuthorization,
                to: TaskState::Running,
            }]
        ));

        let engine_queued = make_test_scheduler_engine(TaskState::Queued);
        let mut ev_none = Vec::new();
        promote_task_from_auth(&engine_queued, TaskId(1), &mut ev_none);
        assert_eq!(
            lock_unpoisoned(&engine_queued.inner)
                .tasks
                .get(&TaskId(1))
                .unwrap()
                .state,
            TaskState::Queued
        );
        assert!(ev_none.is_empty());
    }
}
