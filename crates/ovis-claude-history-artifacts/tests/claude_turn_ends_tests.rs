use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_claude_history_artifacts::claude_turn_ends::{
    ClaudeSessionRef, ClaudeTurnEnds, ClaudeTurnEndsDeps, START_SLACK_MS,
};
use ovis_claude_history_artifacts::stubs::{
    ClaudeTurnEnd, format_iso_timestamp, parse_iso_timestamp_ms,
};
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

fn line(entry: Value) -> String {
    format!("{entry}\n")
}

fn prompt(text: &str, at: i64) -> String {
    line(json!({
        "type": "user",
        "origin": { "kind": "human" },
        "timestamp": format_iso_timestamp(at),
        "message": { "role": "user", "content": text }
    }))
}

fn answer(text: &str, at: i64) -> String {
    line(json!({
        "type": "assistant",
        "timestamp": format_iso_timestamp(at),
        "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": text }] }
    }))
}

fn api_error(at: i64) -> String {
    line(json!({
        "type": "assistant",
        "isApiErrorMessage": true,
        "timestamp": format_iso_timestamp(at),
        "message": { "role": "assistant", "content": [{ "type": "text", "text": "API Error: 429" }] }
    }))
}

fn meta(at: i64) -> String {
    line(json!({
        "type": "user",
        "isMeta": true,
        "timestamp": format_iso_timestamp(at),
        "message": { "role": "user", "content": "note" }
    }))
}

fn append_str(path: &Path, s: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

#[derive(Clone)]
struct HarnessState {
    dir: PathBuf,
    now: i64,
    live: bool,
    id: String,
    wrapped: bool,
}

impl HarnessState {
    fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.jsonl", self.id))
    }
}

struct HarnessDeps {
    state: Rc<RefCell<HarnessState>>,
}

impl ClaudeTurnEndsDeps for HarnessDeps {
    fn session(&self, _pane_id: &str) -> Option<ClaudeSessionRef> {
        let s = self.state.borrow();
        Some(ClaudeSessionRef {
            path: s.path(),
            live: s.live,
        })
    }

    fn session_id(&self, _pane_id: &str) -> Option<String> {
        Some(self.state.borrow().id.clone())
    }

    fn wrapped(&self, _pane_id: &str) -> bool {
        self.state.borrow().wrapped
    }

    fn now(&self) -> i64 {
        self.state.borrow().now
    }
}

fn t_base() -> i64 {
    parse_iso_timestamp_ms("2026-12-05T10:00:00.000Z").unwrap()
}

fn make_ends(dir: &Path, id: &str) -> (ClaudeTurnEnds<HarnessDeps>, Rc<RefCell<HarnessState>>) {
    let state = Rc::new(RefCell::new(HarnessState {
        dir: dir.to_path_buf(),
        now: t_base(),
        live: true,
        id: id.to_owned(),
        wrapped: false,
    }));
    let turn_ends = ClaudeTurnEnds::new(HarnessDeps {
        state: Rc::clone(&state),
    });
    (turn_ends, state)
}

// Original test 1: "reads the turn's part of the transcript, from where it began, and nothing again until it grows"
#[test]
fn reads_the_turns_part_of_the_transcript_from_where_it_began_and_nothing_again_until_it_grows() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    let p = state.borrow().path();
    fs::write(
        &p,
        format!("{}{}", prompt("before", t - 60_000), api_error(t - 59_000)),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), None);
    turn_ends.began("p");
    assert!(turn_ends.open("p"));
    assert_eq!(turn_ends.rest("p"), None);
    // an entry that tells nothing: the failure before the turn began is not read as this turn's
    append_str(&p, &meta(t));
    assert_eq!(turn_ends.rest("p"), None);
    append_str(
        &p,
        &format!("{}{}", prompt("now", t), answer("Done", t + 1000)),
    );
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Answered));
    assert_eq!(turn_ends.rest("p"), None);
    // the turn is read from its beginning each time, so an entry that tells nothing leaves its end as it was
    append_str(&p, &meta(t + 1500));
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Answered));
    append_str(
        &p,
        &format!("{}{}", prompt("again", t + 2000), api_error(t + 3000)),
    );
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Failed));
    turn_ends.settled("p");
    assert!(!turn_ends.open("p"));
}

// Original test 2: "reads nothing where another agent runs its Claude in the pane"
#[test]
fn reads_nothing_where_another_agent_runs_its_claude_in_the_pane() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    let p = state.borrow().path();
    fs::write(&p, "").unwrap();
    turn_ends.began("p");
    append_str(&p, &format!("{}{}", prompt("now", t), api_error(t + 1000)));
    state.borrow_mut().wrapped = true;
    assert_eq!(turn_ends.rest("p"), None);
    state.borrow_mut().wrapped = false;
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Failed));
}

// Original test 3: "takes a transcript found after the turn began for that turn's only when it began for it"
#[test]
fn takes_a_transcript_found_after_the_turn_began_for_that_turns_only_when_it_began_for_it() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    state.borrow_mut().live = false;
    turn_ends.began("p");
    state.borrow_mut().live = true;
    let p1 = state.borrow().path();
    fs::write(
        &p1,
        format!("{}{}", prompt("old", t - 60_000), api_error(t - 59_000)),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), None);
    state.borrow_mut().id = "s2".to_owned();
    let p2 = state.borrow().path();
    fs::write(
        &p2,
        format!("{}{}", prompt("now", t - 2000), api_error(t + 1000)),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Failed));
}

// Original test 4: "takes no transcript begun before the pane last rested for the turn after that rest"
#[test]
fn takes_no_transcript_begun_before_the_pane_last_rested_for_the_turn_after_that_rest() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    state.borrow_mut().live = false;
    state.borrow_mut().now = t - 1000;
    turn_ends.rested("p");
    state.borrow_mut().now = t;
    turn_ends.began("p");
    state.borrow_mut().live = true;
    let p = state.borrow().path();
    fs::write(
        &p,
        format!("{}{}", prompt("earlier", t - 2000), api_error(t - 1500)),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), None);
}

// Original test 5: "forgets a pane with no Claude's turn, and carries a turn to the pane's new ID"
#[test]
fn forgets_a_pane_with_no_claudes_turn_and_carries_a_turn_to_the_panes_new_id() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    let p = state.borrow().path();
    fs::write(&p, "").unwrap();
    turn_ends.began("p");
    turn_ends.moved("p", "q");
    append_str(
        &p,
        &format!("{}{}", prompt("now", t), answer("Done", t + 1000)),
    );
    assert!(!turn_ends.open("p"));
    assert!(turn_ends.open("q"));
    assert_eq!(turn_ends.rest("p"), None);
    assert_eq!(turn_ends.rest("q"), Some(ClaudeTurnEnd::Answered));
    turn_ends.forget("q");
    assert!(!turn_ends.open("q"));
}

// Original test 6: "carries the pane's last rest to its new ID, and forgets it with the pane's turn"
#[test]
fn carries_the_panes_last_rest_to_its_new_id_and_forgets_it_with_the_panes_turn() {
    let dir = TempDir::new("claude-turn-ends-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();
    let earlier = format!("{}{}", prompt("earlier", t - 2000), api_error(t - 1500));
    state.borrow_mut().live = false;
    state.borrow_mut().now = t - 1000;
    turn_ends.rested("p");
    turn_ends.moved("p", "q");
    state.borrow_mut().now = t;
    turn_ends.began("q");
    state.borrow_mut().live = true;
    let p = state.borrow().path();
    fs::write(&p, &earlier).unwrap();
    assert_eq!(turn_ends.rest("q"), None);
    turn_ends.forget("q");
    state.borrow_mut().live = false;
    turn_ends.began("q");
    state.borrow_mut().live = true;
    assert_eq!(turn_ends.rest("q"), Some(ClaudeTurnEnd::Failed));
}

// Additional boundary tests for mutation resilience
#[test]
fn start_slack_exact_boundary_and_running_states() {
    let dir = TempDir::new("claude-turn-ends-boundary-");
    let (mut turn_ends, state) = make_ends(dir.path(), "s1");
    let t = t_base();

    // Exactly START_SLACK_MS + 1 before `began` is rejected
    state.borrow_mut().live = false;
    turn_ends.began("p");
    state.borrow_mut().live = true;
    let p1 = state.borrow().path();
    fs::write(
        &p1,
        format!(
            "{}{}",
            prompt("too-old", t - START_SLACK_MS - 1),
            answer("ok", t)
        ),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), None);
    // Calling again with unchanged file hits cached `looked`
    assert_eq!(turn_ends.rest("p"), None);

    // Exactly START_SLACK_MS before `began` is accepted
    state.borrow_mut().id = "s2".to_owned();
    let p2 = state.borrow().path();
    fs::write(
        &p2,
        format!(
            "{}{}",
            prompt("at-boundary", t - START_SLACK_MS),
            line(json!({
                "type": "assistant",
                "timestamp": format_iso_timestamp(t + 100),
                "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "tu1" }] }
            }))
        ),
    )
    .unwrap();
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Running));

    // Partial line without trailing newline returns None
    append_str(&p2, "{\"type\":\"assistant\"");
    assert_eq!(turn_ends.rest("p"), None);
    append_str(
        &p2,
        &format!(
            ",\"timestamp\":\"{}\",\"message\":{{\"content\":[]}}}}\n",
            format_iso_timestamp(t + 200)
        ),
    );
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Answered));

    // queued_command attachment marks Running, isVirtual/isSidechain ignored
    append_str(
        &p2,
        &line(json!({
            "type": "attachment",
            "attachment": { "type": "queued_command", "commandMode": "prompt" }
        })),
    );
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Running));
    append_str(
        &p2,
        &line(json!({
            "type": "assistant",
            "isVirtual": true,
            "message": { "content": [{ "type": "text", "text": "virtual" }] }
        })),
    );
    assert_eq!(turn_ends.rest("p"), Some(ClaudeTurnEnd::Running));
}
