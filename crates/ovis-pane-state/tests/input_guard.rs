use std::collections::{HashMap, HashSet};

use ovis_pane_state::input_guard::{
    is_mouse_report, is_terminal_reply, sighting_facts, typing_guards, AttachmentKind,
    CurrentSighting, SeenAttachment, SeenSighting,
};

fn attach(id: u64, process: u64, members: &[&str]) -> SeenAttachment<String> {
    SeenAttachment {
        id,
        clients: members.iter().map(|s| (*s).to_string()).collect(),
        ready: true,
        held: false,
        process,
        kind: AttachmentKind::Pty,
        cols: 80,
    }
}

fn typed_then(
    origin: Option<&SeenAttachment<String>>,
    current: Option<&SeenAttachment<String>>,
    client: &str,
) -> bool {
    let seen = SeenSighting {
        attachment: origin,
        process: origin.map(|a| a.process),
        claim: None::<u64>,
        member: origin.is_some(),
    };
    let now = CurrentSighting {
        attachment: current,
        claim: None::<u64>,
    };
    typing_guards::herdr_typing(&sighting_facts(&seen, &now, &client.to_string()))
}

#[test]
// Original: "typing taken with no attach is refused once someone attaches meanwhile"
fn typing_taken_with_no_attach_is_refused_once_someone_attaches_meanwhile() {
    assert!(typed_then(None, None, "a"));
    assert!(!typed_then(None, Some(&attach(1, 1, &["b"])), "a"));
    assert!(!typed_then(None, Some(&attach(2, 2, &["a"])), "a"));
}

#[test]
// Original: "a click or a wheel is told from typing, so a queued one keeps the attach input path"
fn click_or_wheel_is_told_from_typing() {
    assert!(is_mouse_report("\x1b[<0;5;3M"));
    assert!(is_mouse_report("\x1b[<0;5;3M\x1b[<0;5;3m"));
    assert!(is_mouse_report("\x1b[<65;120;40M"));
    assert!(is_mouse_report("\x1b[M #!"));
    assert!(is_mouse_report("\x1b[M\x60;;\x1b[M\x61;;"));
    for text in [
        "",
        "a",
        "\x1b[A",
        "\x1b[<0;5;3",
        "\x1b[<0;5;3Mx",
        "x\x1b[<0;5;3M",
        "\x1b[M #",
        "\x1b[1;5A",
    ] {
        assert!(!is_mouse_report(text), "unexpected match for {text:?}");
    }
}

#[test]
// Original: "the terminal's own answers are told from typing, so queued ones go to the attach that asked (#2816)"
fn terminals_own_answers_are_told_from_typing() {
    assert!(is_terminal_reply("\x1b[I"));
    assert!(is_terminal_reply("\x1b[O"));
    assert!(is_terminal_reply("\x1b]11;rgb:1818/1616/1313\x07"));
    assert!(is_terminal_reply("\x1b[6;17;8t"));
    assert!(is_terminal_reply(
        "\x1b[I\x1b]10;rgb:d8d8/d0d0/c3c3\x1b\\\x1b]12;rgb:f0f0/a8a8/3030\x1b\\\x1b[?1;2c"
    ));
    for text in [
        "",
        "I",
        "\x1b[A",
        "\x1b[1;2A",
        "\x1bOB",
        "\x1b]11;?\x1b\\",
        "\x1b[Ix",
        "x\x1b[I",
        "\x1b]13;rgb:0/0/0\x07",
        "\x1b]11;hello\rworld\x07",
    ] {
        assert!(!is_terminal_reply(text), "unexpected match for {text:?}");
    }
}

#[test]
// Original: "typing taken into an attach goes only into that attach, while it still has the typist"
fn typing_taken_into_attach_goes_only_into_that_attach_while_it_has_typist() {
    let mut origin = attach(1, 1, &["a"]);
    assert!(typed_then(Some(&origin), Some(&origin), "a"));
    assert!(!typed_then(Some(&origin), None, "a"));
    assert!(!typed_then(Some(&origin), Some(&attach(2, 2, &["a"])), "a"));
    origin.clients.remove("a");
    assert!(!typed_then(Some(&origin), Some(&origin), "a"));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NowChoice {
    None,
    Seen,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaimNow {
    None,
    Same,
    Other,
}

fn original_same_attachment(
    origin: Option<&SeenAttachment<u64>>,
    current: Option<&SeenAttachment<u64>>,
    client: u64,
) -> bool {
    match origin {
        Some(o) => current.is_some_and(|c| c.id == o.id) && o.clients.contains(&client),
        None => current.is_none(),
    }
}

fn run_scenarios(
    mut f: impl FnMut(
        &str,
        &HashMap<String, SeenAttachment<u64>>,
        u64,
        &HashMap<String, u64>,
        Option<&SeenAttachment<u64>>,
        Option<&SeenAttachment<u64>>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        ovis_pane_state::input_guard::SightingFacts,
    ),
) {
    let states = [None, Some(false), Some(true)];
    let pane_id = "w1:p1".to_string();
    for seen_one in [false, true] {
        let member_then_vals: &[bool] = if seen_one { &[false, true] } else { &[false] };
        let now_vals: &[NowChoice] = if seen_one {
            &[NowChoice::None, NowChoice::Seen, NowChoice::Other]
        } else {
            &[NowChoice::None, NowChoice::Other]
        };
        for &member_then in member_then_vals {
            for &now in now_vals {
                for member_now in [false, true] {
                    for replaced in [false, true] {
                        for ready in [false, true] {
                            for held in states {
                                let other_held_vals: &[Option<bool>] = if now == NowChoice::Other {
                                    &states
                                } else {
                                    &[None]
                                };
                                let other_member_vals: &[bool] = if now == NowChoice::Other {
                                    &[false, true]
                                } else {
                                    &[false]
                                };
                                for &other_held in other_held_vals {
                                    for &other_member in other_member_vals {
                                        for claim_then in [None, Some(100u64)] {
                                            let claim_now_vals: &[ClaimNow] = if claim_then
                                                .is_some()
                                            {
                                                &[ClaimNow::None, ClaimNow::Same, ClaimNow::Other]
                                            } else {
                                                &[ClaimNow::None, ClaimNow::Other]
                                            };
                                            for &claim_now in claim_now_vals {
                                                let client = 1u64;
                                                let mut client_attached: HashMap<String, u64> =
                                                    HashMap::new();
                                                let mut seen = if seen_one {
                                                    let mut clients = HashSet::new();
                                                    if member_then {
                                                        clients.insert(client);
                                                    }
                                                    Some(SeenAttachment {
                                                        id: 10,
                                                        clients,
                                                        ready: true,
                                                        held: false,
                                                        process: 20,
                                                        kind: AttachmentKind::Pty,
                                                        cols: 80,
                                                    })
                                                } else {
                                                    None
                                                };
                                                let origin_was_member = seen
                                                    .as_ref()
                                                    .is_some_and(|s| s.clients.contains(&client));
                                                let attachment_pty =
                                                    seen.as_ref().map(|s| s.process);
                                                let pty = if origin_was_member {
                                                    attachment_pty
                                                } else {
                                                    None
                                                };
                                                if let Some(ref mut s) = seen {
                                                    s.clients = if member_now {
                                                        HashSet::from([client])
                                                    } else {
                                                        HashSet::new()
                                                    };
                                                    s.ready = ready;
                                                    s.held = held.unwrap_or(false);
                                                    if replaced {
                                                        s.process = 21;
                                                    }
                                                }
                                                let other = SeenAttachment {
                                                    id: 11,
                                                    clients: if other_member {
                                                        HashSet::from([client])
                                                    } else {
                                                        HashSet::new()
                                                    },
                                                    ready: true,
                                                    held: other_held.unwrap_or(false),
                                                    process: 30,
                                                    kind: AttachmentKind::Pty,
                                                    cols: 80,
                                                };
                                                let current = match now {
                                                    NowChoice::Seen => seen.clone(),
                                                    NowChoice::Other => Some(other),
                                                    NowChoice::None => None,
                                                };
                                                let mut attachments = HashMap::new();
                                                if let Some(c) = current {
                                                    attachments.insert(pane_id.clone(), c);
                                                }
                                                let claimed = match claim_now {
                                                    ClaimNow::Same => claim_then,
                                                    ClaimNow::Other => Some(101),
                                                    ClaimNow::None => None,
                                                };
                                                if let Some(c) = claimed {
                                                    client_attached.insert(pane_id.clone(), c);
                                                }
                                                let origin_ref = if origin_was_member {
                                                    seen.as_ref()
                                                } else {
                                                    None
                                                };
                                                let facts = sighting_facts(
                                                    &SeenSighting {
                                                        attachment: seen.as_ref(),
                                                        process: attachment_pty,
                                                        claim: claim_then,
                                                        member: origin_was_member,
                                                    },
                                                    &CurrentSighting {
                                                        attachment: attachments.get(&pane_id),
                                                        claim: client_attached
                                                            .get(&pane_id)
                                                            .copied(),
                                                    },
                                                    &client,
                                                );
                                                f(
                                                    &pane_id,
                                                    &attachments,
                                                    client,
                                                    &client_attached,
                                                    seen.as_ref(),
                                                    origin_ref,
                                                    pty,
                                                    attachment_pty,
                                                    claim_then,
                                                    facts,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
// Original: "each typing guard answers every state as the check it replaced"
fn each_typing_guard_answers_every_state_as_the_check_it_replaced() {
    let mut checked = 0usize;
    run_scenarios(
        |pane_id,
         attachments,
         client,
         client_attached,
         seen_attachment,
         origin,
         pty,
         attachment_pty,
         claim,
         facts| {
            let current = attachments.get(pane_id);
            let current_claim = client_attached.get(pane_id).copied();

            let herdr_oracle =
                current_claim == claim && original_same_attachment(origin, current, client);
            assert_eq!(typing_guards::herdr_typing(&facts), herdr_oracle);
            checked += 1;

            let herdr_turn_oracle =
                current_claim != claim || !original_same_attachment(origin, current, client);
            assert_eq!(!typing_guards::herdr_typing(&facts), herdr_turn_oracle);
            checked += 1;

            let keys_oracle = !current.is_some_and(|c| c.held)
                && match origin {
                    None => true,
                    Some(o) => {
                        current.is_some_and(|c| c.id == o.id)
                            && Some(o.process) == pty
                            && o.ready
                            && current_claim == claim
                            && o.clients.contains(&client)
                    }
                };
            assert_eq!(typing_guards::keys(&facts), keys_oracle);
            checked += 1;

            if let (Some(attachment), Some(_)) = (seen_attachment, origin) {
                let queued_oracle = current.is_some_and(|c| c.id == attachment.id)
                    && Some(attachment.process) == attachment_pty
                    && current_claim == claim
                    && attachment.clients.contains(&client)
                    && attachment.ready
                    && !attachment.held;
                assert_eq!(typing_guards::queued_typing(&facts), queued_oracle);
                checked += 1;

                assert_eq!(!typing_guards::queued_typing(&facts), !queued_oracle);
                checked += 1;

                let secret_oracle = current.is_some_and(|c| c.id == attachment.id)
                    && Some(attachment.process) == attachment_pty
                    && current_claim == claim
                    && attachment.clients.contains(&client);
                assert_eq!(typing_guards::mirror_secret(&facts), secret_oracle);
                checked += 1;
            }

            if let Some(lease_att) = seen_attachment {
                assert_eq!(facts.current_held, current.is_some_and(|c| c.held));
                checked += 1;
                if !current.is_some_and(|c| c.held) {
                    let lease_oracle = current.is_some_and(|att| {
                        att.id == lease_att.id
                            && Some(att.process) == attachment_pty
                            && client_attached.contains_key(pane_id)
                            && att.clients.contains(&client)
                            && att.ready
                    });
                    assert_eq!(typing_guards::pending_lease(&facts), lease_oracle);
                    checked += 1;
                }
            }
        },
    );
    assert!(checked > 10_000, "checked={checked}");
}

#[test]
// Original: "each fact is the expression it stands for in the input paths' ordered checks"
fn each_fact_is_the_expression_it_stands_for() {
    run_scenarios(
        |pane_id,
         attachments,
         client,
         client_attached,
         seen_attachment,
         origin,
         _pty,
         attachment_pty,
         claim,
         facts| {
            let current = attachments.get(pane_id);
            assert_eq!(facts.attached, current.is_some());
            assert_eq!(facts.origin, origin.is_some());
            assert_eq!(
                facts.same_attachment,
                current.map(|c| c.id) == seen_attachment.map(|s| s.id)
            );
            if let Some(att) = seen_attachment {
                assert_eq!(facts.same_pty, Some(att.process) == attachment_pty);
            }
            assert_eq!(
                facts.same_claim,
                client_attached.get(pane_id).copied() == claim
            );
            assert_eq!(facts.claimed, client_attached.contains_key(pane_id));
            assert_eq!(
                facts.member,
                seen_attachment.is_some_and(|a| a.clients.contains(&client))
            );
            assert_eq!(facts.ready, seen_attachment.is_some_and(|a| a.ready));
            assert_eq!(facts.held, seen_attachment.is_some_and(|a| a.held));
            assert_eq!(facts.current_held, current.is_some_and(|a| a.held));
        },
    );
}

#[test]
// Original: "a sighting with no attachment is no origin, and a mirrored one says so with its grid"
fn sighting_with_no_attachment_is_no_origin_and_mirrored_one_says_so_with_grid() {
    let none = sighting_facts::<String, u64, u64, u64>(
        &SeenSighting {
            attachment: None,
            process: None,
            claim: None,
            member: false,
        },
        &CurrentSighting {
            attachment: None,
            claim: None,
        },
        &"a".to_string(),
    );
    assert!(!none.attached);
    assert!(!none.origin);
    assert!(none.same_attachment);
    assert!(!none.member);
    assert!(!none.ready);
    assert!(!none.mirror);
    assert_eq!(none.cols, None);
    assert!(typing_guards::herdr_typing(&none));

    let mut mirror = SeenAttachment {
        id: 1,
        clients: HashSet::from(["a".to_string()]),
        ready: true,
        held: false,
        process: 1,
        kind: AttachmentKind::Mirror,
        cols: 120,
    };
    let seen = sighting_facts(
        &SeenSighting {
            attachment: Some(&mirror),
            process: Some(mirror.process),
            claim: None::<u64>,
            member: true,
        },
        &CurrentSighting {
            attachment: Some(&mirror),
            claim: None::<u64>,
        },
        &"a".to_string(),
    );
    assert!(seen.mirror);
    assert_eq!(seen.cols, Some(120));

    mirror.cols = 90;
    let updated = sighting_facts(
        &SeenSighting {
            attachment: Some(&mirror),
            process: Some(mirror.process),
            claim: None::<u64>,
            member: true,
        },
        &CurrentSighting {
            attachment: Some(&mirror),
            claim: None::<u64>,
        },
        &"a".to_string(),
    );
    assert_eq!(updated.cols, Some(90));
}
