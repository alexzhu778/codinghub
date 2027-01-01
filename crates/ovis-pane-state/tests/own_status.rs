use std::cell::RefCell;
use std::rc::Rc;

use ovis_pane_state::own_status::{own_statuses, OwnStatus, OwnStatusKind};
use ovis_pane_state::{AgentStatus, HerdrPane, SessionSnapshot};

fn pane(id: &str, agent: Option<&str>) -> HerdrPane {
    HerdrPane {
        pane_id: id.to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "w1:t1".to_string(),
        focused: false,
        cwd: Some("/p".to_string()),
        foreground_cwd: Some("/p".to_string()),
        agent: agent.map(str::to_string),
        agent_status: AgentStatus::Working,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

struct MockReader {
    agent: String,
    found: Vec<String>,
    read: Vec<String>,
    log: Rc<RefCell<Vec<String>>>,
}

impl OwnStatus for MockReader {
    fn runs(&self, pane_id: &str) -> bool {
        self.found.iter().any(|id| id == pane_id)
    }

    fn tracks(&self, pane_id: &str) -> bool {
        self.read.iter().any(|id| id == pane_id)
    }

    fn apply(&self, mut snapshot: SessionSnapshot) -> SessionSnapshot {
        for entry in &mut snapshot.panes {
            if self.found.iter().any(|id| id == &entry.pane_id) {
                entry.agent = Some(self.agent.clone());
                if self.read.iter().any(|id| id == &entry.pane_id) {
                    entry.agent_status = AgentStatus::Idle;
                }
            }
        }
        snapshot
    }

    fn ended(&mut self, pane_id: &str) {
        self.log
            .borrow_mut()
            .push(format!("{} ended {pane_id}", self.agent));
    }

    fn start(&mut self) {
        self.log.borrow_mut().push(format!("{} start", self.agent));
    }

    fn background_of(&self, pane_id: &str) -> usize {
        if self.found.iter().any(|id| id == pane_id) {
            self.agent.len()
        } else {
            0
        }
    }
}

fn reader(
    agent: &str,
    wraps: bool,
    found: &[&str],
    read: &[&str],
    log: Rc<RefCell<Vec<String>>>,
) -> OwnStatusKind<MockReader> {
    OwnStatusKind {
        agent: agent.to_string(),
        status: MockReader {
            agent: agent.to_string(),
            found: found.iter().map(|s| (*s).to_string()).collect(),
            read: read.iter().map(|s| (*s).to_string()).collect(),
            log,
        },
        wraps,
    }
}

#[test]
// Original: "names the agent that runs another's program in a pane, the first of them, and none for one herdr names as itself"
fn names_agent_that_runs_anothers_program_in_pane_first_of_them_and_none_for_self() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let own = own_statuses(vec![
        reader("omo", true, &["a", "both"], &[], Rc::clone(&log)),
        reader("gjc", true, &["b", "both"], &[], Rc::clone(&log)),
        reader("letta", false, &["c"], &["c"], Rc::clone(&log)),
    ]);
    assert_eq!(own.wrapper("a").map(|w| w.agent.as_str()), Some("omo"));
    assert_eq!(own.wrapper("b").map(|w| w.agent.as_str()), Some("gjc"));
    assert_eq!(own.wrapper("both").map(|w| w.agent.as_str()), Some("omo"));
    assert!(own.wrapper("c").is_none());
    let wraps: Vec<bool> = ["a", "b", "both", "c", "none"]
        .iter()
        .map(|id| own.wraps(id))
        .collect();
    assert_eq!(wraps, vec![true, true, true, false, false]);
    assert_eq!(
        own.wrapper("b").map(|w| w.status.background_of("b")),
        Some(3)
    );
}

#[test]
// Original: "says a pane's status is read from a record only once one of them reads it, not when it is only found"
fn says_panes_status_is_read_from_record_only_once_read_not_only_found() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let own = own_statuses(vec![
        reader("omo", true, &["found", "read"], &["read"], Rc::clone(&log)),
        reader("letta", false, &["letta"], &["letta"], Rc::clone(&log)),
    ]);
    let tracked: Vec<bool> = ["found", "read", "letta", "none"]
        .iter()
        .map(|id| own.tracks(id))
        .collect();
    assert_eq!(tracked, vec![false, true, true, false]);
}

#[test]
// Original: "gives a snapshot to each in their order, and tells each of a pane that ended and of the start"
fn gives_snapshot_to_each_in_order_and_tells_each_of_ended_and_start() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut own = own_statuses(vec![
        reader("omo", true, &["a"], &["a"], Rc::clone(&log)),
        reader("gjc", true, &["a", "b", "d"], &[], Rc::clone(&log)),
        reader("letta", false, &["d"], &[], Rc::clone(&log)),
    ]);
    let applied = own.apply(SessionSnapshot {
        panes: vec![
            pane("a", Some("claude")),
            pane("b", Some("codex")),
            pane("c", Some("claude")),
            pane("d", Some("letta")),
        ],
        agents: vec![],
    });
    let summary: Vec<(Option<String>, AgentStatus)> = applied
        .panes
        .into_iter()
        .map(|entry| (entry.agent, entry.agent_status))
        .collect();
    assert_eq!(
        summary,
        vec![
            (Some("gjc".to_string()), AgentStatus::Idle),
            (Some("gjc".to_string()), AgentStatus::Working),
            (Some("claude".to_string()), AgentStatus::Working),
            (Some("letta".to_string()), AgentStatus::Working),
        ]
    );
    own.start();
    own.ended("a");
    assert_eq!(
        *log.borrow(),
        vec![
            "omo start",
            "gjc start",
            "letta start",
            "omo ended a",
            "gjc ended a",
            "letta ended a",
        ]
    );
}
