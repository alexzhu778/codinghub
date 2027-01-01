use std::collections::HashMap;

use ovis_core_composer_input::{
    AcpChildView, CapturedSighting, ClientId, ClientSnapshot, InputFrame, InputLane,
    InputLaneConfig, InputLaneHost, InsertFrame, KeysFrame, MAX_WAITING_KEYS, OutgoingFrame,
    PtyKind, SecretFrame, SightingId, create_input_lane,
};
use ovis_core_connections::connections::ClientRole;
use ovis_herdr_client::HerdrError;
use ovis_pane_state::input_guard::SightingFacts;

const PHONE: ClientId = 1;
const OTHER: ClientId = 2;

struct FakeInputHost {
    now: u64,
    clients: HashMap<ClientId, ClientSnapshot>,
    told: HashMap<ClientId, Vec<OutgoingFrame>>,
    typed: Vec<String>,
    facts: SightingFacts,
    pty_kind: PtyKind,
    next_sighting: SightingId,
    agent_for_pane: Option<String>,
    acp_child: Option<AcpChildView>,
    acp_holds: Vec<(u64, String)>,
    screen: String,
    terminal_attach: bool,
    terminal_attach_known: Option<bool>,
}

impl FakeInputHost {
    fn new(ready: bool, pty_kind: PtyKind) -> Self {
        let mut clients = HashMap::new();
        for id in [PHONE, OTHER] {
            clients.insert(
                id,
                ClientSnapshot {
                    connected: true,
                    closing: false,
                    mode: ClientRole::Interact,
                    roles: 1,
                },
            );
        }
        Self {
            now: 1000,
            clients,
            told: HashMap::new(),
            typed: Vec::new(),
            facts: SightingFacts {
                attached: true,
                origin: true,
                same_attachment: true,
                same_pty: true,
                same_claim: true,
                claimed: true,
                member: true,
                ready,
                held: false,
                current_held: false,
                mirror: false,
                cols: Some(80),
            },
            pty_kind,
            next_sighting: 1,
            agent_for_pane: None,
            acp_child: None,
            acp_holds: Vec::new(),
            screen: String::new(),
            terminal_attach: false,
            terminal_attach_known: Some(true),
        }
    }

    fn input_results(&self, client: ClientId) -> Vec<&OutgoingFrame> {
        self.told
            .get(&client)
            .map(|v| {
                v.iter()
                    .filter(|f| matches!(f, OutgoingFrame::InputResult { .. }))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl InputLaneHost for FakeInputHost {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now += ms;
    }

    fn client_snapshot(&self, client: ClientId) -> ClientSnapshot {
        self.clients
            .get(&client)
            .copied()
            .unwrap_or(ClientSnapshot {
                connected: false,
                closing: true,
                mode: ClientRole::Observe,
                roles: 0,
            })
    }

    fn send(&mut self, client: ClientId, frame: OutgoingFrame) {
        self.told.entry(client).or_default().push(frame);
    }

    fn sight(&mut self, _client: ClientId, _pane_id: &str) -> CapturedSighting {
        let id = self.next_sighting;
        self.next_sighting += 1;
        CapturedSighting {
            id,
            origin_id: Some(1),
            pty_id: Some(1),
            claim_id: Some(1),
            pty_kind: self.pty_kind,
        }
    }

    fn sighting_facts(&self, _sighting_id: SightingId) -> SightingFacts {
        self.facts
    }

    fn sighting_pty_kind(&self, _sighting_id: SightingId) -> PtyKind {
        self.pty_kind
    }

    fn sighting_write(&mut self, _sighting_id: SightingId, data: &str, _automatic: bool) -> bool {
        self.typed.push(format!("pty {data}"));
        true
    }

    fn poke(&mut self, _pane_id: &str) {}

    fn terminal_attach(&mut self) -> bool {
        self.terminal_attach
    }

    fn terminal_attach_known(&self) -> Option<bool> {
        self.terminal_attach_known
    }

    fn pane_agent_of(&mut self, _pane_id: &str) -> Option<String> {
        self.agent_for_pane.clone()
    }

    fn may_type(&self, client: ClientId) -> bool {
        self.client_snapshot(client).mode == ClientRole::Interact
    }

    fn authorize_socket(&mut self, _client: ClientId) -> Result<(), HerdrError> {
        Ok(())
    }

    fn pane_read_detection(&mut self, _pane_id: &str) -> Result<String, HerdrError> {
        Ok(self.screen.clone())
    }

    fn pane_send_text(
        &mut self,
        _pane_id: &str,
        text: &str,
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError> {
        if let Some(g) = guard
            && !g()
        {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.typed.push(format!("text {text}"));
        Ok(())
    }

    fn pane_send_keys(
        &mut self,
        _pane_id: &str,
        keys: &[String],
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError> {
        if let Some(g) = guard
            && !g()
        {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.typed.push(format!("keys {}", keys.join(",")));
        Ok(())
    }

    fn acp_for_pane(&self, pane_id: &str) -> Option<AcpChildView> {
        if pane_id == "t1" {
            self.acp_child.clone()
        } else {
            None
        }
    }

    fn acp_hold(&mut self, child_id: u64, session_id: &str) -> Result<(), HerdrError> {
        self.acp_holds.push((child_id, session_id.to_owned()));
        Ok(())
    }
}

fn lane() -> InputLane {
    create_input_lane(InputLaneConfig {
        typed_settle_ms: 200,
        key_settle_ms: 50,
    })
}

fn input_msg(pane: &str, text: &str, id: Option<i64>) -> InputFrame {
    InputFrame {
        pane_id: pane.to_owned(),
        text: text.to_owned(),
        id,
        stop: false,
        automatic: false,
    }
}

#[test]
fn brackets_windows_agent_multiline_paste_before_following_enter() {
    let pane = "w:p1";
    let mut host = FakeInputHost::new(true, PtyKind::WindowsControl);
    host.agent_for_pane = Some("omp".to_owned());
    let mut l = lane();
    l.hold_barrier(pane);
    l.handle_input(PHONE, input_msg(pane, "first\rsecond", Some(1)), &mut host);
    l.handle_input(PHONE, input_msg(pane, "\r", Some(2)), &mut host);
    l.release_barrier(pane, &mut host);
    assert_eq!(
        host.typed,
        vec!["pty \x1b[200~first\rsecond\x1b[201~", "pty \r"]
    );
    assert_eq!(
        host.input_results(PHONE),
        vec![
            &OutgoingFrame::InputResult {
                id: 1,
                pane_id: pane.to_owned(),
                ok: true,
                code: None
            },
            &OutgoingFrame::InputResult {
                id: 2,
                pane_id: pane.to_owned(),
                ok: true,
                code: None
            },
        ]
    );
}

#[test]
fn counts_windows_keystroke_queued_behind_send_but_not_mouse_report() {
    let pane = "w:p1";
    let mut host = FakeInputHost::new(true, PtyKind::WindowsControl);
    let mut l = lane();
    l.hold_barrier(pane);
    l.handle_input(PHONE, input_msg(pane, "a", Some(1)), &mut host);
    l.handle_input(PHONE, input_msg(pane, "\x1b[<0;10;5M", None), &mut host);
    let before = l.typed_into(pane);
    l.release_barrier(pane, &mut host);
    assert_eq!(
        host.input_results(PHONE),
        vec![&OutgoingFrame::InputResult {
            id: 1,
            pane_id: pane.to_owned(),
            ok: true,
            code: None
        }]
    );
    assert_eq!(l.typed_into(pane) - before, 1);
}

#[test]
fn stop_cancels_running_acp_turn_instead_of_typing() {
    let mut host = FakeInputHost::new(true, PtyKind::Generic);
    host.acp_child = Some(AcpChildView {
        child_id: 9,
        session: Some("sess-acp".to_owned()),
        terminal_ready: false,
        connected: true,
    });
    let mut l = lane();
    l.handle_input(
        PHONE,
        InputFrame {
            pane_id: "t1".to_owned(),
            text: "\x1b".to_owned(),
            id: Some(1),
            stop: true,
            automatic: false,
        },
        &mut host,
    );
    assert_eq!(host.acp_holds, vec![(9, "sess-acp".to_owned())]);
    assert!(host.typed.is_empty());
    assert_eq!(
        host.input_results(PHONE),
        vec![&OutgoingFrame::InputResult {
            id: 1,
            pane_id: "t1".to_owned(),
            ok: true,
            code: None
        }]
    );
}

#[test]
fn sends_stop_keys_to_tui_while_acp_child_is_terminal_ready() {
    let mut host = FakeInputHost::new(true, PtyKind::Generic);
    host.acp_child = Some(AcpChildView {
        child_id: 9,
        session: Some("s1".to_owned()),
        terminal_ready: true,
        connected: true,
    });
    let mut l = lane();
    l.handle_input(
        PHONE,
        InputFrame {
            pane_id: "t1".to_owned(),
            text: "\x03".to_owned(),
            id: Some(1),
            stop: true,
            automatic: false,
        },
        &mut host,
    );
    l.handle_input(
        PHONE,
        InputFrame {
            pane_id: "t1".to_owned(),
            text: "\x1b".to_owned(),
            id: Some(2),
            stop: true,
            automatic: false,
        },
        &mut host,
    );
    l.handle_keys(
        PHONE,
        KeysFrame {
            pane_id: "t1".to_owned(),
            keys: vec!["right".to_owned()],
        },
        &mut host,
    );
    assert_eq!(host.typed, vec!["pty \x03", "text \x1b", "keys right"]);
    assert!(host.acp_holds.is_empty());
    assert_eq!(host.input_results(PHONE).len(), 2);
}

#[test]
fn counts_person_typed_and_evicts_lru_beyond_256() {
    let mut host = FakeInputHost::new(true, PtyKind::Generic);
    let mut l = lane();
    assert_eq!(l.typed_into("w:p1"), 0);
    l.handle_input(PHONE, input_msg("w:p1", "a", None), &mut host);
    assert_eq!(l.typed_into("w:p1"), 1);
    l.handle_input(
        PHONE,
        InputFrame {
            pane_id: "w:p1".to_owned(),
            text: "\x1b[12;40R".to_owned(),
            id: None,
            stop: false,
            automatic: true,
        },
        &mut host,
    );
    l.handle_input(PHONE, input_msg("w:p1", "\x1b[<0;10;5M", None), &mut host);
    assert_eq!(l.typed_into("w:p1"), 1);

    l.hold_barrier("w:p1");
    l.handle_keys(
        PHONE,
        KeysFrame {
            pane_id: "w:p1".to_owned(),
            keys: vec!["left".to_owned()],
        },
        &mut host,
    );
    l.handle_input(PHONE, input_msg("w:p1", "b", None), &mut host);
    l.handle_keys(
        OTHER,
        KeysFrame {
            pane_id: "w:p1".to_owned(),
            keys: vec!["right".to_owned()],
        },
        &mut host,
    );
    l.release_barrier("w:p1", &mut host);
    assert_eq!(
        host.typed,
        vec![
            "pty a",
            "pty \x1b[12;40R",
            "pty \x1b[<0;10;5M",
            "keys left",
            "text b",
            "keys right",
        ]
    );
    assert_eq!(l.typed_into("w:p1"), 4);
    assert_eq!(l.typed_into("w:p2"), 0);
    l.person_typed("w:p1", &mut host);
    assert_eq!((l.typed_into("w:p1"), l.typed_into("w:p2")), (5, 0));

    for pane in 0..255 {
        l.handle_input(
            PHONE,
            input_msg(&format!("other:p{pane}"), "a", None),
            &mut host,
        );
    }
    l.handle_input(PHONE, input_msg("w:p1", "a", None), &mut host);
    l.handle_input(PHONE, input_msg("other:p255", "a", None), &mut host);
    assert_eq!((l.typed_into("w:p1"), l.typed_into("other:p0")), (6, 0));
}

#[test]
fn answers_queued_typing_once_typed_and_drops_disconnected_client() {
    for disconnect in [false, true] {
        let mut host = FakeInputHost::new(true, PtyKind::Generic);
        let mut l = lane();
        l.hold_barrier("w:p1");
        l.handle_keys(
            PHONE,
            KeysFrame {
                pane_id: "w:p1".to_owned(),
                keys: vec!["left".to_owned()],
            },
            &mut host,
        );
        l.handle_input(PHONE, input_msg("w:p1", "echo hi", Some(7)), &mut host);
        // Let the first queued keys("left") run while PHONE is still connected,
        // mirroring the TS test where keyStarted resolves before clients.delete(phone).
        l.step_pane("w:p1", &mut host);
        assert!(host.input_results(PHONE).is_empty());
        if disconnect {
            host.clients.remove(&PHONE);
        }
        l.handle_keys(
            OTHER,
            KeysFrame {
                pane_id: "w:p1".to_owned(),
                keys: vec!["right".to_owned()],
            },
            &mut host,
        );
        l.release_barrier("w:p1", &mut host);
        if disconnect {
            assert_eq!(host.typed, vec!["keys left", "keys right"]);
            assert!(host.input_results(PHONE).is_empty());
        } else {
            assert_eq!(host.typed, vec!["keys left", "text echo hi", "keys right"]);
            assert_eq!(
                host.input_results(PHONE),
                vec![&OutgoingFrame::InputResult {
                    id: 7,
                    pane_id: "w:p1".to_owned(),
                    ok: true,
                    code: None
                }]
            );
        }
    }
}

#[test]
fn routes_queued_cursor_key_to_core_attach_or_herdr() {
    for (pty_kind, expected_arrow) in [
        (PtyKind::CoreAttach { mode_current: true }, "pty \x1b[A"),
        (PtyKind::Generic, "text \x1b[A"),
    ] {
        let mut host = FakeInputHost::new(true, pty_kind);
        let mut l = lane();
        l.hold_barrier("w:p1");
        l.handle_keys(
            PHONE,
            KeysFrame {
                pane_id: "w:p1".to_owned(),
                keys: vec!["left".to_owned()],
            },
            &mut host,
        );
        l.handle_input(PHONE, input_msg("w:p1", "\x1b[A", Some(3)), &mut host);
        l.handle_keys(
            OTHER,
            KeysFrame {
                pane_id: "w:p1".to_owned(),
                keys: vec!["right".to_owned()],
            },
            &mut host,
        );
        l.release_barrier("w:p1", &mut host);
        assert_eq!(host.typed, vec!["keys left", expected_arrow, "keys right"]);
        assert_eq!(
            host.input_results(PHONE),
            vec![&OutgoingFrame::InputResult {
                id: 3,
                pane_id: "w:p1".to_owned(),
                ok: true,
                code: None
            }]
        );
        assert_eq!(l.typed_into("w:p1"), 3);
    }
}

#[test]
fn sends_lone_cursor_key_as_named_key_when_core_attach_paused() {
    for (paused, expected) in [
        (true, vec!["pty a", "keys up", "text b", "keys right"]),
        (false, vec!["pty a", "pty \x1bOA", "pty b", "keys right"]),
    ] {
        let mut host = FakeInputHost::new(
            true,
            PtyKind::CoreAttach {
                mode_current: !paused,
            },
        );
        let mut l = lane();
        l.handle_input(PHONE, input_msg("w:p1", "a", None), &mut host);
        if paused {
            l.hold_barrier("w:p1");
        }
        l.handle_input(PHONE, input_msg("w:p1", "\x1bOA", Some(4)), &mut host);
        l.handle_input(PHONE, input_msg("w:p1", "b", None), &mut host);
        l.handle_keys(
            OTHER,
            KeysFrame {
                pane_id: "w:p1".to_owned(),
                keys: vec!["right".to_owned()],
            },
            &mut host,
        );
        if paused {
            l.release_barrier("w:p1", &mut host);
        }
        assert_eq!(host.typed, expected, "paused={paused}");
        assert_eq!(
            host.input_results(PHONE),
            vec![&OutgoingFrame::InputResult {
                id: 4,
                pane_id: "w:p1".to_owned(),
                ok: true,
                code: None
            }]
        );
        assert_eq!(l.typed_into("w:p1"), 4);
    }
}

#[test]
fn answers_direct_pty_typing_refusals_and_omits_receipt_without_id() {
    let mut host = FakeInputHost::new(true, PtyKind::Generic);
    let mut l = lane();
    l.handle_input(PHONE, input_msg("w:p1", "a", Some(1)), &mut host);
    l.handle_input(PHONE, input_msg("w:p1", "b", None), &mut host);
    assert_eq!(host.typed, vec!["pty a", "pty b"]);
    assert_eq!(
        host.input_results(PHONE),
        vec![&OutgoingFrame::InputResult {
            id: 1,
            pane_id: "w:p1".to_owned(),
            ok: true,
            code: None
        }]
    );

    let mut not_ready = FakeInputHost::new(false, PtyKind::Generic);
    let mut l2 = lane();
    l2.handle_input(PHONE, input_msg("w:p1", "a", Some(2)), &mut not_ready);
    assert!(not_ready.typed.is_empty());
    assert_eq!(
        not_ready.input_results(PHONE),
        vec![&OutgoingFrame::InputResult {
            id: 2,
            pane_id: "w:p1".to_owned(),
            ok: false,
            code: Some("input_not_ready".to_owned())
        }]
    );
}

#[test]
fn secret_and_insert_and_key_coalescing_enforced() {
    let mut host = FakeInputHost::new(true, PtyKind::Generic);
    host.screen = "Password:".to_owned();
    let mut l = lane();

    // Secret succeeds when screen matches prompt
    l.handle_secret(
        PHONE,
        SecretFrame {
            id: Some(10),
            pane_id: "w:p1".to_owned(),
            prompt: "Password:".to_owned(),
            secret: "hunter2".to_owned(),
        },
        &mut host,
    );
    assert_eq!(host.typed, vec!["pty hunter2\r"]);
    assert!(host.told[&PHONE].contains(&OutgoingFrame::SecretResult {
        id: Some(10),
        pane_id: "w:p1".to_owned(),
        ok: true,
        code: None
    }));

    // Insert refuses when screen shows a password prompt
    l.handle_insert(
        PHONE,
        InsertFrame {
            id: Some(11),
            pane_id: "w:p1".to_owned(),
            text: "echo hi".to_owned(),
        },
        &mut host,
    );
    assert!(host.told[&PHONE].iter().any(|f| matches!(
        f,
        OutgoingFrame::InsertResult {
            id: 11,
            ok: false,
            code: Some(c),
            ..
        } if c == "secret_prompt"
    )));

    // Insert succeeds on normal prompt
    host.screen = "user@host:~$ ".to_owned();
    l.handle_insert(
        PHONE,
        InsertFrame {
            id: Some(12),
            pane_id: "w:p1".to_owned(),
            text: "echo hi".to_owned(),
        },
        &mut host,
    );
    assert!(host.told[&PHONE].contains(&OutgoingFrame::InsertResult {
        id: 12,
        pane_id: "w:p1".to_owned(),
        ok: true,
        code: None,
        message: None
    }));

    // Key coalescing cap (MAX_WAITING_KEYS = 256)
    l.hold_barrier("w:p2");
    l.handle_keys(
        PHONE,
        KeysFrame {
            pane_id: "w:p2".to_owned(),
            keys: vec!["Up".to_owned(); MAX_WAITING_KEYS],
        },
        &mut host,
    );
    l.handle_keys(
        PHONE,
        KeysFrame {
            pane_id: "w:p2".to_owned(),
            keys: vec!["Down".to_owned()],
        },
        &mut host,
    );
    assert!(host.told[&PHONE].iter().any(|f| matches!(
        f,
        OutgoingFrame::Error { code, pane_id: Some(p), .. } if code == "input_failed" && p == "w:p2"
    )));
}
