use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Default deadline for single-call file tasks (ms).
pub const FILE_TASK_DEADLINE_MS: u64 = 3_000;
/// Deadline for multi-call file tasks such as folder walks, renders, and transcript scans (ms).
pub const FILE_LONG_TASK_DEADLINE_MS: u64 = 15_000;
/// Deadline for command/skill scans (ms).
pub const FILE_SCAN_DEADLINE_MS: u64 = 5 * 60_000;
/// Maximum single-read body size before streaming from an open descriptor (256 KiB).
pub const STREAM_CHUNK_BYTES: usize = 256 * 1024;
/// Threshold (ms) below which a local disk probe counts as fast.
pub const FAST_DISK_MS: f64 = 50.0;

const PROBE_BYTES: usize = 64 * 1024;
const SNIFF_BYTES: usize = 8192;
const WALK_MAX_ENTRIES: usize = 5_000;
const WALK_MAX_FOLDER_ENTRIES: usize = 1_000;
const WALK_MAX_DEPTH: usize = 6;
const WALK_SKIP: &[&str] = &[".git", "node_modules", "dist", "target", ".venv"];

/// Errors produced by [`FilePool`].
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum FilePoolError {
    /// Equivalent to TypeScript `FileBusyError` (`code = "file_busy"`).
    #[error("{0}")]
    Busy(String),
    /// The pool was reset/reconfigured while tasks were in flight or waiting.
    #[error("{0}")]
    Replaced(String),
    /// The last pool holder released the pool.
    #[error("{0}")]
    Stopped(String),
    /// A worker thread failed or exited unexpectedly.
    #[error("{0}")]
    WorkerFailed(String),
    /// The task itself returned an error.
    #[error("{0}")]
    TaskFailed(String),
}

impl FilePoolError {
    /// Returns `true` if this error corresponds to `FileBusyError`.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }

    /// Returns `"file_busy"` for busy errors, matching `FileBusyError.code`.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Busy(_) => Some("file_busy"),
            _ => None,
        }
    }
}

/// Thread-safe cancellation token mirroring `AbortSignal` / `AbortController`.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

struct CancelInner {
    cancelled: AtomicBool,
    next_id: AtomicU64,
    listeners: Mutex<HashMap<u64, Box<dyn FnOnce() + Send>>>,
}

impl Default for CancelInner {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            listeners: Mutex::new(HashMap::new()),
        }
    }
}

impl CancelToken {
    /// Creates a new active (non-cancelled) token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an already-cancelled token (equivalent to `AbortSignal.abort()`).
    pub fn aborted() -> Self {
        let token = Self::new();
        token.cancel();
        token
    }

    /// Cancels the token and triggers all registered listeners once.
    pub fn cancel(&self) {
        if self.inner.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let callbacks: Vec<Box<dyn FnOnce() + Send>> = {
            let mut guard = lock_unpoison(&self.inner.listeners);
            guard.drain().map(|(_, cb)| cb).collect()
        };
        for cb in callbacks {
            cb();
        }
    }

    /// Returns `true` if this token has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Registers a one-shot callback invoked upon cancellation (or immediately if already cancelled).
    pub fn on_cancel<F>(&self, callback: F) -> Option<u64>
    where
        F: FnOnce() + Send + 'static,
    {
        if self.is_cancelled() {
            callback();
            return None;
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = lock_unpoison(&self.inner.listeners);
        if self.is_cancelled() {
            drop(guard);
            callback();
            return None;
        }
        guard.insert(id, Box::new(callback));
        Some(id)
    }

    /// Removes a previously registered listener if it has not yet fired.
    pub fn remove_listener(&self, id: u64) {
        let mut guard = lock_unpoison(&self.inner.listeners);
        guard.remove(&id);
    }
}

/// Safe wrapper around an opened `std::fs::File` whose close state can be observed without `unsafe`.
#[derive(Debug)]
pub struct OpenedHandle {
    file: File,
    closed: Arc<AtomicBool>,
    size: u64,
}

impl OpenedHandle {
    /// Wraps an open `std::fs::File` with observable close state.
    pub fn new(file: File, size: u64) -> (Self, Arc<AtomicBool>) {
        let closed = Arc::new(AtomicBool::new(false));
        (
            Self {
                file,
                closed: Arc::clone(&closed),
                size,
            },
            closed,
        )
    }

    /// Returns the observed file size when opened.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the underlying `File` reference.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Returns the close-state flag (`true` once dropped/closed).
    pub fn closed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.closed)
    }
}

impl Drop for OpenedHandle {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// Shared slot tracking a descriptor opened by an in-flight `open` or `describe` task,
/// mirroring the `SharedArrayBuffer` `openedCell()` in `file-pool.ts`.
#[derive(Clone, Default)]
pub struct OpenedSlot {
    inner: Arc<Mutex<Option<OpenedHandle>>>,
}

impl OpenedSlot {
    /// Creates an empty slot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores an opened file handle in the slot.
    pub fn store(&self, handle: OpenedHandle) {
        let mut guard = lock_unpoison(&self.inner);
        *guard = Some(handle);
    }

    /// Takes the opened handle out of the slot, leaving it empty.
    pub fn take(&self) -> Option<OpenedHandle> {
        let mut guard = lock_unpoison(&self.inner);
        guard.take()
    }

    /// Drops any handle still stored in the slot, closing its OS file descriptor.
    pub fn abandon(&self) {
        let _ = self.take();
    }

    /// Returns `true` if a handle is currently held in the slot.
    pub fn has_handle(&self) -> bool {
        lock_unpoison(&self.inner).is_some()
    }

    /// Returns the close-state flag of the stored handle, if any.
    pub fn closed_flag(&self) -> Option<Arc<AtomicBool>> {
        lock_unpoison(&self.inner)
            .as_ref()
            .map(OpenedHandle::closed_flag)
    }
}

/// Discriminant for all 16 `FileTask` operations from `work/ovis/server/file-tasks.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileTaskOp {
    Info,
    Named,
    Within,
    Describe,
    Walk,
    Documents,
    AgyCatalog,
    RecordTail,
    AgyPending,
    ClaudeTasks,
    Commands,
    Render,
    Open,
    TextRead,
}

impl FileTaskOp {
    /// Returns the deadline in milliseconds for this task op under `options`.
    pub fn deadline_ms(self, options: &PoolOptions) -> u64 {
        match self {
            Self::Commands => options.scan_deadline_ms,
            Self::Render
            | Self::Walk
            | Self::Documents
            | Self::ClaudeTasks
            | Self::AgyCatalog
            | Self::AgyPending
            | Self::TextRead => options.long_deadline_ms,
            Self::Info
            | Self::Named
            | Self::Within
            | Self::Describe
            | Self::RecordTail
            | Self::Open => options.deadline_ms,
        }
    }

    /// Returns `true` if this op tracks an opened descriptor cell (`open` or `describe`).
    pub fn tracks_opened_slot(self) -> bool {
        matches!(self, Self::Open | Self::Describe)
    }
}

/// Range-request options for `FileTask::Open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenGet {
    pub range: Option<String>,
    pub if_range: bool,
}

impl OpenGet {
    /// Full file body request (`{ range: null, ifRange: false }`).
    pub fn whole() -> Self {
        Self {
            range: None,
            if_range: false,
        }
    }
}

/// Parsed byte range result mirroring `byteRange()` in `file-view.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ByteRange {
    Inclusive(u64, u64),
    Unsatisfiable,
}

/// Task payload mirroring `FileTask` in `work/ovis/server/file-tasks.ts`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum FileTask {
    Info {
        path: PathBuf,
    },
    Named {
        path: PathBuf,
    },
    Within {
        paths: Vec<PathBuf>,
        folder: PathBuf,
    },
    Describe {
        path: PathBuf,
        folder: PathBuf,
    },
    Walk {
        cwd: PathBuf,
    },
    Documents {
        cwd: PathBuf,
        paths: Option<Vec<PathBuf>>,
        budget_ms: Option<u64>,
    },
    AgyCatalog {
        path: PathBuf,
    },
    RecordTail {
        path: PathBuf,
    },
    AgyPending {
        path: PathBuf,
    },
    ClaudeTasks {
        path: PathBuf,
        live: bool,
        since: Option<i64>,
    },
    Commands {
        agent: String,
        cwd: Option<PathBuf>,
        home: PathBuf,
        server_env: BTreeMap<String, Option<String>>,
    },
    Render {
        path: PathBuf,
        within: Option<PathBuf>,
    },
    Open {
        path: PathBuf,
        get: Option<OpenGet>,
        fast_disk_ms: Option<f64>,
        within: Option<PathBuf>,
    },
    TextRead {
        path: PathBuf,
        cwd: PathBuf,
    },
}

impl FileTask {
    /// Returns the operation discriminant of this task.
    pub fn op(&self) -> FileTaskOp {
        match self {
            Self::Info { .. } => FileTaskOp::Info,
            Self::Named { .. } => FileTaskOp::Named,
            Self::Within { .. } => FileTaskOp::Within,
            Self::Describe { .. } => FileTaskOp::Describe,
            Self::Walk { .. } => FileTaskOp::Walk,
            Self::Documents { .. } => FileTaskOp::Documents,
            Self::AgyCatalog { .. } => FileTaskOp::AgyCatalog,
            Self::RecordTail { .. } => FileTaskOp::RecordTail,
            Self::AgyPending { .. } => FileTaskOp::AgyPending,
            Self::ClaudeTasks { .. } => FileTaskOp::ClaudeTasks,
            Self::Commands { .. } => FileTaskOp::Commands,
            Self::Render { .. } => FileTaskOp::Render,
            Self::Open { .. } => FileTaskOp::Open,
            Self::TextRead { .. } => FileTaskOp::TextRead,
        }
    }
}

/// File kind classification mirroring `FileKind` in `shared/protocol.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Pdf,
    Text,
    Binary,
}

/// File metadata mirroring `FileInfo` in `shared/protocol.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: String,
    pub mime: String,
    pub kind: FileKind,
}

/// Slash command summary for `FileTask::Commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandInfo {
    pub name: String,
    pub description: String,
}

/// Result of `FileTask::Open`, mirroring `OpenedFile` in `file-tasks.ts`.
#[derive(Debug)]
pub struct OpenedFile {
    pub size: u64,
    pub range: Option<ByteRange>,
    pub bytes: Option<Vec<u8>>,
    pub handle: Option<OpenedHandle>,
    pub fast: bool,
}

/// Output of executing a [`FileTask`].
#[derive(Debug)]
pub enum FileTaskResult {
    Info(Option<FileInfo>),
    InfoList(Vec<FileInfo>),
    Bool(bool),
    Walk(Vec<String>),
    Open(Option<OpenedFile>),
    Text(Option<String>),
    Commands(Vec<SlashCommandInfo>),
    Json(serde_json::Value),
    Null,
}

/// Worker execution function type.
pub type TaskExecutor =
    Arc<dyn Fn(FileTask, Option<&OpenedSlot>) -> Result<FileTaskResult, String> + Send + Sync>;

/// Inline execution function type (runs on the caller thread).
pub type InlineExecutor = Arc<dyn Fn(FileTask) -> Result<FileTaskResult, String> + Send + Sync>;

/// Configuration for [`FilePool`], mirroring `PoolOptions` in `file-pool.ts`.
#[derive(Clone)]
pub struct PoolOptions {
    pub workers: usize,
    pub waiting: usize,
    pub deadline_ms: u64,
    pub long_deadline_ms: u64,
    pub scan_deadline_ms: u64,
    pub scans: usize,
    pub task_scans: usize,
    pub inline: Option<InlineExecutor>,
    pub executor: TaskExecutor,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            workers: 4,
            waiting: 64,
            deadline_ms: FILE_TASK_DEADLINE_MS,
            long_deadline_ms: FILE_LONG_TASK_DEADLINE_MS,
            scan_deadline_ms: FILE_SCAN_DEADLINE_MS,
            scans: 2,
            task_scans: 1,
            inline: None,
            executor: Arc::new(default_execute_task),
        }
    }
}

/// Snapshot of current pool occupancy, mirroring `filePoolSize()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolSize {
    pub threads: usize,
    pub idle: usize,
    pub waiting: usize,
}

/// Handle representing a submitted task (similar to a `Promise<FileTaskResult>`).
pub struct TaskHandle {
    outcome: Arc<TaskOutcome>,
}

struct TaskOutcome {
    result: Mutex<Option<Result<FileTaskResult, FilePoolError>>>,
    cv: Condvar,
}

impl TaskOutcome {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn resolve(&self, value: Result<FileTaskResult, FilePoolError>) {
        let mut guard = lock_unpoison(&self.result);
        if guard.is_none() {
            *guard = Some(value);
            self.cv.notify_all();
        }
    }
}

impl TaskHandle {
    fn ready(value: Result<FileTaskResult, FilePoolError>) -> Self {
        let outcome = Arc::new(TaskOutcome::new());
        outcome.resolve(value);
        Self { outcome }
    }

    /// Blocks until the task settles and returns its result.
    pub fn wait(self) -> Result<FileTaskResult, FilePoolError> {
        let mut guard = lock_unpoison(&self.outcome.result);
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            guard = wait_unpoison(&self.outcome.cv, guard);
        }
    }

    /// Returns `true` if the task has already settled.
    pub fn is_settled(&self) -> bool {
        lock_unpoison(&self.outcome.result).is_some()
    }
}

/// Reference-counted holder guard returned by [`FilePool::hold`].
/// Calling [`PoolHold::release`] (idempotent) decrements the holder count and stops threads when it reaches zero.
pub struct PoolHold {
    inner: Arc<PoolInner>,
    released: AtomicBool,
}

impl PoolHold {
    /// Releases this hold (idempotent). When the last holder releases, all pool threads are ended.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut state = lock_unpoison(&self.inner.state);
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            end_threads_locked(&self.inner, &mut state, "the server stopped", true);
        }
    }
}

struct PendingTask {
    id: u64,
    task: FileTask,
    op: FileTaskOp,
    opened: Option<OpenedSlot>,
    outcome: Arc<TaskOutcome>,
    settled: AtomicBool,
    cancel_cleanup: Mutex<Option<(CancelToken, u64)>>,
    on_run: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl PendingTask {
    fn settle(&self, result: Result<FileTaskResult, FilePoolError>) -> bool {
        if self.settled.swap(true, Ordering::AcqRel) {
            return false;
        }
        if let Some((token, listener_id)) = lock_unpoison(&self.cancel_cleanup).take() {
            token.remove_listener(listener_id);
        }
        self.outcome.resolve(result);
        true
    }

    fn fire_on_run(&self) {
        if let Some(cb) = lock_unpoison(&self.on_run).take() {
            cb();
        }
    }
}

enum WorkerCommand {
    Run(Arc<PendingTask>),
    Terminate,
}

struct WorkerControl {
    cmd: Mutex<Option<WorkerCommand>>,
    cv: Condvar,
}

impl WorkerControl {
    fn new() -> Self {
        Self {
            cmd: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn send(&self, command: WorkerCommand) {
        let mut guard = lock_unpoison(&self.cmd);
        *guard = Some(command);
        self.cv.notify_one();
    }

    fn recv(&self) -> WorkerCommand {
        let mut guard = lock_unpoison(&self.cmd);
        loop {
            if let Some(cmd) = guard.take() {
                return cmd;
            }
            guard = wait_unpoison(&self.cv, guard);
        }
    }
}

struct WorkerEntry {
    control: Arc<WorkerControl>,
    pending: Option<Arc<PendingTask>>,
    orphaned: Option<OpenedSlot>,
}

struct PoolState {
    options: PoolOptions,
    next_task_id: u64,
    next_thread_id: u64,
    threads: HashMap<u64, WorkerEntry>,
    idle: Vec<u64>,
    queue: VecDeque<Arc<PendingTask>>,
    deadlines: HashMap<u64, (Instant, Arc<PendingTask>)>,
    holders: usize,
    ending_count: usize,
    ending_handles: Vec<JoinHandle<()>>,
    shutdown_timer: bool,
}

struct PoolInner {
    state: Mutex<PoolState>,
    timer_cv: Condvar,
    ended_cv: Condvar,
}

/// Bounded worker-thread pool for blocking filesystem operations.
///
/// Mirrors `work/ovis/server/file-pool.ts`.
pub struct FilePool {
    inner: Arc<PoolInner>,
    timer_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Default for FilePool {
    fn default() -> Self {
        Self::new(PoolOptions::default())
    }
}

impl FilePool {
    /// Creates a new [`FilePool`] with the given options.
    pub fn new(options: PoolOptions) -> Self {
        let inner = Arc::new(PoolInner {
            state: Mutex::new(PoolState {
                options,
                next_task_id: 1,
                next_thread_id: 1,
                threads: HashMap::new(),
                idle: Vec::new(),
                queue: VecDeque::new(),
                deadlines: HashMap::new(),
                holders: 0,
                ending_count: 0,
                ending_handles: Vec::new(),
                shutdown_timer: false,
            }),
            timer_cv: Condvar::new(),
            ended_cv: Condvar::new(),
        });

        let weak = Arc::downgrade(&inner);
        let handle = thread::spawn(move || deadline_timer_loop(weak));
        Self {
            inner,
            timer_handle: Mutex::new(Some(handle)),
        }
    }

    /// Replaces pool options and ends all existing threads with `"the file threads were replaced"`.
    pub fn set_options(&self, next: PoolOptions) {
        let mut state = lock_unpoison(&self.inner.state);
        state.options = next;
        end_threads_locked(
            &self.inner,
            &mut state,
            "the file threads were replaced",
            false,
        );
    }

    /// Resets pool options to [`PoolOptions::default()`] and ends all existing threads.
    pub fn reset_options(&self) {
        self.set_options(PoolOptions::default());
    }

    /// Acquires a reference-counted hold on the pool (`holdFilePool()`).
    pub fn hold(&self) -> PoolHold {
        let mut state = lock_unpoison(&self.inner.state);
        state.holders += 1;
        PoolHold {
            inner: Arc::clone(&self.inner),
            released: AtomicBool::new(false),
        }
    }

    /// Returns `{ threads, idle, waiting }` (`filePoolSize()`).
    pub fn size(&self) -> PoolSize {
        let state = lock_unpoison(&self.inner.state);
        PoolSize {
            threads: state.threads.len(),
            idle: state.idle.len(),
            waiting: state.queue.len(),
        }
    }

    /// Waits until all threads that were ended by `set_options` or `hold` release have exited
    /// and abandoned any orphaned descriptors (`fileThreadsClosed()`).
    pub fn threads_closed(&self) {
        let handles = {
            let mut state = lock_unpoison(&self.inner.state);
            while state.ending_count > 0 {
                state = wait_unpoison(&self.inner.ended_cv, state);
            }
            std::mem::take(&mut state.ending_handles)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// Submits a task without blocking, returning a [`TaskHandle`].
    pub fn submit(
        &self,
        task: FileTask,
        cancel: Option<&CancelToken>,
        on_run: Option<Box<dyn FnOnce() + Send>>,
    ) -> TaskHandle {
        let inline = {
            let state = lock_unpoison(&self.inner.state);
            state.options.inline.clone()
        };
        if let Some(inline_fn) = inline {
            let res = inline_fn(task).map_err(FilePoolError::TaskFailed);
            return TaskHandle::ready(res);
        }
        if let Some(tok) = cancel
            && tok.is_cancelled()
        {
            return TaskHandle::ready(Err(FilePoolError::Busy(
                "the request was cancelled".to_string(),
            )));
        }

        let op = task.op();
        let opened = if op.tracks_opened_slot() {
            Some(OpenedSlot::new())
        } else {
            None
        };

        let outcome = Arc::new(TaskOutcome::new());
        let mut state = lock_unpoison(&self.inner.state);
        let id = state.next_task_id;
        state.next_task_id += 1;

        let deadline_ms = op.deadline_ms(&state.options);
        let deadline = Instant::now() + Duration::from_millis(deadline_ms);

        let pending = Arc::new(PendingTask {
            id,
            task,
            op,
            opened,
            outcome: Arc::clone(&outcome),
            settled: AtomicBool::new(false),
            cancel_cleanup: Mutex::new(None),
            on_run: Mutex::new(on_run),
        });

        let can_run = may_run_locked(&state, op);
        let target_thread = if can_run {
            if let Some(tid) = state.idle.pop() {
                Some(tid)
            } else if state.threads.len() < state.options.workers {
                Some(spawn_worker_locked(&self.inner, &mut state))
            } else {
                None
            }
        } else {
            None
        };

        if let Some(tid) = target_thread {
            state.deadlines.insert(id, (deadline, Arc::clone(&pending)));
            self.inner.timer_cv.notify_one();
            run_on_thread_locked(&mut state, tid, Arc::clone(&pending));
            drop(state);
            attach_cancel_listener(&self.inner, &pending, cancel);
            pending.fire_on_run();
        } else if state.queue.len() < state.options.waiting {
            state.deadlines.insert(id, (deadline, Arc::clone(&pending)));
            self.inner.timer_cv.notify_one();
            state.queue.push_back(Arc::clone(&pending));
            drop(state);
            attach_cancel_listener(&self.inner, &pending, cancel);
        } else {
            drop(state);
            pending.settle(Err(FilePoolError::Busy(
                "every file thread is busy".to_string(),
            )));
        }

        TaskHandle { outcome }
    }

    /// Submits a task and blocks until it settles.
    pub fn run_task(
        &self,
        task: FileTask,
        cancel: Option<&CancelToken>,
        on_run: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<FileTaskResult, FilePoolError> {
        self.submit(task, cancel, on_run).wait()
    }
}

impl Drop for FilePool {
    fn drop(&mut self) {
        {
            let mut state = lock_unpoison(&self.inner.state);
            state.shutdown_timer = true;
            end_threads_locked(&self.inner, &mut state, "the server stopped", true);
            self.inner.timer_cv.notify_all();
        }
        if let Some(handle) = lock_unpoison(&self.timer_handle).take() {
            let _ = handle.join();
        }
    }
}

fn attach_cancel_listener(
    inner: &Arc<PoolInner>,
    pending: &Arc<PendingTask>,
    cancel: Option<&CancelToken>,
) {
    let Some(tok) = cancel else {
        return;
    };
    let inner_clone = Arc::clone(inner);
    let pending_clone = Arc::clone(pending);
    if let Some(listener_id) = tok.on_cancel(move || {
        expire_task(&inner_clone, &pending_clone, "the request was cancelled");
    }) {
        *lock_unpoison(&pending.cancel_cleanup) = Some((tok.clone(), listener_id));
        if pending.settled.load(Ordering::Acquire)
            && let Some((t, lid)) = lock_unpoison(&pending.cancel_cleanup).take()
        {
            t.remove_listener(lid);
        }
    }
}

fn expire_task(inner: &Arc<PoolInner>, pending: &Arc<PendingTask>, reason: &str) {
    {
        let mut state = lock_unpoison(&inner.state);
        state.deadlines.remove(&pending.id);
        if let Some(pos) = state.queue.iter().position(|p| p.id == pending.id) {
            state.queue.remove(pos);
        }
    }
    pending.settle(Err(FilePoolError::Busy(reason.to_string())));
}

fn may_run_locked(state: &PoolState, op: FileTaskOp) -> bool {
    if op == FileTaskOp::Documents {
        return !state.threads.values().any(|t| {
            t.pending
                .as_ref()
                .is_some_and(|p| p.op == FileTaskOp::Documents)
        });
    }
    if op != FileTaskOp::Commands && op != FileTaskOp::ClaudeTasks {
        return true;
    }
    let mut scanning = 0usize;
    let mut task_scanning = 0usize;
    for entry in state.threads.values() {
        if let Some(p) = &entry.pending {
            if p.op == FileTaskOp::Commands || p.op == FileTaskOp::ClaudeTasks {
                scanning += 1;
            }
            if p.op == FileTaskOp::ClaudeTasks {
                task_scanning += 1;
            }
        }
    }
    scanning < state.options.scans
        && (op != FileTaskOp::ClaudeTasks || task_scanning < state.options.task_scans)
}

fn next_waiting_locked(state: &mut PoolState) -> Option<Arc<PendingTask>> {
    let pos = state
        .queue
        .iter()
        .position(|p| may_run_locked(state, p.op))?;
    state.queue.remove(pos)
}

fn run_on_thread_locked(state: &mut PoolState, tid: u64, pending: Arc<PendingTask>) {
    if let Some(entry) = state.threads.get_mut(&tid) {
        entry.pending = Some(Arc::clone(&pending));
        entry.control.send(WorkerCommand::Run(pending));
    }
}

fn end_threads_locked(_inner: &Arc<PoolInner>, state: &mut PoolState, reason: &str, stopped: bool) {
    state.idle.clear();
    let old_threads: Vec<(u64, WorkerEntry)> = state.threads.drain().collect();
    let make_err = || {
        if stopped {
            FilePoolError::Stopped(reason.to_string())
        } else {
            FilePoolError::Replaced(reason.to_string())
        }
    };
    for (_tid, mut entry) in old_threads {
        if let Some(pending) = entry.pending.take() {
            state.deadlines.remove(&pending.id);
            pending.settle(Err(make_err()));
            entry.orphaned = pending.opened.clone();
        }
        state.ending_count += 1;
        entry.control.send(WorkerCommand::Terminate);
    }
    let queued: Vec<Arc<PendingTask>> = state.queue.drain(..).collect();
    for pending in queued {
        state.deadlines.remove(&pending.id);
        pending.settle(Err(make_err()));
    }
}

fn spawn_worker_locked(inner: &Arc<PoolInner>, state: &mut PoolState) -> u64 {
    let tid = state.next_thread_id;
    state.next_thread_id += 1;
    let control = Arc::new(WorkerControl::new());
    let executor = Arc::clone(&state.options.executor);
    let inner_clone = Arc::clone(inner);
    let control_clone = Arc::clone(&control);

    state.threads.insert(
        tid,
        WorkerEntry {
            control,
            pending: None,
            orphaned: None,
        },
    );

    let handle = thread::spawn(move || {
        worker_loop(tid, inner_clone, control_clone, executor);
    });
    state.ending_handles.push(handle);
    tid
}

fn worker_loop(
    tid: u64,
    inner: Arc<PoolInner>,
    control: Arc<WorkerControl>,
    executor: TaskExecutor,
) {
    let mut orphaned_slot: Option<OpenedSlot> = None;
    loop {
        match control.recv() {
            WorkerCommand::Terminate => {
                break;
            }
            WorkerCommand::Run(pending) => {
                let outcome = executor(pending.task.clone(), pending.opened.as_ref());
                let next_to_fire: Option<Arc<PendingTask>>;
                let should_exit: bool;

                {
                    let mut state = lock_unpoison(&inner.state);
                    state.deadlines.remove(&pending.id);
                    let still_active = state.threads.contains_key(&tid);
                    if let Some(entry) = state.threads.get_mut(&tid) {
                        entry.pending = None;
                    }

                    if pending.settled.load(Ordering::Acquire) {
                        // Task expired, cancelled, or thread was ended while running.
                        // Discard any returned OpenedFile handle and abandon opened slot.
                        drop(outcome);
                        if still_active {
                            if let Some(slot) = &pending.opened {
                                slot.abandon();
                            }
                        } else {
                            orphaned_slot = pending.opened.clone();
                        }
                    } else {
                        match outcome {
                            Ok(val) => {
                                if !pending.settle(Ok(val))
                                    && let Some(slot) = &pending.opened
                                {
                                    slot.abandon();
                                }
                            }
                            Err(msg) => {
                                if let Some(slot) = &pending.opened {
                                    slot.abandon();
                                }
                                pending.settle(Err(FilePoolError::TaskFailed(msg)));
                            }
                        }
                    }

                    if still_active {
                        if let Some(waiting) = next_waiting_locked(&mut state) {
                            run_on_thread_locked(&mut state, tid, Arc::clone(&waiting));
                            next_to_fire = Some(waiting);
                        } else {
                            state.idle.push(tid);
                            next_to_fire = None;
                        }
                        should_exit = false;
                    } else {
                        next_to_fire = None;
                        should_exit = true;
                    }
                }

                if let Some(next_task) = next_to_fire {
                    next_task.fire_on_run();
                }
                if should_exit {
                    break;
                }
            }
        }
    }

    // Worker has exited any in-flight syscall; safe to abandon orphaned descriptor now.
    if let Some(slot) = orphaned_slot {
        slot.abandon();
    }

    let mut state = lock_unpoison(&inner.state);
    if state.ending_count > 0 {
        state.ending_count -= 1;
        if state.ending_count == 0 {
            inner.ended_cv.notify_all();
        }
    }
}

fn deadline_timer_loop(weak: Weak<PoolInner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let expired: Vec<Arc<PendingTask>> = {
            let mut state = lock_unpoison(&inner.state);
            loop {
                if state.shutdown_timer {
                    return;
                }
                let now = Instant::now();
                let mut due = Vec::new();
                let mut earliest: Option<Instant> = None;
                let mut due_ids = Vec::new();
                for (&id, (deadline, pending)) in &state.deadlines {
                    if *deadline <= now {
                        due_ids.push(id);
                        due.push(Arc::clone(pending));
                    } else {
                        earliest = Some(match earliest {
                            Some(cur) => cur.min(*deadline),
                            None => *deadline,
                        });
                    }
                }
                if !due.is_empty() {
                    for id in due_ids {
                        state.deadlines.remove(&id);
                        if let Some(pos) = state.queue.iter().position(|p| p.id == id) {
                            state.queue.remove(pos);
                        }
                    }
                    break due;
                }
                if let Some(next_at) = earliest {
                    let wait = next_at.saturating_duration_since(now);
                    let (guard, _) = wait_timeout_unpoison(&inner.timer_cv, state, wait);
                    state = guard;
                } else {
                    state = wait_unpoison(&inner.timer_cv, state);
                }
            }
        };

        for pending in expired {
            pending.settle(Err(FilePoolError::Busy(
                "the file system did not answer in time".to_string(),
            )));
        }
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_unpoison<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    cv.wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_timeout_unpoison<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    dur: Duration,
) -> (std::sync::MutexGuard<'a, T>, std::sync::WaitTimeoutResult) {
    cv.wait_timeout(guard, dur)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Parses an HTTP `Range` header for a file of `size` bytes, mirroring `byteRange` in `file-view.ts`.
pub fn byte_range(header: Option<&str>, if_range: bool, size: u64) -> Option<ByteRange> {
    if header.is_none() || if_range || size == 0 {
        return None;
    }
    let header = header?.trim();
    let rest = header
        .strip_prefix("bytes=")
        .or_else(|| header.strip_prefix("BYTES="))
        .or_else(|| {
            if header
                .as_bytes()
                .get(..6)
                .is_some_and(|b| b.eq_ignore_ascii_case(b"bytes="))
            {
                Some(&header[6..])
            } else {
                None
            }
        })?;
    let (first, last) = rest.split_once('-')?;
    if !first.bytes().all(|b| b.is_ascii_digit()) || !last.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if first.is_empty() && last.is_empty() {
        return None;
    }
    if first.is_empty() {
        let suffix: u64 = last.parse().ok()?;
        if suffix == 0 {
            return Some(ByteRange::Unsatisfiable);
        }
        let start = size.saturating_sub(suffix);
        return Some(ByteRange::Inclusive(start, size - 1));
    }
    let start: u64 = first.parse().ok()?;
    if !last.is_empty() {
        let end: u64 = last.parse().ok()?;
        if end < start {
            return None;
        }
        if start >= size {
            return Some(ByteRange::Unsatisfiable);
        }
        return Some(ByteRange::Inclusive(start, end.min(size - 1)));
    }
    if start >= size {
        return Some(ByteRange::Unsatisfiable);
    }
    Some(ByteRange::Inclusive(start, size - 1))
}

fn guess_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some(
            "txt" | "log" | "md" | "markdown" | "csv" | "rs" | "py" | "go" | "c" | "h" | "cpp",
        ) => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs" | "cjs") => "application/javascript",
        Some("ts" | "tsx") => "application/typescript",
        Some("json" | "jsonl") => "application/json",
        Some("xml") => "application/xml",
        Some("yaml" | "yml") => "application/yaml",
        Some("toml") => "application/toml",
        Some("sh") => "application/x-sh",
        Some("sql") => "application/sql",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn kind_from(mime: &str, head: Option<&[u8]>) -> FileKind {
    if mime.starts_with("image/") && mime != "image/svg+xml" {
        return FileKind::Image;
    }
    if mime.starts_with("video/") {
        return FileKind::Video;
    }
    if mime.starts_with("audio/") {
        return FileKind::Audio;
    }
    if mime == "application/pdf" {
        return FileKind::Pdf;
    }
    if mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/javascript"
                | "application/typescript"
                | "application/xml"
                | "application/x-sh"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/sql"
                | "image/svg+xml"
        )
    {
        return FileKind::Text;
    }
    match head {
        Some(bytes) if !bytes.contains(&0) => FileKind::Text,
        _ => FileKind::Binary,
    }
}

fn format_system_time_iso(time: SystemTime) -> String {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{millis}")
}

/// Computes `FileInfo` for a regular file at `path`, returning `None` for directories or missing files.
pub fn file_info(path: &Path) -> Option<FileInfo> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mime = guess_mime(path);
    let head = if mime == "application/octet-stream" {
        File::open(path).ok().and_then(|mut f| {
            let mut buf = vec![0u8; SNIFF_BYTES];
            let n = f.read(&mut buf).ok()?;
            buf.truncate(n);
            Some(buf)
        })
    } else {
        None
    };
    let kind = kind_from(mime, head.as_deref());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let modified = meta
        .modified()
        .map(format_system_time_iso)
        .unwrap_or_else(|_| "0".to_string());
    Some(FileInfo {
        path: path.to_string_lossy().into_owned(),
        name,
        size: meta.len(),
        modified,
        mime: mime.to_string(),
        kind,
    })
}

/// Walks files under `cwd` (BFS, max depth 6, skipping `.git`/`node_modules`/`dist`/`target`/`.venv`),
/// mirroring `walkFiles` in `files.ts`.
pub fn walk_files(cwd: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut visited = 0usize;
    let mut level = vec![cwd.to_path_buf()];

    for _depth in 0..=WALK_MAX_DEPTH {
        if level.is_empty() || visited >= WALK_MAX_ENTRIES {
            break;
        }
        let mut next = Vec::new();
        for dir in level {
            if visited >= WALK_MAX_ENTRIES {
                break;
            }
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<(bool, bool, String, PathBuf)> = Vec::new();
            for entry in read_dir.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if WALK_SKIP.contains(&name.as_str()) {
                    continue;
                }
                entries.push((ft.is_dir(), ft.is_file(), name, entry.path()));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            let mut taken = 0usize;
            for (is_dir, is_file, _name, path) in entries {
                if visited >= WALK_MAX_ENTRIES {
                    break;
                }
                if is_dir {
                    visited += 1;
                    next.push(path);
                } else if is_file {
                    if taken >= WALK_MAX_FOLDER_ENTRIES {
                        continue;
                    }
                    visited += 1;
                    taken += 1;
                    if let Ok(rel) = path.strip_prefix(cwd) {
                        files.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        level = next;
    }
    files
}

/// Returns `true` if every path in `paths` resolves inside `folder`.
pub fn within_folder(paths: &[PathBuf], folder: &Path) -> bool {
    let Ok(root) = fs::canonicalize(folder) else {
        return false;
    };
    paths.iter().all(|p| {
        fs::canonicalize(p)
            .map(|c| c.starts_with(&root) && c != root)
            .unwrap_or(false)
    })
}

/// Opens a file and reads its body (or probes + hands over descriptor for large files on slow disks),
/// mirroring `open()` in `file-tasks.ts`.
pub fn open_file_task(
    path: &Path,
    get: Option<&OpenGet>,
    slot: Option<&OpenedSlot>,
    fast_disk_ms: f64,
    within: Option<&Path>,
) -> Option<OpenedFile> {
    let began = Instant::now();
    if let Some(folder) = within
        && !within_folder(&[path.to_path_buf()], folder)
    {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();

    let range = get.and_then(|g| byte_range(g.range.as_deref(), g.if_range, size));
    if get.is_none() || matches!(range, Some(ByteRange::Unsatisfiable)) {
        return Some(OpenedFile {
            size,
            range,
            bytes: None,
            handle: None,
            fast: false,
        });
    }

    let (start, end) = match range {
        Some(ByteRange::Inclusive(s, e)) => (s, e),
        _ => (0, size.saturating_sub(1)),
    };
    let length = if size == 0 {
        0usize
    } else {
        usize::try_from(end.saturating_sub(start).saturating_add(1)).ok()?
    };

    if length > STREAM_CHUNK_BYTES {
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut probe = vec![0u8; PROBE_BYTES.min(length)];
        let _ = file.read(&mut probe).ok()?;
        let elapsed_ms = began.elapsed().as_secs_f64() * 1000.0;
        if elapsed_ms >= fast_disk_ms {
            let (handle, _) = OpenedHandle::new(file, size);
            if let Some(s) = slot {
                let (slot_handle, _) = OpenedHandle::new(handle.file.try_clone().ok()?, size);
                s.store(slot_handle);
            }
            return Some(OpenedFile {
                size,
                range,
                bytes: None,
                handle: Some(handle),
                fast: false,
            });
        }
        if within.is_some() {
            let (handle, _) = OpenedHandle::new(file, size);
            return Some(OpenedFile {
                size,
                range,
                bytes: None,
                handle: Some(handle),
                fast: cfg!(target_os = "linux"),
            });
        }
        return Some(OpenedFile {
            size,
            range,
            bytes: None,
            handle: None,
            fast: true,
        });
    }

    let mut bytes = vec![0u8; length];
    if length > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut got = 0usize;
        while got < length {
            let n = file.read(&mut bytes[got..]).ok()?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got != length {
            return None;
        }
    }
    Some(OpenedFile {
        size,
        range,
        bytes: Some(bytes),
        handle: None,
        fast: false,
    })
}

fn scan_commands(
    agent: &str,
    cwd: Option<&Path>,
    home: &Path,
    server_env: &BTreeMap<String, Option<String>>,
) -> Vec<SlashCommandInfo> {
    let mut commands = Vec::new();
    let mut seen = HashSet::new();

    if agent == "claude" {
        seen.insert("clear".to_string());
        commands.push(SlashCommandInfo {
            name: "clear".to_string(),
            description: "Clear conversation history".to_string(),
        });
    }

    let mut skill_roots = Vec::new();
    if let Some(c) = cwd {
        skill_roots.push(c.join(".claude").join("skills"));
    }
    skill_roots.push(home.join(".claude").join("skills"));

    let name_re = Regex::new(r"(?m)^name:\s*(.+?)\s*$").ok();
    for root in skill_roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let skill_md = entry.path().join("SKILL.md");
            let Ok(text) = fs::read_to_string(&skill_md) else {
                continue;
            };
            let name = name_re
                .as_ref()
                .and_then(|re| re.captures(&text))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
            if seen.insert(name.clone()) {
                commands.push(SlashCommandInfo {
                    name,
                    description: String::new(),
                });
            }
        }
    }

    if agent == "pi"
        && let Some(Some(agent_dir)) = server_env.get("PI_CODING_AGENT_DIR")
    {
        let prompts_dir = PathBuf::from(agent_dir).join("prompts");
        if let Ok(entries) = fs::read_dir(prompts_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("md")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                    && seen.insert(stem.to_string())
                {
                    commands.push(SlashCommandInfo {
                        name: stem.to_string(),
                        description: String::new(),
                    });
                }
            }
        }
    }

    commands
}

/// Default worker task executor used by [`PoolOptions::default`].
pub fn default_execute_task(
    task: FileTask,
    slot: Option<&OpenedSlot>,
) -> Result<FileTaskResult, String> {
    match task {
        FileTask::Info { path } => Ok(FileTaskResult::Info(file_info(&path))),
        FileTask::Within { paths, folder } => {
            Ok(FileTaskResult::Bool(within_folder(&paths, &folder)))
        }
        FileTask::Walk { cwd } => Ok(FileTaskResult::Walk(walk_files(&cwd))),
        FileTask::Open {
            path,
            get,
            fast_disk_ms,
            within,
        } => Ok(FileTaskResult::Open(open_file_task(
            &path,
            get.as_ref(),
            slot,
            fast_disk_ms.unwrap_or(FAST_DISK_MS),
            within.as_deref(),
        ))),
        FileTask::Describe { path, folder } => {
            if !within_folder(std::slice::from_ref(&path), &folder) {
                return Ok(FileTaskResult::Null);
            }
            if let Ok(file) = File::open(&path)
                && let Ok(meta) = file.metadata()
                && meta.is_file()
            {
                let (handle, _) = OpenedHandle::new(file, meta.len());
                if let Some(s) = slot {
                    s.store(handle);
                }
                let info = file_info(&path);
                if let Some(s) = slot {
                    s.abandon();
                }
                return Ok(FileTaskResult::Info(info));
            }
            Ok(FileTaskResult::Null)
        }
        FileTask::Commands {
            agent,
            cwd,
            home,
            server_env,
        } => Ok(FileTaskResult::Commands(scan_commands(
            &agent,
            cwd.as_deref(),
            &home,
            &server_env,
        ))),
        FileTask::Documents { cwd, .. } => {
            let docs = walk_files(&cwd)
                .into_iter()
                .filter(|f| f.ends_with(".md") || f.ends_with(".markdown"))
                .collect();
            Ok(FileTaskResult::Walk(docs))
        }
        FileTask::ClaudeTasks { .. } => Ok(FileTaskResult::Json(serde_json::json!([]))),
        FileTask::Named { .. }
        | FileTask::AgyCatalog { .. }
        | FileTask::RecordTail { .. }
        | FileTask::AgyPending { .. }
        | FileTask::Render { .. }
        | FileTask::TextRead { .. } => Ok(FileTaskResult::Null),
    }
}
