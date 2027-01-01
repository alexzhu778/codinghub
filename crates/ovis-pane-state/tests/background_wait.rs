use ovis_pane_state::background_wait::{BackgroundWait, WAIT_GRACE_MS, WAIT_LIMIT_MS};
use ovis_pane_state::AgentStatus;

struct Clock {
    now: i64,
}

impl Clock {
    fn new() -> Self {
        Self { now: 0 }
    }
    fn now(&self) -> i64 {
        self.now
    }
    fn pass(&mut self, ms: i64) {
        self.now += ms;
    }
}

#[test]
// Original: "holds an OmO turn past the limit while its tasks run, and a Claude turn no longer"
fn holds_omo_turn_past_limit_while_tasks_run_and_claude_turn_no_longer() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    for (pane, capped) in [("omo", false), ("claude", true)] {
        waits.status(pane, &AgentStatus::Working, time.now());
        waits.running(pane, 1, None, capped, false, time.now());
        waits.status(pane, &AgentStatus::Done, time.now());
    }
    time.pass(WAIT_LIMIT_MS + 1000);
    assert_eq!(waits.tick(time.now()), vec!["claude"]);
    assert_eq!(
        (waits.waiting("omo"), waits.waiting("claude")),
        (true, false)
    );
    waits.running("omo", 0, None, false, false, time.now());
    time.pass(WAIT_GRACE_MS);
    assert_eq!(waits.tick(time.now()), vec!["omo"]);
    assert!(!waits.waiting("omo"));
}

#[test]
// Original: "holds an OmO turn that ends in the same read as its running tasks are counted"
fn holds_omo_turn_that_ends_in_same_read_as_running_tasks_counted() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.running("p1", 0, None, false, false, time.now());
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 2, None, false, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    assert!(waits.waiting("p1"));
    waits.running("p1", 0, None, false, false, time.now());
    assert!(waits.waiting("p1"));
    waits.running("p1", 0, None, false, false, time.now());
    waits.status("p1", &AgentStatus::Working, time.now());
    assert!(!waits.waiting("p1"));
    waits.running("p1", 0, None, false, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "accepts the first working baseline after count-only discovery without overwriting later events"
fn accepts_first_working_baseline_after_count_only_discovery_without_overwriting() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.running("p1", 1, Some(0), true, false, time.now());
    waits.seed("p1", &AgentStatus::Working, time.now());
    assert!(waits.status("p1", &AgentStatus::Done, time.now()));
    waits.seed("p1", &AgentStatus::Working, time.now());
    assert!(waits.waiting("p1"));
}

#[test]
// Original: "does not rehold a resting baseline after restart or generate another finish"
fn does_not_rehold_resting_baseline_after_restart() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.seed("p1", &AgentStatus::Done, time.now());
    assert!(!waits.running("p1", 1, None, true, false, time.now()));
    assert!(!waits.waiting("p1"));
    time.pass(WAIT_LIMIT_MS);
    assert!(waits.tick(time.now()).is_empty());
    waits.status("p1", &AgentStatus::Idle, time.now());
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "gives each rest its own deadline when a notice resumes a turn and it rests on what still runs"
fn gives_each_rest_its_own_deadline_when_notice_resumes_turn() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 2, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    time.pass(WAIT_LIMIT_MS - 1000);
    waits.running("p1", 1, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    time.pass(1000);
    assert!(waits.tick(time.now()).is_empty());
    assert!(waits.waiting("p1"));
    time.pass(WAIT_LIMIT_MS - 1000);
    assert_eq!(waits.tick(time.now()), vec!["p1"]);
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "holds a turn that ended while what it started runs, and lets go once Claude goes on with it"
fn holds_turn_that_ended_while_work_runs_and_lets_go_when_claude_goes_on() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    assert!(!waits.running("p1", 1, None, true, false, time.now()));
    assert!(waits.status("p1", &AgentStatus::Done, time.now()));
    assert!(waits.waiting("p1"));
    time.pass(5 * 60_000);
    assert!(!waits.running("p1", 0, None, true, false, time.now()));
    time.pass(2000);
    assert!(waits.status("p1", &AgentStatus::Working, time.now()));
    assert!(!waits.waiting("p1"));
    assert!(!waits.status("p1", &AgentStatus::Done, time.now()));
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "holds a while after the work ended for Claude to go on, then lets go"
fn holds_a_while_after_work_ended_for_claude_to_go_on_then_lets_go() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 2, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Idle, time.now());
    waits.running("p1", 1, None, true, false, time.now());
    waits.running("p1", 0, None, true, false, time.now());
    time.pass(WAIT_GRACE_MS - 1);
    assert!(waits.tick(time.now()).is_empty());
    time.pass(1);
    assert_eq!(waits.tick(time.now()), vec!["p1"]);
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "holds nothing for work that ended before the turn did, or for a turn that started nothing"
fn holds_nothing_for_work_ended_before_turn_or_turn_that_started_nothing() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 1, None, true, false, time.now());
    waits.running("p1", 0, None, true, false, time.now());
    assert!(!waits.status("p1", &AgentStatus::Done, time.now()));
    waits.status("p2", &AgentStatus::Working, time.now());
    assert!(!waits.status("p2", &AgentStatus::Done, time.now()));
    assert_eq!((waits.waiting("p1"), waits.waiting("p2")), (false, false));
}

#[test]
// Original: "lets go at the limit, takes no status seen meanwhile for a new rest, and holds a new prompt's"
fn lets_go_at_limit_takes_no_status_seen_meanwhile_and_holds_new_prompt() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 1, Some(time.now()), true, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    time.pass(WAIT_LIMIT_MS - 1);
    assert!(waits.tick(time.now()).is_empty());
    time.pass(1);
    assert_eq!(waits.tick(time.now()), vec!["p1"]);
    assert!(!waits.status("p1", &AgentStatus::Idle, time.now()));
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 1, Some(time.now()), true, false, time.now());
    assert!(waits.status("p1", &AgentStatus::Done, time.now()));
}

#[test]
// Original: "associates delayed prompts with the rests observed before discovery, the last one owning the deadline"
fn associates_delayed_prompts_with_rests_observed_before_discovery() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    time.pass(10);
    waits.status("p1", &AgentStatus::Done, time.now());
    time.pass(10);
    assert!(waits.running("p1", 1, Some(0), true, false, time.now()));
    let prompt = time.now();
    waits.status("p1", &AgentStatus::Working, time.now());
    time.pass(10);
    waits.status("p1", &AgentStatus::Done, time.now());
    time.pass(10);
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    waits.running("p1", 1, Some(prompt), true, false, time.now());
    time.pass(WAIT_LIMIT_MS - 1);
    assert!(waits.waiting("p1"));
    assert!(waits.tick(time.now()).is_empty());
    time.pass(1);
    assert_eq!(waits.tick(time.now()), vec!["p1"]);
    waits.running("p1", 1, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Working, time.now());
    time.pass(WAIT_LIMIT_MS);
    waits.status("p1", &AgentStatus::Done, time.now());
    waits.running("p1", 1, Some(prompt), true, false, time.now());
    assert!(waits.waiting("p1"));
    time.pass(1);
    waits.running("p1", 0, Some(time.now()), true, false, time.now());
    assert!(!waits.waiting("p1"));
    waits.running("p1", 1, Some(time.now()), true, false, time.now());
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "holds only an observed busy-to-rest transition and never masks blocked"
fn holds_only_observed_busy_to_rest_transition_and_never_masks_blocked() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.running("p1", 1, None, true, false, time.now());
    assert!(!waits.waiting("p1"));
    assert!(!waits.status("p1", &AgentStatus::Done, time.now()));
    assert!(!waits.status("p1", &AgentStatus::Blocked, time.now()));
    assert!(!waits.waiting("p1"));
    assert!(waits.status("p1", &AgentStatus::Done, time.now()));
    assert!(waits.status("p1", &AgentStatus::Blocked, time.now()));
}

#[test]
// Original: "takes a snapshot's status only for a pane it does not know yet: an event seen is newer"
fn takes_snapshot_status_only_for_unknown_pane() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.seed("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 1, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    assert!(waits.waiting("p1"));
    waits.seed("p1", &AgentStatus::Working, time.now());
    assert!(waits.waiting("p1"));
}

#[test]
// Original: "keeps, past another agent's lifetime, only the rests seen since the agent that followed began"
fn keeps_past_another_agents_lifetime_only_rests_seen_since_next_agent_began() {
    let mut time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p", &AgentStatus::Working, time.now());
    waits.running("p", 1, None, true, false, time.now());
    waits.status("p", &AgentStatus::Done, time.now());
    assert!(waits.waiting("p"));
    time.pass(1000);
    let since = time.now();
    waits.status("p", &AgentStatus::Working, time.now());
    time.pass(1000);
    waits.status("p", &AgentStatus::Idle, time.now());
    waits.reset_before("p", since);
    assert!(!waits.waiting("p"));
    waits.running("p", 1, Some(since), true, false, time.now());
    assert!(waits.waiting("p"));
    waits.reset("p");
    waits.running("p", 1, Some(since), true, false, time.now());
    assert!(!waits.waiting("p"));
}

#[test]
// Original: "lets go at once when a count falls without its work ending (a setting turned off)"
fn lets_go_at_once_when_count_falls_without_work_ending() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.status("p1", &AgentStatus::Working, time.now());
    waits.running("p1", 1, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    assert!(waits.waiting("p1"));
    assert!(waits.running("p1", 0, None, true, true, time.now()));
    assert!(!waits.waiting("p1"));
}

#[test]
// Original: "forgets a pane"
fn forgets_a_pane() {
    let time = Clock::new();
    let mut waits = BackgroundWait::new();
    waits.running("p1", 1, None, true, false, time.now());
    waits.status("p1", &AgentStatus::Done, time.now());
    waits.forget("p1");
    assert!(!waits.waiting("p1"));
    assert!(waits.tick(time.now()).is_empty());
}
