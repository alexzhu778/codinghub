mod common;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    TempSession, append_str, at, at_ms, json_line, lock_test, make_pane, now_const, set_mtime_ms,
};
use ovis_claude_subagents::{
    BusySource, ClaudeSubagentDeps, ClaudeSubagentStatus, DetailIoHooks, EnsureStep, HerdrPane,
    LOOP_HOLD_MS, ResolvedSession, claude_subagents, format_iso_timestamp, set_detail_io_hooks,
};
use serde_json::{Value, json};

// Minimal faithful port of work/ovis/server/background-wait.ts used in 3 ClaudeSubagentStatus tests.
const WAIT_GRACE_MS: i64 = 60_000;
const WAIT_LIMIT_MS: i64 = 30 * 60_000;

#[derive(Default)]
struct WaitPane {
    status_seen: bool,
    busy: bool,
    rest_at: Option<i64>,
    prompt_at: Option<i64>,
    turn_running: usize,
    ended_at: Option<i64>,
    waiting: bool,
    capped: bool,
}

struct BackgroundWait {
    panes: HashMap<String, WaitPane>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl BackgroundWait {
    fn new(now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            panes: HashMap::new(),
            now,
        }
    }

    fn pane_mut(&mut self, pane_id: &str) -> &mut WaitPane {
        self.panes
            .entry(pane_id.to_string())
            .or_insert_with(|| WaitPane {
                capped: true,
                ..Default::default()
            })
    }

    fn status(&mut self, pane_id: &str, status: &str) -> bool {
        let now = (self.now)();
        let pane = self.pane_mut(pane_id);
        pane.status_seen = true;
        if status == "working" || status == "blocked" {
            pane.busy = true;
            pane.ended_at = None;
        } else if pane.busy {
            pane.busy = false;
            pane.rest_at = Some(now);
        }
        Self::settle_pane(pane, now)
    }

    fn seed(&mut self, pane_id: &str, status: &str) {
        if !self.panes.get(pane_id).is_some_and(|p| p.status_seen) {
            self.status(pane_id, status);
        }
    }

    fn running(&mut self, pane_id: &str, turn_running: usize, prompt_at: Option<i64>) -> bool {
        let now = (self.now)();
        let pane = self.pane_mut(pane_id);
        pane.capped = true;
        let new_prompt = prompt_at.is_some() && prompt_at != pane.prompt_at;
        if new_prompt {
            pane.prompt_at = prompt_at;
            pane.ended_at = None;
        }
        if !new_prompt && turn_running == 0 && pane.turn_running > 0 && !pane.busy {
            pane.ended_at = Some(now);
        }
        pane.turn_running = turn_running;
        Self::settle_pane(pane, now)
    }

    fn tick(&mut self) -> Vec<String> {
        let now = (self.now)();
        let mut out = Vec::new();
        for (id, pane) in &mut self.panes {
            if Self::settle_pane(pane, now) {
                out.push(id.clone());
            }
        }
        out
    }

    fn waiting(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|p| p.waiting)
    }

    fn reset(&mut self, pane_id: &str) {
        if let Some(pane) = self.panes.get_mut(pane_id) {
            pane.rest_at = None;
            pane.prompt_at = None;
            pane.turn_running = 0;
            pane.ended_at = None;
            pane.waiting = false;
        }
    }

    fn settle_pane(pane: &mut WaitPane, now: i64) -> bool {
        let rest_at = pane
            .rest_at
            .filter(|&r| pane.prompt_at.is_none_or(|p| r >= p));
        let under_limit = if pane.capped {
            rest_at.is_some_and(|r| now - r < WAIT_LIMIT_MS)
        } else {
            rest_at.is_some()
        };
        let waiting = !pane.busy
            && under_limit
            && (pane.turn_running > 0 || pane.ended_at.is_some_and(|e| now - e < WAIT_GRACE_MS));
        let changed = waiting != pane.waiting;
        pane.waiting = waiting;
        changed
    }
}

fn rest(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "system",
        "subtype": "stop_hook_summary",
        "isSidechain": false,
        "hookCount": 1,
        "hookErrors": [],
        "preventedContinuation": false,
        "timestamp": at(minute)
    }));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(minute)
    }));
}

fn fire(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "system",
        "subtype": "scheduled_task_fire",
        "timestamp": at(minute),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
}

fn fire_at_ms(s: &TempSession, ms: Option<i64>) {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("system"));
    obj.insert("subtype".into(), json!("scheduled_task_fire"));
    if let Some(m) = ms {
        obj.insert("timestamp".into(), json!(format_iso_timestamp(m)));
    }
    obj.insert("taskKind".into(), json!("loop"));
    obj.insert("taskId".into(), json!("591b6f5a"));
    s.parent(&Value::Object(obj));
}

fn answer(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(minute),
        "message": {
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "checked" }]
        }
    }));
}

fn resumes(s: &TempSession, minute: i64, is_loop: bool, written: Option<&str>, keys: &str) {
    let ts = written.map_or_else(|| at(minute), ToString::to_string);
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("user"));
    obj.insert("isMeta".into(), json!(true));
    obj.insert("isSidechain".into(), json!(false));
    obj.insert("permissionMode".into(), json!("auto"));
    obj.insert("promptSource".into(), json!("system"));
    obj.insert("queuePriority".into(), json!("later"));
    if keys != "wakeupSource" {
        obj.insert("turnOrigin".into(), json!("scheduled"));
    }
    if keys != "turnOrigin" {
        obj.insert(
            "wakeupSource".into(),
            json!(if is_loop {
                "loop_wakeup"
            } else {
                "schedule_wakeup"
            }),
        );
    }
    obj.insert("scheduledTaskId".into(), json!("591b6f5a"));
    obj.insert("scheduledFireId".into(), json!("0b6c1d7e"));
    obj.insert("timestamp".into(), json!(ts));
    obj.insert(
        "message".into(),
        json!({ "role": "user", "content": "check the deploy" }),
    );
    s.parent(&Value::Object(obj));
}

struct Tracked {
    status: ClaudeSubagentStatus,
    change_count: Arc<AtomicUsize>,
    seen_count: usize,
    told: Vec<bool>,
}

impl Tracked {
    fn new(s: &TempSession, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        let change_count = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&change_count);
        let path = s.path.to_string_lossy().into_owned();
        let mut deps = ClaudeSubagentDeps::new(
            Box::new(move |_: &HerdrPane| {
                Some(ResolvedSession {
                    path: path.clone(),
                    started_at: None,
                    pid: None,
                })
            }),
            Box::new(
                move |_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {
                    cc.fetch_add(1, Ordering::SeqCst);
                },
            ),
        );
        deps.now = Box::new(move || clock());
        let status = ClaudeSubagentStatus::new(deps);
        let mut t = Self {
            status,
            change_count,
            seen_count: 0,
            told: Vec::new(),
        };
        t.refresh(&[make_pane("p1", Some("claude"), "s1")]);
        t
    }

    fn sync_told(&mut self) {
        let cur = self.change_count.load(Ordering::SeqCst);
        while self.seen_count < cur {
            self.told.push(self.status.loop_holds("p1"));
            self.seen_count += 1;
        }
    }

    fn refresh(&mut self, panes: &[ovis_claude_subagents::HerdrPane]) {
        self.status.refresh(panes);
        self.sync_told();
    }

    fn poll(&mut self) {
        self.status.poll(None);
        self.sync_told();
    }

    fn loop_holds_now(&mut self, pane_id: &str) -> bool {
        let v = self.status.loop_holds_now(pane_id);
        self.sync_told();
        v
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.status.stop();
    }
}

// =========================================================================
// ClaudeSubagentStatus (lines 848-1087)
// =========================================================================

// Original: "keeps task-list reads bound to a pane lifetime across process replacement and close/reopen"
#[test]
fn status_keeps_task_list_reads_bound_to_pane_lifetime() {
    let _g = lock_test();
    let s = TempSession::new();
    let pid = Arc::new(AtomicU32::new(1));
    let now = Arc::new(AtomicI64::new(now_const()));
    let path = s.path.to_string_lossy().into_owned();
    let pid_r = Arc::clone(&pid);
    let pid_p = Arc::clone(&pid);
    let now_c = Arc::clone(&now);
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: Some(pid_r.load(Ordering::SeqCst)),
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.pid = Some(Box::new(move |_: &HerdrPane| {
        Some(pid_p.load(Ordering::SeqCst))
    }));
    deps.now = Box::new(move || now_c.load(Ordering::SeqCst));
    deps.refresh_ms = 1000;
    let mut status = ClaudeSubagentStatus::new(deps);

    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    let first = status.session_of("p1").unwrap().read;
    now.fetch_add(1000, Ordering::SeqCst);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(status.session_of("p1").unwrap().read, first);

    pid.fetch_add(1, Ordering::SeqCst);
    now.fetch_add(1000, Ordering::SeqCst);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    let replaced = status.session_of("p1").unwrap().read;
    assert_ne!(replaced, first);

    status.refresh(&[]);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    let reopened = status.session_of("p1").unwrap().read;
    assert_ne!(reopened, replaced);

    status.refresh(&[make_pane("p1", Some("claude"), "s2")]);
    assert_ne!(status.session_of("p1").unwrap().read, reopened);
}

// Original: "adopts a delayed transcript without losing the observed rest or renewing its deadline"
#[test]
fn status_adopts_delayed_transcript_without_losing_rest_or_renewing_deadline() {
    let _g = lock_test();
    for order in ["early", "late", "baseline", "expired"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        s.bash("suite", 2, None, None);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_w = Arc::clone(&now);
        let waits = Arc::new(Mutex::new(BackgroundWait::new(Arc::new(move || {
            now_w.load(Ordering::SeqCst)
        }))));
        let waits_r = Arc::clone(&waits);
        let waits_c = Arc::clone(&waits);
        let now_s = Arc::clone(&now);

        let mut deps = ClaudeSubagentDeps::new(
            Box::new(|_: &HerdrPane| None),
            Box::new(
                move |id: &str, _: usize, running: usize, prompt: Option<i64>, _: bool| {
                    waits_c.lock().unwrap().running(id, running, prompt);
                },
            ),
        );
        deps.now = Box::new(move || now_s.load(Ordering::SeqCst));
        deps.on_reset = Some(Box::new(move |id: &str| {
            waits_r.lock().unwrap().reset(id);
        }));
        let mut status = ClaudeSubagentStatus::new(deps);

        waits.lock().unwrap().status(
            "p1",
            if order == "baseline" {
                "done"
            } else {
                "working"
            },
        );
        let batch = status
            .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
            .unwrap();
        let token = match &batch[0].1 {
            EnsureStep::NeedsResolve(tok) => tok.clone(),
            other => panic!("expected NeedResolve, got {other:?}"),
        };
        if order == "early" {
            status.finish_resolve(
                &token,
                Some(ResolvedSession {
                    path: s.path.to_string_lossy().into_owned(),
                    started_at: None,
                    pid: None,
                }),
            );
            assert!(status.finish_refresh_batch().is_none());
        }
        status.poll(Some("p1"));
        waits.lock().unwrap().status("p1", "done");
        now.fetch_add(
            if order == "expired" {
                WAIT_LIMIT_MS
            } else {
                WAIT_LIMIT_MS - 1
            },
            Ordering::SeqCst,
        );
        if order != "early" {
            status.finish_resolve(
                &token,
                Some(ResolvedSession {
                    path: s.path.to_string_lossy().into_owned(),
                    started_at: None,
                    pid: None,
                }),
            );
            assert!(status.finish_refresh_batch().is_none());
        }
        waits.lock().unwrap().tick();
        assert_eq!(status.count_of("p1"), 1, "order={order}");
        assert_eq!(
            waits.lock().unwrap().waiting("p1"),
            order == "early" || order == "late",
            "order={order}"
        );
        now.fetch_add(1, Ordering::SeqCst);
        waits.lock().unwrap().tick();
        assert!(!waits.lock().unwrap().waiting("p1"), "order={order}");
        status.stop();
    }
}

// Original: "forgets old transition evidence when a session changes during discovery, but keeps the new session's observations"
#[test]
fn status_forgets_old_transition_evidence_on_session_change_during_discovery() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.bash("suite", 2, None, None);
    let waits = Arc::new(Mutex::new(BackgroundWait::new(Arc::new(now_const))));
    let waits_r = Arc::clone(&waits);
    let waits_c = Arc::clone(&waits);
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(
            move |id: &str, _: usize, running: usize, prompt: Option<i64>, _: bool| {
                waits_c.lock().unwrap().running(id, running, prompt);
            },
        ),
    );
    deps.now = Box::new(now_const);
    deps.on_reset = Some(Box::new(move |id: &str| {
        waits_r.lock().unwrap().reset(id);
    }));
    let mut status = ClaudeSubagentStatus::new(deps);

    let batch1 = status
        .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
        .unwrap();
    let tok1 = match &batch1[0].1 {
        EnsureStep::NeedsResolve(tok) => tok.clone(),
        other => panic!("expected NeedResolve, got {other:?}"),
    };
    waits.lock().unwrap().status("p1", "working");
    waits.lock().unwrap().status("p1", "done");

    // Queue next refresh with s2 while s1 lookup is still in flight
    assert!(
        status
            .begin_refresh(vec![make_pane("p1", Some("claude"), "s2")])
            .is_none()
    );
    status.finish_resolve(
        &tok1,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    let batch2 = status.finish_refresh_batch().unwrap();
    let tok2 = match &batch2[0].1 {
        EnsureStep::NeedsResolve(tok) => tok.clone(),
        other => panic!("expected NeedResolve, got {other:?}"),
    };
    status.finish_resolve(
        &tok2,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert!(status.finish_refresh_batch().is_none());

    assert_eq!(status.count_of("p1"), 1);
    assert!(!waits.lock().unwrap().waiting("p1"));

    waits.lock().unwrap().status("p1", "working");
    waits.lock().unwrap().status("p1", "done");
    assert!(waits.lock().unwrap().waiting("p1"));

    let batch3 = status
        .begin_refresh(vec![make_pane("p1", Some("claude"), "s3")])
        .unwrap();
    let tok3 = match &batch3[0].1 {
        EnsureStep::NeedsResolve(tok) => tok.clone(),
        other => panic!("expected NeedResolve, got {other:?}"),
    };
    status.finish_resolve(
        &tok3,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert!(status.finish_refresh_batch().is_none());
    assert_eq!(status.count_of("p1"), 1);
    assert!(!waits.lock().unwrap().waiting("p1"));
}

// Original: "retains the latest pane status, but no old hold, across asynchronous process replacement"
#[test]
fn status_retains_latest_pane_status_not_old_hold_across_async_process_replacement() {
    let _g = lock_test();
    for latest in ["working", "done"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        s.bash("suite", 2, None, None);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_w = Arc::clone(&now);
        let now_s = Arc::clone(&now);
        let waits = Arc::new(Mutex::new(BackgroundWait::new(Arc::new(move || {
            now_w.load(Ordering::SeqCst)
        }))));
        let waits_r = Arc::clone(&waits);
        let waits_c = Arc::clone(&waits);

        let mut deps = ClaudeSubagentDeps::new(
            Box::new(|_: &HerdrPane| None),
            Box::new(
                move |id: &str, _: usize, running: usize, prompt: Option<i64>, _: bool| {
                    waits_c.lock().unwrap().running(id, running, prompt);
                },
            ),
        );
        deps.pid = Some(Box::new(|_: &HerdrPane| None));
        deps.now = Box::new(move || now_s.load(Ordering::SeqCst));
        deps.refresh_ms = 1000;
        deps.on_reset = Some(Box::new(move |id: &str| {
            waits_r.lock().unwrap().reset(id);
        }));
        let mut status = ClaudeSubagentStatus::new(deps);

        // Initial refresh with pid=1
        let batch1 = status
            .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
            .unwrap();
        let tok1 = match &batch1[0].1 {
            EnsureStep::NeedsResolve(tok) => tok.clone(),
            other => panic!("expected NeedResolve, got {other:?}"),
        };
        status.finish_resolve(
            &tok1,
            Some(ResolvedSession {
                path: s.path.to_string_lossy().into_owned(),
                started_at: Some(at_ms(0)),
                pid: Some(1),
            }),
        );
        assert!(status.finish_refresh_batch().is_none());

        waits.lock().unwrap().status("p1", "working");
        waits.lock().unwrap().status("p1", "done");
        assert!(waits.lock().unwrap().waiting("p1"));

        now.fetch_add(1000, Ordering::SeqCst);
        let batch2 = status
            .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
            .unwrap();
        let tok_pid = match &batch2[0].1 {
            EnsureStep::NeedsPid(tok) => tok.clone(),
            other => panic!("expected NeedPid, got {other:?}"),
        };
        let tok_res = match status.finish_pid(&tok_pid, Some(2)) {
            EnsureStep::NeedsResolve(tok) => tok,
            other => panic!("expected NeedResolve after pid change, got {other:?}"),
        };
        waits.lock().unwrap().status("p1", latest);
        status.finish_resolve(
            &tok_res,
            Some(ResolvedSession {
                path: s.path.to_string_lossy().into_owned(),
                started_at: Some(at_ms(0) + 1),
                pid: Some(2),
            }),
        );
        assert!(status.finish_refresh_batch().is_none());

        assert_eq!(status.count_of("p1"), 1);
        assert!(!waits.lock().unwrap().waiting("p1"));
        waits.lock().unwrap().seed(
            "p1",
            if latest == "working" {
                "done"
            } else {
                "working"
            },
        );
        now.fetch_add(1000, Ordering::SeqCst);
        waits.lock().unwrap().status("p1", "done");
        assert_eq!(waits.lock().unwrap().waiting("p1"), latest == "working");
        now.fetch_add(WAIT_LIMIT_MS - 1, Ordering::SeqCst);
        waits.lock().unwrap().tick();
        assert_eq!(waits.lock().unwrap().waiting("p1"), latest == "working");
        now.fetch_add(1, Ordering::SeqCst);
        waits.lock().unwrap().tick();
        assert!(!waits.lock().unwrap().waiting("p1"));
    }
}

// Original: "rereads a same-size replaced parent and a replaced subagent directory"
#[test]
fn status_rereads_same_size_replaced_parent_and_replaced_subagent_dir() {
    let _g = lock_test();
    let s = TempSession::new();
    let real_now = ovis_claude_subagents::now_ms();
    let old = real_now - 5000;
    let now = real_now + 5000;
    let launch = |id: &str| {
        json_line(&json!({
            "type": "user",
            "timestamp": at(1),
            "toolUseResult": { "backgroundTaskId": id },
            "message": { "content": [] }
        }))
    };
    fs::write(&s.path, launch("one")).unwrap();
    set_mtime_ms(&s.path, old);

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(move || now);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);

    let new_path = s.path.with_extension("jsonl.new");
    fs::write(&new_path, launch("two")).unwrap();
    set_mtime_ms(&new_path, old);
    fs::rename(&new_path, &s.path).unwrap();
    status.poll(None);
    s.notify("two", 3, None, None, Some("Background command ended"), None);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 0);

    s.agent("a1");
    set_mtime_ms(&s.dir, old);
    status.poll(None);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);

    let dir_old = s.dir.with_file_name("subagents.old");
    fs::rename(&s.dir, &dir_old).unwrap();
    fs::create_dir(&s.dir).unwrap();
    s.agent("a2");
    s.agent("a3");
    set_mtime_ms(&s.dir.join("agent-a2.meta.json"), old);
    set_mtime_ms(&s.dir, old);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 2);

    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": { "content": [{ "type": "tool_use", "id": "toolu_a2", "name": "Agent", "input": {} }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "toolu_a2", "content": "done" }] }
    }));
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);

    let dir_second = s.dir.with_file_name("subagents.second");
    fs::rename(&s.dir, &dir_second).unwrap();
    fs::create_dir(&s.dir).unwrap();
    s.agent_opts(
        "a2",
        None,
        None,
        Some("toolu_b2"),
        Some(&[(1, 10), (2, 20)]),
    );
    s.agent("a3");
    set_mtime_ms(&s.dir.join("agent-a2.meta.json"), old);
    set_mtime_ms(&s.dir, old);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 2);

    fs::remove_file(s.dir.join("agent-a2.meta.json")).unwrap();
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);
}

// Original: "expires unchanged agent files exactly after a day, while newer agents remain counted"
#[test]
fn status_expires_unchanged_agent_files_exactly_after_a_day() {
    let _g = lock_test();
    let s = TempSession::new();
    let old = ovis_claude_subagents::now_ms() - 5000;
    for (id, stamp) in [("old", old), ("new", old + 2000)] {
        let file = s.agent(id);
        set_mtime_ms(&file, stamp);
    }
    let now = Arc::new(AtomicI64::new(old + 10_000));
    let now_c = Arc::clone(&now);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(move || now_c.load(Ordering::SeqCst));
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 2);

    now.store(old + 24 * 60 * 60 * 1000, Ordering::SeqCst);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 2);

    now.fetch_add(1, Ordering::SeqCst);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);
    let ids: Vec<String> = claude_subagents(&s.path, true, now.load(Ordering::SeqCst), None)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, vec!["new"]);
}

// Original: "counts a Claude pane's running subagents and says only when the count changes"
#[test]
fn status_counts_claude_pane_running_subagents_and_notifies_on_change() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    s.agent_opts("a2", None, None, None, Some(&[(1, 1)]));
    let told = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
    let looked = Arc::new(Mutex::new(Vec::<String>::new()));
    let told_c = Arc::clone(&told);
    let looked_c = Arc::clone(&looked);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |p: &HerdrPane| {
            looked_c.lock().unwrap().push(p.pane_id.clone());
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |pane_id: &str, running: usize, _: usize, _: Option<i64>, _: bool| {
                told_c.lock().unwrap().push((pane_id.to_string(), running));
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);

    status.refresh(&[
        make_pane("p1", Some("claude"), "s1"),
        make_pane("p2", Some("codex"), "s1"),
        make_pane("p3", None, "s1"),
    ]);
    assert_eq!(*told.lock().unwrap(), vec![("p1".to_string(), 2)]);
    assert_eq!(status.count_of("p1"), 2);

    status.refresh(&[
        make_pane("p1", Some("claude"), "s1"),
        make_pane("p2", Some("codex"), "s1"),
    ]);
    status.poll(None);
    s.notify("a1", 3, None, None, None, None);
    status.poll(None);
    assert_eq!(*looked.lock().unwrap(), vec!["p1"]);
    assert_eq!(
        *told.lock().unwrap(),
        vec![("p1".to_string(), 2), ("p1".to_string(), 1)]
    );
    assert_eq!(status.count_of("p2"), 0);
    assert!(status.session_of("p2").is_none());
}

// Original: "reads a pane that stopped running Claude as having nothing running, and its subagents as lost"
#[test]
fn status_pane_stopped_running_claude_has_nothing_running() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    let told = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
    let told_c = Arc::clone(&told);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |pane_id: &str, running: usize, _: usize, _: Option<i64>, _: bool| {
                told_c.lock().unwrap().push((pane_id.to_string(), running));
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);

    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    let sess = status.session_of("p1").unwrap();
    assert_eq!(sess.path, s.path.to_string_lossy());
    assert!(sess.live);
    assert_eq!(sess.started_at, None);

    status.refresh(&[make_pane("p1", None, "s1")]);
    assert_eq!(
        *told.lock().unwrap(),
        vec![("p1".to_string(), 1), ("p1".to_string(), 0)]
    );
    let sess2 = status.session_of("p1").unwrap();
    assert_eq!(sess2.path, s.path.to_string_lossy());
    assert!(!sess2.live);
    assert_eq!(sess2.started_at, None);

    status.refresh(&[]);
    assert!(status.session_of("p1").is_none());
}

// Original: "looks again when the pane's session changes, and for a transcript that was not there yet"
#[test]
fn status_looks_again_on_session_change_and_missing_transcript() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    let calls = Arc::new(AtomicUsize::new(0));
    let at_clock = Arc::new(AtomicI64::new(0));
    let calls_c = Arc::clone(&calls);
    let clock_c = Arc::clone(&at_clock);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                None
            } else {
                Some(ResolvedSession {
                    path: path.clone(),
                    started_at: None,
                    pid: None,
                })
            }
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(move || clock_c.load(Ordering::SeqCst));
    deps.refresh_ms = 1000;
    let mut status = ClaudeSubagentStatus::new(deps);

    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(status.session_of("p1").is_none());

    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    at_clock.store(1000, Ordering::SeqCst);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(status.count_of("p1"), 1);

    status.refresh(&[make_pane("p1", Some("claude"), "s2")]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(status.count_of("p1"), 1);
}

// =========================================================================
// a /loop wakeup's fire (#3494) (lines 1121-1865)
// =========================================================================

// Original: "holds the queue from a fire written after the first read to the resumed turn's rest, whatever herdr reads the pane as"
#[test]
fn loop_holds_queue_from_fire_to_resumed_turns_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    assert!(!t.status.loop_holds("p1"));
    fire(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    t.status.quiet("p1", false);
    t.status.quiet("p1", true);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    answer(&s, 4);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    rest(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "takes a fire found written long before the first read for history, and holds on the next one"
#[test]
fn loop_takes_old_fire_for_history_and_holds_on_next() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire(&s, 3);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    assert!(!t.status.loop_holds("p1"));
    answer(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    rest(&s, 5);
    fire(&s, 6);
    t.poll();
    assert!(t.status.loop_holds("p1"));
}

// Original: "holds on a fire written a moment before the first read, for what is left of its time by its own timestamp"
#[test]
fn loop_holds_on_recent_fire_for_remaining_time_by_timestamp() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire_at_ms(&s, Some(now_const() - 20_000));
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    assert!(t.status.loop_holds("p1"));
    assert_eq!(t.told, vec![true]);
    t.status.quiet("p1", true);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.store(now_const() - 20_000 + LOOP_HOLD_MS - 1, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(1, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(t.told, vec![true, false]);
}

// Original: "ends the hold of a fire found at the first read at its turn's rest, not when herdr tells that turn"
#[test]
fn loop_ends_hold_of_initial_fire_at_rest_not_herdr_busy() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire_at_ms(&s, Some(now_const() - 1000));
    let mut t = Tracked::new(&s, Arc::new(now_const));
    assert!(t.status.loop_holds("p1"));
    t.status.quiet("p1", true);
    t.status.busy("p1", BusySource::Herdr, None);
    t.status.quiet("p1", true);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    assert_eq!(t.told.last().copied(), Some(true));
    rest(&s, 3);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told.last().copied(), Some(false));
}

// Original: "holds on a fire found at the first read though herdr said the pane works since the server started"
#[test]
fn loop_holds_on_initial_fire_despite_herdr_working_since_start() {
    let _g = lock_test();
    for heard in [
        "before the pane's transcript was found",
        "after its first read",
    ] {
        for end in ["rest", "time"] {
            let s = TempSession::new();
            s.prompt(1, Some("human"));
            rest(&s, 2);
            fire_at_ms(&s, Some(now_const() - 1000));
            let found = Arc::new(AtomicBool::new(heard == "after its first read"));
            let now = Arc::new(AtomicI64::new(now_const()));
            let change_count = Arc::new(AtomicUsize::new(0));
            let found_c = Arc::clone(&found);
            let now_c = Arc::clone(&now);
            let cc = Arc::clone(&change_count);
            let path = s.path.to_string_lossy().into_owned();
            let mut deps = ClaudeSubagentDeps::new(
                Box::new(move |_: &HerdrPane| {
                    if found_c.load(Ordering::SeqCst) {
                        Some(ResolvedSession {
                            path: path.clone(),
                            started_at: None,
                            pid: None,
                        })
                    } else {
                        None
                    }
                }),
                Box::new(
                    move |_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {
                        cc.fetch_add(1, Ordering::SeqCst);
                    },
                ),
            );
            deps.now = Box::new(move || now_c.load(Ordering::SeqCst));
            let mut t = Tracked {
                status: ClaudeSubagentStatus::new(deps),
                change_count,
                seen_count: 0,
                told: Vec::new(),
            };
            t.refresh(&[make_pane("p1", Some("claude"), "s1")]);
            t.status.quiet("p1", false);
            t.status.busy("p1", BusySource::Herdr, None);
            if !found.load(Ordering::SeqCst) {
                found.store(true, Ordering::SeqCst);
                now.fetch_add(5000, Ordering::SeqCst);
                t.refresh(&[make_pane("p1", Some("claude"), "s1")]);
                assert_eq!(
                    t.status.session_of("p1").map(|x| x.path),
                    Some(s.path.to_string_lossy().into_owned())
                );
            }
            assert!(t.status.loop_holds("p1"));
            assert_eq!(t.told.last().copied(), Some(true));
            t.status.quiet("p1", true);
            t.status.busy("p1", BusySource::Herdr, None);
            t.poll();
            assert!(t.status.loop_holds("p1"));
            if end == "rest" {
                rest(&s, 3);
            } else {
                now.store(now_const() - 1000 + LOOP_HOLD_MS, Ordering::SeqCst);
            }
            t.poll();
            assert!(!t.status.loop_holds("p1"));
            assert_eq!(t.told.last().copied(), Some(false));
        }
    }
}

// Original: "takes a fire found at the first read for history once it is as old as LOOP_HOLD_MS, or tells no time"
#[test]
fn loop_takes_fire_at_loop_hold_ms_or_missing_time_as_history() {
    let _g = lock_test();
    for written in [Some(now_const() - LOOP_HOLD_MS), None] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        fire_at_ms(&s, written);
        let t = Tracked::new(&s, Arc::new(now_const));
        assert!(!t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false]);
    }
}

// Original: "holds no longer than LOOP_HOLD_MS from the first read on a fire dated ahead of this PC's clock"
#[test]
fn loop_caps_hold_for_future_dated_fire() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire_at_ms(&s, Some(now_const() + 60 * 60 * 1000));
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(t.told, vec![true, false]);
}

// Original: "holds no longer than LOOP_HOLD_MS past the poll that finds this PC's clock set back since the hold began"
#[test]
fn loop_caps_hold_when_clock_set_back_since_hold_began() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    fire(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.store(now_const() - 10 * 60_000, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(LOOP_HOLD_MS - 1, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(1, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "ends a hold a minute after the poll that finds the clock set back to before it began, and one set back by less a minute after it began by the clock as it is"
#[test]
fn loop_clock_setback_before_vs_after_hold_start() {
    let _g = lock_test();
    let steps = [
        (10_000_i64, 30_000_i64, LOOP_HOLD_MS),
        (59_000, 59_001, LOOP_HOLD_MS),
        (50_000, 40_000, LOOP_HOLD_MS - 10_000),
        (59_000, 58_000, LOOP_HOLD_MS - 1000),
    ];
    for (into, back, left) in steps {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_c = Arc::clone(&now);
        let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
        fire(&s, 3);
        t.poll();
        now.fetch_add(500, Ordering::SeqCst);
        t.poll();
        now.fetch_add(into - 500, Ordering::SeqCst);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.fetch_sub(back, Ordering::SeqCst);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.fetch_add(left - 1, Ordering::SeqCst);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.fetch_add(1, Ordering::SeqCst);
        assert!(!t.status.loop_holds("p1"));
        t.poll();
        assert_eq!(t.told, vec![false, true, false]);
    }
}

// Original: "brings no hold back when this PC's clock is set back after the hold ran out its time"
#[test]
fn loop_does_not_revive_expired_hold_on_clock_setback() {
    let _g = lock_test();
    for files in ["read at each poll", "quiet, and read by no later poll"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let start = if files == "read at each poll" {
            now_const()
        } else {
            ovis_claude_subagents::now_ms() + 5000
        };
        let now = Arc::new(AtomicI64::new(start));
        let now_c = Arc::clone(&now);
        let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
        fire(&s, 3);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false, true, false]);
        now.fetch_add(4000, Ordering::SeqCst);
        t.poll();
        now.fetch_add(6000, Ordering::SeqCst);
        t.poll();
        now.fetch_sub(10 * 60_000, Ordering::SeqCst);
        assert!(!t.status.loop_holds("p1"));
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        assert!(!t.loop_holds_now("p1"));
        now.fetch_add(9 * 60_000 + 30_000, Ordering::SeqCst);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false, true, false]);
        fire(&s, 4);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false, true, false, true]);
    }
}

// Original: "lets go by itself, and says so, once no rest was written for LOOP_HOLD_MS"
#[test]
fn loop_expires_and_notifies_after_loop_hold_ms() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    fire(&s, 3);
    t.poll();
    now.fetch_add(LOOP_HOLD_MS - 1, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    let before = t.told.len();
    now.fetch_add(1, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(&t.told[before..], &[false]);
    answer(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
}

// Original: "keeps the hold through a new lookup of the pane's session, and says it is over though that lookup came before any poll found it so"
#[test]
fn loop_keeps_hold_through_session_relookup_and_announces_expiry() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    fire(&s, 3);
    t.poll();
    assert_eq!(t.told.last().copied(), Some(true));
    let before = t.status.session_of("p1").unwrap();
    now.fetch_add(30_000, Ordering::SeqCst);
    t.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(t.status.session_of("p1").unwrap(), before);
    assert!(t.status.loop_holds("p1"));
    assert_eq!(t.told.last().copied(), Some(true));
    now.store(now_const() + LOOP_HOLD_MS, Ordering::SeqCst);
    t.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(t.status.session_of("p1").unwrap(), before);
    assert_eq!(t.told.last().copied(), Some(false));
}

// Original: "holds from the fire to the resumed turn's rest or its time, whatever herdr says of the pane and whenever it says it"
#[test]
fn loop_holds_across_all_herdr_and_chat_signal_sequences() {
    let _g = lock_test();
    let words: [fn(&mut ClaudeSubagentStatus); 6] = [
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
        },
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
        },
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
        },
        |st| {
            st.quiet("p1", false);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
        },
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
        },
        |st| {
            st.busy("p1", BusySource::Chat, Some(at_ms(3)));
        },
    ];
    for say in words {
        for before in [
            "the turn read at rest",
            "a short turn of the person's that herdr has not told",
        ] {
            for said in [
                "before the fire is written",
                "with the fire written and read by no poll",
                "after the fire was read",
            ] {
                for end in ["rest", "time"] {
                    let s = TempSession::new();
                    s.prompt(1, Some("human"));
                    rest(&s, 2);
                    let now = Arc::new(AtomicI64::new(now_const()));
                    let now_c = Arc::clone(&now);
                    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
                    if before != "the turn read at rest" {
                        s.prompt(3, Some("human"));
                        rest(&s, 4);
                    }
                    if said == "before the fire is written" {
                        say(&mut t.status);
                    }
                    fire(&s, 5);
                    if said == "with the fire written and read by no poll" {
                        say(&mut t.status);
                    }
                    t.poll();
                    if said == "after the fire was read" {
                        say(&mut t.status);
                    }
                    t.poll();
                    assert!(t.status.loop_holds("p1"));
                    assert_eq!(t.told.last().copied(), Some(true));
                    resumes(&s, 5, true, None, "both");
                    answer(&s, 5);
                    t.poll();
                    assert!(t.status.loop_holds("p1"));
                    if end == "rest" {
                        rest(&s, 6);
                    } else {
                        now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
                    }
                    t.poll();
                    assert!(!t.status.loop_holds("p1"));
                    assert_eq!(t.told.last().copied(), Some(false));
                }
            }
        }
    }
}

// Original: "holds on the second of two loops due together: its prompt follows the first loop turn's rest with no fire between"
#[test]
fn loop_holds_on_second_of_two_loops_due_together() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    fire(&s, 3);
    fire(&s, 3);
    resumes(&s, 3, true, None, "both");
    t.poll();
    assert!(t.status.loop_holds("p1"));
    answer(&s, 4);
    rest(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    resumes(&s, 4, true, None, "both");
    t.poll();
    assert!(t.status.loop_holds("p1"));
    t.status.quiet("p1", true);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    rest(&s, 5);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told, vec![false, true, false, true, false]);
}

// Original: "holds anew, for its full time, on what resumes after a turn that wrote no rest"
#[test]
fn loop_holds_anew_for_full_time_after_turn_without_rest() {
    let _g = lock_test();
    for next in ["the second loop's prompt", "another fire"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_c = Arc::clone(&now);
        let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
        fire(&s, 3);
        fire(&s, 3);
        resumes(&s, 3, true, None, "both");
        answer(&s, 3);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.fetch_add(12_000, Ordering::SeqCst);
        let ts_3_2 = format_iso_timestamp(at_ms(3) + 12_000);
        if next == "another fire" {
            fire_at_ms(&s, Some(at_ms(3) + 12_000));
        } else {
            resumes(&s, 3, true, Some(&ts_3_2), "both");
        }
        t.poll();
        now.store(now_const() + LOOP_HOLD_MS, Ordering::SeqCst);
        t.poll();
        assert!(t.status.loop_holds("p1"));
        now.store(now_const() + 12_000 + LOOP_HOLD_MS - 1, Ordering::SeqCst);
        assert!(t.status.loop_holds("p1"));
        now.fetch_add(1, Ordering::SeqCst);
        assert!(!t.status.loop_holds("p1"));
        t.poll();
        assert_eq!(t.told, vec![false, true, false]);
    }
}

// Original: "holds on a scheduled task that is no loop from its fire, until its rest or its time"
#[test]
fn loop_holds_on_non_loop_scheduled_task_fire() {
    let _g = lock_test();
    for end in ["rest", "time"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_c = Arc::clone(&now);
        let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
        s.parent(&json!({
            "type": "system",
            "subtype": "scheduled_task_fire",
            "isSidechain": false,
            "timestamp": at(3),
            "taskId": "7c2e9a10"
        }));
        t.poll();
        assert!(t.status.loop_holds("p1"));
        resumes(&s, 3, false, None, "both");
        t.poll();
        assert!(t.status.loop_holds("p1"));
        if end == "rest" {
            rest(&s, 4);
        } else {
            now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
        }
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false, true, true, false]);
    }
}

// Original: "holds nothing on a fire that is a subagent's, however its line is spaced, or that is no system entry"
#[test]
fn loop_ignores_sidechain_or_non_system_fire() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    s.parent(&json!({
        "type": "system",
        "subtype": "scheduled_task_fire",
        "isSidechain": true,
        "timestamp": at(3),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
    append_str(
        &s.path,
        &format!(
            "{{\"type\":\"system\",\"subtype\":\"scheduled_task_fire\",\"isSidechain\": true,\"timestamp\":\"{}\",\"taskId\":\"591b6f5a\"}}\n",
            at(3)
        ),
    );
    s.parent(&json!({
        "type": "attachment",
        "subtype": "scheduled_task_fire",
        "timestamp": at(3),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    fire(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
}

// Original: "tells a self-resumed turn's prompt by either of its keys"
#[test]
fn loop_tells_self_resumed_prompt_by_either_key() {
    let _g = lock_test();
    for keys in ["turnOrigin", "wakeupSource"] {
        for is_loop in [true, false] {
            let s = TempSession::new();
            s.prompt(1, Some("human"));
            rest(&s, 2);
            let mut t = Tracked::new(&s, Arc::new(now_const));
            resumes(&s, 3, is_loop, None, keys);
            t.poll();
            assert!(t.status.loop_holds("p1"));
        }
    }
}

// Original: "holds on a self-resumed turn's prompt found at the first read as on a fire: by its own age"
#[test]
fn loop_holds_on_initial_self_resumed_prompt_by_age() {
    let _g = lock_test();
    for (age, held) in [(20_000_i64, true), (LOOP_HOLD_MS, false)] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let ts = format_iso_timestamp(now_const() - age);
        resumes(&s, 3, true, Some(&ts), "both");
        let t = Tracked::new(&s, Arc::new(now_const));
        assert_eq!(t.status.loop_holds("p1"), held);
    }
}

// Original: "holds anew on a later wakeup though the turn the one before resumed wrote no rest"
#[test]
fn loop_holds_anew_on_later_wakeup_after_unrested_expired_turn() {
    let _g = lock_test();
    for before in ["a turn", "nothing"] {
        for next in ["fire", "prompt"] {
            let s = TempSession::new();
            s.prompt(1, Some("human"));
            rest(&s, 2);
            let now = Arc::new(AtomicI64::new(now_const()));
            let now_c = Arc::clone(&now);
            let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
            fire(&s, 3);
            if before == "a turn" {
                resumes(&s, 3, true, None, "both");
                answer(&s, 3);
            }
            t.poll();
            now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
            t.poll();
            assert!(!t.status.loop_holds("p1"));
            if next == "fire" {
                fire(&s, 8);
            } else {
                resumes(&s, 8, false, None, "both");
            }
            t.poll();
            assert!(t.status.loop_holds("p1"));
            assert_eq!(t.told, vec![false, true, false, true]);
        }
    }
}

// Original: "ends a wakeup at its rest: what resumes next holds anew, though that turn wrote nothing else"
#[test]
fn loop_ends_wakeup_at_rest_and_next_holds_anew() {
    let _g = lock_test();
    for next in ["fire", "prompt"] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let mut t = Tracked::new(&s, Arc::new(now_const));
        fire(&s, 3);
        t.poll();
        rest(&s, 3);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        let ts_3_1 = format_iso_timestamp(at_ms(3) + 6_000);
        if next == "fire" {
            fire_at_ms(&s, Some(at_ms(3) + 6_000));
        } else {
            resumes(&s, 3, true, Some(&ts_3_1), "both");
        }
        t.poll();
        assert!(t.status.loop_holds("p1"));
        assert_eq!(t.told, vec![false, true, false, true]);
    }
}

// Original: "takes the keys of a self-resumed prompt only from the session's own entry, not from words that quote them"
#[test]
fn loop_takes_self_resumed_keys_only_from_top_level_session_user_entry() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    let mut holds_nothing = |write: &dyn Fn(&TempSession)| {
        write(&s);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        rest(&s, 3);
        t.poll();
    };
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "timestamp": at(3),
            "permissionMode": "default",
            "origin": { "kind": "human" },
            "turnOrigin": "human",
            "message": { "role": "user", "content": "why \"turnOrigin\":\"scheduled\" and \"wakeupSource\":\"loop_wakeup\"?" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "timestamp": at(3),
            "permissionMode": "default",
            "origin": { "kind": "human" },
            "turnOrigin": "human",
            "message": { "role": "user", "content": "and this?" },
            "attached": { "turnOrigin": "scheduled", "wakeupSource": "loop_wakeup" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isSidechain": true,
            "isMeta": true,
            "turnOrigin": "scheduled",
            "wakeupSource": "loop_wakeup",
            "timestamp": at(3),
            "message": { "role": "user", "content": "check" }
        }));
    });
    holds_nothing(&|s| {
        append_str(
            &s.path,
            &format!(
                "{{\"type\":\"user\",\"isSidechain\": true,\"isMeta\":true,\"turnOrigin\":\"scheduled\",\"wakeupSource\":\"loop_wakeup\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"check\"}}}}\n",
                at(3)
            ),
        );
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "assistant",
            "turnOrigin": "scheduled",
            "wakeupSource": "loop_wakeup",
            "timestamp": at(3),
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "on it" }] }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "api-request",
            "turnOrigin": "scheduled",
            "wakeupSource": "loop_wakeup",
            "timestamp": at(3),
            "params": { "messages": [{ "type": "user" }] }
        }));
    });
    resumes(&s, 3, true, None, "both");
    t.poll();
    assert!(t.status.loop_holds("p1"));
}

// Original: "holds on a fire written to the file that took the transcript's place, by what that file says alone"
#[test]
fn loop_holds_on_fire_in_replaced_transcript_file() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire(&s, 3);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    assert!(!t.status.loop_holds("p1"));
    let new_path = s.path.with_extension("jsonl.new");
    fs::copy(&s.path, &new_path).unwrap();
    fs::rename(&new_path, &s.path).unwrap();
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    rest(&s, 4);
    fire(&s, 5);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    rest(&s, 6);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told.last().copied(), Some(false));
}

// Original: "reads the transcript for a hold begun or ended since the pane's last poll, and tells of it"
#[test]
fn loop_holds_now_reads_transcript_since_last_poll_and_notifies() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    assert!(!t.loop_holds_now("p1"));
    fire(&s, 3);
    assert!(!t.status.loop_holds("p1"));
    assert!(t.loop_holds_now("p1"));
    assert_eq!(t.told.last().copied(), Some(true));
    rest(&s, 4);
    assert!(t.status.loop_holds("p1"));
    assert!(!t.loop_holds_now("p1"));
    assert_eq!(t.told.last().copied(), Some(false));
    fire(&s, 5);
    assert!(t.loop_holds_now("p1"));
    now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
    let before = t.told.len();
    assert!(!t.loop_holds_now("p1"));
    assert_eq!(&t.told[before..], &[false]);
    assert!(!t.loop_holds_now("p1"));
    assert_eq!(&t.told[before..], &[false]);
}

// Original: "reads nothing else and tells nothing where no wakeup was written: the pane's busy signals stay as its last poll left them"
#[test]
fn loop_holds_now_reads_nothing_else_when_no_wakeup_written() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let changes = Arc::new(AtomicUsize::new(0));
    let now_c = Arc::clone(&now);
    let cc = Arc::clone(&changes);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {
                cc.fetch_add(1, Ordering::SeqCst);
            },
        ),
    );
    deps.now = Box::new(move || now_c.load(Ordering::SeqCst));
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    status.busy("p1", BusySource::Herdr, None);
    let told = changes.load(Ordering::SeqCst);
    now.fetch_add(5000, Ordering::SeqCst);
    s.agent_opts("a1", None, None, None, Some(&[(3, 1)]));
    assert!(!status.loop_holds_now("p1"));
    assert_eq!(changes.load(Ordering::SeqCst), told);
    assert!(!status.holds_queue("p1"));
    assert_eq!(status.count_of("p1"), 0);
    status.poll(None);
    assert_eq!(changes.load(Ordering::SeqCst), told + 1);
    assert!(status.holds_queue("p1"));
    assert_eq!(status.count_of("p1"), 1);
    status.stop();
}

// Original: "has no hold to read for a pane whose transcript is not found"
#[test]
fn loop_holds_now_false_when_transcript_not_found() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    fire(&s, 3);
    let found = Arc::new(AtomicBool::new(false));
    let found_c = Arc::clone(&found);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            if found_c.load(Ordering::SeqCst) {
                Some(ResolvedSession {
                    path: path.clone(),
                    started_at: None,
                    pid: None,
                })
            } else {
                None
            }
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(|| at_ms(3) + 1000);
    let mut status = ClaudeSubagentStatus::new(deps);
    assert!(!status.loop_holds_now("p1"));
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert!(status.session_of("p1").is_none());
    assert!(!status.loop_holds_now("p1"));
    found.store(true, Ordering::SeqCst);
    status.refresh(&[make_pane("p1", Some("claude"), "s2")]);
    assert!(status.loop_holds_now("p1"));
    status.stop();
}

struct OpenSpy(Arc<AtomicUsize>);
impl DetailIoHooks for OpenSpy {
    fn open_file(&self, path: &Path, flags: i32) -> Result<std::fs::File, std::io::Error> {
        use std::os::unix::fs::OpenOptionsExt;
        self.0.fetch_add(1, Ordering::SeqCst);
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }
    fn read_at(
        &self,
        file: &std::fs::File,
        buf: &mut [u8],
        offset: u64,
    ) -> Result<usize, std::io::Error> {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
}

// Original: it.each(["the pane left Claude", "the tracker stopped"])("reads nothing once %s: what the pane's last poll found stands, for its time")
#[test]
fn loop_holds_now_reads_nothing_once_pane_left_claude() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    fire(&s, 3);
    assert!(t.loop_holds_now("p1"));
    t.refresh(&[make_pane("p1", Some("codex"), "s1")]);
    rest(&s, 4);
    let opens = Arc::new(AtomicUsize::new(0));
    set_detail_io_hooks(Some(Arc::new(OpenSpy(Arc::clone(&opens)))));
    assert!(t.loop_holds_now("p1"));
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    set_detail_io_hooks(None);
}

#[test]
fn loop_holds_now_reads_nothing_once_tracker_stopped() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    fire(&s, 3);
    assert!(t.loop_holds_now("p1"));
    t.status.stop();
    rest(&s, 4);
    let opens = Arc::new(AtomicUsize::new(0));
    set_detail_io_hooks(Some(Arc::new(OpenSpy(Arc::clone(&opens)))));
    assert!(t.loop_holds_now("p1"));
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    set_detail_io_hooks(None);
}

// Original: "reads the hold anew from another file found in the transcript's place since the pane's last poll, by what that file says alone"
#[test]
fn loop_holds_now_reads_hold_anew_from_replaced_transcript() {
    let _g = lock_test();
    {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let mut t = Tracked::new(&s, Arc::new(now_const));
        let other = s.path.with_extension("jsonl.other");
        fs::copy(&s.path, &other).unwrap();
        fire(&s, 3);
        assert!(t.loop_holds_now("p1"));
        fs::rename(&other, &s.path).unwrap();
        assert!(!t.loop_holds_now("p1"));
        assert_eq!(t.told.last().copied(), Some(false));
    }
    {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        let now = Arc::new(AtomicI64::new(now_const()));
        let now_c = Arc::clone(&now);
        let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
        fire_at_ms(&s, Some(now_const() - 1000));
        let other = s.path.with_extension("jsonl.other");
        fs::copy(&s.path, &other).unwrap();
        t.poll();
        rest(&s, 4);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        fs::rename(&other, &s.path).unwrap();
        assert!(t.loop_holds_now("p1"));
        assert_eq!(t.told.last().copied(), Some(true));
        now.store(now_const() - 1000 + LOOP_HOLD_MS, Ordering::SeqCst);
        assert!(!t.loop_holds_now("p1"));
        assert_eq!(t.told.last().copied(), Some(false));
    }
}

// Original: it.each(["the pane's poll", "a send's own read of the hold"])("holds on a fire in a transcript rewritten in place, though it stands before the last one read, when %s finds it")
#[test]
fn loop_holds_on_fire_in_inplace_rewritten_transcript_via_poll() {
    let _g = lock_test();
    run_inplace_rewrite_test(true);
}

#[test]
fn loop_holds_on_fire_in_inplace_rewritten_transcript_via_loop_holds_now() {
    let _g = lock_test();
    run_inplace_rewrite_test(false);
}

fn run_inplace_rewrite_test(via_poll: bool) {
    use std::os::unix::fs::MetadataExt;
    let s = TempSession::new();
    let long = json!({
        "type": "user",
        "timestamp": at(1),
        "permissionMode": "default",
        "origin": { "kind": "human" },
        "message": { "role": "user", "content": "a long prompt ".repeat(100) }
    });
    s.parent(&long);
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    fire(&s, 3);
    t.poll();
    rest(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    let before = fs::metadata(&s.path).unwrap();
    let content = fs::read_to_string(&s.path).unwrap();
    let shortened = content.replacen(&json_line(&long), "", 1);
    let mut f = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&s.path)
        .unwrap();
    f.write_all(shortened.as_bytes()).unwrap();
    drop(f);
    fire(&s, 5);
    let after = fs::metadata(&s.path).unwrap();
    assert_eq!(after.ino(), before.ino());
    assert!(after.len() < before.len());
    if via_poll {
        t.poll();
    }
    assert!(t.loop_holds_now("p1"));
    assert_eq!(t.told.last().copied(), Some(true));
    rest(&s, 6);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
}

// Original: "ends no hold on a rest that tells no time: the resumed turn holds to a rest that does"
#[test]
fn loop_ends_no_hold_on_timeless_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    fire(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false
    }));
    t.poll();
    assert!(t.status.loop_holds("p1"));
    assert!(t.loop_holds_now("p1"));
    rest(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "ends the hold of a fire written while another turn worked at that turn's rest: the task's own turn holds from its prompt"
#[test]
fn loop_ends_hold_of_fire_during_another_turn_at_that_turns_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    s.prompt(3, Some("human"));
    fire(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    rest(&s, 4);
    assert!(!t.loop_holds_now("p1"));
    resumes(&s, 4, true, None, "both");
    assert!(t.loop_holds_now("p1"));
    rest(&s, 5);
    assert!(!t.loop_holds_now("p1"));
}

// =========================================================================
// a turn resumed on a background task's notice (lines 1883-2149)
// =========================================================================

fn notice_block(id: &str) -> String {
    format!(
        "<task-notification>\n<task-id>{id}</task-id>\n<tool-use-id>toolu_{id}</tool-use-id>\n<status>completed</status>\n<summary>Background command \"bun test\" completed (exit code 0)</summary>\n</task-notification>"
    )
}

fn queued(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": at(minute),
        "content": notice_block("bq1")
    }));
}

fn taken(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "dequeue",
        "timestamp": at(minute)
    }));
}

fn notice_prompt(s: &TempSession, minute: i64, written: Option<&str>) {
    let ts = written.map_or_else(|| at(minute), ToString::to_string);
    s.parent(&json!({
        "type": "user",
        "isSidechain": false,
        "origin": { "kind": "task-notification" },
        "permissionMode": "auto",
        "turnOrigin": "task_notification",
        "timestamp": ts,
        "message": { "role": "user", "content": notice_block("bq1") }
    }));
}

fn notices(s: &TempSession, minute: i64) {
    queued(s, minute);
    taken(s, minute);
    notice_prompt(s, minute, None);
}

// Original: "holds the queue from the prompt of the notice's turn to that turn's rest, whatever herdr reads the pane as"
#[test]
fn notice_turn_holds_queue_from_prompt_to_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    queued(&s, 3);
    taken(&s, 3);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    notice_prompt(&s, 3, None);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    t.status.quiet("p1", false);
    t.status.quiet("p1", true);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    answer(&s, 4);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    rest(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "holds to that turn's rest or its time, whatever herdr says of the pane and whenever it says it"
#[test]
fn notice_turn_holds_across_all_herdr_and_chat_signals() {
    let _g = lock_test();
    let words: [fn(&mut ClaudeSubagentStatus); 4] = [
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
        },
        |st| {
            st.quiet("p1", true);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
        },
        |st| {
            st.quiet("p1", false);
            st.busy("p1", BusySource::Herdr, None);
            st.quiet("p1", true);
        },
        |st| {
            st.busy("p1", BusySource::Chat, Some(at_ms(3)));
        },
    ];
    for say in words {
        for said in [
            "before the prompt is written",
            "with the prompt written and read by no poll",
            "after the prompt was read",
        ] {
            for end in ["rest", "time"] {
                let s = TempSession::new();
                s.prompt(1, Some("human"));
                rest(&s, 2);
                let now = Arc::new(AtomicI64::new(now_const()));
                let now_c = Arc::clone(&now);
                let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
                if said == "before the prompt is written" {
                    say(&mut t.status);
                }
                notices(&s, 5);
                if said == "with the prompt written and read by no poll" {
                    say(&mut t.status);
                }
                t.poll();
                if said == "after the prompt was read" {
                    say(&mut t.status);
                }
                t.poll();
                assert!(t.status.loop_holds("p1"));
                assert_eq!(t.told.last().copied(), Some(true));
                answer(&s, 5);
                t.poll();
                assert!(t.status.loop_holds("p1"));
                if end == "rest" {
                    rest(&s, 6);
                } else {
                    now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
                }
                t.poll();
                assert!(!t.status.loop_holds("p1"));
                assert_eq!(t.told.last().copied(), Some(false));
            }
        }
    }
}

// Original: "lets go by itself, and says so, LOOP_HOLD_MS after the prompt of a notice's turn that wrote no rest was read"
#[test]
fn notice_turn_expires_after_loop_hold_ms() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    notices(&s, 3);
    t.poll();
    now.fetch_add(LOOP_HOLD_MS - 1, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    let before = t.told.len();
    now.fetch_add(1, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(&t.told[before..], &[false]);
    answer(&s, 4);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
}

// Original: "brings no hold back for a notice's turn that wrote no rest when this PC's clock is set back after its minute"
#[test]
fn notice_turn_does_not_revive_on_clock_setback() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(ovis_claude_subagents::now_ms() + 5000));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    notices(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(LOOP_HOLD_MS, Ordering::SeqCst);
    t.poll();
    assert_eq!(t.told, vec![false, true, false]);
    now.fetch_add(4000, Ordering::SeqCst);
    t.poll();
    now.fetch_add(6000, Ordering::SeqCst);
    t.poll();
    now.fetch_sub(10 * 60_000, Ordering::SeqCst);
    t.poll();
    assert!(!t.status.loop_holds("p1"));
    assert!(!t.loop_holds_now("p1"));
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "tells a notice's turn by the turnOrigin of the session's own prompt alone"
#[test]
fn notice_turn_recognized_only_by_top_level_session_prompt_turn_origin() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    let mut holds_nothing = |write: &dyn Fn(&TempSession)| {
        write(&s);
        t.poll();
        assert!(!t.status.loop_holds("p1"));
        rest(&s, 3);
        t.poll();
    };
    holds_nothing(&|s| queued(s, 3));
    holds_nothing(&|s| taken(s, 3));
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "attachment",
            "timestamp": at(3),
            "attachment": { "type": "queued_command", "commandMode": "task-notification", "prompt": notice_block("bq1") }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isSidechain": false,
            "origin": { "kind": "task-notification" },
            "permissionMode": "auto",
            "timestamp": at(3),
            "message": { "role": "user", "content": notice_block("bq1") }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isMeta": true,
            "timestamp": at(3),
            "message": { "role": "user", "content": notice_block("bq1") }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "timestamp": at(3),
            "permissionMode": "default",
            "origin": { "kind": "human" },
            "turnOrigin": "human",
            "message": { "role": "user", "content": "why \"turnOrigin\":\"task_notification\"?" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "timestamp": at(3),
            "permissionMode": "default",
            "origin": { "kind": "human" },
            "turnOrigin": "human",
            "message": { "role": "user", "content": "and this?" },
            "attached": { "turnOrigin": "task_notification" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isMeta": true,
            "isSidechain": false,
            "origin": { "kind": "peer" },
            "permissionMode": "auto",
            "turnOrigin": "peer",
            "timestamp": at(3),
            "message": { "role": "user", "content": "the build is green" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isSidechain": false,
            "permissionMode": "auto",
            "turnOrigin": "sdk",
            "timestamp": at(3),
            "message": { "role": "user", "content": "next" }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "user",
            "isSidechain": true,
            "origin": { "kind": "task-notification" },
            "turnOrigin": "task_notification",
            "timestamp": at(3),
            "message": { "role": "user", "content": notice_block("bq1") }
        }));
    });
    holds_nothing(&|s| {
        append_str(
            &s.path,
            &format!(
                "{{\"type\":\"user\",\"isSidechain\": true,\"turnOrigin\":\"task_notification\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"notice\"}}}}\n",
                at(3)
            ),
        );
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "assistant",
            "turnOrigin": "task_notification",
            "timestamp": at(3),
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "on it" }] }
        }));
    });
    holds_nothing(&|s| {
        s.parent(&json!({
            "type": "api-request",
            "turnOrigin": "task_notification",
            "timestamp": at(3),
            "params": { "messages": [{ "type": "user" }] }
        }));
    });
    notice_prompt(&s, 3, None);
    t.poll();
    assert!(t.status.loop_holds("p1"));
}

// Original: "holds on the prompt of a notice's turn found at the first read by its own age, as on a fire"
#[test]
fn notice_turn_initial_prompt_holds_by_own_age() {
    let _g = lock_test();
    for (age, held) in [(20_000_i64, true), (LOOP_HOLD_MS, false)] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        rest(&s, 2);
        queued(&s, 3);
        taken(&s, 3);
        let ts = format_iso_timestamp(now_const() - age);
        notice_prompt(&s, 3, Some(&ts));
        let t = Tracked::new(&s, Arc::new(now_const));
        assert_eq!(t.status.loop_holds("p1"), held);
    }
}

// Original: "holds from the prompt of a notice that came while another turn worked: nothing of it is written before that turn's rest"
#[test]
fn notice_turn_queued_during_another_turn_holds_from_prompt() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    s.prompt(3, Some("human"));
    queued(&s, 3);
    assert!(!t.loop_holds_now("p1"));
    rest(&s, 4);
    assert!(!t.loop_holds_now("p1"));
    taken(&s, 4);
    notice_prompt(&s, 4, None);
    assert!(t.loop_holds_now("p1"));
    rest(&s, 5);
    assert!(!t.loop_holds_now("p1"));
}

// Original: "ends the hold of a notice's prompt written while another turn worked at that turn's rest, as a fire's"
#[test]
fn notice_turn_prompt_written_during_another_turn_ends_at_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    s.prompt(3, Some("human"));
    answer(&s, 3);
    notice_prompt(&s, 3, None);
    assert!(t.loop_holds_now("p1"));
    rest(&s, 4);
    assert!(!t.loop_holds_now("p1"));
}

// Original: "holds anew, for its full time, on the next notice's turn after one that wrote no rest"
#[test]
fn notice_turn_holds_anew_after_unrested_notice_turn() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let now = Arc::new(AtomicI64::new(now_const()));
    let now_c = Arc::clone(&now);
    let mut t = Tracked::new(&s, Arc::new(move || now_c.load(Ordering::SeqCst)));
    notices(&s, 3);
    answer(&s, 3);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(12_000, Ordering::SeqCst);
    let ts_3_2 = format_iso_timestamp(at_ms(3) + 12_000);
    queued(&s, 3);
    taken(&s, 3);
    notice_prompt(&s, 3, Some(&ts_3_2));
    t.poll();
    now.store(now_const() + LOOP_HOLD_MS, Ordering::SeqCst);
    t.poll();
    assert!(t.status.loop_holds("p1"));
    now.store(now_const() + 12_000 + LOOP_HOLD_MS - 1, Ordering::SeqCst);
    assert!(t.status.loop_holds("p1"));
    now.fetch_add(1, Ordering::SeqCst);
    assert!(!t.status.loop_holds("p1"));
    t.poll();
    assert_eq!(t.told, vec![false, true, false]);
}

// Original: "reads the prompt of a notice's turn written since the pane's last poll, and that turn's rest, when a send asks"
#[test]
fn notice_turn_loop_holds_now_reads_prompt_and_rest_since_last_poll() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    rest(&s, 2);
    let mut t = Tracked::new(&s, Arc::new(now_const));
    notices(&s, 3);
    assert!(!t.status.loop_holds("p1"));
    assert!(t.loop_holds_now("p1"));
    assert_eq!(t.told.last().copied(), Some(true));
    rest(&s, 4);
    assert!(t.status.loop_holds("p1"));
    assert!(!t.loop_holds_now("p1"));
    assert_eq!(t.told.last().copied(), Some(false));
}

// Original: "counts and rests as before through a notice's turn: only the queue's hold is new"
#[test]
fn notice_turn_counts_and_rests_as_before() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.agent_opts("a1", None, None, None, Some(&[(1, 10)]));
    rest(&s, 2);
    let seen = Arc::new(Mutex::new(Vec::<(usize, usize, Option<i64>, bool)>::new()));
    let seen_c = Arc::clone(&seen);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str,
                  running: usize,
                  turn_running: usize,
                  prompt_at: Option<i64>,
                  resting: bool| {
                seen_c
                    .lock()
                    .unwrap()
                    .push((running, turn_running, prompt_at, resting));
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(
        seen.lock().unwrap().last().copied(),
        Some((1, 1, Some(at_ms(1)), true))
    );
    assert!(status.rests_on("p1"));
    notices(&s, 3);
    status.poll(None);
    assert_eq!(
        seen.lock().unwrap().last().copied(),
        Some((1, 1, Some(at_ms(1)), false))
    );
    assert!(!status.rests_on("p1"));
    assert!(!status.holds_queue("p1"));
    rest(&s, 4);
    status.poll(None);
    assert_eq!(
        seen.lock().unwrap().last().copied(),
        Some((1, 1, Some(at_ms(1)), true))
    );
    assert!(status.rests_on("p1"));
    assert!(!status.loop_holds("p1"));
    status.stop();
}
