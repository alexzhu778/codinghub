//! 1:1 Rust port of Ovis `server/codex-turn-ends.test.ts`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::Result;
use ovis_pi_codex_readers::codex_turn_ends::{
    AgentSession, CodexTurnEnd, CodexTurnEnds, CodexTurnEndsDeps, HerdrPane, PaneTranscriptInfo,
    ServedTurnState, SessionSnapshot, TranscriptSource, TurnEndOutcome,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("ovis-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pane(id: &str, session: Option<&str>) -> HerdrPane {
    HerdrPane {
        pane_id: id.to_string(),
        agent: Some("codex".to_string()),
        agent_session: session.map(|v| AgentSession {
            agent: "codex".to_string(),
            value: v.to_string(),
        }),
    }
}

struct MockDeps {
    served_state: Option<ServedTurnState>,
    rollout: PathBuf,
    source: TranscriptSource,
    next_end: CodexTurnEnd,
    told: Vec<String>,
    reads: Vec<PathBuf>,
    transcript_asks: Vec<String>,
}

impl Default for MockDeps {
    fn default() -> Self {
        Self {
            served_state: None,
            rollout: PathBuf::from("/none"),
            source: TranscriptSource::CodexTranscript,
            next_end: CodexTurnEnd::Answered,
            told: Vec::new(),
            reads: Vec::new(),
            transcript_asks: Vec::new(),
        }
    }
}

impl CodexTurnEndsDeps for MockDeps {
    fn served(&self, _pane_id: &str) -> Option<ServedTurnState> {
        self.served_state
    }

    fn snapshot(&mut self) -> Result<SessionSnapshot> {
        Ok(SessionSnapshot {
            panes: vec![pane("p", None)],
        })
    }

    fn transcript(
        &mut self,
        _pane_id: &str,
        _seen: &SessionSnapshot,
    ) -> Result<PaneTranscriptInfo> {
        self.transcript_asks.push("asked".to_string());
        Ok(PaneTranscriptInfo {
            source: self.source.clone(),
            path: self.rollout.clone(),
        })
    }

    fn last_turn_end(&mut self, path: &Path) -> Result<CodexTurnEnd> {
        self.reads.push(path.to_path_buf());
        Ok(self.next_end)
    }

    fn ended(&mut self, pane_id: &str, end: TurnEndOutcome) {
        let label = match end {
            TurnEndOutcome::Answered => "answered",
            TurnEndOutcome::Failed => "failed",
        };
        self.told.push(format!("{pane_id} {label}"));
    }
}

#[test]
fn reads_nothing_for_a_pane_herdr_never_read_at_work_as_a_codex() {
    let mut turn_ends = CodexTurnEnds::new(MockDeps::default());
    turn_ends.rest("p", None);
    assert!(turn_ends.deps().told.is_empty());
    assert!(turn_ends.deps().reads.is_empty());
}

#[test]
fn takes_the_app_servers_word_where_it_has_one_and_reads_no_rollout() {
    let mut turn_ends = CodexTurnEnds::new(MockDeps {
        served_state: Some(ServedTurnState::Failed),
        ..MockDeps::default()
    });
    turn_ends.working("p", true);
    turn_ends.rest("p", None);
    assert_eq!(turn_ends.deps().told, vec!["p failed"]);
    assert!(turn_ends.deps().reads.is_empty());
}

#[test]
fn tells_the_end_the_panes_rollout_holds_and_does_not_read_a_rollout_that_did_not_grow_again() {
    let dir = TempDir::new("codex-turn-ends");
    let rollout = dir.join("rollout.jsonl");
    fs::write(&rollout, "{}\n").unwrap();

    let mut turn_ends = CodexTurnEnds::new(MockDeps {
        rollout: rollout.clone(),
        next_end: CodexTurnEnd::Running,
        ..MockDeps::default()
    });
    turn_ends.working("p", true);
    turn_ends.rest("p", None);
    assert!(turn_ends.deps().told.is_empty());
    assert_eq!(turn_ends.deps().reads.len(), 1);
    assert!(turn_ends.unsettled("p"));

    // Size unchanged -> no second read
    turn_ends.rest("p", None);
    assert_eq!(turn_ends.deps().reads.len(), 1);

    // Append -> re-read and report failed
    let mut f = OpenOptions::new().append(true).open(&rollout).unwrap();
    f.write_all(b"{}\n").unwrap();
    drop(f);
    turn_ends.deps_mut().next_end = CodexTurnEnd::Failed;
    turn_ends.rest("p", None);
    assert_eq!(turn_ends.deps().told, vec!["p failed"]);
    assert_eq!(turn_ends.deps().reads.len(), 2);
    assert!(!turn_ends.unsettled("p"));
}

#[test]
fn tells_nothing_of_a_look_begun_for_a_turn_that_is_no_longer_the_panes() {
    let dir = TempDir::new("codex-turn-ends-race");
    let rollout = dir.join("rollout.jsonl");
    fs::write(&rollout, "{}\n").unwrap();

    let mut turn_ends = CodexTurnEnds::new(MockDeps {
        rollout,
        ..MockDeps::default()
    });
    turn_ends.working("p", true);
    let ticket = turn_ends.begin_look("p", None).unwrap();
    // Next turn begins while the rollout read is in flight
    turn_ends.working("p", true);
    turn_ends.complete_look(&ticket, CodexTurnEnd::Failed);

    assert!(turn_ends.deps().told.is_empty());
    assert!(!turn_ends.unsettled("p"));
}

#[test]
fn gives_a_pane_with_no_codex_rollout_no_second_look() {
    let mut turn_ends = CodexTurnEnds::new(MockDeps {
        source: TranscriptSource::ClaudeTranscript,
        rollout: PathBuf::from("/claude.jsonl"),
        ..MockDeps::default()
    });
    turn_ends.working("p", true);
    turn_ends.rest("p", None);
    turn_ends.rest("p", None);
    assert_eq!(turn_ends.deps().transcript_asks, vec!["asked"]);
    assert!(turn_ends.deps().reads.is_empty());
}

#[test]
fn forgets_the_turn_when_another_codex_session_is_in_the_pane_than_it_began_in() {
    let mut turn_ends = CodexTurnEnds::new(MockDeps::default());
    turn_ends.working("p", true);
    turn_ends.note_session(&pane("p", Some("one")));
    assert_eq!(turn_ends.turn_of("p"), Some(1));
    turn_ends.note_session(&pane("p", Some("two")));
    assert_eq!(turn_ends.turn_of("p"), None);
}

#[test]
fn keeps_a_failure_until_turn_answers_or_pane_works_again_and_carries_it_to_new_id() {
    let mut turn_ends = CodexTurnEnds::new(MockDeps::default());
    let before = turn_ends.begin_read();
    turn_ends.working("p", true);
    turn_ends.fail("p");
    assert!(turn_ends.failed("p"));
    assert!(turn_ends.any_failed());
    assert!(!turn_ends.failed_before("p", before));
    let after = turn_ends.begin_read();
    assert!(turn_ends.failed_before("p", after));

    turn_ends.moved("p", "q");
    assert!(!turn_ends.failed("p"));
    assert!(turn_ends.failed("q"));
    assert_eq!(turn_ends.turn_of("q"), Some(1));

    assert!(turn_ends.answer("q"));
    assert!(!turn_ends.answer("q"));
    assert!(!turn_ends.any_failed());

    turn_ends.fail("q");
    turn_ends.working("q", true);
    assert!(!turn_ends.failed("q"));
    assert_eq!(turn_ends.turn_of("q"), Some(2));
}
