use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rpmx_core::events::{Event, EventEnvelope, PlannedChange};
use rpmx_core::scheduler::{
    CancelHandle, CancelOutcome, CommandExecutor, CommandInvocation, ConfirmOverrides,
    ExecutionScheduler, ResourceLock, RunningCommand, SchedulerConfig, SchedulerEvent, ScopeChoice,
    SubprocessExecutor, TaskRequest, TaskState,
};

fn wait_flag(cv: &Condvar, lock: &Mutex<bool>, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut flag = lock.lock().expect(label);
    while !*flag {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            panic!("timed out waiting for {label}");
        };
        let (next, res) = cv.wait_timeout(flag, rem).expect(label);
        flag = next;
        assert!(!res.timed_out() || *flag, "timed out waiting for {label}");
    }
}

struct Gate {
    entered: Mutex<bool>,
    enter_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Mutex::new(false),
            enter_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
        })
    }

    fn arrive_and_wait(&self) {
        {
            let mut g = self.entered.lock().expect("entered lock");
            *g = true;
            self.enter_cv.notify_all();
        }
        wait_flag(&self.release_cv, &self.release, "gate release");
    }

    fn wait_entered(&self) {
        wait_flag(&self.enter_cv, &self.entered, "gate entered");
    }

    fn release(&self) {
        let mut r = self.release.lock().expect("release lock");
        *r = true;
        self.release_cv.notify_all();
    }
}

#[derive(Clone)]
struct ScriptedStep {
    match_arg: String,
    gate: Option<Arc<Gate>>,
    events: Vec<Event>,
    exit_code: i32,
    wait_for_cancel: bool,
}

#[derive(Default)]
struct MockMetrics {
    steps: Mutex<Vec<ScriptedStep>>,
    spawns: AtomicUsize,
    cancels: AtomicUsize,
    active_by_label: Mutex<HashMap<String, usize>>,
    max_by_label: Mutex<HashMap<String, usize>>,
    active_total: AtomicUsize,
    max_active_total: AtomicUsize,
    active_elevated: AtomicUsize,
    max_active_elevated: AtomicUsize,
}

struct MockExecutor {
    metrics: Arc<MockMetrics>,
}

impl MockExecutor {
    fn new(steps: Vec<ScriptedStep>) -> Arc<Self> {
        Arc::new(Self {
            metrics: Arc::new(MockMetrics {
                steps: Mutex::new(steps),
                ..Default::default()
            }),
        })
    }

    fn record_max(atomic_max: &AtomicUsize, current: usize) {
        let _ = atomic_max.fetch_max(current, Ordering::SeqCst);
    }
}

struct MockCancelHandle {
    cancelled: Arc<AtomicBool>,
    cancel_cv: Arc<Condvar>,
    cancel_mu: Arc<Mutex<bool>>,
    metrics: Arc<MockMetrics>,
}

impl CancelHandle for MockCancelHandle {
    fn cancel(&self) {
        self.metrics.cancels.fetch_add(1, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
        let mut g = self.cancel_mu.lock().expect("cancel mu");
        *g = true;
        self.cancel_cv.notify_all();
    }
}

type EventCallback = Box<dyn FnMut(EventEnvelope) + Send>;

struct MockHandle {
    step: ScriptedStep,
    inv: CommandInvocation,
    on_event: Mutex<Option<EventCallback>>,
    cancel: Arc<MockCancelHandle>,
    metrics: Arc<MockMetrics>,
}

impl RunningCommand for MockHandle {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::clone(&self.cancel) as Arc<dyn CancelHandle>
    }

    fn wait(self: Box<Self>) -> Result<i32, String> {
        let label = self
            .inv
            .env
            .iter()
            .find(|(k, _)| k == "TEST_GROUP")
            .map_or_else(|| self.inv.program.clone(), |(_, v)| v.clone());
        let is_elevated = self
            .inv
            .env
            .iter()
            .any(|(k, v)| k == "TEST_ELEVATED" && v == "1");

        let cur_total = self.metrics.active_total.fetch_add(1, Ordering::SeqCst) + 1;
        MockExecutor::record_max(&self.metrics.max_active_total, cur_total);
        if is_elevated {
            let cur_el = self.metrics.active_elevated.fetch_add(1, Ordering::SeqCst) + 1;
            MockExecutor::record_max(&self.metrics.max_active_elevated, cur_el);
        }
        {
            let mut map = self.metrics.active_by_label.lock().expect("label map");
            let count = map.entry(label.clone()).or_insert(0);
            *count += 1;
            let val = *count;
            let mut max_map = self.metrics.max_by_label.lock().expect("max label map");
            let max_entry = max_map.entry(label.clone()).or_insert(0);
            *max_entry = (*max_entry).max(val);
        }

        let mut emit = self.on_event.lock().expect("on_event").take().expect("cb");
        for ev in &self.step.events {
            emit(EventEnvelope::now(ev.clone()));
        }

        if let Some(gate) = &self.step.gate {
            gate.arrive_and_wait();
        }

        if self.step.wait_for_cancel {
            wait_flag(&self.cancel.cancel_cv, &self.cancel.cancel_mu, "cancel cv");
        }

        {
            let mut map = self.metrics.active_by_label.lock().expect("label map");
            if let Some(cnt) = map.get_mut(&label) {
                *cnt = cnt.saturating_sub(1);
            }
        }
        if is_elevated {
            self.metrics.active_elevated.fetch_sub(1, Ordering::SeqCst);
        }
        self.metrics.active_total.fetch_sub(1, Ordering::SeqCst);

        if self.cancel.cancelled.load(Ordering::SeqCst) && self.step.wait_for_cancel {
            return Ok(14);
        }
        Ok(self.step.exit_code)
    }
}

impl CommandExecutor for MockExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.metrics.spawns.fetch_add(1, Ordering::SeqCst);
        let step = {
            let mut steps = self.metrics.steps.lock().expect("steps");
            if let Some(pos) = steps.iter().position(|s| {
                invocation.args.iter().any(|a| a.contains(&s.match_arg))
                    || invocation.program.contains(&s.match_arg)
            }) {
                steps.remove(pos)
            } else {
                ScriptedStep {
                    match_arg: String::new(),
                    gate: None,
                    events: Vec::new(),
                    exit_code: 0,
                    wait_for_cancel: false,
                }
            }
        };
        let cancel = Arc::new(MockCancelHandle {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_cv: Arc::new(Condvar::new()),
            cancel_mu: Arc::new(Mutex::new(false)),
            metrics: Arc::clone(&self.metrics),
        });
        Ok(Box::new(MockHandle {
            step,
            inv: invocation.clone(),
            on_event: Mutex::new(Some(on_event)),
            cancel,
            metrics: Arc::clone(&self.metrics),
        }))
    }
}

fn direct_task(arg: &str, group: &str, lock: ResourceLock, elevated: bool) -> TaskRequest {
    TaskRequest::direct(
        format!("task-{arg}"),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["--output".to_owned(), "json".to_owned(), arg.to_owned()],
            env: vec![
                ("TEST_GROUP".to_owned(), group.to_owned()),
                (
                    "TEST_ELEVATED".to_owned(),
                    if elevated { "1" } else { "0" }.to_owned(),
                ),
            ],
        },
        vec![lock],
        elevated,
    )
}

fn wait_until_terminal(
    rx: &std::sync::mpsc::Receiver<SchedulerEvent>,
    expected_count: usize,
) -> Vec<SchedulerEvent> {
    let mut out = Vec::new();
    let mut finished = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while finished < expected_count {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for {expected_count} finished tasks; got {out:?}"
        );
        let ev = rx.recv_timeout(rem).expect("recv event");
        if matches!(ev, SchedulerEvent::Finished { .. }) {
            finished += 1;
        }
        out.push(ev);
    }
    out
}

struct ReleaseOnDrop(Arc<Gate>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[test]
fn serializes_two_native_system_tasks() {
    let gate = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "one".to_owned(),
            gate: Some(Arc::clone(&gate)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "two".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _gate_guard = ReleaseOnDrop(Arc::clone(&gate));
    let rx = scheduler.subscribe();

    let id1 = scheduler.submit(direct_task(
        "one",
        "native",
        ResourceLock::NativeSystem,
        true,
    ));
    gate.wait_entered();
    let id2 = scheduler.submit(direct_task(
        "two",
        "native",
        ResourceLock::NativeSystem,
        true,
    ));

    let snap = scheduler.snapshot();
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == id1 && t.state == TaskState::AwaitingAuthorization)
    );
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == id2 && t.state == TaskState::Queued)
    );
    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);

    gate.release();
    let events = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.max_by_label.lock().expect("max")["native"], 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id2)));
}

#[test]
fn runs_native_system_and_flatpak_user_in_parallel() {
    let gate_native = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "native-op".to_owned(),
            gate: Some(Arc::clone(&gate_native)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "fp-user-op".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&gate_native));
    let rx = scheduler.subscribe();

    let _id1 = scheduler.submit(direct_task(
        "native-op",
        "g",
        ResourceLock::NativeSystem,
        true,
    ));
    gate_native.wait_entered();
    let id2 = scheduler.submit(direct_task(
        "fp-user-op",
        "g",
        ResourceLock::FlatpakUser,
        false,
    ));

    let events = wait_until_terminal(&rx, 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id2)));
    gate_native.release();
    let _ = wait_until_terminal(&rx, 1);
    assert_eq!(exec.metrics.max_active_total.load(Ordering::SeqCst), 2);
}

#[test]
fn runs_native_system_and_independent_appimages_in_parallel() {
    let g_nat = Gate::new();
    let g_ai1 = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "nat".to_owned(),
            gate: Some(Arc::clone(&g_nat)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "ai-a".to_owned(),
            gate: Some(Arc::clone(&g_ai1)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "ai-b".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g1 = ReleaseOnDrop(Arc::clone(&g_nat));
    let _g2 = ReleaseOnDrop(Arc::clone(&g_ai1));
    let rx = scheduler.subscribe();

    let _ = scheduler.submit(direct_task("nat", "g", ResourceLock::NativeSystem, false));
    g_nat.wait_entered();
    let _ = scheduler.submit(direct_task(
        "ai-a",
        "g",
        ResourceLock::AppImageTarget("a".into()),
        false,
    ));
    g_ai1.wait_entered();
    let _ = scheduler.submit(direct_task(
        "ai-b",
        "g",
        ResourceLock::AppImageTarget("b".into()),
        false,
    ));

    let _ = wait_until_terminal(&rx, 1);
    assert_eq!(exec.metrics.max_active_total.load(Ordering::SeqCst), 3);
    g_nat.release();
    g_ai1.release();
    let _ = wait_until_terminal(&rx, 2);
}

#[test]
fn serializes_duplicate_target_locks() {
    let g = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "tb1".to_owned(),
            gate: Some(Arc::clone(&g)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "tb2".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&g));
    let rx = scheduler.subscribe();

    let id1 = scheduler.submit(direct_task(
        "tb1",
        "tb",
        ResourceLock::TarballTarget("tool".into()),
        false,
    ));
    g.wait_entered();
    let id2 = scheduler.submit(direct_task(
        "tb2",
        "tb",
        ResourceLock::TarballTarget("tool".into()),
        false,
    ));
    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);

    let snap = scheduler.snapshot();
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == id2 && t.state == TaskState::Queued)
    );
    assert!(snap.conflicts_with(&[ResourceLock::TarballTarget("tool".into())]));
    assert!(!snap.conflicts_with(&[ResourceLock::FlatpakUser]));

    g.release();
    let events = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.max_by_label.lock().expect("max")["tb"], 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id1)));
}

#[test]
fn runs_flatpak_user_concurrently_with_flatpak_system() {
    let g_sys = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "fp-sys".to_owned(),
            gate: Some(Arc::clone(&g_sys)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "fp-usr".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&g_sys));
    let rx = scheduler.subscribe();

    let _ = scheduler.submit(direct_task("fp-sys", "g", ResourceLock::NativeSystem, true));
    g_sys.wait_entered();
    let usr_id = scheduler.submit(direct_task("fp-usr", "g", ResourceLock::FlatpakUser, false));

    let events = wait_until_terminal(&rx, 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == usr_id)));
    g_sys.release();
    let _ = wait_until_terminal(&rx, 1);
    assert_eq!(exec.metrics.max_active_total.load(Ordering::SeqCst), 2);
}

#[test]
fn serializes_repo_mutation_with_native_package_transaction() {
    let gate = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "repo-add".to_owned(),
            gate: Some(Arc::clone(&gate)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "pkg-install".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&gate));
    let rx = scheduler.subscribe();

    let _ = scheduler.submit(direct_task(
        "repo-add",
        "sys",
        ResourceLock::NativeSystem,
        true,
    ));
    gate.wait_entered();
    let _ = scheduler.submit(direct_task(
        "pkg-install",
        "sys",
        ResourceLock::NativeSystem,
        true,
    ));
    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);

    gate.release();
    let _ = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.max_by_label.lock().expect("max")["sys"], 1);
}

#[test]
fn serializes_multiple_tasks_requiring_elevation_into_single_auth_slot() {
    let gate = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "el1".to_owned(),
            gate: Some(Arc::clone(&gate)),
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "el2".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&gate));
    let rx = scheduler.subscribe();

    let _ = scheduler.submit(direct_task("el1", "e1", ResourceLock::NativeSystem, true));
    gate.wait_entered();
    // Different resource lock (`TarballTarget`), yet also elevated -> must serialize auth!
    let id2 = scheduler.submit(direct_task(
        "el2",
        "e2",
        ResourceLock::TarballTarget("x".into()),
        true,
    ));

    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);
    let snap = scheduler.snapshot();
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == id2 && t.state == TaskState::Queued)
    );

    gate.release();
    let _ = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.max_active_elevated.load(Ordering::SeqCst), 1);
}

#[test]
fn cancels_queued_task_immediately_without_spawning() {
    let gate = Gate::new();
    let exec = MockExecutor::new(vec![ScriptedStep {
        match_arg: "first".to_owned(),
        gate: Some(Arc::clone(&gate)),
        events: vec![],
        exit_code: 0,
        wait_for_cancel: false,
    }]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&gate));
    let rx = scheduler.subscribe();

    let _ = scheduler.submit(direct_task("first", "n", ResourceLock::NativeSystem, false));
    gate.wait_entered();
    let queued_id = scheduler.submit(direct_task(
        "never-runs",
        "n",
        ResourceLock::NativeSystem,
        false,
    ));

    let outcome = scheduler.cancel(queued_id).expect("cancel queued");
    assert_eq!(outcome, CancelOutcome::CancelledImmediately);

    gate.release();
    let events = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Cancelled, .. } if *task_id == queued_id)));
}

#[test]
fn cancels_safe_running_task_cooperatively_and_releases_lock() {
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "safe-run".to_owned(),
            gate: None,
            events: vec![Event::Progress {
                stage: "dnf5".to_owned(),
                message: "Downloading...".to_owned(),
                percent: Some(25.0),
                cancellable: Some(true),
            }],
            exit_code: 0,
            wait_for_cancel: true,
        },
        ScriptedStep {
            match_arg: "next".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let rx = scheduler.subscribe();

    let id1 = scheduler.submit(direct_task(
        "safe-run",
        "n",
        ResourceLock::NativeSystem,
        false,
    ));
    let id2 = scheduler.submit(direct_task("next", "n", ResourceLock::NativeSystem, false));

    loop {
        let ev = rx.recv_timeout(Duration::from_secs(2)).expect("progress");
        if matches!(ev, SchedulerEvent::Progress { task_id, .. } if task_id == id1) {
            break;
        }
    }

    let outcome = scheduler.cancel(id1).expect("cancel safe running");
    assert_eq!(outcome, CancelOutcome::CancellationRequested);

    let events = wait_until_terminal(&rx, 2);
    assert_eq!(exec.metrics.cancels.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Cancelled, .. } if *task_id == id1)));
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id2)));
}

#[test]
fn defers_cancellation_during_non_interruptible_commit_until_completion() {
    let gate = Gate::new();
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "commit-run".to_owned(),
            gate: Some(Arc::clone(&gate)),
            events: vec![Event::Progress {
                stage: "dnf5".to_owned(),
                message: "Running transaction".to_owned(),
                percent: Some(80.0),
                cancellable: Some(false),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "queued-after".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let _g = ReleaseOnDrop(Arc::clone(&gate));
    let rx = scheduler.subscribe();

    let id1 = scheduler.submit(direct_task(
        "commit-run",
        "n",
        ResourceLock::NativeSystem,
        false,
    ));
    let id2 = scheduler.submit(direct_task(
        "queued-after",
        "n",
        ResourceLock::NativeSystem,
        false,
    ));
    gate.wait_entered();

    let mut entered_non_interruptible = false;
    for _ in 0..300 {
        if scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == id1 && t.state == TaskState::RunningNonInterruptible)
        {
            entered_non_interruptible = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        entered_non_interruptible,
        "task never entered RunningNonInterruptible"
    );

    let outcome = scheduler
        .cancel(id1)
        .expect("cancel during non-interruptible commit");
    assert_eq!(outcome, CancelOutcome::DeferredNonInterruptible);
    assert_eq!(exec.metrics.cancels.load(Ordering::SeqCst), 0);
    assert_eq!(exec.metrics.spawns.load(Ordering::SeqCst), 1);

    gate.release();
    let events = wait_until_terminal(&rx, 2);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id1)));
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == id2)));
}

#[test]
fn releases_locks_and_auth_slot_on_backend_failure() {
    let exec = MockExecutor::new(vec![
        ScriptedStep {
            match_arg: "failing".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 13,
            wait_for_cancel: false,
        },
        ScriptedStep {
            match_arg: "recovery".to_owned(),
            gate: None,
            events: vec![],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);
    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let rx = scheduler.subscribe();

    let id1 = scheduler.submit(direct_task(
        "failing",
        "n",
        ResourceLock::NativeSystem,
        true,
    ));
    let id2 = scheduler.submit(direct_task(
        "recovery",
        "n",
        ResourceLock::NativeSystem,
        true,
    ));

    let events = wait_until_terminal(&rx, 2);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Failed, exit_code: 13, .. } if *task_id == id1)));
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, exit_code: 0, .. } if *task_id == id2)));
    assert!(scheduler.snapshot().held_locks.is_empty());
    assert!(!scheduler.snapshot().auth_busy);
}

#[cfg(unix)]
#[test]
fn reaps_real_subprocesses_and_cleans_up_on_drop() {
    let scheduler =
        ExecutionScheduler::new(Arc::new(SubprocessExecutor), SchedulerConfig::default());
    let rx = scheduler.subscribe();
    let task_id = scheduler.submit(TaskRequest::direct(
        "sleep-child".to_owned(),
        CommandInvocation {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "echo '{\"event\":\"v1\",\"ts\":\"2026-11-30T00:00:00Z\",\"type\":\"progress\",\"stage\":\"test\",\"message\":\"working\",\"percent\":10.0,\"cancellable\":true}'; exec sleep 30".to_owned()],
            env: Vec::new(),
        },
        vec![ResourceLock::FlatpakUser],
        false,
    ));

    loop {
        let ev = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("progress from real child");
        if matches!(ev, SchedulerEvent::Progress { task_id: id, .. } if id == task_id) {
            break;
        }
    }

    let start = Instant::now();
    drop(scheduler);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "dropping scheduler must kill & reap child rapidly"
    );
}

fn scripted_plan(
    match_arg: &str,
    summary: &str,
    requires_elevation: bool,
    changes: Vec<PlannedChange>,
) -> ScriptedStep {
    ScriptedStep {
        match_arg: match_arg.to_owned(),
        gate: None,
        events: vec![Event::ConfirmRequired {
            action: "install".to_owned(),
            source: "native".to_owned(),
            requires_elevation,
            reboot_required: false,
            summary: summary.to_owned(),
            changes,
        }],
        exit_code: 10,
        wait_for_cancel: false,
    }
}

fn planned_pkg(name: &str, version: &str) -> PlannedChange {
    PlannedChange {
        action: "install".to_owned(),
        name: name.to_owned(),
        version: Some(version.to_owned()),
        source: "native".to_owned(),
    }
}

#[test]
fn revalidates_unchanged_plan_before_commit_and_proceeds() {
    let exec = MockExecutor::new(vec![
        scripted_plan(
            "clean-plan",
            "Install alpha",
            false,
            vec![planned_pkg("alpha", "1.0")],
        ),
        scripted_plan(
            "clean-plan",
            "Install alpha",
            false,
            vec![planned_pkg("alpha", "1.0")],
        ),
        ScriptedStep {
            match_arg: "clean-apply".to_owned(),
            gate: None,
            events: vec![Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Installed alpha".to_owned()),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);

    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let rx = scheduler.subscribe();

    let clean_id = scheduler.submit(TaskRequest::two_phase(
        "clean".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["clean-plan".to_owned()],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["clean-apply".to_owned()],
            env: Vec::new(),
        },
        vec![ResourceLock::FlatpakUser],
        true,
    ));

    loop {
        if let SchedulerEvent::PlanReady { task_id, delta, .. } =
            rx.recv_timeout(Duration::from_secs(2)).expect("clean plan")
            && task_id == clean_id
        {
            assert!(delta.is_none());
            break;
        }
    }
    scheduler
        .confirm(clean_id, &ConfirmOverrides::default())
        .expect("confirm clean");
    let events = wait_until_terminal(&rx, 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == clean_id)));
}

#[test]
fn revalidates_drifted_plan_before_commit_and_pauses_with_delta() {
    let drifted = vec![planned_pkg("beta", "2.0"), planned_pkg("libbeta", "2.0")];
    let exec = MockExecutor::new(vec![
        scripted_plan(
            "drift-plan",
            "Install beta 1.0",
            false,
            vec![planned_pkg("beta", "1.0")],
        ),
        scripted_plan(
            "drift-plan",
            "Install beta 2.0 + dep",
            true,
            drifted.clone(),
        ),
        scripted_plan("drift-plan", "Install beta 2.0 + dep", true, drifted),
        ScriptedStep {
            match_arg: "drift-apply".to_owned(),
            gate: None,
            events: vec![Event::Done {
                ok: true,
                exit_code: 0,
                staged: true,
                reboot_required: true,
                summary: Some("Staged beta 2.0".to_owned()),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);

    let scheduler = ExecutionScheduler::new(Arc::clone(&exec) as _, SchedulerConfig::default());
    let rx = scheduler.subscribe();

    let drift_id = scheduler.submit(TaskRequest::two_phase(
        "drift".to_owned(),
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["drift-plan".to_owned()],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "rpmx".to_owned(),
            args: vec!["drift-apply".to_owned()],
            env: Vec::new(),
        },
        vec![ResourceLock::NativeSystem],
        true,
    ));

    loop {
        if let SchedulerEvent::PlanReady { task_id, delta, .. } = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drift plan 1")
            && task_id == drift_id
        {
            assert!(delta.is_none());
            break;
        }
    }
    scheduler
        .confirm(drift_id, &ConfirmOverrides::default())
        .expect("confirm initial drift");

    loop {
        if let SchedulerEvent::PlanReady {
            task_id,
            plan,
            delta,
        } = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drift delta")
            && task_id == drift_id
        {
            let d = delta.expect("stale plan must attach delta and pause confirmation");
            assert_eq!(d.added.len(), 1);
            assert_eq!(d.added[0].name, "libbeta");
            assert!(plan.requires_elevation);
            break;
        }
    }

    assert!(
        scheduler
            .snapshot()
            .tasks
            .iter()
            .any(|t| t.id == drift_id && t.state == TaskState::AwaitingConfirmation)
    );
    scheduler
        .confirm(drift_id, &ConfirmOverrides::default())
        .expect("confirm updated drift");
    let events = wait_until_terminal(&rx, 1);
    assert!(events.iter().any(|e| matches!(e, SchedulerEvent::Finished { task_id, state: TaskState::RebootRequired, reboot_required: true, .. } if *task_id == drift_id)));
}

struct CaptureExecutor {
    inner: Arc<MockExecutor>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl CommandExecutor for CaptureExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        if invocation.args.iter().any(|a| a == "--yes") {
            self.seen
                .lock()
                .expect("lock args")
                .clone_from(&invocation.args);
        }
        self.inner.spawn(invocation, on_event)
    }
}

#[test]
fn scope_override_places_flag_after_flatpak_spawn_host_and_rpmx() {
    let seen_args: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let inner = MockExecutor::new(vec![
        scripted_plan(
            "install",
            "Install org.example.App",
            false,
            vec![planned_pkg("org.example.App", "1.0")],
        ),
        ScriptedStep {
            match_arg: "--yes".to_owned(),
            gate: None,
            events: vec![Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Done".to_owned()),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);

    let scheduler = ExecutionScheduler::new(
        Arc::new(CaptureExecutor {
            inner,
            seen: Arc::clone(&seen_args),
        }),
        SchedulerConfig::default(),
    );
    let rx = scheduler.subscribe();
    let tid = scheduler.submit(TaskRequest::two_phase(
        "flatpak ask".to_owned(),
        CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "rpmx".to_owned(),
                "--output".to_owned(),
                "json".to_owned(),
                "install".to_owned(),
                "--from".to_owned(),
                "flatpak".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        },
        CommandInvocation {
            program: "flatpak-spawn".to_owned(),
            args: vec![
                "--host".to_owned(),
                "rpmx".to_owned(),
                "--output".to_owned(),
                "json".to_owned(),
                "--yes".to_owned(),
                "install".to_owned(),
                "--from".to_owned(),
                "flatpak".to_owned(),
                "org.example.App".to_owned(),
            ],
            env: Vec::new(),
        },
        vec![ResourceLock::FlatpakUser],
        false,
    ));

    loop {
        if let SchedulerEvent::PlanReady { task_id, .. } =
            rx.recv_timeout(Duration::from_secs(2)).expect("plan")
            && task_id == tid
        {
            break;
        }
    }
    scheduler
        .confirm(
            tid,
            &ConfirmOverrides {
                scope: Some(ScopeChoice::User),
                ..Default::default()
            },
        )
        .expect("confirm user scope");
    let _ = wait_until_terminal(&rx, 1);

    let args = seen_args.lock().expect("read captured args").clone();
    assert_eq!(args.first().map(String::as_str), Some("--host"));
    let rpmx_pos = args.iter().position(|a| a == "rpmx").expect("rpmx arg");
    let user_pos = args.iter().position(|a| a == "--user").expect("--user arg");
    assert!(
        user_pos > rpmx_pos,
        "--user must appear after `rpmx` under flatpak-spawn: {args:?}"
    );
}

#[test]
fn a_successful_query_cannot_substitute_for_a_plan_or_revalidation() {
    for revalidate in [false, true] {
        let mut steps = Vec::new();
        if revalidate {
            steps.push(scripted_plan("remove", "Remove example", false, vec![]));
        }
        // The mock returns exit 0 with no plan once the scripted steps are exhausted.
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let exec = RecordingExecutor {
            inner: MockExecutor::new(steps),
            recorded: Arc::clone(&recorded),
        };
        let scheduler = ExecutionScheduler::new(Arc::new(exec), SchedulerConfig::default());
        let rx = scheduler.subscribe();
        let id = scheduler.submit(TaskRequest::two_phase(
            "Remove example".into(),
            flatpak_remove_inv(&[]),
            flatpak_remove_inv(&["--yes"]),
            vec![ResourceLock::FlatpakUser],
            true,
        ));
        if revalidate {
            wait_plan_ready(&rx, id, "initial plan");
            scheduler.confirm(id, &ConfirmOverrides::default()).unwrap();
        }
        assert!(wait_until_terminal(&rx, 1).iter().any(|e| matches!(
            e,
            SchedulerEvent::Finished {
                state: TaskState::Failed,
                exit_code: 1,
                ..
            }
        )));
        assert!(
            !recorded
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|arg| arg == "--yes")
        );
        assert!(scheduler.snapshot().held_locks.is_empty());
    }
}

#[test]
fn plan_revalidation_detects_source_and_action_changes_even_without_package_deltas() {
    use rpmx_core::scheduler::{ConfirmPlan, PlanDelta};
    let original = ConfirmPlan {
        action: "remove".into(),
        source: "appimage".into(),
        requires_elevation: false,
        reboot_required: false,
        summary: "Remove demo".into(),
        changes: vec![],
    };
    let mut updated = original.clone();
    updated.source = "tarball".into();
    assert!(PlanDelta::diff(&original, &updated).is_some());
    let mut updated = original.clone();
    updated.action = "install".into();
    assert!(PlanDelta::diff(&original, &updated).is_some());
}

#[cfg(unix)]
#[test]
fn subprocess_requires_a_complete_consistent_v1_stream_for_success_or_confirmation() {
    let run = |lines: &[&str], code: i32| {
        let invocation = CommandInvocation {
            program: "sh".to_owned(),
            args: vec![
                "-c".into(),
                r#"printf '%s\n' "$1"; exit "$2""#.into(),
                "sh".into(),
                lines.join("\n"),
                code.to_string(),
            ],
            env: vec![],
        };
        SubprocessExecutor
            .spawn(&invocation, Box::new(|_| {}))
            .unwrap()
            .wait()
    };
    let start = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"start","command":"remove","dry_run":false,"elevated":false}"#;
    let done = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false,"extra":42}"#;
    let plan = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"confirm-required","action":"remove","source":"native","requires_elevation":true,"reboot_required":false,"summary":"Remove demo","changes":[]}"#;
    let planned = done.replace("code\":0", "code\":10");
    let future = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"future-event"}"#;
    let error = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"error","code":"problem","message":"failed"}"#;
    let bad_item = r#"{"event":"v1","ts":"2026-12-14T00:00:00Z","type":"item"}"#;
    assert_eq!(run(&[start, future, done], 0), Ok(0));
    assert_eq!(run(&[start, plan, &planned], 10), Ok(10));
    assert_eq!(run(&[], 12), Ok(12));
    for lines in [
        vec![],
        vec![start],
        vec![done],
        vec![start, start, done],
        vec![start, "garbage", done],
        vec![start, bad_item, done],
        vec![start, error, done],
        vec![start, done, done],
        vec![start, done, error],
        vec![start, plan, done],
    ] {
        assert!(run(&lines, 0).is_err(), "unexpected success for {lines:?}");
    }
    assert!(run(&[start, &done.replace("v1", "v2")], 0).is_err());
    assert!(run(&[start, &done.replace("true", "false")], 0).is_err());
    assert!(run(&[start, plan, &planned], 0).is_err());
    assert!(run(&[start, plan, plan, &planned], 10).is_err());
    assert!(run(&[start, plan], 10).is_err());
    assert!(run(&[start, &planned], 10).is_err());
}

#[test]
fn subprocess_executor_forwards_stderr_lines_as_warnings() {
    let scheduler =
        ExecutionScheduler::new(Arc::new(SubprocessExecutor), SchedulerConfig::default());
    let rx = scheduler.subscribe();
    let tid = scheduler.submit(TaskRequest::direct(
        "stderr probe".to_owned(),
        CommandInvocation {
            program: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                r#"echo '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"start","command":"list","dry_run":false,"elevated":false}'
                   echo '{"event":"v1","ts":"2026-12-02T00:00:00Z","type":"done","ok":true,"exit_code":0,"staged":false,"reboot_required":false}'
                   echo 'cache warning line' >&2"#.to_owned(),
            ],
            env: Vec::new(),
        },
        Vec::new(),
        false,
    ));
    let events = wait_until_terminal(&rx, 1);
    assert!(
        events.iter().any(|e| matches!(
            e,
            SchedulerEvent::Warning { task_id, code, message }
            if *task_id == tid && code == "stderr" && message.contains("cache warning line")
        )),
        "expected stderr warning in scheduler events: {events:?}"
    );
}

fn flatpak_remove_inv(extra: &[&str]) -> CommandInvocation {
    let mut args = vec!["--output".to_owned(), "json".to_owned()];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.extend(["remove", "--from", "flatpak", "org.example.App"].map(str::to_owned));
    CommandInvocation {
        program: "rpmx".to_owned(),
        args,
        env: Vec::new(),
    }
}

#[test]
fn confirm_with_options_delete_data_revalidates_without_false_plan_drift() {
    let seen_yes_args: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let change = planned_pkg("org.example.App", "1.0");
    let inner = MockExecutor::new(vec![
        scripted_plan(
            "remove",
            "Remove org.example.App (flatpak user)",
            false,
            vec![change.clone()],
        ),
        scripted_plan(
            "--delete-data",
            "Remove org.example.App and user data/cache (flatpak user)",
            false,
            vec![change],
        ),
        ScriptedStep {
            match_arg: "--yes".to_owned(),
            gate: None,
            events: vec![Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Removed org.example.App".to_owned()),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);

    let scheduler = ExecutionScheduler::new(
        Arc::new(CaptureExecutor {
            inner,
            seen: Arc::clone(&seen_yes_args),
        }),
        SchedulerConfig::default(),
    );
    let rx = scheduler.subscribe();
    let tid = scheduler.submit(TaskRequest::two_phase(
        "remove app".to_owned(),
        flatpak_remove_inv(&[]),
        flatpak_remove_inv(&["--yes"]),
        vec![ResourceLock::FlatpakUser],
        true,
    ));

    loop {
        if let SchedulerEvent::PlanReady { task_id, delta, .. } = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial plan")
            && task_id == tid
        {
            assert!(delta.is_none());
            break;
        }
    }

    scheduler
        .confirm_with_options(tid, &ConfirmOverrides::default(), true)
        .expect("confirm with delete_data=true");

    let events = wait_until_terminal(&rx, 1);
    assert!(
        !events.iter().any(
            |e| matches!(e, SchedulerEvent::PlanReady { task_id, delta: Some(_), .. } if *task_id == tid)
        ),
        "toggling delete_data must not trigger false PlanDelta drift re-prompt: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == tid
        )),
        "expected task to succeed: {events:?}"
    );

    let captured = seen_yes_args.lock().expect("lock args").clone();
    assert!(
        captured.iter().any(|a| a == "--delete-data"),
        "expected --delete-data in apply invocation: {captured:?}"
    );
}

struct RecordingExecutor {
    inner: Arc<MockExecutor>,
    recorded: Arc<Mutex<Vec<Vec<String>>>>,
}

impl CommandExecutor for RecordingExecutor {
    fn spawn(
        &self,
        invocation: &CommandInvocation,
        on_event: Box<dyn FnMut(EventEnvelope) + Send>,
    ) -> Result<Box<dyn RunningCommand>, String> {
        self.recorded
            .lock()
            .expect("recorded args lock")
            .push(invocation.args.clone());
        self.inner.spawn(invocation, on_event)
    }
}

fn wait_plan_ready(
    rx: &std::sync::mpsc::Receiver<SchedulerEvent>,
    tid: rpmx_core::scheduler::TaskId,
    label: &str,
) -> Option<rpmx_core::scheduler::PlanDelta> {
    loop {
        if let SchedulerEvent::PlanReady { task_id, delta, .. } =
            rx.recv_timeout(Duration::from_secs(2)).expect(label)
            && task_id == tid
        {
            return delta;
        }
    }
}

#[test]
fn confirm_with_options_delete_data_does_not_leak_after_plan_delta_reprompt() {
    let recorded_args: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let initial_pkg = planned_pkg("org.example.App", "1.0");
    let drifted_pkgs = vec![
        initial_pkg.clone(),
        planned_pkg("org.example.App.Locale", "1.0"),
    ];
    let inner = MockExecutor::new(vec![
        scripted_plan(
            "remove",
            "Remove org.example.App (flatpak user)",
            false,
            vec![initial_pkg],
        ),
        scripted_plan(
            "--delete-data",
            "Remove org.example.App + Locale and user data/cache",
            false,
            drifted_pkgs.clone(),
        ),
        scripted_plan(
            "remove",
            "Remove org.example.App + Locale (preserve data)",
            false,
            drifted_pkgs,
        ),
        ScriptedStep {
            match_arg: "--yes".to_owned(),
            gate: None,
            events: vec![Event::Done {
                ok: true,
                exit_code: 0,
                staged: false,
                reboot_required: false,
                summary: Some("Removed org.example.App".to_owned()),
            }],
            exit_code: 0,
            wait_for_cancel: false,
        },
    ]);

    let scheduler = ExecutionScheduler::new(
        Arc::new(RecordingExecutor {
            inner,
            recorded: Arc::clone(&recorded_args),
        }),
        SchedulerConfig::default(),
    );
    let rx = scheduler.subscribe();
    let tid = scheduler.submit(TaskRequest::two_phase(
        "remove app with reprompt".to_owned(),
        flatpak_remove_inv(&[]),
        flatpak_remove_inv(&["--yes"]),
        vec![ResourceLock::FlatpakUser],
        true,
    ));

    assert!(wait_plan_ready(&rx, tid, "initial plan").is_none());

    // Attempt 1: opt in to --delete-data; revalidation drifts and triggers PlanDelta reprompt.
    scheduler
        .confirm_with_options(tid, &ConfirmOverrides::default(), true)
        .expect("confirm attempt 1 with delete_data=true");

    let delta = wait_plan_ready(&rx, tid, "reprompt plan delta")
        .expect("drifted plan must produce PlanDelta reprompt");
    assert_eq!(delta.added.len(), 1);
    assert_eq!(delta.added[0].name, "org.example.App.Locale");

    // Attempt 2: user leaves delete_data unchecked (false); neither plan_inv nor apply_inv may leak --delete-data.
    scheduler
        .confirm_with_options(tid, &ConfirmOverrides::default(), false)
        .expect("confirm attempt 2 with delete_data=false");

    let events = wait_until_terminal(&rx, 1);
    assert!(
        events.iter().any(|e| matches!(
            e,
            SchedulerEvent::Finished { task_id, state: TaskState::Succeeded, .. } if *task_id == tid
        )),
        "expected task to succeed after attempt 2: {events:?}"
    );

    let recorded = recorded_args.lock().expect("read recorded args").clone();
    assert_eq!(
        recorded.len(),
        4,
        "expected 4 invocations (initial plan, attempt 1 revalidation, attempt 2 revalidation, attempt 2 apply): {recorded:?}"
    );
    assert!(
        recorded[1].iter().any(|a| a == "--delete-data"),
        "attempt 1 revalidation should have included --delete-data: {:?}",
        recorded[1]
    );
    assert!(
        !recorded[2].iter().any(|a| a == "--delete-data"),
        "attempt 2 plan_inv revalidation leaked --delete-data: {:?}",
        recorded[2]
    );
    assert!(
        !recorded[3].iter().any(|a| a == "--delete-data"),
        "attempt 2 apply_inv leaked --delete-data: {:?}",
        recorded[3]
    );
}
