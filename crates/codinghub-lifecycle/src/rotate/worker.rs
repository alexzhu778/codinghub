//! Detached rotate worker entry (C1448 §1, erratum 25).
//!
//! `cmdExec`'s default path spawns this worker in an independent
//! process (`rotate-worker` subcommand of the assembled binary,
//! spawned by [`super::default_spawn_detached_worker`]) so that
//! stopping the old session can never kill the operator process.
//! The assembled binary's hidden `rotate-worker` entrypoint calls
//! [`run_detached_rotate_worker_with_signal`] on the surgery thread
//! and wires SIGTERM/SIGINT on its signal thread to
//! [`finalize_worker_abort_after_signal`] (C1484 §1): the signal
//! side only *requests* a cooperative stop via
//! [`WorkerSignalController`]; the surgery thread checks the flag
//! between steps, stops itself and runs the single finalization
//! (pane `keep` release + [`cleanup_owned_lock_on_abort`]) before
//! setting the done flag. Only when the surgery has not finished
//! within the timeout (default
//! [`WORKER_SIGNAL_ABORT_TIMEOUT`]) does the signal side fall back
//! to [`finalize_worker_abort_on_signal`] — under `catch_unwind`,
//! so a panicking fallback can never leak out of signal handling
//! and instead returns an explicit must-exit outcome. Surgery
//! progress and failures land in `rotate.log` through the combined
//! log sink below.

use super::prepare::{CmdActionOutcome, CmdParams, cmd_exec};
use super::*;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Default budget (C1484 §1) for a signalled surgery to stop
/// itself cooperatively after the stop flag is set before the
/// signal side falls back to finalizing from its own thread.
pub const WORKER_SIGNAL_ABORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Machine code marking a cooperative worker-signal abort
/// (`ExecSurgeryOutcome.code` / lock-log tag).
pub const WORKER_SIGNAL_ABORT_CODE: &str = "worker_signal_abort";

/// Reason text for a cooperative worker-signal abort; recorded in
/// `rotate.log`, the blocked lock, and the worker's error message.
pub const WORKER_SIGNAL_ABORT_REASON: &str =
    "worker_signal_abort: 收到停止信号，手术在步骤间协作中止";

/// Cooperative stop controller for the detached rotate worker
/// (C1484 §1). One controller is shared between the signal thread
/// (sets [`Self::stop_flag`] only — never touches the lock) and
/// the surgery thread (checks between steps via
/// `RotateDeps::worker_signal`, then performs the single claimed
/// finalization and sets [`Self::done_flag`]). The default
/// [`run_detached_rotate_worker`] entrypoint owns a private
/// controller; the assembled binary uses
/// [`run_detached_rotate_worker_with_signal`] with a controller it
/// keeps for its signal thread.
#[derive(Debug)]
pub struct WorkerSignalController {
    /// Signal-side stop request: set to `true` on SIGTERM/SIGINT
    /// and nothing else. The surgery thread polls it between steps.
    pub stop_flag: Arc<AtomicBool>,
    /// Set once the surgery thread has finished its (single)
    /// cooperative finalization — or once a signal-side fallback
    /// has run to completion (successfully or not).
    pub done_flag: Arc<AtomicBool>,
    done_wait: Arc<(Mutex<bool>, Condvar)>,
    finalize_claimed: Arc<AtomicBool>,
    /// Thread that won [`WorkerSignalController::claim_finalize`]
    /// (C1501 §II.2): `finalize_failed_surgery` may proceed only
    /// for the owning thread (claim-then-finalize chains on one
    /// thread); a second thread that lost the claim stands down.
    finalize_claim_owner: Arc<Mutex<Option<std::thread::ThreadId>>>,
    /// Whether *this* surgery enabled the pane `keep` (C1490
    /// §II.3): set by the stop-old path when it turns keep on.
    /// Abort finalization releases keep only when this is set —
    /// a seat's pre-existing keep setting is never touched.
    pub keep_enabled_by_surgery: Arc<AtomicBool>,
}

impl Default for WorkerSignalController {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerSignalController {
    /// Fresh controller: no stop requested, not done, finalization
    /// unclaimed.
    pub fn new() -> Self {
        Self {
            stop_flag: Arc::new(AtomicBool::new(false)),
            done_flag: Arc::new(AtomicBool::new(false)),
            done_wait: Arc::new((Mutex::new(false), Condvar::new())),
            finalize_claimed: Arc::new(AtomicBool::new(false)),
            finalize_claim_owner: Arc::new(Mutex::new(None)),
            keep_enabled_by_surgery: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Signal-side request: set the stop flag and nothing more.
    /// This is the only store a signal handler / signal thread may
    /// perform — all lock work stays on the surgery thread.
    pub fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    /// Whether a cooperative stop has been requested.
    pub fn is_stop_requested(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    /// Whether the surgery (or a signal-side fallback) has
    /// signalled completion through [`Self::mark_done`].
    pub fn is_done(&self) -> bool {
        self.done_flag.load(Ordering::SeqCst)
    }

    /// Mark the worker finished: set the done flag and wake every
    /// [`Self::wait_done`] waiter. Idempotent.
    pub fn mark_done(&self) {
        self.done_flag.store(true, Ordering::SeqCst);
        if let Ok(mut done) = self.done_wait.0.lock() {
            *done = true;
        }
        self.done_wait.1.notify_all();
    }

    /// Block until [`Self::mark_done`] or `timeout` elapses;
    /// returns whether the worker finished in time.
    pub fn wait_done(&self, timeout: Duration) -> bool {
        if self.is_done() {
            return true;
        }
        // Fast path on the condvar state; a poisoned mutex falls
        // back to polling the atomic flag until the deadline.
        let Ok(mut done) = self.done_wait.0.lock() else {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.is_done() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            return self.is_done();
        };
        if *done {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return *done;
            }
            match self.done_wait.1.wait_timeout(done, remaining) {
                Ok((guard, wait_result)) => {
                    done = guard;
                    if *done || wait_result.timed_out() {
                        return *done;
                    }
                }
                Err(poisoned) => {
                    let (guard, _) = poisoned.into_inner();
                    done = guard;
                    if *done {
                        return true;
                    }
                }
            }
        }
    }

    /// Claim the single worker finalization: exactly one caller
    /// (surgery thread cooperative abort, worker wrapper, or
    /// signal-side fallback) wins and performs the lock/keep
    /// finalization; every later caller stands down instead of
    /// touching the lock a second time. Returns `true` for the
    /// winning (claiming) caller.
    pub fn claim_finalize(&self) -> bool {
        let won = !self.finalize_claimed.swap(true, Ordering::AcqRel);
        if won {
            let me = Some(std::thread::current().id());
            match self.finalize_claim_owner.lock() {
                Ok(mut owner) => *owner = me,
                Err(poisoned) => *poisoned.into_inner() = me,
            }
        }
        won
    }

    /// Claim the single finalization *or* confirm this thread
    /// already owns it (C1501 §II.2): `true` only when the current
    /// thread won [`Self::claim_finalize`] (now or earlier on this
    /// same thread, e.g. a claim-then-finalize chain), `false`
    /// when another thread owns the claim — the caller must then
    /// stand down without finalizing a second time. A race with
    /// the winner still recording ownership reads as `false`,
    /// which is the safe direction for the loser.
    pub fn claim_finalize_or_owned_by_current_thread(&self) -> bool {
        if !self.finalize_claimed() {
            return self.claim_finalize();
        }
        let current = std::thread::current().id();
        match self.finalize_claim_owner.lock() {
            Ok(owner) => *owner == Some(current),
            Err(poisoned) => *poisoned.into_inner() == Some(current),
        }
    }

    /// Whether some thread has already claimed the finalization.
    pub fn finalize_claimed(&self) -> bool {
        self.finalize_claimed.load(Ordering::SeqCst)
    }

    /// Record that this surgery enabled the pane `keep` (C1490
    /// §II.3, stop-old native-direct path). Only then may an abort
    /// finalization turn keep back off.
    pub fn note_keep_enabled_by_surgery(&self) {
        self.keep_enabled_by_surgery.store(true, Ordering::SeqCst);
    }

    /// Whether this surgery enabled the pane `keep` (C1490 §II.3).
    pub fn is_keep_enabled_by_surgery(&self) -> bool {
        self.keep_enabled_by_surgery.load(Ordering::SeqCst)
    }

    /// Interruptible sleep (C1490 §II.1): sleep `dur` in short
    /// slices, returning `false` as soon as a stop is requested;
    /// `true` when the full duration elapsed undisturbed.
    pub fn sleep_interruptible(&self, dur: Duration) -> bool {
        sleep_interruptible(dur, self)
    }
}

/// Interruptible sleep shared by every long worker wait (C1490
/// §II.1): checks [`WorkerSignalController::is_stop_requested`]
/// between short slices and returns `false` immediately when a
/// stop lands, so terminal startup / new-session capture /
/// first-sentence verify / handoff-writing waits abort at the
/// next step boundary instead of sleeping through the signal.
pub fn sleep_interruptible(dur: Duration, controller: &WorkerSignalController) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        if controller.is_stop_requested() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return !controller.is_stop_requested();
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

/// Outcome of a signal-side wait after requesting a cooperative
/// stop (C1484 §1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalAbortOutcome {
    /// The surgery thread noticed the stop flag, finalized itself
    /// exactly once, and set the done flag within the timeout.
    /// The signal side touched nothing.
    SurgeryFinalized,
    /// The surgery did not stop within the timeout, so the
    /// signal-side fallback ran the finalization; `cleaned`
    /// reports whether the owned-lock cleanup acted.
    FallbackFinalized {
        /// Whether the fallback's owned-lock cleanup acted.
        cleaned: bool,
    },
    /// The surgery did not stop within the timeout and the
    /// fallback could not complete safely: it panicked (caught —
    /// never propagated into signal handling) or the single
    /// finalization had already been claimed by the stuck surgery
    /// thread. The process MUST exit now; limping on risks a
    /// second thread mutating the lock concurrently.
    FallbackFailedMustExit,
}

impl SignalAbortOutcome {
    /// Whether the calling (signal-side) thread must instruct the
    /// process to exit. True for every fallback outcome: once the
    /// fallback ran, the surgery thread may still be stuck on
    /// another thread, and exiting is the only safe continuation.
    /// A cooperatively finalized surgery needs no such instruction
    /// — it returns through its own error path.
    pub fn must_exit(&self) -> bool {
        matches!(
            self,
            Self::FallbackFinalized { .. } | Self::FallbackFailedMustExit
        )
    }
}

/// Signal-side cooperative-stop wait (C1484 §1): set the stop flag
/// (only), wait up to `timeout` for the surgery thread to finalize
/// itself and set the done flag, and — only on timeout — run
/// `fallback` (returning whether its cleanup acted) under
/// `catch_unwind`. A panicking fallback never propagates: it
/// yields [`SignalAbortOutcome::FallbackFailedMustExit`] so the
/// caller exits the process explicitly.
pub fn await_worker_signal_abort<F>(
    controller: &WorkerSignalController,
    timeout: Duration,
    fallback: F,
) -> SignalAbortOutcome
where
    F: FnOnce() -> bool,
{
    controller.request_stop();
    if controller.wait_done(timeout) {
        return SignalAbortOutcome::SurgeryFinalized;
    }
    if !controller.claim_finalize() {
        // The surgery thread claimed (and is stuck inside) the one
        // finalization: running ours concurrently would mutate
        // the lock from two threads — refuse and demand exit.
        controller.mark_done();
        return SignalAbortOutcome::FallbackFailedMustExit;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(fallback));
    controller.mark_done();
    match result {
        Ok(cleaned) => SignalAbortOutcome::FallbackFinalized { cleaned },
        Err(_) => SignalAbortOutcome::FallbackFailedMustExit,
    }
}

/// [`await_worker_signal_abort`] with the default
/// [`WORKER_SIGNAL_ABORT_TIMEOUT`] (5 seconds).
pub fn await_worker_signal_abort_default<F>(
    controller: &WorkerSignalController,
    fallback: F,
) -> SignalAbortOutcome
where
    F: FnOnce() -> bool,
{
    await_worker_signal_abort(controller, WORKER_SIGNAL_ABORT_TIMEOUT, fallback)
}

/// Concrete signal-side entrypoint (C1484 §1): request the
/// cooperative stop, wait the default
/// [`WORKER_SIGNAL_ABORT_TIMEOUT`], and only on timeout fall back
/// to [`finalize_worker_abort_on_signal`] for this worker. The
/// assembled binary's signal thread calls this; a
/// [`SignalAbortOutcome::must_exit`] outcome means "exit the
/// process now".
pub fn finalize_worker_abort_after_signal(
    controller: &WorkerSignalController,
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    reason: &str,
) -> SignalAbortOutcome {
    finalize_worker_abort_after_signal_with_timeout(
        controller,
        WORKER_SIGNAL_ABORT_TIMEOUT,
        root,
        role,
        term,
        deps,
        reason,
    )
}

/// [`finalize_worker_abort_after_signal`] with an injectable
/// timeout (tests use a short budget).
pub fn finalize_worker_abort_after_signal_with_timeout(
    controller: &WorkerSignalController,
    timeout: Duration,
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    reason: &str,
) -> SignalAbortOutcome {
    await_worker_signal_abort(controller, timeout, || {
        finalize_worker_abort_on_signal(root, role, term, deps, reason)
    })
}

/// Run the surgery as the detached worker: forces worker mode
/// (`--detached-worker` semantics: run the surgery in-process),
/// mirrors every log line into `rotate.log`, and on failure runs
/// the owned-lock abort cleanup before propagating the error.
///
/// This legacy entrypoint owns a private [`WorkerSignalController`]
/// no signal thread can reach; new wiring should call
/// [`run_detached_rotate_worker_with_signal`] and hand its signal
/// thread the same controller (see
/// [`finalize_worker_abort_after_signal`]).
pub fn run_detached_rotate_worker(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    run_detached_rotate_worker_with_signal(
        params,
        deps,
        on_log,
        Arc::new(WorkerSignalController::new()),
    )
}

/// [`run_detached_rotate_worker`] driven by a caller-shared
/// [`WorkerSignalController`] (C1484 §1): the controller is
/// installed into the surgery deps so `exec_surgery` checks it
/// between steps; a stop requested before dispatch finalizes
/// (once) without ever entering the surgery, and every exit path
/// sets the done flag so the signal side's timed wait returns
/// promptly. The dispatch result itself is unchanged (the legacy
/// signature/behaviour are preserved).
pub fn run_detached_rotate_worker_with_signal(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
    controller: Arc<WorkerSignalController>,
) -> Result<CmdActionOutcome, RotateCliError> {
    let root = params.root.clone();
    let role = params.member.role.clone();
    let term = params
        .member
        .hc_term
        .clone()
        .filter(|s| !s.is_empty() && s != "—")
        .unwrap_or_default();
    // C1484 §1: the surgery runs under the shared controller —
    // `exec_surgery` polls it between steps; this wrapper polls
    // it before dispatch and on every exit path.
    let mut deps_owned = deps.clone();
    deps_owned.worker_signal = Some(controller.clone());
    let deps = &deps_owned;
    // C1490 §I.3: adopt the launcher's flock fd the moment the
    // worker starts (the same open file description — the lock
    // never lapses across the handoff), resetting FD_CLOEXEC so
    // no AI/`hc` descendant inherits it. Without an inherited fd
    // (direct entry call), take the seat flock directly; a busy
    // flock refuses the dispatch with `rotate_in_progress`.
    // The guard lives for the whole dispatch and releases the
    // flock on drop — the lock file itself is never deleted.
    let _flock_guard: Option<lock::RotateFlockGuard> =
        if let Some(fd) = lock::inherited_lock_fd_from_env() {
            let flock_path =
                lock::RotateFlockGuard::path(&root, &role).unwrap_or_default();
            Some(lock::RotateFlockGuard::adopt_fd(fd, flock_path))
        } else {
            match lock::try_acquire_rotate_flock(&root, &role) {
                Ok(guard) => guard,
                Err(e) => {
                    lock::append_rotate_log(&root, &role, "worker_flock_failed", &e);
                    return Err(fail_cli(
                        7,
                        format!("✗ rotate worker flock 获取失败（{role}：{e}），拒绝执行"),
                    ));
                }
            }
        };
    if _flock_guard.is_none() && lock::inherited_lock_fd_from_env().is_none() {
        // (Acquired-none above = a live holder owns the seat lock;
        // the inherited-fd path always yields a guard.)
        return Err(fail_cli_code(
            5,
            "rotate_in_progress",
            format!("✗ {role} 已有手术在跑（flock 被占用），拒绝重复拉起"),
        ));
    }
    // C1480 §2: the independent worker proves itself against the
    // lock credential minted before the spawn. The supplied
    // `--worker-nonce` must match `workerNonce` in `.rotate.lock`,
    // and surgery then runs under the lock-recorded `caller` —
    // never an assumed `human`. Any mismatch, a missing supplied
    // nonce, or a lock without a caller credential refuses
    // execution outright (no surgery, no lock cleanup: a worker
    // that cannot prove itself must not touch the owner's lock).
    let lock_value = lock::read_rotate_lock(&root, &role);
    let lock_nonce = lock_value
        .as_ref()
        .and_then(|l| l.get("workerNonce"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let supplied_nonce = params
        .worker_nonce
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reject_nonce = |reason: &str| -> RotateCliError {
        lock::append_rotate_log(&root, &role, "worker_nonce_rejected", reason);
        fail_cli(
            4,
            format!("✗ rotate worker workerNonce 校验失败（{role}：{reason}），拒绝执行"),
        )
    };
    match (supplied_nonce, lock_nonce) {
        (Some(supplied), Some(expected)) if supplied == expected => {}
        (None, _) => return Err(reject_nonce("缺失 --worker-nonce")),
        (_, None) => return Err(reject_nonce("锁内无 workerNonce")),
        _ => return Err(reject_nonce("workerNonce 不匹配")),
    }
    // C1484 §3: the lock-recorded initiator resolves through the
    // single unified parser (caller credential first, then the
    // legacy watchdog markers) — never a field-local guess.
    let lock_caller = lock_value.as_ref().and_then(lock::rotate_lock_caller);
    let Some(lock_caller) = lock_caller else {
        return Err(reject_nonce("锁内无 caller 凭证"));
    };
    // C1490 §I.5 + C1501 §I.1: report adoption to the launcher's
    // handshake wait before dispatching — `workerAdoptedAt` plus
    // this launch's `workerAdoptedNonce` (and this process's real
    // pid/startTime, written by this worker itself) — so a
    // launcher only reports `started` once this independent
    // worker really holds the seat flock and is about to operate.
    if let Err(e) =
        lock::mark_worker_adopted(&root, &role, supplied_nonce.unwrap_or(""), deps.now_ms())
    {
        lock::append_rotate_log(
            &root,
            &role,
            "worker_adoption_failed",
            &e.message,
        );
        return Err(fail_cli(
            7,
            format!(
                "✗ rotate worker 接手标记写入失败（{role}：{}），拒绝执行",
                e.message
            ),
        ));
    }
    lock::append_rotate_log(
        &root,
        &role,
        "worker_adopted",
        &format!("pid={}", std::process::id()),
    );
    let combined: LogFn = {
        let base = on_log.clone();
        let root_c = root.clone();
        let role_c = role.clone();
        Arc::new(move |name: &str, detail: &str| {
            // Surgery log always lands in rotate.log (C1448 §1.4),
            // including failure reasons, even with stdio detached.
            lock::append_rotate_log(&root_c, &role_c, name, detail);
            base(name, detail);
        })
    };
    let mut worker_params = params.clone();
    // Act under the lock-recorded caller, never the (unverified)
    // caller the worker entrypoint was handed.
    worker_params.caller = lock_caller;
    worker_params.opts.detached_worker = true;
    worker_params.opts.inline = false;
    // C1475 §2.2: a force launch's worker resumes the force tail
    // (`cmd_force_continue`) instead of a plain exec — the lock
    // mode written by the launching `cmd_force` is the dispatch.
    let force_mode = lock_value
        .as_ref()
        .and_then(|l| l.get("mode"))
        .and_then(Value::as_str)
        .is_some_and(|m| m == "force");
    // C1484 §1: a stop requested before dispatch never enters the
    // surgery at all — this thread performs the single claimed
    // finalization inline and releases the signal side at once.
    if controller.is_stop_requested() {
        if controller.claim_finalize() {
            finalize_worker_abort_on_signal(
                &root,
                &role,
                &term,
                deps,
                WORKER_SIGNAL_ABORT_REASON,
            );
        }
        controller.mark_done();
        return Err(fail_cli(
            7,
            format!("✗ rotate worker {WORKER_SIGNAL_ABORT_REASON}（已收尾释放）"),
        ));
    }
    // C1475 §5: a panic anywhere in the surgery must still run the
    // abort finalization (owned-lock cleanup + keep release)
    // instead of unwinding past it with the lock/keep stranded.
    let dispatch = std::panic::AssertUnwindSafe(|| {
        if force_mode {
            super::prepare::cmd_force_continue(&worker_params, deps, &combined)
        } else {
            cmd_exec(&worker_params, deps, &combined)
        }
    });
    match std::panic::catch_unwind(dispatch) {
        Ok(Ok(outcome)) => {
            controller.mark_done();
            Ok(outcome)
        }
        Ok(Err(e)) => {
            if controller.is_stop_requested() {
                // Cooperative abort: `exec_surgery` already ran
                // the single claimed finalization when it stopped
                // between steps — claiming again stands down, so
                // the lock is never mutated twice. Any other
                // pre-surgery error under a stop request finalizes
                // here, exactly once.
                if controller.claim_finalize() {
                    finalize_worker_abort_on_signal(&root, &role, &term, deps, &e.message);
                }
            } else if controller.claim_finalize() {
                // C1490 §II.2: ordinary failure finalization takes
                // the same single-claim discipline as the signal
                // path — whoever claims first finalizes, the other
                // thread stands down instead of收尾 twice.
                cleanup_owned_lock_on_abort(&root, &role, &term, deps, &e.message);
            }
            controller.mark_done();
            Err(e)
        }
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            let reason = format!("worker_panic: {detail}");
            lock::append_rotate_log(&root, &role, "worker_panic", &reason);
            combined("worker_panic", &reason);
            if controller.claim_finalize() {
                finalize_worker_abort_on_signal(&root, &role, &term, deps, &reason);
            }
            controller.mark_done();
            Err(fail_cli(
                7,
                format!("✗ rotate worker panic：{reason}（已收尾释放）"),
            ))
        }
    }
}

/// Unified abort finalization for the detached worker (C1475 §5):
/// release the pane `keep` (`set_keep(term, false)` — the inverse
/// of the native-direct stop-old hold, gated on this surgery
/// having enabled keep per C1490 §II.3), then run the owned-lock
/// abort cleanup. The assembled binary's `rotate-worker`
/// entrypoint reaches this only as the signal-side fallback of
/// [`finalize_worker_abort_after_signal`] after the cooperative
/// timeout (C1484 §1) — never literally inside a signal handler,
/// and never concurrently with the surgery thread's own claimed
/// finalization. Returns whether the owned lock cleanup acted.
pub fn finalize_worker_abort_on_signal(
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    reason: &str,
) -> bool {
    // C1490 §II.3: release keep only when *this* surgery enabled
    // it — never turn off a keep setting the seat already had.
    let keep_enabled = deps
        .worker_signal
        .as_ref()
        .is_some_and(|c| c.is_keep_enabled_by_surgery())
        || surgery::active_surgery_state()
            .filter(|s| s.root == root.to_string_lossy() && s.role == role)
            .is_some_and(|s| s.keep_enabled_by_surgery.load(Ordering::SeqCst));
    if keep_enabled && !term.trim().is_empty() && term != "—"
        && let Err(e) = deps.terminal_io.set_keep(term, false)
    {
            lock::append_rotate_log(
                root,
                role,
                "worker_abort_keep_release_failed",
                &e.message,
            );
    }
    cleanup_owned_lock_on_abort(root, role, term, deps, reason)
}

/// Abort cleanup for a lock owned by this process (JS
/// `cleanupOwnedLockOnAbort`): if the lock pid is ours and the
/// surgery has not already landed as blocked, finalize through
/// the unified failure pad — untouched sessions clear lock+label,
/// mutated sessions stay `blocked:true` / `rotating_blocked`.
/// Returns whether cleanup acted. Callers on the signal side must
/// go through the claimed/timeout discipline of
/// [`finalize_worker_abort_after_signal`] (C1484 §1), never call
/// this directly from a signal handler while surgery runs.
pub fn cleanup_owned_lock_on_abort(
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    reason: &str,
) -> bool {
    let Some(lock) = lock::read_rotate_lock(root, role) else {
        return false;
    };
    let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if pid != std::process::id() as i64 {
        return false;
    }
    let is_blue_green = lock.get("stagingTerm").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
        || lock.get("phase").and_then(Value::as_str) == Some("cutover_roster");
    if is_blue_green {
        lock::append_rotate_log(root, role, "worker_abort_blue_green_reconcile", reason);
        let _ = super::blue_green_ops::reconcile_dead_worker_rotate_lock(root, role, &lock, deps, &noop_log());
        return true;
    }
    let blocked = lock.get("blocked") == Some(&Value::Bool(true));
    let active = surgery::active_surgery_state().filter(|s| {
        s.root == root.to_string_lossy() && s.role == role
    });
    if blocked && active.is_none() {
        // Already finalized as blocked (W0-5): never downgrade.
        return false;
    }
    let session_mutated =
        active.as_ref().is_some_and(|s| s.session_mutated) || blocked;
    lock::append_rotate_log(root, role, "worker_abort", reason);
    let _ = surgery::finalize_failed_surgery(
        &surgery::FinalizeFailedParams {
            root: Some(root.to_path_buf()),
            role: role.to_string(),
            hc_term: Some(term.to_string()),
            reason: reason.to_string(),
            session_mutated,
            ..Default::default()
        },
        deps,
        None,
    );
    true
}
