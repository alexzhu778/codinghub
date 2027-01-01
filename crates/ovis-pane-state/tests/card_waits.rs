use std::collections::VecDeque;

use ovis_pane_state::card_waits::{CardRead, CardWaits, FoundCard, Roster, WaitingKind};
use ovis_pane_state::{AgentInfo, AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};

fn pane(agent: Option<&str>, agent_status: AgentStatus) -> HerdrPane {
    HerdrPane {
        pane_id: "t1".to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "w1:t1".to_string(),
        focused: false,
        cwd: None,
        foreground_cwd: None,
        agent: agent.map(str::to_string),
        agent_status,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

fn pane_with_session(
    agent: Option<&str>,
    agent_status: AgentStatus,
    session_agent: &str,
    session_value: &str,
) -> HerdrPane {
    let mut p = pane(agent, agent_status);
    p.agent_session = Some(AgentSessionInfo {
        agent: session_agent.to_string(),
        kind: "id".to_string(),
        source: "test".to_string(),
        value: session_value.to_string(),
    });
    p
}

fn card(kind: Option<WaitingKind>, id: &str) -> CardRead {
    CardRead::Found(FoundCard {
        kind,
        id: id.to_string(),
        asking: None,
    })
}

fn card_asking(kind: Option<WaitingKind>, id: &str, asking: &str) -> CardRead {
    CardRead::Found(FoundCard {
        kind,
        id: id.to_string(),
        asking: Some(asking.to_string()),
    })
}

struct SimpleRoster {
    panes: Vec<HerdrPane>,
    lifetime: u64,
}

impl SimpleRoster {
    fn new(panes: Vec<HerdrPane>) -> Self {
        Self { panes, lifetime: 0 }
    }

    fn with_lifetime(panes: Vec<HerdrPane>, lifetime: u64) -> Self {
        Self { panes, lifetime }
    }
}

impl Roster for SimpleRoster {
    fn all(&self) -> Vec<HerdrPane> {
        self.panes.clone()
    }

    fn pane(&self, pane_id: &str) -> Option<HerdrPane> {
        self.panes.iter().find(|p| p.pane_id == pane_id).cloned()
    }

    fn lifetime(&self, _pane_id: &str) -> u64 {
        self.lifetime
    }
}

struct Harness {
    cards: CardWaits,
    reads: VecDeque<CardRead>,
    told: Vec<(String, bool)>,
    read_panes: Vec<String>,
}

impl Harness {
    fn new(reads: Vec<CardRead>) -> Self {
        Self {
            cards: CardWaits::new(),
            reads: reads.into(),
            told: Vec::new(),
            read_panes: Vec::new(),
        }
    }

    fn tick_all(&mut self, panes: Vec<HerdrPane>) {
        self.tick_with(panes, |_| true, |_| false);
    }

    fn tick_with(
        &mut self,
        panes: Vec<HerdrPane>,
        reads_filter: impl Fn(&HerdrPane) -> bool,
        owned: impl Fn(&str) -> bool,
    ) {
        let roster = SimpleRoster::new(panes);
        let reads = &mut self.reads;
        let read_panes = &mut self.read_panes;
        let told = &mut self.told;
        self.cards.tick(
            &roster,
            reads_filter,
            owned,
            None,
            |seen, _| {
                read_panes.push(seen.pane_id.clone());
                reads.pop_front().unwrap_or(CardRead::Unknown)
            },
            |pane_id, waiting| {
                told.push((pane_id.to_string(), waiting));
            },
        );
    }
}

// --- describe("which cards are an agent waiting for its user") ---
// Note: In ovis TS, these 5 tests exercise `parseInteractivePrompt`, `codexQueuedPrompt`,
// `waitingKindOf`, and `waitingCard` (defined in prompt.ts / codex-queue.ts / opencode-service.ts,
// outside the 6 modules of `ovis-pane-state`). Here we preserve all 5 test cases to verify
// `CardWaits`'s behavior on those exact card-read kinds (`None`, `Some(Question)`, `CardRead::Unknown`).

#[test]
// Original: "reads Claude Code's folder trust as waiting, with no kind of its own"
fn reads_claude_codes_folder_trust_as_waiting_with_no_kind_of_its_own() {
    let mut h = Harness::new(vec![card(None, "folder-trust")]);
    h.tick_all(vec![pane(Some("claude"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    assert_eq!(h.cards.kind_of("t1"), Some(None));
    assert_eq!(h.told, vec![("t1".to_string(), true)]);
}

#[test]
// Original: "reads Codex's collapsed question as waiting on a question"
fn reads_codexs_collapsed_question_as_waiting_on_a_question() {
    let mut h = Harness::new(vec![card(Some(WaitingKind::Question), "queued-q1")]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    assert_eq!(h.cards.kind_of("t1"), Some(Some(WaitingKind::Question)));
}

#[test]
// Original: "reads Codex's update menu at its start as waiting, with no kind of its own"
fn reads_codexs_update_menu_at_start_as_waiting_with_no_kind_of_its_own() {
    let mut h = Harness::new(vec![card(None, "update-menu")]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    assert_eq!(h.cards.kind_of("t1"), Some(None));
}

#[test]
// Original: "does not read a picker the user opened, nor a fallback card, as waiting"
fn does_not_read_picker_or_fallback_card_as_waiting() {
    let mut h = Harness::new(vec![CardRead::None, CardRead::None]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    h.tick_all(vec![pane(Some("amp"), AgentStatus::Working)]);
    assert!(!h.cards.waiting("t1"));
    assert!(h.told.is_empty());
}

#[test]
// Original: "takes OpenCode's question for no read once the lookup of its form stops answering"
fn takes_opencodes_question_for_no_read_once_lookup_stops_answering() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "opencode-form"),
        CardRead::Unknown,
    ]);
    let asking = pane_with_session(
        Some("opencode"),
        AgentStatus::Working,
        "opencode",
        "ses_fixture",
    );
    h.tick_all(vec![asking.clone()]);
    assert_eq!(h.cards.kind_of("t1"), Some(Some(WaitingKind::Question)));
    h.tick_all(vec![asking]);
    // Unknown read does not immediately end the wait
    assert!(h.cards.waiting("t1"));
}

// --- describe("a wait on a card") ---

#[test]
// Original: "begins once, and the same card redrawn five times is the same wait"
fn begins_once_and_same_card_redrawn_five_times_is_same_wait() {
    let mut h = Harness::new(vec![card(Some(WaitingKind::Question), "c1"); 6]);
    for _ in 0..6 {
        h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    }
    assert_eq!(h.told, vec![("t1".to_string(), true)]);
    assert_eq!(h.cards.kind_of("t1"), Some(Some(WaitingKind::Question)));
}

#[test]
// Original: "survives one read caught mid-repaint and ends at the second read without a card"
fn survives_one_read_caught_mid_repaint_and_ends_at_second_read_without_card() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Permission), "c1"),
        CardRead::None,
        card(Some(WaitingKind::Permission), "c1"),
        CardRead::None,
        CardRead::None,
    ]);
    for _ in 0..3 {
        h.tick_all(vec![pane(Some("claude"), AgentStatus::Working)]);
    }
    assert_eq!(h.told, vec![("t1".to_string(), true)]);
    h.tick_all(vec![pane(Some("claude"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    h.tick_all(vec![pane(Some("claude"), AgentStatus::Working)]);
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "ends at the first read without a card after an answer from a card"
fn ends_at_first_read_without_card_after_answer() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "c1"),
        card(Some(WaitingKind::Question), "c1"),
        CardRead::None,
    ]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    let gen = h.cards.generation("t1");
    h.cards.answer("t1", gen, None, None, None);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "does not end an answered wait on a pre-answer empty repaint that settles after delivery"
fn does_not_end_answered_wait_on_pre_answer_empty_repaint_settling_after_delivery() {
    let mut cards = CardWaits::new();
    let mut told: Vec<(String, bool)> = Vec::new();
    let roster = SimpleRoster::new(vec![pane(Some("codex"), AgentStatus::Working)]);

    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| card(Some(WaitingKind::Question), "c1"),
        |id, w| told.push((id.to_string(), w)),
    );
    assert!(cards.waiting("t1"));
    let generation = cards.generation("t1");

    // A read begins BEFORE the answer is delivered and captures an empty repaint
    let mut on_change = |id: &str, w: bool| told.push((id.to_string(), w));
    let mut plan = cards.begin_tick(&roster, |_| true, |_| false, None, &mut on_change);
    let batch = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch");
    cards.answer("t1", generation, None, None, None);
    cards.finish_batch(
        batch,
        vec![CardRead::None],
        &roster,
        |_| false,
        &mut on_change,
    );

    // Pre-answer empty read counts only as a single repaint
    assert!(cards.waiting("t1"));
    assert_eq!(told, vec![("t1".to_string(), true)]);

    // Post-delivery read still sees the card drawn, resetting empty count, then next empty ends it
    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| card(Some(WaitingKind::Question), "c1"),
        |id, w| told.push((id.to_string(), w)),
    );
    assert!(cards.waiting("t1"));
    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| CardRead::None,
        |id, w| told.push((id.to_string(), w)),
    );
    assert!(!cards.waiting("t1"));
    assert_eq!(
        told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "keeps a wait through reads that say nothing, and ends it after ten in a row rather than stay stuck"
fn keeps_wait_through_unknown_reads_and_ends_after_ten_in_a_row() {
    let mut reads = vec![card(Some(WaitingKind::Question), "c1")];
    reads.extend(vec![CardRead::Unknown; 9]);
    reads.push(card(Some(WaitingKind::Question), "c1"));
    reads.extend(vec![CardRead::Unknown; 10]);

    let mut h = Harness::new(reads);
    for _ in 0..11 {
        h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    }
    assert_eq!(h.told, vec![("t1".to_string(), true)]);
    for _ in 0..10 {
        h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    }
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "is another wait for another card in its place: told anew, and an answer to the first does not end it"
fn is_another_wait_for_another_card_in_its_place() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "asked"),
        card(Some(WaitingKind::Permission), "next"),
        CardRead::None,
        CardRead::None,
    ]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    let gen = h.cards.generation("t1");
    h.cards.answer("t1", gen, None, None, None);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert_eq!(
        h.told,
        vec![
            ("t1".to_string(), true),
            ("t1".to_string(), false),
            ("t1".to_string(), true),
        ]
    );
    assert_eq!(h.cards.kind_of("t1"), Some(Some(WaitingKind::Permission)));
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(!h.cards.waiting("t1"));
}

fn assert_keeps_wait_for_agent(told_panes: Vec<HerdrPane>, kept: bool) {
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut cards = CardWaits::new();
    for shown in told_panes {
        let roster = SimpleRoster::new(vec![shown]);
        cards.tick(
            &roster,
            |_| true,
            |_| false,
            None,
            |_, _| card(Some(WaitingKind::Question), "c1"),
            |id, waiting| {
                if !waiting || seen.is_empty() {
                    seen.push((id.to_string(), waiting));
                }
            },
        );
    }
    let expected = if kept {
        vec![("t1".to_string(), true)]
    } else {
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    };
    assert_eq!(seen, expected);
}

#[test]
// Original: "keeps a wait only for the agent it began with: another agent"
fn keeps_wait_only_for_agent_it_began_with_another_agent() {
    assert_keeps_wait_for_agent(
        vec![
            pane(Some("codex"), AgentStatus::Working),
            pane(Some("claude"), AgentStatus::Working),
        ],
        false,
    );
}

#[test]
// Original: "keeps a wait only for the agent it began with: another session of the agent"
fn keeps_wait_only_for_agent_it_began_with_another_session() {
    assert_keeps_wait_for_agent(
        vec![
            pane_with_session(Some("codex"), AgentStatus::Working, "codex", "one"),
            pane_with_session(Some("codex"), AgentStatus::Working, "codex", "two"),
        ],
        false,
    );
}

#[test]
// Original: "keeps a wait only for the agent it began with: the same agent, its session now known"
fn keeps_wait_only_for_agent_it_began_with_same_agent_session_now_known() {
    assert_keeps_wait_for_agent(
        vec![
            pane(Some("codex"), AgentStatus::Working),
            pane_with_session(Some("codex"), AgentStatus::Working, "codex", "one"),
        ],
        true,
    );
}

#[test]
// Original: "keeps a wait only for the agent it began with: the same agent, its session known later and then another"
fn keeps_wait_only_for_agent_it_began_with_session_known_later_then_another() {
    assert_keeps_wait_for_agent(
        vec![
            pane(Some("codex"), AgentStatus::Working),
            pane_with_session(Some("codex"), AgentStatus::Working, "codex", "one"),
            pane_with_session(Some("codex"), AgentStatus::Working, "codex", "two"),
        ],
        false,
    );
}

#[test]
// Original: "keeps a wait only for the agent it began with: the same agent, the session left over from the one before it"
fn keeps_wait_only_for_agent_it_began_with_leftover_session_from_previous_agent() {
    assert_keeps_wait_for_agent(
        vec![
            pane(Some("codex"), AgentStatus::Working),
            pane_with_session(Some("codex"), AgentStatus::Working, "claude", "one"),
        ],
        true,
    );
}

#[test]
// Original: "drops a read under way once the pane is listed with another agent, whatever is counted of it"
fn drops_read_under_way_once_pane_listed_with_another_agent() {
    let mut cards = CardWaits::new();
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut roster = SimpleRoster::new(vec![pane(Some("codex"), AgentStatus::Working)]);
    let mut on_change = |id: &str, w: bool| seen.push((id.to_string(), w));

    let mut plan = cards.begin_tick(&roster, |_| true, |_| false, None, &mut on_change);
    let batch = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch");
    roster.panes = vec![pane(Some("claude"), AgentStatus::Working)];
    cards.finish_batch(
        batch,
        vec![card(Some(WaitingKind::Question), "c1")],
        &roster,
        |_| false,
        &mut on_change,
    );
    assert!(seen.is_empty());
}

#[test]
// Original: "ends a wait, and drops a read under way, once the pane changed hands, also back to the agent it began with"
fn ends_wait_and_drops_read_under_way_once_pane_changed_hands_back_to_same_agent() {
    let mut cards = CardWaits::new();
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut roster =
        SimpleRoster::with_lifetime(vec![pane(Some("codex"), AgentStatus::Working)], 0);

    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| card(Some(WaitingKind::Question), "c1"),
        |id, w| seen.push((id.to_string(), w)),
    );

    roster.lifetime = 2;
    let mut on_change = |id: &str, w: bool| seen.push((id.to_string(), w));
    let mut plan = cards.begin_tick(&roster, |_| true, |_| false, None, &mut on_change);
    let batch = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch");
    roster.lifetime = 4;
    cards.finish_batch(
        batch,
        vec![card(Some(WaitingKind::Question), "c1")],
        &roster,
        |_| false,
        &mut on_change,
    );
    assert_eq!(
        seen,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "never reads a terminal no agent runs in, nor one another tracker tells"
fn never_reads_terminal_without_agent_or_owned_by_another_tracker() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "c1"),
        card(Some(WaitingKind::Question), "c1"),
    ]);
    h.tick_all(vec![pane(None, AgentStatus::Unknown)]);
    h.tick_with(
        vec![pane(Some("omo"), AgentStatus::Working)],
        |_| true,
        |_| true,
    );
    assert!(h.read_panes.is_empty());
    assert!(h.told.is_empty());
}

#[test]
// Original: "ends a wait begun before a tracker of its own took the pane, without reading it again"
fn ends_wait_begun_before_own_tracker_took_pane_without_reading_again() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "c1"),
        card(Some(WaitingKind::Question), "c1"),
    ]);
    h.tick_all(vec![pane(Some("claude"), AgentStatus::Working)]);
    h.tick_with(
        vec![pane(Some("claude"), AgentStatus::Working)],
        |_| true,
        |_| true,
    );
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
    assert_eq!(h.read_panes, vec!["t1"]);
}

#[test]
// Original: "starts no wait from a read under way when a tracker of its own took the pane"
fn starts_no_wait_from_read_under_way_when_own_tracker_took_pane() {
    let mut cards = CardWaits::new();
    let mut told: Vec<(String, bool)> = Vec::new();
    let roster = SimpleRoster::new(vec![pane(Some("claude"), AgentStatus::Working)]);
    let mut owned = false;
    let mut on_change = |id: &str, w: bool| told.push((id.to_string(), w));

    let mut plan = cards.begin_tick(&roster, |_| true, |_| owned, None, &mut on_change);
    let batch = cards
        .next_batch(&mut plan, &roster, |_| owned)
        .expect("batch");
    owned = true;
    cards.finish_batch(
        batch,
        vec![card(Some(WaitingKind::Question), "c1")],
        &roster,
        |_| owned,
        &mut on_change,
    );
    assert!(told.is_empty());
    assert!(!cards.waiting("t1"));
}

#[test]
// Original: "forgets a pane no longer listed, telling nobody"
fn forgets_pane_no_longer_listed_telling_nobody() {
    let mut h = Harness::new(vec![card(Some(WaitingKind::Question), "c1")]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    h.tick_all(vec![]);
    assert!(!h.cards.waiting("t1"));
    assert_eq!(h.told, vec![("t1".to_string(), true)]);
}

#[test]
// Original: "shows a waiting pane blocked with the card's kind, and leaves the agent's own blocked and its words alone"
fn shows_waiting_pane_blocked_with_card_kind_and_leaves_own_blocked_alone() {
    let mut h = Harness::new(vec![card(Some(WaitingKind::Question), "c1")]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert_eq!(
        h.cards.status("t1", &AgentStatus::Working),
        AgentStatus::Blocked
    );

    let snap = |panes: Vec<HerdrPane>| SessionSnapshot {
        agents: panes
            .iter()
            .map(|p| AgentInfo {
                pane_id: p.pane_id.clone(),
                agent: p.agent.clone(),
                agent_status: p.agent_status.clone(),
            })
            .collect(),
        panes,
    };

    let applied = h
        .cards
        .apply(&snap(vec![pane(Some("codex"), AgentStatus::Working)]));
    assert_eq!(applied.panes[0].agent_status, AgentStatus::Blocked);
    assert_eq!(applied.panes[0].agent_kind.as_deref(), Some("question"));
    assert_eq!(applied.agents[0].agent_status, AgentStatus::Blocked);

    let mut own = pane(Some("codex"), AgentStatus::Blocked);
    own.agent_kind = Some("permission".to_string());
    own.agent_message = Some("approve rm".to_string());
    assert_eq!(h.cards.apply(&snap(vec![own.clone()])).panes[0], own);
}

#[test]
// Original: "ends a wait at once when the pane's agent is gone, without reading it"
fn ends_wait_at_once_when_panes_agent_is_gone_without_reading_it() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "c1"),
        card(Some(WaitingKind::Question), "c1"),
    ]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    h.tick_all(vec![pane(None, AgentStatus::Unknown)]);
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
    assert_eq!(h.read_panes, vec!["t1"]);
    assert_eq!(
        h.cards.status("t1", &AgentStatus::Unknown),
        AgentStatus::Unknown
    );
}

#[test]
// Original: "reads no pane forgotten while it waits its turn behind the panes read before it"
fn reads_no_pane_forgotten_while_waiting_behind_earlier_batch() {
    let mut cards = CardWaits::new();
    let mut read: Vec<String> = Vec::new();
    let mut told: Vec<String> = Vec::new();
    let five: Vec<HerdrPane> = ["t1", "t2", "t3", "t4", "t5"]
        .into_iter()
        .map(|id| {
            let mut p = pane(Some("codex"), AgentStatus::Working);
            p.pane_id = id.to_string();
            p
        })
        .collect();
    let roster = SimpleRoster::new(five);
    let mut on_change = |id: &str, _w: bool| told.push(id.to_string());

    let mut plan = cards.begin_tick(&roster, |_| true, |_| false, None, &mut on_change);
    let batch1 = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch 1");
    for p in batch1.panes_to_read() {
        read.push(p.pane_id.clone());
    }
    // The fifth pane's agent exits while the first four are read
    cards.forget("t5");
    cards.finish_batch(
        batch1,
        vec![card(Some(WaitingKind::Question), "c1"); 4],
        &roster,
        |_| false,
        &mut on_change,
    );

    let batch2 = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch 2");
    for p in batch2.panes_to_read() {
        read.push(p.pane_id.clone());
    }
    let results2 = vec![card(Some(WaitingKind::Question), "c1"); batch2.panes_to_read().len()];
    cards.finish_batch(batch2, results2, &roster, |_| false, &mut on_change);

    assert_eq!(read, vec!["t1", "t2", "t3", "t4"]);
    assert!(!cards.waiting("t5"));
    assert_eq!(told, vec!["t1", "t2", "t3", "t4"]);
}

#[test]
// Original: "reads only the panes the rule picks, and every pane that waits"
fn reads_only_panes_rule_picks_and_every_pane_that_waits() {
    let mut h = Harness::new(vec![
        card(Some(WaitingKind::Question), "c1"),
        CardRead::None,
        CardRead::None,
    ]);
    let at_rest = |seen: &HerdrPane| {
        matches!(
            seen.agent_status,
            AgentStatus::Working | AgentStatus::Unknown
        )
    };
    h.tick_with(
        vec![pane(Some("codex"), AgentStatus::Idle)],
        at_rest,
        |_| false,
    );
    assert!(h.read_panes.is_empty());
    h.tick_with(
        vec![pane(Some("codex"), AgentStatus::Working)],
        at_rest,
        |_| false,
    );
    h.tick_with(
        vec![pane(Some("codex"), AgentStatus::Idle)],
        at_rest,
        |_| false,
    );
    assert_eq!(h.read_panes, vec!["t1", "t1"]);
}

#[test]
// Original: "suppresses a spurious wait when a pre-sighting answer matches the same asking, without affecting a later distinct asking in the same words"
fn suppresses_spurious_wait_for_pre_sighting_answer_matching_same_asking() {
    let mut h = Harness::new(vec![
        card_asking(Some(WaitingKind::Question), "q1", "asking:1"),
        card_asking(Some(WaitingKind::Question), "q1", "asking:2"),
        CardRead::None,
        CardRead::None,
    ]);
    h.cards.answer("t1", None, Some("asking:1"), Some(0), None);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(!h.cards.waiting("t1"));
    assert!(h.told.is_empty());

    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));
    assert_eq!(h.told, vec![("t1".to_string(), true)]);

    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(h.cards.waiting("t1"));

    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(!h.cards.waiting("t1"));
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "does not clear a remembered pre-sighting answer on a pre-answer empty read that settles after delivery"
fn does_not_clear_remembered_pre_sighting_answer_on_pre_answer_empty_read() {
    let mut cards = CardWaits::new();
    let mut told: Vec<(String, bool)> = Vec::new();
    let roster = SimpleRoster::new(vec![pane(Some("codex"), AgentStatus::Working)]);
    let mut on_change = |id: &str, w: bool| told.push((id.to_string(), w));

    let mut plan = cards.begin_tick(&roster, |_| true, |_| false, None, &mut on_change);
    let batch = cards
        .next_batch(&mut plan, &roster, |_| false)
        .expect("batch");
    cards.answer("t1", None, Some("asking:1"), Some(0), None);
    cards.finish_batch(
        batch,
        vec![CardRead::None],
        &roster,
        |_| false,
        &mut on_change,
    );

    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| card_asking(Some(WaitingKind::Question), "q1", "asking:1"),
        |id, w| told.push((id.to_string(), w)),
    );
    assert!(!cards.waiting("t1"));
    assert!(told.is_empty());
}

#[test]
// Original: "discards a remembered pre-sighting answer when the pane changes lifetime, and matches an in-flight wait for the same asking"
fn discards_remembered_pre_sighting_answer_on_lifetime_change_and_matches_in_flight_wait() {
    let mut seen: Vec<(String, bool)> = Vec::new();
    let mut cards = CardWaits::new();
    cards.answer("t1", None, Some("asking:1"), Some(0), None);
    let roster = SimpleRoster::with_lifetime(vec![pane(Some("codex"), AgentStatus::Working)], 1);
    cards.tick(
        &roster,
        |_| true,
        |_| false,
        None,
        |_, _| card_asking(Some(WaitingKind::Question), "q1", "asking:1"),
        |id, w| seen.push((id.to_string(), w)),
    );
    assert!(cards.waiting("t1"));
    assert_eq!(seen, vec![("t1".to_string(), true)]);

    let mut second = Harness::new(vec![
        card_asking(Some(WaitingKind::Question), "q1", "asking:5"),
        CardRead::None,
    ]);
    second.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(second.cards.waiting("t1"));
    second
        .cards
        .answer("t1", None, Some("asking:5"), Some(0), None);
    second.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(!second.cards.waiting("t1"));
    assert_eq!(
        second.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}

#[test]
// Original: "ends a stale wait without starting a new one when a distinct unread replacement card was already answered"
fn ends_stale_wait_without_starting_new_one_when_replacement_already_answered() {
    let mut h = Harness::new(vec![
        card_asking(Some(WaitingKind::Question), "q1", "asking:1"),
        card_asking(Some(WaitingKind::Permission), "p2", "asking:2"),
    ]);
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    let gen = h.cards.generation("t1");
    let began_asking = h.cards.asking_of("t1").map(str::to_string);
    h.cards.answer(
        "t1",
        gen,
        Some("asking:2"),
        Some(0),
        began_asking.as_deref(),
    );
    h.tick_all(vec![pane(Some("codex"), AgentStatus::Working)]);
    assert!(!h.cards.waiting("t1"));
    assert_eq!(
        h.told,
        vec![("t1".to_string(), true), ("t1".to_string(), false)]
    );
}
