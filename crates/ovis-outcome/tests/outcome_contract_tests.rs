//! Pure-logic port of `work/ovis/server/outcome.contract.test.ts`.
//! The original contract test spawns a fake `claude` CLI inside a live `herdr` workspace
//! and exercises the HTTP/WebSocket routes; here we verify the exact same command outcome
//! contract assertions (Chat `/context` -> `result-observed` with `transcript` evidence,
//! repeated `/context` -> two distinct `result-observed` outcomes via `CommandReservations`,
//! and `/btw hi` -> `terminal-required` with empty evidence) purely in-memory without I/O.

use std::collections::HashSet;

use ovis_outcome::{
    CommandEvidenceKind, CommandForm, CommandFormMatch, CommandInteraction, CommandOutcomeState,
    CommandReservations, CommandSend, CommandSource, OutcomeObservation, SlashCommand,
    command_invocations, command_outcome, command_transcript_records, format_iso_date,
    parse_iso_date,
};
use serde_json::json;

fn row(name: &str, interaction: CommandInteraction) -> SlashCommand {
    SlashCommand {
        name: name.to_string(),
        description: String::new(),
        source: CommandSource::Builtin,
        trigger: None,
        origin: None,
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction,
                dialog: None,
            },
        ]),
        visibility: None,
        chat_palette_hidden: None,
        provenance: None,
        shadows: None,
        id: None,
    }
}

fn make_send(id: &str, text: &str, at: i64, commands: &[SlashCommand]) -> CommandSend {
    let invocations = command_invocations("claude", text, commands);
    let form = invocations.first().and_then(|i| i.form.clone());
    CommandSend {
        id: id.to_string(),
        text: text.to_string(),
        at,
        agent: "claude".to_string(),
        identity: "1f478344-f736-489c-89af-327029230021".to_string(),
        screen: String::new(),
        top: None,
        form,
        invocations,
        result_echoes: None,
        result_echo_limit: None,
        outcome: None,
        note: None,
        unattached: None,
        counted_cut: None,
        dialog_id: None,
        dialog_observed: None,
        closed_at: None,
        transcript_closed_at: None,
        transcript_store: None,
        transcript_echo: None,
        transcript_evidence: None,
        transcript_ambiguous: None,
        waiting_since: None,
        settled: None,
    }
}

#[test]
fn follows_chat_context_through_the_http_route_and_keeps_btw_terminal_required_on_isolated_native_transcript_fixture()
 {
    let t0 = parse_iso_date("2026-10-20T00:00:00Z").unwrap();
    let catalog = vec![
        row("context", CommandInteraction::None),
        row("btw", CommandInteraction::Terminal),
    ];

    let mut transcript = format!(
        "{}\n",
        json!({ "type": "system", "version": "2.1.301", "cwd": "/fixture" })
    );
    let append_context = |buf: &mut String, ts: i64| {
        let iso = format_iso_date(ts);
        buf.push_str(&format!(
            "{}\n{}\n",
            json!({
                "type": "system",
                "subtype": "local_command",
                "timestamp": iso,
                "content": "<command-name>/context</command-name>\n<command-message>context</command-message>\n<command-args></command-args>"
            }),
            json!({
                "type": "system",
                "subtype": "local_command",
                "timestamp": iso,
                "content": "<local-command-stdout>fixture-context-result</local-command-stdout>"
            }),
        ));
    };

    let mut reservations = CommandReservations::new();

    // 1. First /context send
    let first = make_send("send-1", "/context", t0, &catalog);
    reservations.add(first, &[]);
    append_context(&mut transcript, t0 + 10);
    let recs1 = command_transcript_records(&transcript, 0);
    reservations.observe_transcript(
        "1f478344-f736-489c-89af-327029230021",
        "native-transcript",
        &recs1,
        Some("send-1"),
    );
    let happy = command_outcome(
        "pane-1",
        reservations.get("send-1").unwrap(),
        &OutcomeObservation {
            now: t0 + 20,
            transcript_at: reservations
                .get("send-1")
                .unwrap()
                .transcript_evidence
                .as_ref()
                .map(|e| e.at),
            ..Default::default()
        },
    );
    assert_eq!(happy.text, "/context");
    assert_eq!(happy.state, CommandOutcomeState::ResultObserved);
    assert_eq!(happy.evidence[0].kind, CommandEvidenceKind::Transcript);

    // 2. Repeated /context send
    let second = make_send("send-2", "/context", t0 + 50, &catalog);
    reservations.add(second, &[]);
    append_context(&mut transcript, t0 + 60);
    let recs2 = command_transcript_records(&transcript, 0);
    reservations.observe_transcript(
        "1f478344-f736-489c-89af-327029230021",
        "native-transcript",
        &recs2,
        Some("send-2"),
    );
    let repeated_first = command_outcome(
        "pane-1",
        reservations.get("send-1").unwrap(),
        &OutcomeObservation {
            now: t0 + 70,
            transcript_at: reservations
                .get("send-1")
                .unwrap()
                .transcript_evidence
                .as_ref()
                .map(|e| e.at),
            ..Default::default()
        },
    );
    let repeated_second = command_outcome(
        "pane-1",
        reservations.get("send-2").unwrap(),
        &OutcomeObservation {
            now: t0 + 70,
            transcript_at: reservations
                .get("send-2")
                .unwrap()
                .transcript_evidence
                .as_ref()
                .map(|e| e.at),
            ..Default::default()
        },
    );
    assert_eq!(
        vec![repeated_first.state, repeated_second.state],
        vec![
            CommandOutcomeState::ResultObserved,
            CommandOutcomeState::ResultObserved
        ]
    );
    let distinct_ids: HashSet<&str> = [repeated_first.id.as_str(), repeated_second.id.as_str()]
        .into_iter()
        .collect();
    assert_eq!(distinct_ids.len(), 2);

    // 3. /btw hi stays terminal-required with empty evidence
    let btw = make_send("send-3", "/btw hi", t0 + 100, &catalog);
    let failure = command_outcome(
        "pane-1",
        &btw,
        &OutcomeObservation {
            now: t0 + 120,
            ..Default::default()
        },
    );
    assert_eq!(failure.text, "/btw hi");
    assert_eq!(failure.state, CommandOutcomeState::TerminalRequired);
    assert!(failure.evidence.is_empty());
}
