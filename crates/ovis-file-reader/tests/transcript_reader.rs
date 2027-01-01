use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use ovis_file_reader::file_pool::CancelToken;
use ovis_file_reader::transcript_reader::{
    FileStats, FilesystemInfo, NativeTranscriptIo, ReadOptions, ReaderSize, SystemClock,
    TranscriptClock, TranscriptError, TranscriptHandle, TranscriptIo, TranscriptReader,
    is_local_filesystem_type, transcript_version,
};
use tempfile::tempdir;

struct SignalGate {
    state: Mutex<(bool, bool)>, // (entered, open)
    cv: Condvar,
}

impl SignalGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        })
    }

    fn resolve(&self) {
        let mut g = self.state.lock().unwrap();
        g.1 = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut g = self.state.lock().unwrap();
        g.0 = true;
        self.cv.notify_all();
        while !g.1 {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn wait_entered(&self) {
        let mut g = self.state.lock().unwrap();
        while !g.0 {
            g = self.cv.wait(g).unwrap();
        }
    }
}

struct ManualClock {
    now_ms: AtomicU64,
    perf_ms: Mutex<f64>,
}

impl ManualClock {
    fn new(now_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicU64::new(now_ms),
            perf_ms: Mutex::new(0.0),
        })
    }

    fn set_now(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }

    fn advance_now(&self, delta: u64) {
        self.now_ms.fetch_add(delta, Ordering::SeqCst);
    }

    fn advance_perf(&self, delta: f64) {
        let mut p = self.perf_ms.lock().unwrap();
        *p += delta;
    }
}

impl TranscriptClock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn perf_now_ms(&self) -> f64 {
        *self.perf_ms.lock().unwrap()
    }
}

fn default_stat() -> FileStats {
    FileStats {
        dev: 1,
        ino: 2,
        size: 4,
        mtime_ms: 1.0,
        ctime_ms: 1.0,
        is_file: true,
    }
}

type PathStatFn = Box<dyn Fn(&str, bool) -> Result<FileStats, TranscriptError> + Send + Sync>;

struct MockBackend {
    opened: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
    reads: Mutex<Vec<String>>,
    read_log: Mutex<Vec<String>>,
    buffers: Mutex<Vec<usize>>,
    opening: Mutex<HashMap<String, Arc<SignalGate>>>,
    reading: Mutex<HashMap<String, Arc<SignalGate>>>,
    reading_by_pos: Mutex<HashMap<u64, Arc<SignalGate>>>,
    closing: Mutex<HashMap<String, Arc<SignalGate>>>,
    fail_method: Mutex<Option<(String, String)>>,
    path_stat_override: Mutex<Option<PathStatFn>>,
    fd_stat_count: AtomicUsize,
    path_stat_count: AtomicUsize,
}

impl MockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            opened: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            read_log: Mutex::new(Vec::new()),
            buffers: Mutex::new(Vec::new()),
            opening: Mutex::new(HashMap::new()),
            reading: Mutex::new(HashMap::new()),
            reading_by_pos: Mutex::new(HashMap::new()),
            closing: Mutex::new(HashMap::new()),
            fail_method: Mutex::new(None),
            path_stat_override: Mutex::new(None),
            fd_stat_count: AtomicUsize::new(0),
            path_stat_count: AtomicUsize::new(0),
        })
    }

    fn opened(&self) -> Vec<String> {
        self.opened.lock().unwrap().clone()
    }

    fn closed(&self) -> Vec<String> {
        self.closed.lock().unwrap().clone()
    }

    fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }

    fn read_log(&self) -> Vec<String> {
        self.read_log.lock().unwrap().clone()
    }

    fn buffers(&self) -> Vec<usize> {
        self.buffers.lock().unwrap().clone()
    }
}

struct MockHandle {
    path: String,
    backend: Arc<MockBackend>,
}

impl TranscriptHandle for MockHandle {
    fn stat(&self) -> Result<FileStats, TranscriptError> {
        self.backend.fd_stat_count.fetch_add(1, Ordering::SeqCst);
        if let Some((ref bad, ref method)) = *self.backend.fail_method.lock().unwrap()
            && *bad == self.path
            && method == "stat"
        {
            return Err(TranscriptError::Other("synthetic stat".to_string()));
        }
        Ok(default_stat())
    }

    fn read(&self, buf: &mut [u8], position: u64) -> Result<usize, TranscriptError> {
        if let Some((ref bad, ref method)) = *self.backend.fail_method.lock().unwrap()
            && *bad == self.path
            && method == "read"
        {
            return Err(TranscriptError::Other("synthetic read".to_string()));
        }
        self.backend
            .read_log
            .lock()
            .unwrap()
            .push(format!("read {position}"));
        self.backend
            .buffers
            .lock()
            .unwrap()
            .push(buf.as_ptr() as usize);
        let pos_gate = self
            .backend
            .reading_by_pos
            .lock()
            .unwrap()
            .get(&position)
            .cloned();
        if let Some(gate) = pos_gate {
            gate.wait();
        }
        self.backend.reads.lock().unwrap().push(self.path.clone());
        let read_gate = self
            .backend
            .reading
            .lock()
            .unwrap()
            .get(&self.path)
            .cloned();
        if let Some(gate) = read_gate {
            gate.wait();
        }
        let data = b"abcd";
        let pos = usize::try_from(position).unwrap_or(data.len());
        if pos >= data.len() {
            self.backend
                .read_log
                .lock()
                .unwrap()
                .push(format!("done {position}"));
            return Ok(0);
        }
        let n = (data.len() - pos).min(buf.len());
        buf[..n].copy_from_slice(&data[pos..pos + n]);
        self.backend
            .read_log
            .lock()
            .unwrap()
            .push(format!("done {position}"));
        Ok(n)
    }

    fn close(&self) -> Result<(), TranscriptError> {
        if let Some((ref bad, ref method)) = *self.backend.fail_method.lock().unwrap()
            && *bad == self.path
            && method == "close"
        {
            return Err(TranscriptError::Other("synthetic close".to_string()));
        }
        self.backend.closed.lock().unwrap().push(self.path.clone());
        let close_gate = self
            .backend
            .closing
            .lock()
            .unwrap()
            .get(&self.path)
            .cloned();
        if let Some(gate) = close_gate {
            gate.wait();
        }
        Ok(())
    }
}

impl TranscriptIo for MockBackend {
    fn open(&self, path: &Path) -> Result<Arc<dyn TranscriptHandle>, TranscriptError> {
        let p = path.to_string_lossy().into_owned();
        if let Some((ref bad, ref method)) = *self.fail_method.lock().unwrap()
            && *bad == p
            && method == "open"
        {
            return Err(TranscriptError::Other("synthetic open".to_string()));
        }
        self.opened.lock().unwrap().push(p.clone());
        let open_gate = self.opening.lock().unwrap().get(&p).cloned();
        if let Some(gate) = open_gate {
            gate.wait();
        }
        Ok(Arc::new(MockHandle {
            path: p,
            backend: Arc::new(MockBackendRef::clone_from(self)),
        }))
    }

    fn stat(&self, path: &Path, follow: bool) -> Result<FileStats, TranscriptError> {
        self.path_stat_count.fetch_add(1, Ordering::SeqCst);
        let p = path.to_string_lossy().into_owned();
        if let Some(ref f) = *self.path_stat_override.lock().unwrap() {
            return f(&p, follow);
        }
        Ok(default_stat())
    }
}

// Helper wrapper so MockBackend can implement TranscriptIo via Arc<MockBackend>
struct MockIo(Arc<MockBackend>);
struct MockBackendRef;
impl MockBackendRef {
    fn clone_from(_b: &MockBackend) -> MockBackend {
        // Not used because we always wrap via MockIo(Arc<MockBackend>)
        unreachable!()
    }
}

impl TranscriptIo for MockIo {
    fn open(&self, path: &Path) -> Result<Arc<dyn TranscriptHandle>, TranscriptError> {
        let p = path.to_string_lossy().into_owned();
        if let Some((ref bad, ref method)) = *self.0.fail_method.lock().unwrap()
            && *bad == p
            && method == "open"
        {
            return Err(TranscriptError::Other("synthetic open".to_string()));
        }
        self.0.opened.lock().unwrap().push(p.clone());
        let open_gate = self.0.opening.lock().unwrap().get(&p).cloned();
        if let Some(gate) = open_gate {
            gate.wait();
        }
        Ok(Arc::new(MockHandle {
            path: p,
            backend: Arc::clone(&self.0),
        }))
    }

    fn stat(&self, path: &Path, follow: bool) -> Result<FileStats, TranscriptError> {
        self.0.path_stat_count.fetch_add(1, Ordering::SeqCst);
        let p = path.to_string_lossy().into_owned();
        if let Some(ref f) = *self.0.path_stat_override.lock().unwrap() {
            return f(&p, follow);
        }
        Ok(default_stat())
    }
}

fn wait_until(mut pred: impl FnMut() -> bool) {
    for _ in 0..500 {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

// 1. "bounds physical work and lets a healthy path pass one held path"
#[test]
fn bounds_physical_work_and_lets_healthy_path_pass_held_path() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let held = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("held".to_string(), Arc::clone(&held));

    let first = reader.submit("held", ReadOptions::default(), |file| file.read(0, 4));
    held.wait_entered();

    let healthy = reader
        .read("healthy", ReadOptions::default(), |file| file.read(1, 2))
        .unwrap();
    assert_eq!(healthy, b"bc");

    let second = reader.submit("held", ReadOptions::default(), |file| file.read(0, 1));
    assert_eq!(b.opened(), vec!["held", "healthy"]);
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 1,
            waiting: 1,
            paths: 1
        }
    );

    held.resolve();
    assert_eq!(first.join().unwrap(), b"abcd");
    assert_eq!(second.join().unwrap(), b"a");
    assert_eq!(reader.size().active, 0);
}

// 2. "admits an immediately runnable healthy path when one held path fills the metadata queue"
#[test]
fn admits_immediately_runnable_healthy_path_when_held_fills_queue() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 2);
    let gate = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("held".to_string(), Arc::clone(&gate));

    let first = reader.submit("held", ReadOptions::default(), |file| file.read(0, 4));
    gate.wait_entered();
    let q1 = reader.submit("held", ReadOptions::default(), |file| file.read(0, 1));
    let q2 = reader.submit("held", ReadOptions::default(), |file| file.read(0, 1));

    let refused = reader.read("held", ReadOptions::default(), |file| file.read(0, 1));
    assert!(refused.unwrap_err().is_busy());

    let healthy = reader
        .read("healthy", ReadOptions::default(), |file| file.read(1, 2))
        .unwrap();
    assert_eq!(healthy, b"bc");
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 1,
            waiting: 2,
            paths: 1
        }
    );
    assert_eq!(b.opened(), vec!["held", "healthy"]);

    gate.resolve();
    first.join().unwrap();
    q1.join().unwrap();
    q2.join().unwrap();
}

// 3. "retains both physical leases through cancellation, reset and pending close"
#[test]
fn retains_both_physical_leases_through_cancellation_reset_and_pending_close() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 2);
    let gate = SignalGate::new();
    let close = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&gate));
    b.reading
        .lock()
        .unwrap()
        .insert("b".to_string(), Arc::clone(&gate));
    b.closing
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&close));

    let a = reader.submit("a", ReadOptions::default(), |file| file.read(0, 4));
    let bb = reader.submit("b", ReadOptions::default(), |file| file.read(0, 4));
    wait_until(|| b.reads().len() == 2);

    reader.reset();
    assert!(a.join().unwrap_err().is_busy());
    assert!(bb.join().unwrap_err().is_busy());

    let next = reader.submit("a", ReadOptions::default(), |file| file.read(0, 4));
    let healthy = reader.submit("c", ReadOptions::default(), |file| file.read(0, 4));
    let d_err = reader
        .read("d", ReadOptions::default(), |file| file.read(0, 4))
        .unwrap_err();
    assert!(d_err.is_busy());
    assert_eq!(b.opened().len(), 2);

    gate.resolve();
    assert_eq!(healthy.join().unwrap(), b"abcd");
    assert_eq!(b.opened().len(), 3);
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 1,
            waiting: 1,
            paths: 1
        }
    );

    close.resolve();
    assert_eq!(next.join().unwrap(), b"abcd");
    assert_eq!(b.opened().len(), 4);
    assert_eq!(b.opened().last().map(String::as_str), Some("a"));
}

// 4. "closes a late open after abort without starting a read or admitting its replacement"
#[test]
fn closes_late_open_after_abort_without_starting_read_or_admitting_replacement() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 1, 32);
    let gate = SignalGate::new();
    let close = SignalGate::new();
    b.opening
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&gate));
    b.closing
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&close));

    let abort = CancelToken::new();
    let first = reader.submit(
        "a",
        ReadOptions {
            cancel: Some(abort.clone()),
            ..ReadOptions::default()
        },
        |file| file.read(0, 4),
    );
    gate.wait_entered();
    abort.cancel();
    assert!(first.join().unwrap_err().is_busy());

    let next = reader.submit("b", ReadOptions::default(), |file| file.read(0, 4));
    gate.resolve();
    close.wait_entered();

    assert_eq!(b.closed(), vec!["a"]);
    assert!(b.reads().is_empty());
    assert_eq!(b.opened(), vec!["a"]);

    close.resolve();
    assert_eq!(next.join().unwrap(), b"abcd");
}

// 5. "never opens cancelled queued work and bounds a wait by its deadline"
#[test]
fn never_opens_cancelled_queued_work_and_bounds_wait_by_deadline() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 1, 32);
    let gate = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&gate));

    let first = reader.submit("a", ReadOptions::default(), |file| file.read(0, 4));
    gate.wait_entered();

    let abort = CancelToken::new();
    let queued = reader.submit(
        "b",
        ReadOptions {
            cancel: Some(abort.clone()),
            ..ReadOptions::default()
        },
        |file| file.read(0, 4),
    );
    abort.cancel();
    assert!(queued.join().unwrap_err().is_busy());

    let now = SystemClock::new().now_ms();
    let timed_out = reader.read(
        "c",
        ReadOptions {
            deadline: Some(now + 20),
            ..ReadOptions::default()
        },
        |file| file.read(0, 4),
    );
    assert!(timed_out.unwrap_err().is_busy());
    assert_eq!(b.opened(), vec!["a"]);

    gate.resolve();
    first.join().unwrap();
}

// 6-9. it.each(["open", "stat", "read", "close"])("releases a settled %s failure and serves the next path")
fn assert_releases_settled_failure(method: &str) {
    let b = MockBackend::new();
    *b.fail_method.lock().unwrap() = Some(("bad".to_string(), method.to_string()));
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 1, 32);

    let err = reader
        .read("bad", ReadOptions::default(), |file| file.read(0, 4))
        .unwrap_err();
    assert!(err.to_string().contains(&format!("synthetic {method}")));

    let good = reader
        .read("good", ReadOptions::default(), |file| file.read(0, 4))
        .unwrap();
    assert_eq!(good, b"abcd");
    assert_eq!(reader.size().active, 0);
}

#[test]
fn releases_settled_open_failure_and_serves_next_path() {
    assert_releases_settled_failure("open");
}

#[test]
fn releases_settled_stat_failure_and_serves_next_path() {
    assert_releases_settled_failure("stat");
}

#[test]
fn releases_settled_read_failure_and_serves_next_path() {
    assert_releases_settled_failure("read");
}

#[test]
fn releases_settled_close_failure_and_serves_next_path() {
    assert_releases_settled_failure("close");
}

// 10. "reads owned explicit-position windows and identifies replacement after the lease closes"
#[test]
fn reads_owned_explicit_position_windows_and_identifies_replacement() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let next = dir.path().join("replacement");
    fs::write(&path, "first line\nsecond line\n").unwrap();
    fs::write(&next, "replacement\n").unwrap();

    let reader = TranscriptReader::default();
    let before = reader
        .read(&path, ReadOptions::default(), |file| {
            let before = file.stat()?;
            let stats = file.stats()?;
            assert_eq!(transcript_version(&stats), Some(before.clone()));
            assert!(stats.ctime_ms > 0.0);
            let second = file.read(11, 12)?;
            assert_eq!(second, b"second line\n");
            assert_eq!(file.read(0, 5)?, b"first");
            assert_eq!(second, b"second line\n");
            assert_eq!(file.path_version()?.unwrap().id, before.id);
            assert_eq!(file.read(0, 5)?, b"first");
            Ok(before)
        })
        .unwrap();

    fs::rename(&next, &path).unwrap();
    let after_id = reader
        .read(&path, ReadOptions::default(), |file| {
            Ok(file.initial().id.clone())
        })
        .unwrap();
    assert_ne!(after_id, before.id);
    let content = reader
        .read(&path, ReadOptions::default(), |file| file.read(0, 100))
        .unwrap();
    assert_eq!(content, b"replacement\n");
}

// 11. "keeps pinned bytes distinct from a changed named identity and rejects mismatched admission"
#[test]
fn keeps_pinned_bytes_distinct_from_changed_named_identity_and_rejects_mismatched_admission() {
    let b = MockBackend::new();
    let named = Arc::new(Mutex::new(default_stat()));
    let named_for_stat = Arc::clone(&named);
    *b.path_stat_override.lock().unwrap() = Some(Box::new(move |_, _| {
        Ok(named_for_stat.lock().unwrap().clone())
    }));

    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let named_for_cb = Arc::clone(&named);
    reader
        .read("file", ReadOptions::default(), move |file| {
            let before = file.initial().clone();
            assert_eq!(file.read(0, 4)?, b"abcd");
            {
                let mut replacement = default_stat();
                replacement.ino = 3;
                *named_for_cb.lock().unwrap() = replacement;
            }
            assert_ne!(file.path_version()?.unwrap().id, before.id);
            assert_eq!(file.stat()?.id, before.id);
            assert_eq!(file.read(1, 2)?, b"bc");
            Ok(())
        })
        .unwrap();

    let called = Arc::new(AtomicBool::new(false));
    let called_cb = Arc::clone(&called);
    let err = reader
        .read("file", ReadOptions::default(), move |_| {
            called_cb.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err();
    assert!(err.to_string().contains("the transcript was replaced"));
    assert!(!called.load(Ordering::SeqCst));
    assert_eq!(b.closed(), vec!["file", "file"]);
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 0,
            waiting: 0,
            paths: 0
        }
    );
}

// 12. "checks a path by its own entry unless told to follow a link to the transcript"
#[test]
fn checks_path_by_own_entry_unless_told_to_follow_link() {
    let b = MockBackend::new();
    let asked = Arc::new(Mutex::new(Vec::<bool>::new()));
    let asked_cb = Arc::clone(&asked);
    *b.path_stat_override.lock().unwrap() = Some(Box::new(move |_, follow| {
        asked_cb.lock().unwrap().push(follow);
        if follow {
            Ok(default_stat())
        } else {
            let mut link = default_stat();
            link.ino = 9;
            link.is_file = false;
            Ok(link)
        }
    }));

    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let err = reader
        .read("file", ReadOptions::default(), |_| Ok("read"))
        .unwrap_err();
    assert!(err.to_string().contains("the transcript was replaced"));

    let res = reader
        .read(
            "file",
            ReadOptions {
                follow: true,
                ..ReadOptions::default()
            },
            |file| {
                assert_eq!(file.path_version()?.unwrap().id, file.initial().id);
                Ok("read")
            },
        )
        .unwrap();
    assert_eq!(res, "read");
    assert_eq!(*asked.lock().unwrap(), vec![false, true, true]);
    assert_eq!(b.closed(), vec!["file", "file"]);
}

// 13. "exposes the metadata checked at admission without another stat"
#[test]
fn exposes_metadata_checked_at_admission_without_another_stat() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    reader
        .read("file", ReadOptions::default(), |file| {
            assert_eq!(
                file.initial(),
                &transcript_version(&default_stat()).unwrap()
            );
            file.read(0, 4)
        })
        .unwrap();
    assert_eq!(b.fd_stat_count.load(Ordering::SeqCst), 1);
    assert_eq!(b.path_stat_count.load(Ordering::SeqCst), 1);
    assert_eq!(b.closed(), vec!["file"]);
}

// 14. "enforces the absolute deadline before a late callback can publish ahead of its timer"
#[test]
fn enforces_absolute_deadline_before_late_callback_can_publish() {
    let b = MockBackend::new();
    let clock = ManualClock::new(10_000);
    let deadline = 10_010;
    let reader = TranscriptReader::with_clock(
        Arc::new(MockIo(Arc::clone(&b))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let clock_cb = Arc::clone(&clock);
    let err = reader
        .read(
            "a",
            ReadOptions {
                deadline: Some(deadline),
                ..ReadOptions::default()
            },
            move |_| {
                clock_cb.set_now(deadline + 1);
                Ok("late")
            },
        )
        .unwrap_err();
    assert!(err.is_busy());
    reader.settled();
    assert_eq!(b.closed(), vec!["a"]);
}

// 15. "rejects an undefined callback error rather than publishing undefined success"
#[test]
fn rejects_empty_callback_error_rather_than_publishing_success() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let res: Result<(), TranscriptError> = reader.read("a", ReadOptions::default(), |_| {
        Err(TranscriptError::Other(String::new()))
    });
    assert!(res.is_err());
    assert_eq!(b.closed(), vec!["a"]);
}

// 16. "checks the absolute deadline after a pending close settles before the timer can run"
#[test]
fn checks_absolute_deadline_after_pending_close_settles() {
    let b = MockBackend::new();
    let gate = SignalGate::new();
    b.closing
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&gate));
    let clock = ManualClock::new(10_000);
    let deadline = 10_010;
    let reader = TranscriptReader::with_clock(
        Arc::new(MockIo(Arc::clone(&b))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );

    let pending = reader.submit(
        "a",
        ReadOptions {
            deadline: Some(deadline),
            ..ReadOptions::default()
        },
        |_| Ok("late"),
    );
    gate.wait_entered();
    assert_eq!(b.closed(), vec!["a"]);
    clock.set_now(deadline + 1);
    gate.resolve();
    assert!(pending.join().unwrap_err().is_busy());
    reader.settled();
    assert_eq!(reader.size().active, 0);
}

// 17. "hands a window's buffer to another lease only once every read into it has settled"
#[test]
fn hands_window_buffer_to_another_lease_only_once_read_settled() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let held = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("held".to_string(), Arc::clone(&held));

    let abort = CancelToken::new();
    let cancelled = reader.submit(
        "held",
        ReadOptions {
            cancel: Some(abort.clone()),
            ..ReadOptions::default()
        },
        |file| file.window(0, 4),
    );
    held.wait_entered();
    abort.cancel();
    assert!(cancelled.join().unwrap_err().is_busy());

    let next = reader
        .read("next", ReadOptions::default(), |file| file.window(1, 2))
        .unwrap();
    assert_eq!(next, b"bc");
    let bufs_after_next = b.buffers();
    assert_ne!(bufs_after_next[1], bufs_after_next[0]);

    held.resolve();
    reader.settled();

    reader
        .read("last", ReadOptions::default(), |file| file.window(0, 4))
        .unwrap();
    let bufs_after_last = b.buffers();
    assert!(bufs_after_last[2] == bufs_after_last[0] || bufs_after_last[2] == bufs_after_last[1]);

    assert_eq!(reader.spare_count(), 2);
    reader.reset();
    assert_eq!(reader.spare_count(), 0);
    reader
        .read("after", ReadOptions::default(), |file| file.window(0, 4))
        .unwrap();
    assert_eq!(reader.spare_count(), 1);
}

// 18. "never keeps the process alive for a read's deadline alone"
#[test]
fn never_keeps_process_alive_for_read_deadline_alone() {
    let b = MockBackend::new();
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);
    let now = SystemClock::new().now_ms();
    let res = reader
        .read(
            "a",
            ReadOptions {
                deadline: Some(now + 60_000),
                ..ReadOptions::default()
            },
            |file| Ok(file.deadline()),
        )
        .unwrap();
    assert_eq!(res, Some(now + 60_000));
    // Dropping reader exits the deadline timer cleanly without waiting 60s
    let started = std::time::Instant::now();
    drop(reader);
    assert!(started.elapsed() < Duration::from_secs(2));
}

// 19. "counts a read's budget from its lease, not from its wait behind another read of the path"
#[test]
fn counts_read_budget_from_lease_not_wait_behind_another_read() {
    let b = MockBackend::new();
    let clock = ManualClock::new(50_000);
    let reader = TranscriptReader::with_clock(
        Arc::new(MockIo(Arc::clone(&b))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let held = SignalGate::new();
    b.reading
        .lock()
        .unwrap()
        .insert("a".to_string(), Arc::clone(&held));

    let first = reader.submit("a", ReadOptions::default(), |file| file.read(0, 4));
    held.wait_entered();
    let queued = reader.submit(
        "a",
        ReadOptions {
            budget: Some(10),
            ..ReadOptions::default()
        },
        |file| Ok(file.deadline()),
    );
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 1,
            waiting: 1,
            paths: 1
        }
    );

    clock.advance_now(1_000);
    let leased = clock.now_ms();
    held.resolve();
    first.join().unwrap();
    assert_eq!(queued.join().unwrap(), Some(leased + 10));

    let work_gate = SignalGate::new();
    let work_cb = Arc::clone(&work_gate);
    let spent = reader.submit(
        "a",
        ReadOptions {
            budget: Some(10),
            ..ReadOptions::default()
        },
        move |_| {
            work_cb.wait();
            Ok("late")
        },
    );
    work_gate.wait_entered();
    clock.advance_now(9);
    reader.tick_deadlines();
    assert_eq!(reader.size().active, 1);
    clock.advance_now(1);
    reader.tick_deadlines();
    assert!(spent.join().unwrap_err().is_busy());
    work_gate.resolve();
    reader.settled();

    let now = clock.now_ms();
    let capped = reader
        .read(
            "a",
            ReadOptions {
                deadline: Some(now + 5),
                budget: Some(10),
                ..ReadOptions::default()
            },
            |file| Ok(file.deadline()),
        )
        .unwrap();
    assert_eq!(capped, Some(now + 5));

    let infinite = reader
        .read("a", ReadOptions::default(), |file| Ok(file.deadline()))
        .unwrap();
    assert_eq!(infinite, None);
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 0,
            waiting: 0,
            paths: 0
        }
    );
}

// 20. "reads ahead while the lease awaits a stat, and hands the bytes to the window that asks for them"
#[test]
fn reads_ahead_while_lease_awaits_stat_and_hands_bytes_to_window() {
    let b = MockBackend::new();
    let gate = SignalGate::new();
    b.reading_by_pos
        .lock()
        .unwrap()
        .insert(2, Arc::clone(&gate));
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);

    let b_cb = Arc::clone(&b);
    let gate_cb = Arc::clone(&gate);
    reader
        .read("file", ReadOptions::default(), move |file| {
            let first = file.window(0, 2)?;
            file.ahead(2, 2)?;
            gate_cb.wait_entered();
            file.stat()?;
            assert_eq!(b_cb.read_log(), vec!["read 0", "done 0", "read 2"]);
            gate_cb.resolve();
            wait_until(|| b_cb.read_log().len() == 4);
            assert_eq!(
                b_cb.read_log(),
                vec!["read 0", "done 0", "read 2", "done 2"]
            );
            assert_eq!(first, b"ab");
            let second = file.window(2, 2)?;
            assert_eq!(second, b"cd");
            file.ahead(0, 2)?;
            file.stat()?;
            wait_until(|| b_cb.read_log().last().map(String::as_str) == Some("done 0"));
            assert_eq!(second, b"cd");
            Ok(())
        })
        .unwrap();

    assert_eq!(b.reads(), vec!["file", "file", "file"]);
    let bufs = b.buffers();
    assert_ne!(bufs[1], bufs[0]);
}

// 21. "lets a read ahead settle before a window that asks for other bytes"
#[test]
fn lets_read_ahead_settle_before_window_asking_for_other_bytes() {
    let b = MockBackend::new();
    let gate = SignalGate::new();
    b.reading_by_pos
        .lock()
        .unwrap()
        .insert(2, Arc::clone(&gate));
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);

    let b_cb = Arc::clone(&b);
    let gate_cb = Arc::clone(&gate);
    reader
        .read("file", ReadOptions::default(), move |file| {
            file.window(0, 2)?;
            file.ahead(2, 2)?;
            gate_cb.wait_entered();
            assert_eq!(b_cb.read_log(), vec!["read 0", "done 0", "read 2"]);
            let gate_release = Arc::clone(&gate_cb);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(15));
                gate_release.resolve();
            });
            let other = file.window(1, 2)?;
            assert_eq!(other, b"bc");
            assert_eq!(
                b_cb.read_log(),
                vec!["read 0", "done 0", "read 2", "done 2", "read 1", "done 1"]
            );
            Ok(())
        })
        .unwrap();
}

// 22. "closes a lease and gives its buffers to another only once a read ahead nobody asked for settled"
#[test]
fn closes_lease_and_returns_buffers_only_after_unused_read_ahead_settles() {
    let b = MockBackend::new();
    let gate = SignalGate::new();
    b.reading_by_pos
        .lock()
        .unwrap()
        .insert(2, Arc::clone(&gate));
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);

    let gate_cb = Arc::clone(&gate);
    let pending = reader.submit("file", ReadOptions::default(), move |file| {
        file.window(0, 2)?;
        file.ahead(2, 2)?;
        gate_cb.wait_entered();
        Ok("done")
    });
    gate.wait_entered();
    assert!(b.closed().is_empty());

    reader
        .read("other", ReadOptions::default(), |file| file.window(0, 4))
        .unwrap();
    let bufs_so_far = b.buffers();
    assert!(!bufs_so_far[..2].contains(&bufs_so_far[2]));

    gate.resolve();
    assert_eq!(pending.join().unwrap(), "done");
    assert_eq!(b.closed(), vec!["other", "file"]);

    reader
        .read("last", ReadOptions::default(), |file| file.window(0, 4))
        .unwrap();
    let all_bufs = b.buffers();
    assert!(all_bufs[..2].contains(&all_bufs[3]));
}

// 23. "ends a cancelled lease's read ahead without an unhandled rejection"
#[test]
fn ends_cancelled_lease_read_ahead_cleanly() {
    let b = MockBackend::new();
    let gate = SignalGate::new();
    b.reading_by_pos
        .lock()
        .unwrap()
        .insert(2, Arc::clone(&gate));
    let reader = TranscriptReader::new(Arc::new(MockIo(Arc::clone(&b))), 2, 32);

    let abort = CancelToken::new();
    let gate_cb = Arc::clone(&gate);
    let pending = reader.submit(
        "file",
        ReadOptions {
            cancel: Some(abort.clone()),
            ..ReadOptions::default()
        },
        move |file| {
            file.window(0, 2)?;
            file.ahead(2, 2)?;
            gate_cb.wait_entered();
            Ok(())
        },
    );
    gate.wait_entered();
    abort.cancel();
    assert!(pending.join().unwrap_err().is_busy());
    gate.resolve();
    reader.settled();
    assert_eq!(b.closed(), vec!["file"]);
}

// --- Local filesystem fast-path harness mirroring `onFilesystem` / `stillClock` / `opensAsync` / `readsNow` ---

type ReadNowHook = Box<dyn Fn(usize) -> Result<(), TranscriptError> + Send + Sync>;

struct LocalFastPathIo {
    fs_type: u64,
    fs_gate: Option<Arc<SignalGate>>,
    dev_offset: u64,
    clock: Arc<ManualClock>,
    opens_async: AtomicUsize,
    reads_now: AtomicUsize,
    on_read_now: Mutex<Option<ReadNowHook>>,
    open_now_ms: Mutex<f64>,
    open_now_fail: AtomicBool,
    close_now_ms: Mutex<f64>,
    close_now_fail: AtomicBool,
}

impl LocalFastPathIo {
    fn new(fs_type: u64, clock: Arc<ManualClock>) -> Arc<Self> {
        Arc::new(Self {
            fs_type,
            fs_gate: None,
            dev_offset: 0,
            clock,
            opens_async: AtomicUsize::new(0),
            reads_now: AtomicUsize::new(0),
            on_read_now: Mutex::new(None),
            open_now_ms: Mutex::new(0.0),
            open_now_fail: AtomicBool::new(false),
            close_now_ms: Mutex::new(0.0),
            close_now_fail: AtomicBool::new(false),
        })
    }
}

struct InstrumentedHandle {
    inner: Arc<dyn TranscriptHandle>,
    io: Arc<LocalFastPathIo>,
}

impl TranscriptHandle for InstrumentedHandle {
    fn stat(&self) -> Result<FileStats, TranscriptError> {
        self.inner.stat().map(|mut st| {
            st.dev = 100;
            st
        })
    }

    fn read(&self, buf: &mut [u8], position: u64) -> Result<usize, TranscriptError> {
        self.inner.read(buf, position)
    }

    fn close(&self) -> Result<(), TranscriptError> {
        let ms = *self.io.close_now_ms.lock().unwrap();
        if ms > 0.0 {
            self.io.clock.advance_perf(ms);
        }
        let res = self.inner.close();
        if self.io.close_now_fail.swap(false, Ordering::SeqCst) {
            return Err(TranscriptError::Other("closeSync failed".to_string()));
        }
        res
    }

    fn has_now(&self) -> bool {
        true
    }

    fn stat_now(&self) -> Option<Result<FileStats, TranscriptError>> {
        self.inner.stat_now().map(|r| {
            r.map(|mut st| {
                st.dev = 100;
                st
            })
        })
    }

    fn read_now(&self, buf: &mut [u8], position: u64) -> Option<Result<usize, TranscriptError>> {
        let count = self.io.reads_now.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(ref hook) = *self.io.on_read_now.lock().unwrap()
            && let Err(e) = hook(count)
        {
            return Some(Err(e));
        }
        self.inner.read_now(buf, position)
    }
}

struct FastPathIoWrapper(Arc<LocalFastPathIo>);

impl TranscriptIo for FastPathIoWrapper {
    fn open(&self, path: &Path) -> Result<Arc<dyn TranscriptHandle>, TranscriptError> {
        self.0.opens_async.fetch_add(1, Ordering::SeqCst);
        let h = NativeTranscriptIo.open(path)?;
        Ok(Arc::new(InstrumentedHandle {
            inner: h,
            io: Arc::clone(&self.0),
        }))
    }

    fn stat(&self, path: &Path, follow: bool) -> Result<FileStats, TranscriptError> {
        NativeTranscriptIo.stat(path, follow).map(|mut st| {
            st.dev = 100;
            st
        })
    }

    fn supports_now(&self) -> bool {
        true
    }

    fn filesystem(&self, directory: &Path) -> Option<Result<FilesystemInfo, TranscriptError>> {
        if let Some(ref gate) = self.0.fs_gate {
            gate.wait();
        }
        let dir_stat = NativeTranscriptIo.stat(directory, true);
        Some(dir_stat.map(|_| FilesystemInfo {
            local: is_local_filesystem_type(self.0.fs_type),
            dev: 100 + self.0.dev_offset,
        }))
    }

    fn open_now(&self, path: &Path) -> Option<Result<Arc<dyn TranscriptHandle>, TranscriptError>> {
        let ms = *self.0.open_now_ms.lock().unwrap();
        if ms > 0.0 {
            self.0.clock.advance_perf(ms);
        }
        if self.0.open_now_fail.swap(false, Ordering::SeqCst) {
            return Some(Err(TranscriptError::Other("openSync failed".to_string())));
        }
        Some(NativeTranscriptIo.open(path).map(|h| {
            Arc::new(InstrumentedHandle {
                inner: h,
                io: Arc::clone(&self.0),
            }) as Arc<dyn TranscriptHandle>
        }))
    }

    fn stat_now(&self, path: &Path, follow: bool) -> Option<Result<FileStats, TranscriptError>> {
        Some(NativeTranscriptIo.stat(path, follow).map(|mut st| {
            st.dev = 100;
            st
        }))
    }
}

// 24. "reads a transcript on a local filesystem on the event loop, and one on any other through the thread pool"
#[test]
fn reads_transcript_on_local_fs_fast_path_and_remote_fs_async() {
    let cases = [
        (0x9123_683e_u64, true),
        (0xef53, true),
        (0x0102_1994, true),
        (0x6969, false),
        (0x6573_5546, false),
        (0x0102_1997, false),
    ];
    for (fs_type, expected_local) in cases {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        fs::write(&path, "abcdefgh\n").unwrap();
        let clock = ManualClock::new(1000);
        let io = LocalFastPathIo::new(fs_type, Arc::clone(&clock));
        let reader = TranscriptReader::with_clock(
            Arc::new(FastPathIoWrapper(Arc::clone(&io))),
            clock as Arc<dyn TranscriptClock>,
            2,
            32,
        );
        let bytes = reader
            .read(&path, ReadOptions::default(), |file| {
                file.stat()?;
                file.window(2, 4)
            })
            .unwrap();
        assert_eq!(bytes, b"cdef");
        assert_eq!(io.reads_now.load(Ordering::SeqCst) > 0, expected_local);
    }
}

// 25. "reads into the caller's buffer on the event loop and through the thread pool, short at the end of the file"
#[test]
fn reads_into_caller_buffer_fast_and_async_short_at_eof() {
    for (fs_type, expected_local) in [(0x9123_683e_u64, true), (0x6573_5546, false)] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        fs::write(&path, "abcdefgh\n").unwrap();
        let clock = ManualClock::new(1000);
        let io = LocalFastPathIo::new(fs_type, Arc::clone(&clock));
        let reader = TranscriptReader::with_clock(
            Arc::new(FastPathIoWrapper(Arc::clone(&io))),
            clock as Arc<dyn TranscriptClock>,
            2,
            32,
        );
        let into = reader
            .read(&path, ReadOptions::default(), |file| {
                let mut buf = vec![b'-'; 12];
                let n1 = file.read_into(2, &mut buf[0..4])?;
                let n2 = file.read_into(6, &mut buf[4..10])?;
                let n3 = file.read_into(20, &mut buf[10..12])?;
                assert_eq!(&buf[0..n1], b"cdef");
                assert_eq!(&buf[4..4 + n2], b"gh\n");
                assert_eq!(n3, 0);
                Ok(buf)
            })
            .unwrap();
        assert_eq!(into, b"cdefgh\n-----");
        assert_eq!(io.reads_now.load(Ordering::SeqCst) > 0, expected_local);
    }
}

// 26. "sends the rest of a lease through the thread pool once two reads into a buffer on the event loop in a row were slow"
#[test]
fn sends_rest_of_lease_async_once_two_reads_in_a_row_were_slow() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let clock_hook = Arc::clone(&clock);
    *io.on_read_now.lock().unwrap() = Some(Box::new(move |count| {
        if count <= 2 {
            clock_hook.advance_perf(3.0);
        }
        Ok(())
    }));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let text = reader
        .read(&path, ReadOptions::default(), |file| {
            let mut into = vec![0u8; 4];
            let n1 = file.read_into(0, &mut into[0..1])?;
            let n2 = file.read_into(1, &mut into[1..2])?;
            let n3 = file.read_into(2, &mut into[2..4])?;
            assert_eq!((n1, n2, n3), (1, 1, 2));
            Ok(String::from_utf8(into).unwrap())
        })
        .unwrap();
    assert_eq!(text, "abcd");
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 2);
}

// 27. "counts two slow reads in a row with a fast stat between them (a scan stats its file each window)"
#[test]
fn counts_two_slow_reads_in_a_row_with_fast_stat_between_them() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let clock_hook = Arc::clone(&clock);
    *io.on_read_now.lock().unwrap() = Some(Box::new(move |count| {
        if count <= 2 {
            clock_hook.advance_perf(3.0);
        }
        Ok(())
    }));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let text = reader
        .read(&path, ReadOptions::default(), |file| {
            let mut out = Vec::new();
            for at in 0..4u64 {
                file.stat()?;
                out.extend_from_slice(&file.window(at, 1)?);
            }
            Ok(String::from_utf8(out).unwrap())
        })
        .unwrap();
    assert_eq!(text, "abcd");
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 2);
}

// 28. "leaves the event loop on the second slow call in a row, not on one alone (a pause of the process's own)"
#[test]
fn leaves_fast_path_on_second_slow_call_in_a_row_not_one_alone() {
    let cases = [
        ([true, false, false, false], 4usize),
        ([true, true, false, false], 2usize),
        ([true, false, true, false], 4usize),
    ];
    for (stalls, expected_on_loop) in cases {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        fs::write(&path, "abcdefgh\n").unwrap();
        let clock = ManualClock::new(1000);
        let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
        let clock_hook = Arc::clone(&clock);
        *io.on_read_now.lock().unwrap() = Some(Box::new(move |count| {
            if (1..=4).contains(&count) && stalls[count - 1] {
                clock_hook.advance_perf(3.0);
            }
            Ok(())
        }));
        let reader = TranscriptReader::with_clock(
            Arc::new(FastPathIoWrapper(Arc::clone(&io))),
            clock as Arc<dyn TranscriptClock>,
            2,
            32,
        );
        let text = reader
            .read(&path, ReadOptions::default(), |file| {
                let mut out = Vec::new();
                for idx in 0..4u64 {
                    out.extend_from_slice(&file.read(idx, 1)?);
                }
                Ok(String::from_utf8(out).unwrap())
            })
            .unwrap();
        assert_eq!(text, "abcd");
        assert_eq!(io.reads_now.load(Ordering::SeqCst), expected_on_loop);

        let e = reader
            .read(&path, ReadOptions::default(), |file| file.read(4, 1))
            .unwrap();
        assert_eq!(e, b"e");
        assert_eq!(
            io.reads_now.load(Ordering::SeqCst),
            if expected_on_loop == 4 { 5 } else { 2 }
        );
    }
}

// 29. "reads through the thread pool for a second once two reads on the event loop in a row were slow, then tries the event loop again"
#[test]
fn reads_async_for_a_second_after_two_slow_reads_then_retries_fast_path() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(10_000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let clock_hook = Arc::clone(&clock);
    *io.on_read_now.lock().unwrap() = Some(Box::new(move |count| {
        if count <= 2 {
            clock_hook.advance_perf(3.0);
        }
        Ok(())
    }));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );

    let read_from = |from: u64| {
        reader
            .read(&path, ReadOptions::default(), move |file| {
                let mut out = Vec::new();
                out.extend_from_slice(&file.window(from, 1)?);
                out.extend_from_slice(&file.window(from + 1, 1)?);
                out.extend_from_slice(&file.window(from + 2, 2)?);
                Ok(String::from_utf8(out).unwrap())
            })
            .unwrap()
    };

    assert_eq!(read_from(0), "abcd");
    assert_eq!(read_from(2), "cdef");
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 2);

    clock.advance_now(1_000);
    assert_eq!(read_from(4), "efgh");
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 5);
}

// 30. "gives up a read on the event loop between windows once cancelled"
#[test]
fn gives_up_fast_path_read_between_windows_once_cancelled() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let abort = CancelToken::new();
    let abort_cb = abort.clone();
    let windows = Arc::new(AtomicUsize::new(0));
    let windows_cb = Arc::clone(&windows);

    let err = reader
        .read(
            &path,
            ReadOptions {
                cancel: Some(abort),
                ..ReadOptions::default()
            },
            move |file| {
                while windows_cb.load(Ordering::SeqCst) < 100 {
                    file.window(0, 4)?;
                    if windows_cb.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                        abort_cb.cancel();
                    }
                }
                Ok("read on past cancel")
            },
        )
        .unwrap_err();

    assert!(err.is_busy());
    reader.settled();
    assert_eq!(windows.load(Ordering::SeqCst), 3);
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 3);
    assert_eq!(
        reader.size(),
        ReaderSize {
            active: 0,
            waiting: 0,
            paths: 0
        }
    );
}

// 31. "opens a transcript while its filesystem is looked up, and reads it on the event loop once that says local"
#[test]
fn opens_transcript_while_filesystem_looked_up_then_reads_fast_path() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let lookup_gate = SignalGate::new();
    let io = Arc::new(LocalFastPathIo {
        fs_type: 0x9123_683e,
        fs_gate: Some(Arc::clone(&lookup_gate)),
        dev_offset: 0,
        clock: Arc::clone(&clock),
        opens_async: AtomicUsize::new(0),
        reads_now: AtomicUsize::new(0),
        on_read_now: Mutex::new(None),
        open_now_ms: Mutex::new(0.0),
        open_now_fail: AtomicBool::new(false),
        close_now_ms: Mutex::new(0.0),
        close_now_fail: AtomicBool::new(false),
    });
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );

    let handle = reader.submit(&path, ReadOptions::default(), |file| file.window(0, 4));
    wait_until(|| io.opens_async.load(Ordering::SeqCst) == 1);
    assert_eq!(io.opens_async.load(Ordering::SeqCst), 1);
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 0);

    lookup_gate.resolve();
    assert_eq!(handle.join().unwrap(), b"abcd");
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 1);
}

// 32. "tells the work whether the event loop ran while the lease waited"
#[test]
fn tells_work_whether_lease_waited() {
    // Local fast path: immediate = true, now = true => [false, false]
    let dir = tempdir().unwrap();
    let local = dir.path().join("local.jsonl");
    fs::write(&local, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        1,
        32,
    );
    let r1 = reader
        .read(&local, ReadOptions::default(), |file| {
            let before = file.waited();
            file.window(0, 4)?;
            let after = file.waited();
            Ok((before, after))
        })
        .unwrap();
    assert_eq!(r1, (false, false));

    // Queued behind another read on same path: immediate = false => [true, false]
    let held = SignalGate::new();
    let held_cb = Arc::clone(&held);
    let first = reader.submit(&local, ReadOptions::default(), move |_| {
        held_cb.wait();
        Ok(())
    });
    held.wait_entered();
    let second = reader.submit(&local, ReadOptions::default(), |file| {
        let before = file.waited();
        file.window(0, 4)?;
        let after = file.waited();
        Ok((before, after))
    });
    held.resolve();
    first.join().unwrap();
    assert_eq!(second.join().unwrap(), (true, false));

    // Network filesystem (NFS 0x6969): [true, true]
    let net_io = LocalFastPathIo::new(0x6969, Arc::clone(&clock));
    let net_reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(net_io)),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let r_net = net_reader
        .read(&local, ReadOptions::default(), |file| {
            let before = file.waited();
            file.window(0, 4)?;
            let after = file.waited();
            Ok((before, after))
        })
        .unwrap();
    assert_eq!(r_net, (true, true));

    // Slow reads fall back on 3rd operation: [false, false, true]
    let slow_io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let clock_hook = Arc::clone(&clock);
    *slow_io.on_read_now.lock().unwrap() = Some(Box::new(move |_| {
        clock_hook.advance_perf(3.0);
        Ok(())
    }));
    let slow_reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(slow_io)),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let r_slow = slow_reader
        .read(&local, ReadOptions::default(), |file| {
            file.window(0, 4)?;
            let w1 = file.waited();
            file.window(0, 4)?;
            let w2 = file.waited();
            file.stat()?;
            let w3 = file.waited();
            Ok((w1, w2, w3))
        })
        .unwrap();
    assert_eq!(r_slow, (false, false, true));
}

// 33-34. "reads through the thread pool for a second once an open / a close on the event loop was slow or threw"
fn assert_slow_or_throwing_open_or_close_falls_back(is_open: bool) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(10_000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        Arc::clone(&clock) as Arc<dyn TranscriptClock>,
        2,
        32,
    );
    let read_once = || reader.read(&path, ReadOptions::default(), |file| file.window(0, 4));

    assert_eq!(read_once().unwrap(), b"abcd");
    assert_eq!(
        (
            io.opens_async.load(Ordering::SeqCst),
            io.reads_now.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    assert_eq!(read_once().unwrap(), b"abcd");
    assert_eq!(
        (
            io.opens_async.load(Ordering::SeqCst),
            io.reads_now.load(Ordering::SeqCst)
        ),
        (1, 2)
    );

    if is_open {
        *io.open_now_ms.lock().unwrap() = 3.0;
    } else {
        *io.close_now_ms.lock().unwrap() = 3.0;
    }
    assert_eq!(read_once().unwrap(), b"abcd");
    *io.open_now_ms.lock().unwrap() = 0.0;
    *io.close_now_ms.lock().unwrap() = 0.0;
    if is_open {
        assert_eq!(io.reads_now.load(Ordering::SeqCst), 2);
    }

    assert_eq!(read_once().unwrap(), b"abcd");
    assert_eq!(io.opens_async.load(Ordering::SeqCst), 2);

    clock.advance_now(1_000);
    if is_open {
        io.open_now_fail.store(true, Ordering::SeqCst);
    } else {
        io.close_now_fail.store(true, Ordering::SeqCst);
    }
    let _ = read_once();
    assert_eq!(io.opens_async.load(Ordering::SeqCst), 2);

    assert_eq!(read_once().unwrap(), b"abcd");
    assert_eq!(io.opens_async.load(Ordering::SeqCst), 3);
}

#[test]
fn reads_async_for_a_second_once_open_on_fast_path_was_slow_or_threw() {
    assert_slow_or_throwing_open_or_close_falls_back(true);
}

#[test]
fn reads_async_for_a_second_once_close_on_fast_path_was_slow_or_threw() {
    assert_slow_or_throwing_open_or_close_falls_back(false);
}

// 35. "reads a transcript on another device than its local directory through the thread pool"
#[test]
fn reads_transcript_on_another_device_than_local_directory_async() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = Arc::new(LocalFastPathIo {
        fs_type: 0x9123_683e,
        fs_gate: None,
        dev_offset: 1, // Directory dev differs from file dev
        clock: Arc::clone(&clock),
        opens_async: AtomicUsize::new(0),
        reads_now: AtomicUsize::new(0),
        on_read_now: Mutex::new(None),
        open_now_ms: Mutex::new(0.0),
        open_now_fail: AtomicBool::new(false),
        close_now_ms: Mutex::new(0.0),
        close_now_fail: AtomicBool::new(false),
    });
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );

    assert_eq!(
        reader
            .read(&path, ReadOptions::default(), |file| file.window(0, 4))
            .unwrap(),
        b"abcd"
    );
    assert_eq!(io.reads_now.load(Ordering::SeqCst), 0);

    assert_eq!(
        reader
            .read(&path, ReadOptions::default(), |file| file.window(0, 4))
            .unwrap(),
        b"abcd"
    );
    assert_eq!(
        (
            io.opens_async.load(Ordering::SeqCst),
            io.reads_now.load(Ordering::SeqCst)
        ),
        (2, 0)
    );
}

// 36. "reads through the thread pool for a second once a read on the event loop threw"
#[test]
fn reads_async_for_a_second_once_read_on_fast_path_threw() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, "abcdefgh\n").unwrap();
    let clock = ManualClock::new(1000);
    let io = LocalFastPathIo::new(0x9123_683e, Arc::clone(&clock));
    let fails = Arc::new(AtomicBool::new(true));
    let fails_hook = Arc::clone(&fails);
    *io.on_read_now.lock().unwrap() = Some(Box::new(move |_| {
        if fails_hook.swap(false, Ordering::SeqCst) {
            return Err(TranscriptError::Other("readSync failed".to_string()));
        }
        Ok(())
    }));
    let reader = TranscriptReader::with_clock(
        Arc::new(FastPathIoWrapper(Arc::clone(&io))),
        clock as Arc<dyn TranscriptClock>,
        2,
        32,
    );

    let err = reader
        .read(&path, ReadOptions::default(), |file| file.window(0, 4))
        .unwrap_err();
    assert!(err.to_string().contains("readSync failed"));

    assert_eq!(
        reader
            .read(&path, ReadOptions::default(), |file| file.window(0, 4))
            .unwrap(),
        b"abcd"
    );
    assert_eq!(
        (
            io.opens_async.load(Ordering::SeqCst),
            io.reads_now.load(Ordering::SeqCst)
        ),
        (2, 1)
    );
}
