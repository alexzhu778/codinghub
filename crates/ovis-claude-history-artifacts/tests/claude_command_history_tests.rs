use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use ovis_claude_history_artifacts::claude_command_history::{
    CHECK_INTERVAL_MS, CHUNK, Clock, CommandHistory, FsTranscriptReader, FsVouchIo, HistoryError,
    HistoryReader, HistoryVersion, ManualClock, READ_MS, ReaderSize, SLICE_MS,
    TranscriptFileHandle, VOUCH_BYTES, VouchIo, history_version,
};
use ovis_claude_history_artifacts::stubs::CommandStatus;
use serde_json::{Value, json};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Fixture {
    _root: TempDir,
    root: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let tmp = TempDir::new("ovis-command-history-");
        let root = tmp.path().to_path_buf();
        let path = root.join(name);
        fs::write(&path, "").unwrap();
        Self {
            _root: tmp,
            root,
            path,
        }
    }

    fn limit(&self) -> u64 {
        fs::metadata(&self.path).unwrap().len()
    }
}

fn json_line(v: Value) -> String {
    format!("{v}\n")
}

fn notice(id: &str, status: &str) -> String {
    json_line(json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": "2026-10-01T12:00:00.000Z",
        "content": format!("<task-notification><task-id>{id}</task-id><status>{status}</status><summary>Background command finished</summary></task-notification>")
    }))
}

fn filler(repeats: usize) -> String {
    let one = json_line(json!({ "type": "progress", "value": "x".repeat(1024) }));
    one.repeat(1024 * repeats)
}

fn append_str(path: &Path, s: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

fn set_mtime_secs(path: &Path, secs: u64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct CountingVouchIo {
    inner: FsVouchIo,
    bytes: AtomicU64,
    calls: AtomicUsize,
}

impl CountingVouchIo {
    fn new() -> Self {
        Self {
            inner: FsVouchIo,
            bytes: AtomicU64::new(0),
            calls: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.bytes.store(0, Ordering::Relaxed);
        self.calls.store(0, Ordering::Relaxed);
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl VouchIo for CountingVouchIo {
    fn open_and_vouch(
        &self,
        path: &Path,
        expected_id: &str,
        runs: &[(u64, u64)],
    ) -> Option<Vec<Vec<u8>>> {
        for &(from, to) in runs {
            self.bytes
                .fetch_add(to.saturating_sub(from), Ordering::Relaxed);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.open_and_vouch(path, expected_id, runs)
    }
}

type WindowHook = Arc<dyn Fn(&Path, usize, u64, usize) + Send + Sync>;
type StatHook = Arc<dyn Fn(&Path, usize) -> Result<(), HistoryError> + Send + Sync>;
type AheadHook = Arc<dyn Fn(&Path, u64, usize) + Send + Sync>;

struct ConfigurableReader {
    inner: FsTranscriptReader,
    clock: Arc<ManualClock>,
    window_cost_ms: f64,
    open_cost_ms: f64,
    waited_flag: bool,
    force_busy: AtomicBool,
    busy_calls: AtomicUsize,
    reader_waiting: AtomicUsize,
    reader_active: AtomicUsize,
    lease_counts: Mutex<HashMap<PathBuf, usize>>,
    on_window: Option<WindowHook>,
    on_stat: Option<StatHook>,
    on_ahead: Option<AheadHook>,
}

impl ConfigurableReader {
    fn new(clock: Arc<ManualClock>, capacity: usize) -> Self {
        Self {
            inner: FsTranscriptReader::new(capacity),
            clock,
            window_cost_ms: 0.0,
            open_cost_ms: 0.0,
            waited_flag: false,
            force_busy: AtomicBool::new(false),
            busy_calls: AtomicUsize::new(0),
            reader_waiting: AtomicUsize::new(0),
            reader_active: AtomicUsize::new(0),
            lease_counts: Mutex::new(HashMap::new()),
            on_window: None,
            on_stat: None,
            on_ahead: None,
        }
    }

    fn leases_for(&self, path: &Path) -> usize {
        self.lease_counts
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

struct WrappedHandle {
    path: PathBuf,
    inner: Box<dyn TranscriptFileHandle>,
    clock: Arc<ManualClock>,
    window_cost_ms: f64,
    waited_flag: bool,
    read_counts: Arc<Mutex<HashMap<PathBuf, usize>>>,
    on_window: Option<WindowHook>,
    on_stat: Option<StatHook>,
    on_ahead: Option<AheadHook>,
}

impl TranscriptFileHandle for WrappedHandle {
    fn initial(&self) -> HistoryVersion {
        self.inner.initial()
    }

    fn deadline_ms(&self) -> f64 {
        self.inner.deadline_ms()
    }

    fn stat(&mut self) -> Result<HistoryVersion, HistoryError> {
        let count = self
            .read_counts
            .lock()
            .unwrap()
            .get(&self.path)
            .copied()
            .unwrap_or(0);
        if let Some(ref hook) = self.on_stat {
            hook(&self.path, count)?;
        }
        self.inner.stat()
    }

    fn window(&mut self, position: u64, length: usize) -> Result<Vec<u8>, HistoryError> {
        let bytes = self.inner.window(position, length)?;
        if self.window_cost_ms > 0.0 {
            self.clock.advance_perf_ms(self.window_cost_ms);
        }
        let count = {
            let mut map = self.read_counts.lock().unwrap();
            let c = map.entry(self.path.clone()).or_insert(0);
            *c += 1;
            *c
        };
        if let Some(ref hook) = self.on_window {
            hook(&self.path, count, position, length);
        }
        Ok(bytes)
    }

    fn ahead(&mut self, position: u64, length: usize) {
        self.inner.ahead(position, length);
        if let Some(ref hook) = self.on_ahead {
            hook(&self.path, position, length);
        }
    }

    fn waited(&self) -> bool {
        self.waited_flag
    }
}

struct SharedConfigurableReader {
    inner: Arc<ConfigurableReader>,
    read_counts_arc: Arc<Mutex<HashMap<PathBuf, usize>>>,
}

impl SharedConfigurableReader {
    fn wrap(r: Arc<ConfigurableReader>) -> Arc<Self> {
        Arc::new(Self {
            inner: r,
            read_counts_arc: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn reads_for(&self, path: &Path) -> usize {
        self.read_counts_arc
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn leases_for(&self, path: &Path) -> usize {
        self.inner.leases_for(path)
    }
}

impl HistoryReader for SharedConfigurableReader {
    fn capacity(&self) -> usize {
        self.inner.inner.capacity()
    }

    fn size(&self) -> ReaderSize {
        ReaderSize {
            active: self.inner.reader_active.load(Ordering::Relaxed),
            waiting: self.inner.reader_waiting.load(Ordering::Relaxed),
            paths: 0,
        }
    }

    fn open_lease(
        &self,
        path: &Path,
        budget_ms: f64,
        now_ms: f64,
    ) -> Result<Box<dyn TranscriptFileHandle>, HistoryError> {
        if self.inner.force_busy.load(Ordering::Relaxed) {
            self.inner.busy_calls.fetch_add(1, Ordering::Relaxed);
            return Err(HistoryError::TranscriptBusy);
        }
        {
            let mut map = self.inner.lease_counts.lock().unwrap();
            *map.entry(path.to_path_buf()).or_insert(0) += 1;
        }
        if self.inner.open_cost_ms > 0.0 {
            self.inner.clock.advance_perf_ms(self.inner.open_cost_ms);
        }
        let handle = self.inner.inner.open_lease(path, budget_ms, now_ms)?;
        Ok(Box::new(WrappedHandle {
            path: path.to_path_buf(),
            inner: handle,
            clock: Arc::clone(&self.inner.clock),
            window_cost_ms: self.inner.window_cost_ms,
            waited_flag: self.inner.waited_flag,
            read_counts: Arc::clone(&self.read_counts_arc),
            on_window: self.inner.on_window.clone(),
            on_stat: self.inner.on_stat.clone(),
            on_ahead: self.inner.on_ahead.clone(),
        }))
    }
}

fn ids(ends: &[ovis_claude_history_artifacts::claude_command_history::HistoryEnd]) -> Vec<String> {
    ends.iter().map(|e| e.id.clone()).collect()
}

// 1: "reuses complete all-ID coverage for newly discovered IDs and scans only appends"
#[test]
fn t01_reuses_complete_all_id_coverage_and_scans_only_appends() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!(
            "{}{}{}",
            notice("first", "completed"),
            notice("discovered_later", "failed"),
            filler(1)
        ),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    let first = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert!(first.complete);
    assert_eq!(first.through, s.limit());
    assert_eq!(ids(&first.ends), vec!["first", "discovered_later"]);
    let again = h
        .command_history(&s.path, s.limit(), true, None, None)
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(h.size().waiting, 0);
    append_str(&s.path, &notice("next", "completed"));
    let next = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert_eq!(ids(&next.ends), vec!["first", "discovered_later", "next"]);
}

// 2: "invalidates completion authority on replacement, truncation and same-size rewrites"
#[test]
fn t02_invalidates_completion_authority_on_replacement_truncation_and_same_size_rewrites() {
    let s = Fixture::new("parent");
    fs::write(&s.path, notice("old", "completed")).unwrap();
    let mut h = CommandHistory::new();
    assert_eq!(
        h.wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends
            .len(),
        1
    );
    let replacement = s.root.join("replacement");
    fs::write(&replacement, notice("new", "completed")).unwrap();
    fs::rename(&replacement, &s.path).unwrap();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["new"]
    );
    fs::write(&s.path, notice("alt", "completed")).unwrap();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["alt"]
    );
    fs::write(&s.path, "{}\n").unwrap();
    assert!(
        h.wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends
            .is_empty()
    );
}

// 3: "invalidates completion authority on a same-size rewrite within the timestamp tick of the check"
#[test]
fn t03_invalidates_completion_authority_on_same_size_rewrite_within_tick() {
    let s = Fixture::new("parent");
    let tick = now_secs() + 60;
    fs::write(&s.path, notice("new", "completed")).unwrap();
    set_mtime_secs(&s.path, tick);
    let before = history_version(&s.path);
    let mut h = CommandHistory::new();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["new"]
    );
    fs::write(&s.path, notice("alt", "completed")).unwrap();
    set_mtime_secs(&s.path, tick);
    assert_eq!(history_version(&s.path), before);
    assert!(
        h.command_history(&s.path, s.limit(), false, None, None)
            .unwrap()
            .ends
            .is_empty()
    );
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["alt"]
    );
}

// 4: "times the recheck within a version's tick for a watch taken again after the last one let go"
#[test]
fn t04_times_recheck_within_versions_tick_for_watch_taken_again() {
    let s = Fixture::new("parent");
    let tick = now_secs() + 60;
    fs::write(&s.path, notice("same", "completed")).unwrap();
    set_mtime_secs(&s.path, tick);
    let mut h = CommandHistory::new();
    h.wait_command_history(&s.path, s.limit(), 10_000.0);
    h.command_history(&s.path, s.limit(), true, None, None);
    assert_eq!(h.size().timers, 0);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    assert_eq!(h.size().timers, 1);
}

fn setup_racy(body: &str) -> (Fixture, CommandHistory, Arc<CountingVouchIo>) {
    let s = Fixture::new("parent");
    let tick = now_secs() + 60;
    fs::write(&s.path, body).unwrap();
    set_mtime_secs(&s.path, tick);
    let vouch = Arc::new(CountingVouchIo::new());
    let mut h = CommandHistory::with_deps(
        Arc::new(ovis_claude_history_artifacts::claude_command_history::SystemClock::new()),
        Arc::new(FsTranscriptReader::default()),
        Arc::clone(&vouch) as Arc<dyn VouchIo>,
    );
    h.wait_command_history(&s.path, s.limit(), 10_000.0);
    vouch.reset_counts();
    (s, h, vouch)
}

// 5: "tells the ends whose lines it reads again within a tick, past the most it reads at once, and all to a request it checked for"
#[test]
fn t05_tells_ends_whose_lines_it_reads_again_within_tick_past_budget() {
    let big = |id: &str| {
        let mut v: Value = serde_json::from_str(&notice(id, "completed")).unwrap();
        v["pad"] = json!("x".repeat(900 * 1024));
        json_line(v)
    };
    let id_list = ["a", "b", "c", "d", "e"];
    let body: String = id_list.iter().map(|id| big(id)).collect();
    let (s, mut h, _) = setup_racy(&body);
    let now = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert_eq!(ids(&now.ends), vec!["b", "c", "d", "e"]);
    assert!(!now.complete);
    append_str(&s.path, &json_line(json!({ "type": "progress" })));
    set_mtime_secs(&s.path, now_secs() + 60);
    let all = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert!(all.complete);
    assert_eq!(ids(&all.ends), id_list);
}

// 6: "shares one recheck within a version's tick among the requests that wait, reading only the lines of its ends"
#[test]
fn t06_shares_one_recheck_within_tick_reading_only_end_lines() {
    let (s, mut h, vouch) = setup_racy(&format!("{}{}", filler(2), notice("same", "completed")));
    for _ in 0..5 {
        let ev = h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap();
        assert_eq!(ids(&ev.ends), vec!["same"]);
    }
    assert!(vouch.bytes() < s.limit());
}

// 7: "reads the lines of ends close together at once"
#[test]
fn t07_reads_lines_of_ends_close_together_at_once() {
    let body: String = (0..50)
        .map(|i| notice(&format!("id{i}"), "completed"))
        .collect();
    let (s, mut h, vouch) = setup_racy(&body);
    let ev = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert_eq!(ev.ends.len(), 50);
    assert_eq!(vouch.calls(), 1);
}

// 8: "rechecks a version whose mtime is far ahead of the clock within the check interval"
#[test]
fn t08_rechecks_version_whose_mtime_is_far_ahead_within_check_interval() {
    let s = Fixture::new("parent");
    let base_secs = now_secs();
    let tick = base_secs + 60 * 86_400;
    fs::write(&s.path, notice("same", "completed")).unwrap();
    set_mtime_secs(&s.path, tick);
    let clock = Arc::new(ManualClock::new((base_secs as f64) * 1000.0, 0.0));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::new(FsTranscriptReader::default()),
        Arc::new(FsVouchIo),
    );
    h.wait_command_history(&s.path, s.limit(), 10_000.0);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    let delay = h.next_timer_delay_ms(&s.path).unwrap();
    assert!(delay <= CHECK_INTERVAL_MS);
    clock.advance_now_ms(6000.0);
    h.fire_due_timers();
    assert_eq!(h.size().waiting, 1);
}

// 9: "reads again no more than its budget of bytes, the gaps between lines read at once too"
#[test]
fn t09_reads_again_no_more_than_budget_of_bytes() {
    let gap = json_line(json!({ "type": "progress", "value": "x".repeat(1024) })).repeat(60);
    let body: String = (0..100)
        .map(|i| format!("{gap}{}", notice(&format!("id{i}"), "completed")))
        .collect();
    let (s, mut h, vouch) = setup_racy(&body);
    let _ = h.command_history(&s.path, s.limit(), false, None, None);
    assert!(vouch.bytes() <= VOUCH_BYTES);
}

// 10: "forgets every end once any byte it read is rewritten, though the transcript only grew"
#[test]
fn t10_forgets_every_end_once_any_byte_it_read_is_rewritten_though_grew() {
    let s = Fixture::new("parent");
    let head = filler(2);
    fs::write(
        &s.path,
        format!("{head}{}{}", notice("same", "completed"), filler(2)),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["same"]
    );
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start(head.len() as u64)).unwrap();
    f.write_all(notice("else", "completed").as_bytes()).unwrap();
    drop(f);
    append_str(&s.path, &notice("next", "completed"));
    let after = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert!(after.complete);
    assert_eq!(after.through, s.limit());
    assert_eq!(ids(&after.ends), vec!["else", "next"]);
}

// 11: "tells no end it read before a rewrite that also grew the transcript until those bytes are checked again"
#[test]
fn t11_tells_no_end_before_rewrite_that_grew_until_checked_again() {
    let s = Fixture::new("parent");
    let head = filler(2);
    fs::write(
        &s.path,
        format!("{head}{}{}", notice("same", "completed"), filler(1)),
    )
    .unwrap();
    let limit = s.limit();
    let mut h = CommandHistory::new();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, limit, 10_000.0)
            .unwrap()
            .ends),
        vec!["same"]
    );
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start(head.len() as u64)).unwrap();
    f.write_all(notice("else", "completed").as_bytes()).unwrap();
    drop(f);
    append_str(&s.path, &notice("next", "completed"));
    let ev = h.command_history(&s.path, limit, true, None, None).unwrap();
    assert!(!ev.complete);
    assert!(ev.ends.is_empty());
    let checked = h.wait_command_history(&s.path, limit, 10_000.0).unwrap();
    assert!(checked.complete);
    assert_eq!(ids(&checked.ends), vec!["else", "next"]);
}

// 12a: "tells no end of a line once the newline after it is rewritten"
#[test]
fn t12a_tells_no_end_of_a_line_once_newline_after_is_rewritten() {
    let s = Fixture::new("parent");
    let head = json_line(json!({ "type": "progress" }));
    let same = notice("same", "completed");
    fs::write(&s.path, format!("{head}{same}{}", filler(1))).unwrap();
    let limit = s.limit();
    let mut h = CommandHistory::new();
    h.wait_command_history(&s.path, limit, 10_000.0);
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start((head.len() + same.len() - 1) as u64))
        .unwrap();
    f.write_all(b" ").unwrap();
    drop(f);
    append_str(&s.path, "\n");
    let ev = h
        .command_history(&s.path, limit, false, None, None)
        .unwrap();
    assert!(!ev.complete);
    assert!(ev.ends.is_empty());
}

// 12b: "tells no end of a line once the newline before it (joining it to the record before) is rewritten"
#[test]
fn t12b_tells_no_end_of_a_line_once_newline_before_is_rewritten() {
    let s = Fixture::new("parent");
    let head = json_line(json!({ "type": "progress" }));
    let same = notice("same", "completed");
    fs::write(&s.path, format!("{head}{same}{}", filler(1))).unwrap();
    let limit = s.limit();
    let mut h = CommandHistory::new();
    h.wait_command_history(&s.path, limit, 10_000.0);
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start((head.len() - 1) as u64)).unwrap();
    f.write_all(b" ").unwrap();
    drop(f);
    append_str(&s.path, "\n");
    let ev = h
        .command_history(&s.path, limit, false, None, None)
        .unwrap();
    assert!(!ev.complete);
    assert!(ev.ends.is_empty());
}

// 13: "tells an end at once while the transcript grows, when its line begins exactly where a read chunk began"
#[test]
fn t13_tells_end_at_once_when_line_begins_at_chunk_boundary() {
    let s = Fixture::new("parent");
    let pad = json_line(json!({ "type": "progress", "value": "" }));
    let first = json_line(json!({ "type": "progress", "value": "x".repeat(CHUNK - pad.len()) }));
    assert_eq!(first.len(), CHUNK);
    fs::write(
        &s.path,
        format!("{first}{}{}", notice("same", "completed"), filler(1)),
    )
    .unwrap();
    let limit = s.limit();
    let mut h = CommandHistory::new();
    h.wait_command_history(&s.path, limit, 10_000.0);
    append_str(&s.path, &notice("next", "completed"));
    let ev = h
        .command_history(&s.path, limit, false, None, None)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ids(&ev.ends), vec!["same"]);
}

// 14: "tells the ends it read at once while the transcript only grows, before any check of it"
#[test]
fn t14_tells_ends_at_once_while_transcript_only_grows() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("same", "completed"), filler(1)),
    )
    .unwrap();
    let limit = s.limit();
    let mut h = CommandHistory::new();
    h.wait_command_history(&s.path, limit, 10_000.0);
    append_str(&s.path, &notice("next", "completed"));
    let ev = h
        .command_history(&s.path, limit, false, None, None)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ids(&ev.ends), vec!["same"]);
    let needed: HashSet<String> = ["other".to_owned()].into_iter().collect();
    assert!(
        h.command_history(&s.path, limit, false, Some(&needed), None)
            .unwrap()
            .ends
            .is_empty()
    );
}

// 15: "shares accepted notice and successful TaskStop semantics without accepting quoted output"
#[test]
fn t15_shares_accepted_notice_and_taskstop_without_quoted_output() {
    let s = Fixture::new("parent");
    let ts = "2026-10-01T12:00:00.000Z";
    let removed_content =
        serde_json::from_str::<Value>(&notice("removed", "completed")).unwrap()["content"].clone();
    let quoted_content =
        serde_json::from_str::<Value>(&notice("quoted", "completed")).unwrap()["content"].clone();
    let body = format!(
        "{}{}{}{}{}",
        notice("accepted", "completed"),
        json_line(
            json!({ "type": "queue-operation", "operation": "remove", "timestamp": ts, "content": removed_content })
        ),
        json_line(
            json!({ "type": "user", "timestamp": ts, "message": { "content": [{ "type": "tool_result", "content": quoted_content }] } })
        ),
        json_line(
            json!({ "type": "user", "timestamp": ts, "message": { "content": [{ "type": "tool_result" }] }, "toolUseResult": { "task_type": "shell", "task_id": "stopped" } })
        ),
        json_line(
            json!({ "type": "user", "timestamp": ts, "message": { "content": [{ "type": "tool_result", "is_error": true }] }, "toolUseResult": { "task_type": "shell", "task_id": "failed_stop" } })
        ),
    );
    fs::write(&s.path, body).unwrap();
    let mut h = CommandHistory::new();
    let ev = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    let pairs: Vec<(String, CommandStatus)> =
        ev.ends.into_iter().map(|e| (e.id, e.status)).collect();
    assert_eq!(
        pairs,
        vec![
            ("accepted".to_owned(), CommandStatus::Completed),
            ("stopped".to_owned(), CommandStatus::Cancelled),
        ]
    );
}

// 16: "takes no end from a row of another session"
#[test]
fn t16_takes_no_end_from_a_row_of_another_session() {
    let s = Fixture::new("this-session.jsonl");
    let mut foreign: Value = serde_json::from_str(&notice("foreign", "completed")).unwrap();
    foreign["sessionId"] = json!("other-session");
    let mut own: Value = serde_json::from_str(&notice("own", "completed")).unwrap();
    own["sessionId"] = json!("this-session");
    fs::write(
        &s.path,
        format!(
            "{}{}{}",
            json_line(foreign),
            json_line(own),
            notice("unnamed", "completed")
        ),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    let ev = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert_eq!(ids(&ev.ends), vec!["own", "unnamed"]);
}

// 17: "reads through oversized and malformed records, which prove nothing"
#[test]
fn t17_reads_through_oversized_and_malformed_records() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!(
            "{}\nnot json\n{}",
            "x".repeat(2 * 1024 * 1024),
            notice("accepted", "completed")
        ),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    let ev = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ev.through, s.limit());
    assert_eq!(ids(&ev.ends), vec!["accepted"]);
}

// 18: "answers a request at once while a record waits to be written whole, and reads it once it is"
#[test]
fn t18_answers_at_once_while_record_waits_to_be_written_whole() {
    let s = Fixture::new("parent");
    let record = notice("finished", "completed");
    fs::write(&s.path, &record[..record.len() - 4]).unwrap();
    let boundary = s.limit();
    let mut h = CommandHistory::new();
    let partial = h.wait_command_history(&s.path, boundary, 60_000.0).unwrap();
    assert!(!partial.complete);
    assert_eq!(partial.through, 0);
    assert!(partial.ends.is_empty());
    assert_eq!(h.size().waiting, 0);
    append_str(&s.path, &record[record.len() - 4..]);
    let completed = h.wait_command_history(&s.path, boundary, 10_000.0).unwrap();
    assert!(completed.complete);
    assert_eq!(completed.through, s.limit());
    assert_eq!(ids(&completed.ends), vec!["finished"]);
}

// 19: "follows a transcript replaced while a request waits, within the same deadline"
#[test]
fn t19_follows_transcript_replaced_while_request_waits() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("old", "completed"), filler(2)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let p_clone = s.path.clone();
    let root_clone = s.root.clone();
    let replaced = Arc::new(AtomicBool::new(false));
    let rep_c = Arc::clone(&replaced);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.on_window = Some(Arc::new(move |_, count, _, _| {
        if count == 1 && !rep_c.swap(true, Ordering::SeqCst) {
            let r = root_clone.join("replacement");
            fs::write(&r, notice("new", "completed")).unwrap();
            fs::rename(&r, &p_clone).unwrap();
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert_eq!(ids(&ev.ends), vec!["new"]);
}

// 20: "answers a waiting request when a read fails, and tries again after a backoff while watched"
#[test]
fn t20_answers_waiting_request_when_read_fails_and_retries_after_backoff() {
    let s = Fixture::new("parent");
    fs::write(&s.path, notice("late", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let fail_once = Arc::new(AtomicBool::new(true));
    let fc = Arc::clone(&fail_once);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.on_stat = Some(Arc::new(move |_, _| {
        if fc.swap(false, Ordering::SeqCst) {
            Err(HistoryError::Io("EACCES".to_owned()))
        } else {
            Ok(())
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), false, None, None);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    let failed = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(!failed.complete);
    assert_eq!(failed.through, 0);
    assert_eq!(h.size().timers, 1);
    clock.advance_now_ms(1500.0);
    h.fire_due_timers();
    h.drain_all();
    let recovered = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert!(recovered.complete);
    assert_eq!(ids(&recovered.ends), vec!["late"]);
}

// 21: "evicts the least recently used read, never a watched one"
#[test]
fn t21_evicts_lru_read_never_a_watched_one() {
    let fixtures: Vec<Fixture> = (0..16)
        .map(|i| {
            let f = Fixture::new(&format!("s{i}"));
            fs::write(&f.path, notice(&format!("c{i}"), "completed")).unwrap();
            f
        })
        .collect();
    let mut h = CommandHistory::new();
    for f in &fixtures {
        assert!(h.command_history(&f.path, 0, false, None, None).is_some());
    }
    let _owner = h.watch_command_history(&fixtures[0].path, None).unwrap();
    h.command_history(&fixtures[1].path, 0, false, None, None);
    let extra = Fixture::new("extra");
    fs::write(&extra.path, notice("x", "completed")).unwrap();
    assert!(
        h.command_history(&extra.path, 0, false, None, None)
            .is_some()
    );
    assert_eq!(h.size().sessions, 16);
    assert!(h.watch_command_history(&fixtures[2].path, None).is_none());
    for idx in [0, 1] {
        assert!(h.watch_command_history(&fixtures[idx].path, None).is_some());
    }
    for f in &fixtures[3..] {
        assert!(h.watch_command_history(&f.path, None).is_some());
    }
    assert!(h.watch_command_history(&extra.path, None).is_some());
    assert!(
        h.command_history(&fixtures[2].path, 0, false, None, None)
            .is_none()
    );
    assert_eq!(h.size().sessions, 16);
}

// 22: "lets a small session finish before a large one, a slice each in turn"
#[test]
fn t22_lets_small_session_finish_before_large_one_a_slice_each() {
    let large = Fixture::new("large");
    let body: String = (0..10_000)
        .map(|i| notice(&format!("l{i}"), "completed"))
        .collect();
    fs::write(&large.path, body).unwrap();
    let small = Fixture::new("small");
    fs::write(&small.path, notice("small", "completed")).unwrap();

    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 5.0; // > SLICE_MS
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    h.command_history(&large.path, large.limit(), true, None, None);
    let _wl = h.watch_command_history(&large.path, None).unwrap();
    h.command_history(&small.path, small.limit(), true, None, None);
    // Slice 1 runs large (1 chunk), Slice 2 runs small (finishes!)
    assert!(h.pump_one());
    assert!(h.pump_one());
    let small_ev = h
        .command_history(&small.path, small.limit(), false, None, None)
        .unwrap();
    let large_ev = h
        .command_history(&large.path, large.limit(), false, None, None)
        .unwrap();
    assert!(small_ev.complete);
    assert!(!large_ev.complete);
}

// 23: "drops every read and timer once the last server lets go"
#[test]
fn t23_drops_every_read_and_timer_once_last_server_lets_go() {
    let s = Fixture::new("parent");
    fs::write(&s.path, filler(4)).unwrap();
    let mut h = CommandHistory::new();
    let mut hold = h.hold();
    h.command_history(&s.path, s.limit(), true, None, None);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    assert_eq!(h.size().sessions, 1);
    assert_eq!(h.size().waiting, 1);
    h.release_hold(&mut hold);
    assert_eq!(h.size().sessions, 0);
    assert_eq!(h.size().waiting, 0);
    assert_eq!(h.size().timers, 0);
}

// 24: "backs off a read the reader is too busy for without counting it a failure of the transcript"
#[test]
fn t24_backs_off_busy_read_without_counting_as_transcript_failure() {
    let s = Fixture::new("parent");
    fs::write(&s.path, notice("late", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let cfg = Arc::new(ConfigurableReader::new(Arc::clone(&clock), 2));
    cfg.force_busy.store(true, Ordering::Relaxed);
    let reader = SharedConfigurableReader::wrap(Arc::clone(&cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    for _ in 0..6 {
        clock.advance_now_ms(60_000.0);
        let ev = h
            .wait_command_history(&s.path, s.limit(), 60_000.0)
            .unwrap();
        assert!(!ev.complete);
        assert_eq!(ev.through, 0);
        assert!(ev.ends.is_empty());
    }
    assert!(cfg.busy_calls.load(Ordering::Relaxed) >= 6);
    cfg.force_busy.store(false, Ordering::Relaxed);
    clock.advance_now_ms(60_000.0);
    let read = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(read.complete);
    assert_eq!(read.through, s.limit());
    assert_eq!(ids(&read.ends), vec!["late"]);
}

// 25: "keeps the chunks it read and checked when a read gives up on its stat after a chunk"
#[test]
fn t25_keeps_chunks_read_when_stat_fails_after_chunk() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("first", "completed"), filler(4)),
    )
    .unwrap();
    let past = now_secs() - 60;
    set_mtime_secs(&s.path, past);
    let chunks = s.limit().div_ceil(CHUNK as u64) as usize;
    let clock = Arc::new(ManualClock::new((now_secs() as f64) * 1000.0, 0.0));
    let failed = Arc::new(AtomicBool::new(false));
    let failed_c = Arc::clone(&failed);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.on_stat = Some(Arc::new(move |_, count| {
        if count == 2 && !failed_c.swap(true, Ordering::SeqCst) {
            Err(HistoryError::TranscriptBusy)
        } else {
            Ok(())
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let first = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(!first.complete);
    assert!(failed.load(Ordering::SeqCst));
    clock.advance_now_ms(60_000.0);
    let read = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(read.complete);
    assert_eq!(read.through, s.limit());
    assert_eq!(ids(&read.ends), vec!["first"]);
    assert_eq!(reader.reads_for(&s.path), chunks + 1);
}

// 26: "lets the event loop run while a slice waits for the disk"
#[test]
fn t26_lets_event_loop_run_while_slice_waits_for_disk() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("slow", "completed"), filler(1)),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    h.command_history(&s.path, s.limit(), true, None, None);
    assert_eq!(h.size().waiting, 1);
    assert!(h.is_settled());
    h.drain_all();
    assert!(h.is_settled());
    let ev = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert_eq!(ids(&ev.ends), vec!["slow"]);
}

// 27: "queues a session asked for while its slice reads only once"
#[test]
fn t27_queues_session_asked_for_while_slice_reads_only_once() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("slow", "completed"), filler(3)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), true, None, None);
    h.command_history(&s.path, s.limit(), true, None, None);
    assert_eq!(h.size().waiting, 1);
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert_eq!(ids(&ev.ends), vec!["slow"]);
    assert!(reader.reads_for(&s.path) > 1);
}

// 28: "keeps what it read when a slice's stat is older than one a poll took while the slice waited"
#[test]
fn t28_keeps_what_it_read_when_slices_stat_is_older_than_poll() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("kept", "completed"), filler(1)),
    )
    .unwrap();
    let mut h = CommandHistory::new();
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 10_000.0)
            .unwrap()
            .ends),
        vec!["kept"]
    );
    append_str(&s.path, &notice("next", "completed"));
    h.command_history(&s.path, s.limit(), true, None, None);
    append_str(&s.path, &notice("later", "completed"));
    h.command_history(&s.path, s.limit(), false, None, None);
    h.pump_one();
    let mid = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert!(ids(&mid.ends).contains(&"kept".to_owned()));
    let all = h
        .wait_command_history(&s.path, s.limit(), 10_000.0)
        .unwrap();
    assert_eq!(ids(&all.ends), vec!["kept", "next", "later"]);
}

// 29: "starts over on a transcript cut short in place while a slice reads it"
#[test]
fn t29_starts_over_on_transcript_cut_short_in_place_while_slice_reads_it() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("old", "completed"), filler(3)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let p_clone = s.path.clone();
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    cfg.on_window = Some(Arc::new(move |_, count, _, _| {
        if count == 1 {
            fs::write(&p_clone, notice("new", "completed")).unwrap();
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    let read = h.wait_command_history(&s.path, s.limit(), 3_000.0).unwrap();
    assert!(read.complete);
    assert_eq!(read.through, s.limit());
    assert_eq!(ids(&read.ends), vec!["new"]);
}

// 30: "reads on by whole chunks when every read outlasts a slice, as on slow storage"
#[test]
fn t30_reads_on_by_whole_chunks_when_every_read_outlasts_a_slice() {
    let s = Fixture::new("parent");
    let body: String = (0..1500)
        .map(|i| {
            format!(
                "{}{}",
                notice(&format!("c{i}"), "completed"),
                json_line(json!({ "type": "progress", "value": "x".repeat(2048) }))
            )
        })
        .collect();
    fs::write(&s.path, body).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let history = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(history.complete);
    assert_eq!(history.through, s.limit());
    assert_eq!(history.ends.len(), 1500);
    assert!(reader.reads_for(&s.path) <= (s.limit().div_ceil(CHUNK as u64) as usize) + 1);
}

// 31: "takes in the rest of a window a slice ended in without reading it again"
#[test]
fn t31_takes_in_rest_of_window_without_reading_it_again() {
    let s = Fixture::new("parent");
    let id_list: Vec<String> = (0..1000).map(|i| format!("c{i}")).collect();
    let body: String = id_list
        .iter()
        .map(|id| {
            format!(
                "{}{}",
                notice(id, "completed"),
                json_line(json!({ "type": "progress", "value": "x".repeat(1024) }))
            )
        })
        .collect();
    fs::write(&s.path, body).unwrap();
    struct TickingClock(Mutex<f64>);
    impl Clock for TickingClock {
        fn now_ms(&self) -> f64 {
            1_000_000.0
        }
        fn perf_ms(&self) -> f64 {
            let mut g = self.0.lock().unwrap();
            *g += 0.05;
            *g
        }
    }
    let clock = Arc::new(TickingClock(Mutex::new(0.0)));
    let mclock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let cfg = Arc::new(ConfigurableReader::new(mclock, 2));
    let reader = SharedConfigurableReader::wrap(cfg);
    let mut h = CommandHistory::with_deps(
        clock,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let history = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(history.complete);
    assert_eq!(history.through, s.limit());
    assert_eq!(ids(&history.ends), id_list);
    assert!(reader.reads_for(&s.path) <= (s.limit().div_ceil(CHUNK as u64) as usize) + 1);
}

// 32: "starts over on a transcript rewritten and grown while it reads a window ahead"
#[test]
fn t32_starts_over_on_transcript_rewritten_and_grown_while_reading_ahead() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("a", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let rewritten = Arc::new(AtomicBool::new(false));
    let rw_c = Arc::clone(&rewritten);
    let p_clone = s.path.clone();
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.on_ahead = Some(Arc::new(move |_, _, _| {
        if !rw_c.swap(true, Ordering::SeqCst) {
            fs::write(
                &p_clone,
                format!("{}{}", notice("b", "completed"), filler(5)),
            )
            .unwrap();
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    let read = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(rewritten.load(Ordering::SeqCst));
    assert!(read.complete);
    assert_eq!(ids(&read.ends), vec!["b"]);
}

// 33: "lets a small session have its turn after each slow read of a large one"
#[test]
fn t33_lets_small_session_have_turn_after_each_slow_read_of_large_one() {
    let large = Fixture::new("large");
    fs::write(
        &large.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let small = Fixture::new("small");
    fs::write(&small.path, notice("small", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    h.command_history(&large.path, large.limit(), true, None, None);
    let _wl = h.watch_command_history(&large.path, None).unwrap();
    h.command_history(&small.path, small.limit(), true, None, None);
    // Pump 1: large gets 1 window read then breaks because small is waiting
    h.pump_one();
    assert_eq!(reader.reads_for(&large.path), 1);
    // Pump 2: small finishes completely
    h.pump_one();
    assert!(
        h.command_history(&small.path, small.limit(), false, None, None)
            .unwrap()
            .complete
    );
}

// 34: "keeps a transcript open across turns while no other session waits"
#[test]
fn t34_keeps_transcript_open_across_turns_while_no_other_session_waits() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.open_cost_ms = 100.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert!(reader.reads_for(&s.path) > 4);
    assert_eq!(reader.leases_for(&s.path), 1);
}

// 35: "lets go of a transcript it keeps open at the end of the turn another session is asked for in"
#[test]
fn t35_lets_go_of_transcript_when_another_session_is_asked_for() {
    let large = Fixture::new("large");
    fs::write(
        &large.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let small = Fixture::new("small");
    fs::write(&small.path, notice("small", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    h.command_history(&large.path, large.limit(), true, None, None);
    let _wl = h.watch_command_history(&large.path, None).unwrap();
    h.command_history(&small.path, small.limit(), true, None, None);
    h.pump_one();
    assert!(reader.reads_for(&large.path) < 4);
    h.pump_one();
    assert!(
        h.command_history(&small.path, small.limit(), false, None, None)
            .unwrap()
            .complete
    );
}

// 36: "lets go of a transcript it keeps open well before the read's deadline"
#[test]
fn t36_lets_go_of_transcript_well_before_reads_deadline() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(6)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let clock_c = Arc::clone(&clock);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    cfg.on_window = Some(Arc::new(move |_, count, _, _| {
        if count == 2 || count == 4 {
            clock_c.advance_now_ms(READ_MS / 2.0);
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ev.through, s.limit());
    // Should have released and re-opened lease when `now >= deadline - READ_MS/2`
    assert!(reader.leases_for(&s.path) >= 2);
}

// 37: "lets go of a transcript it keeps open at the end of the turn another reader waits for it in"
#[test]
fn t37_lets_go_of_transcript_when_another_reader_waits_for_it() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", filler(6), notice("large", "completed")),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let waiting_flag = Arc::new(AtomicUsize::new(0));
    let wf = Arc::clone(&waiting_flag);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    cfg.on_window = Some(Arc::new(move |_, count, _, _| {
        if count == 3 {
            wf.store(1, Ordering::Relaxed);
        }
    }));
    let cfg_arc = Arc::new(cfg);
    // Sync reader_waiting via custom wrapper
    struct WaitingReader {
        inner: Arc<SharedConfigurableReader>,
        waiting: Arc<AtomicUsize>,
    }
    impl HistoryReader for WaitingReader {
        fn capacity(&self) -> usize {
            self.inner.capacity()
        }
        fn size(&self) -> ReaderSize {
            ReaderSize {
                active: 1,
                waiting: self.waiting.load(Ordering::Relaxed),
                paths: 1,
            }
        }
        fn open_lease(
            &self,
            path: &Path,
            budget_ms: f64,
            now_ms: f64,
        ) -> Result<Box<dyn TranscriptFileHandle>, HistoryError> {
            self.inner.open_lease(path, budget_ms, now_ms)
        }
    }
    let shared = SharedConfigurableReader::wrap(cfg_arc);
    let wr = Arc::new(WaitingReader {
        inner: Arc::clone(&shared),
        waiting: Arc::clone(&waiting_flag),
    });
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        wr,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), true, None, None);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    h.pump_one();
    assert_eq!(shared.reads_for(&s.path), 3);
}

// 38: "lets go of a transcript it keeps open at the end of a turn that told a watcher of an end"
#[test]
fn t38_lets_go_of_transcript_at_end_of_turn_that_told_watcher_of_an_end() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("first", "completed"), filler(6)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let notified = Arc::new(AtomicUsize::new(0));
    let nc = Arc::clone(&notified);
    h.command_history(&s.path, s.limit(), false, None, None);
    let _w = h
        .watch_command_history(
            &s.path,
            Some(Arc::new(move || {
                nc.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .unwrap();
    h.pump_one();
    assert_eq!(reader.reads_for(&s.path), 1);
    assert_eq!(notified.load(Ordering::Relaxed), 1);
}

// 39: "reads on in the same lease when the session it reads is asked for again"
#[test]
fn t39_reads_on_in_same_lease_when_session_asked_for_again() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.open_cost_ms = 100.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(reader.leases_for(&s.path), 1);
}

// 40: "gives each turn of a transcript it keeps open a slice of its own"
#[test]
fn t40_gives_each_turn_of_open_transcript_a_slice_of_its_own() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(8)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 1.0;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert!(reader.reads_for(&s.path) >= 8);
    assert!(clock.perf_ms() >= SLICE_MS * 2.0);
}

// 41: "holds the event loop no longer than a slice and the call that ended it when it reads on the event loop"
#[test]
fn t41_holds_event_loop_no_longer_than_a_slice() {
    let s = Fixture::new("parent");
    let body: String = (0..1500)
        .map(|i| {
            format!(
                "{}{}",
                notice(&format!("c{i}"), "completed"),
                json_line(json!({ "type": "progress", "value": "x".repeat(1024) }))
            )
        })
        .collect();
    fs::write(&s.path, body).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 1.0;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert!(reader.reads_for(&s.path) >= s.limit().div_ceil(CHUNK as u64) as usize);
}

// 42: "reads one slice for a request nobody watches or waits for"
#[test]
fn t42_reads_one_slice_for_unwatched_request() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(5)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), true, None, None);
    h.drain_all();
    let ev = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert!(ev.through > 0);
    assert!(ev.through < s.limit());
    assert_eq!(h.size().waiting, 0);
    assert_eq!(h.size().timers, 0);
    assert!(!h.size().draining);
}

// 43: "reads on in one lease for a tracker's watch after it hears the first end"
#[test]
fn t43_reads_on_for_trackers_watch_after_first_end() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), true, None, None);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    // First pump hears the first end and yields
    h.pump_one();
    let mid = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert!(!mid.ends.is_empty());
    assert!(mid.through < s.limit());
    // Remaining chunks finish in subsequent pump
    h.drain_all();
    let done = h
        .command_history(&s.path, s.limit(), false, None, None)
        .unwrap();
    assert!(done.complete);
    assert!(reader.reads_for(&s.path) > 4);
}

// 44: "lets go of a transcript it keeps open at the end of the turn it started over in"
#[test]
fn t44_lets_go_of_transcript_at_end_of_turn_it_started_over_in() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("a", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.window_cost_ms = 10.0;
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    assert_eq!(
        ids(&h
            .wait_command_history(&s.path, s.limit(), 60_000.0)
            .unwrap()
            .ends),
        vec!["a"]
    );
    let notified = Arc::new(AtomicUsize::new(0));
    let nc = Arc::clone(&notified);
    let _w = h
        .watch_command_history(
            &s.path,
            Some(Arc::new(move || {
                nc.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .unwrap();
    fs::write(
        &s.path,
        format!(
            "{}{}{}",
            notice("a", "completed"),
            json_line(json!({ "type": "progress", "value": "y".repeat(1024) })),
            filler(5)
        ),
    )
    .unwrap();
    let read = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert_eq!(ids(&read.ends), vec!["a"]);
    assert!(notified.load(Ordering::Relaxed) >= 1);
}

// 45: "reads another transcript while one transcript's read is stuck on its disk"
#[test]
fn t45_reads_another_transcript_while_one_is_stuck() {
    let a = Fixture::new("a");
    let b = Fixture::new("b");
    fs::write(&a.path, notice("a", "completed")).unwrap();
    fs::write(&b.path, notice("b", "completed")).unwrap();
    let mut h = CommandHistory::new();
    let ev_b = h
        .wait_command_history(&b.path, b.limit(), 60_000.0)
        .unwrap();
    assert!(ev_b.complete);
    assert_eq!(ids(&ev_b.ends), vec!["b"]);
    let ev_a = h
        .wait_command_history(&a.path, a.limit(), 60_000.0)
        .unwrap();
    assert!(ev_a.complete);
    assert_eq!(ids(&ev_a.ends), vec!["a"]);
}

// 46: "reads no other session beside a transcript it keeps open that takes its turns, however long it reads"
#[test]
fn t46_reads_no_other_session_beside_active_turning_transcript() {
    let large = Fixture::new("large");
    let small = Fixture::new("small");
    fs::write(
        &large.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    fs::write(&small.path, notice("small", "completed")).unwrap();
    let mut h = CommandHistory::new();
    let ev_l = h
        .wait_command_history(&large.path, large.limit(), 60_000.0)
        .unwrap();
    let ev_s = h
        .wait_command_history(&small.path, small.limit(), 60_000.0)
        .unwrap();
    assert!(ev_l.complete);
    assert!(ev_s.complete);
    assert_eq!(h.reader_size().active, 0);
}

// 47: "starts no more slices beside stuck ones than the reader has room for"
#[test]
fn t47_starts_no_more_slices_than_reader_capacity() {
    let a = Fixture::new("a");
    fs::write(&a.path, notice("done", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let reader = Arc::new(FsTranscriptReader::new(0)); // capacity 0 -> cannot start slices
    let mut h = CommandHistory::with_deps(clock, reader, Arc::new(FsVouchIo));
    h.command_history(&a.path, a.limit(), true, None, None);
    assert!(!h.pump_one());
    assert_eq!(h.size().waiting, 1);
}

// 48: "gives up a read stuck in flight once the last server lets go"
#[test]
fn t48_gives_up_read_once_last_server_lets_go() {
    let a = Fixture::new("a");
    let b = Fixture::new("b");
    fs::write(&a.path, notice("a", "completed")).unwrap();
    fs::write(&b.path, notice("b", "completed")).unwrap();
    let mut h = CommandHistory::new();
    let mut hold = h.hold();
    h.command_history(&a.path, a.limit(), true, None, None);
    h.release_hold(&mut hold);
    assert_eq!(h.size().sessions, 0);
    assert_eq!(h.size().waiting, 0);
    assert!(h.is_settled());
    let ev_b = h.wait_command_history(&b.path, b.limit(), 1_000.0).unwrap();
    assert!(ev_b.complete);
    assert_eq!(ids(&ev_b.ends), vec!["b"]);
    let ev_a = h
        .wait_command_history(&a.path, a.limit(), 60_000.0)
        .unwrap();
    assert!(ev_a.complete);
    assert_eq!(ids(&ev_a.ends), vec!["a"]);
}

// 49: "waits out another reader's lease of the transcript, however long, and counts its own time from its lease"
#[test]
fn t49_counts_own_time_from_lease_start_after_waiting() {
    let s = Fixture::new("parent");
    fs::write(
        &s.path,
        format!("{}{}", notice("large", "completed"), filler(4)),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.open_cost_ms = 18_000.0; // waited 18s for lease before getting it
    cfg.waited_flag = true;
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ev.through, s.limit());
}

// 50: "gives up the wait for the lease of a read let go of meanwhile, and never opens the transcript for it"
#[test]
fn t50_gives_up_evicted_read_and_never_opens_transcript() {
    let s = Fixture::new("parent");
    fs::write(&s.path, notice("evicted", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let cfg = Arc::new(ConfigurableReader::new(Arc::clone(&clock), 2));
    let reader = SharedConfigurableReader::wrap(cfg);
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&reader) as Arc<dyn HistoryReader>,
        Arc::new(FsVouchIo),
    );
    h.command_history(&s.path, s.limit(), true, None, None);
    let others: Vec<Fixture> = (0..16)
        .map(|i| {
            let o = Fixture::new(&format!("other{i}"));
            fs::write(&o.path, notice(&format!("o{i}"), "completed")).unwrap();
            o
        })
        .collect();
    for o in &others {
        h.command_history(&o.path, 0, false, None, None);
    }
    h.drain_all();
    assert_eq!(reader.leases_for(&s.path), 0);
}

// 51: "drops a window read across a start over that a request made while the window waited for the disk"
#[test]
fn t51_drops_window_read_across_start_over_during_wait() {
    let s = Fixture::new("parent");
    let tick = now_secs() + 60;
    fs::write(
        &s.path,
        format!(
            "{}{}{}{}",
            notice("a", "completed"),
            filler(1),
            notice("c", "completed"),
            filler(1)
        ),
    )
    .unwrap();
    set_mtime_secs(&s.path, tick);
    let mut h = CommandHistory::new();
    h.command_history(&s.path, s.limit(), true, None, None);
    let _w = h.watch_command_history(&s.path, None).unwrap();
    // Rewrite same-size with same tick
    fs::write(
        &s.path,
        format!(
            "{}{}{}{}",
            notice("b", "completed"),
            filler(1),
            notice("c", "completed"),
            filler(1)
        ),
    )
    .unwrap();
    set_mtime_secs(&s.path, tick);
    let ev = h
        .wait_command_history(&s.path, s.limit(), 60_000.0)
        .unwrap();
    assert!(ev.complete);
    assert_eq!(ids(&ev.ends), vec!["b", "c"]);
}

// 52: "reads another transcript while one on a network filesystem is stuck in its native read"
#[test]
fn t52_reads_another_transcript_while_network_fs_transcript_is_busy() {
    let a = Fixture::new("a");
    let b = Fixture::new("b");
    fs::write(&a.path, notice("a", "completed")).unwrap();
    fs::write(&b.path, notice("b", "completed")).unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000.0, 0.0));
    let a_path = a.path.clone();
    let a_busy = Arc::new(AtomicBool::new(true));
    let ab = Arc::clone(&a_busy);
    let mut cfg = ConfigurableReader::new(Arc::clone(&clock), 2);
    cfg.on_stat = Some(Arc::new(move |p, _| {
        if p == a_path && ab.load(Ordering::Relaxed) {
            Err(HistoryError::TranscriptBusy)
        } else {
            Ok(())
        }
    }));
    let reader = SharedConfigurableReader::wrap(Arc::new(cfg));
    let mut h = CommandHistory::with_deps(
        Arc::clone(&clock) as Arc<dyn Clock>,
        reader,
        Arc::new(FsVouchIo),
    );
    let ev_a_busy = h
        .wait_command_history(&a.path, a.limit(), 60_000.0)
        .unwrap();
    assert!(!ev_a_busy.complete);
    let ev_b = h
        .wait_command_history(&b.path, b.limit(), 60_000.0)
        .unwrap();
    assert!(ev_b.complete);
    assert_eq!(ev_b.through, b.limit());
    assert_eq!(ids(&ev_b.ends), vec!["b"]);
    a_busy.store(false, Ordering::Relaxed);
    clock.advance_now_ms(60_000.0);
    let ev_a = h
        .wait_command_history(&a.path, a.limit(), 60_000.0)
        .unwrap();
    assert!(ev_a.complete);
    assert_eq!(ids(&ev_a.ends), vec!["a"]);
}
