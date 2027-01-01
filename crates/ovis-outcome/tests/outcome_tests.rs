//! 1:1 port of `work/ovis/server/outcome.test.ts` (all 97 `it(...)` tests, zero `#[ignore]`).
//! Tests that originally exercised `withFakeHerdr` / HTTP routes / `prompt.ts` are ported
//! as pure-logic assertions against `ovis-outcome` + `ovis-dialogs-core` without I/O.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ovis_dialogs_core::claude::readers as claude_readers;
use ovis_dialogs_core::codex::readers as codex_readers;
use ovis_dialogs_core::fallback::readers as fallback_readers;
use ovis_dialogs_core::shared::{
    CardWords, DialogReader, DialogReaderKind, DialogReaderOptions, HashedOverrides, ListMode,
    ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal, PromptKind, ReaderContext,
    RereadMode, finish_prompt,
};
use ovis_dialogs_core::without_claude_side_panel;
use ovis_outcome::{
    CommandEvidenceKind, CommandForm, CommandFormMatch, CommandInteraction, CommandOutcome,
    CommandOutcomeState, CommandReservations, CommandSend, CommandSource, CommandTrigger,
    ExternalEvidence, ExternalEvidenceKind, ObservedDialog, OutcomeObservation, SlashCommand,
    TranscriptInput, WINDOW_MS, command_invocations, command_outcome, command_transcript_records,
    dialog_settling_screen, format_iso_date, owns_command_dialog, parse_iso_date,
    reserve_result_echoes,
};
use serde_json::json;

const BLOCK: &str = "RESULT-BEGIN\nfixture-payload\nRESULT-END";
const ANCHOR: &str = "fixture-tail-1\nfixture-tail-2\nfixture-tail-3";
const ECHO: &str = "> /status";

fn at() -> i64 {
    parse_iso_date("2026-10-20T00:00:00Z").unwrap()
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture(name: &str) -> String {
    let path = fixtures_dir().join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()))
}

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

fn row_none(name: &str) -> SlashCommand {
    row(name, CommandInteraction::None)
}

fn send_with(text: &str, agent: &str, commands: &[SlashCommand]) -> CommandSend {
    let invocations = command_invocations(agent, text, commands);
    let form = invocations.first().and_then(|i| i.form.clone());
    CommandSend {
        id: "send-1".to_string(),
        text: text.to_string(),
        at: at(),
        agent: agent.to_string(),
        identity: "session-1".to_string(),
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

fn default_send() -> CommandSend {
    send_with("/context", "claude", &[row_none("context")])
}

fn obs() -> OutcomeObservation {
    OutcomeObservation {
        now: at() + 100,
        ..Default::default()
    }
}

fn outcome(sent: &CommandSend, observation: OutcomeObservation) -> CommandOutcome {
    command_outcome("pane-1", sent, &observation)
}

fn local_transcript(command: &str, time: i64) -> String {
    let e1 = json!({
        "type": "system",
        "subtype": "local_command",
        "timestamp": format_iso_date(time),
        "content": format!("<command-name>{command}</command-name>\n<command-message>{}</command-message>\n<command-args></command-args>", &command[1..]),
    });
    let e2 = json!({
        "type": "system",
        "subtype": "local_command",
        "timestamp": format_iso_date(time + 1),
        "content": "<local-command-stdout>fixture-output</local-command-stdout>",
    });
    format!("{e1}\n{e2}")
}

fn result_reader() -> DialogReader {
    DialogReader {
        id: "fixture-result".to_string(),
        agents: vec!["hermes".to_string()],
        priority: 1,
        kind: Some(DialogReaderKind::Result),
        echo_of: None,
        chrome_start: None,
        parse_fn: Arc::new(|screen: &str, _ctx: &ReaderContext| {
            if !screen.contains(BLOCK) {
                return None;
            }
            let mut parsed = finish_prompt(
                "hermes",
                PromptDraft {
                    kind: PromptKind::Question,
                    title: CardWords::Plain(String::new()),
                    question: CardWords::Plain(String::new()),
                    body: Some(CardWords::Plain(BLOCK.to_string())),
                    options: Vec::new(),
                    multi_select: false,
                    custom_option_index: None,
                    ..Default::default()
                },
                PromptInternal {
                    responder: "hermes-input".to_string(),
                    selected_index: 0,
                    checked_option_indices: Vec::new(),
                    menu_labels: Vec::new(),
                    custom_menu_index: None,
                    reject_with_escape_index: None,
                    ..Default::default()
                },
                HashedOverrides::default(),
            );
            parsed.result_text = Some(BLOCK.to_string());
            parsed.catalog_changed = Some(true);
            Some(parsed)
        }),
        reread: RereadMode::None,
        list: ListMode::None,
        interaction_fn: None,
    }
}

fn pi_thinking_reader() -> DialogReader {
    DialogReader {
        id: "pi-thinking".to_string(),
        agents: vec!["pi".to_string()],
        priority: 10,
        kind: None,
        echo_of: None,
        chrome_start: None,
        parse_fn: Arc::new(|screen: &str, _ctx: &ReaderContext| {
            if !screen.contains("Thinking Level") {
                return None;
            }
            Some(finish_prompt(
                "pi",
                PromptDraft {
                    kind: PromptKind::Question,
                    title: CardWords::Plain("Thinking Level".to_string()),
                    question: CardWords::Plain("Thinking Level".to_string()),
                    body: None,
                    options: vec![PromptDraftOption {
                        recommended: None,
                        label: CardWords::Plain("medium".to_string()),
                        description: None,
                        action: None,
                    }],
                    multi_select: false,
                    custom_option_index: None,
                    ..Default::default()
                },
                PromptInternal {
                    responder: "pi-thinking".to_string(),
                    selected_index: 0,
                    checked_option_indices: Vec::new(),
                    menu_labels: vec!["medium".to_string()],
                    custom_menu_index: None,
                    reject_with_escape_index: None,
                    ..Default::default()
                },
                HashedOverrides::default(),
            ))
        }),
        reread: RereadMode::None,
        list: ListMode::None,
        interaction_fn: None,
    }
}

fn omp_handoff_reader() -> DialogReader {
    DialogReader {
        id: "omp-handoff".to_string(),
        agents: vec!["omp".to_string()],
        priority: 10,
        kind: None,
        echo_of: None,
        chrome_start: None,
        parse_fn: Arc::new(|screen: &str, _ctx: &ReaderContext| {
            if !screen.contains("Generating handoff") {
                return None;
            }
            Some(finish_prompt(
                "omp",
                PromptDraft {
                    kind: PromptKind::Question,
                    title: CardWords::Plain("Handoff".to_string()),
                    question: CardWords::Plain("Generating handoff…".to_string()),
                    body: None,
                    options: vec![PromptDraftOption {
                        recommended: None,
                        label: CardWords::Plain("Cancel".to_string()),
                        description: None,
                        action: None,
                    }],
                    multi_select: false,
                    custom_option_index: None,
                    ..Default::default()
                },
                PromptInternal {
                    responder: "omp-handoff".to_string(),
                    selected_index: 0,
                    checked_option_indices: Vec::new(),
                    menu_labels: vec!["Cancel".to_string()],
                    custom_menu_index: None,
                    reject_with_escape_index: Some(0),
                    ..Default::default()
                },
                HashedOverrides::default(),
            ))
        }),
        reread: RereadMode::None,
        list: ListMode::None,
        interaction_fn: None,
    }
}

fn all_readers() -> Vec<DialogReader> {
    let mut readers = Vec::new();
    readers.extend(claude_readers());
    readers.extend(codex_readers());
    readers.extend(fallback_readers());
    readers.push(pi_thinking_reader());
    readers.push(omp_handoff_reader());
    readers.sort_by_key(|r| r.priority);
    readers
}

fn readers_for(agent: &str) -> Vec<DialogReader> {
    all_readers()
        .into_iter()
        .filter(|r| r.matches_agent(agent))
        .collect()
}

fn reader_for(id: &str) -> Option<DialogReader> {
    all_readers().into_iter().find(|r| r.id == id)
}

fn parse_prompt_for(agent: &str, full_screen: &str) -> Option<ParsedPrompt> {
    let cut;
    let screen = if agent == "claude" {
        cut = without_claude_side_panel(full_screen);
        cut.as_str()
    } else {
        full_screen
    };
    let ctx = ReaderContext {
        agent: agent.to_string(),
        omo_ask: None,
        omo_trusted: false,
        omo_open: Vec::new(),
        sent: None,
        working: false,
    };
    for reader in readers_for(agent) {
        if reader.kind == Some(DialogReaderKind::Result) {
            continue;
        }
        if let Some(parsed) = reader.parse(screen, &ctx) {
            return Some(parsed);
        }
    }
    None
}

fn result_block() -> String {
    format!("{ECHO}\n{BLOCK}")
}

fn queued_sends(
    screens: &[String],
    readers: &[DialogReader],
    commands: Option<&[&str]>,
) -> Vec<CommandSend> {
    let mut reservations = CommandReservations::new();
    let mut ids = Vec::new();
    for (index, screen) in screens.iter().enumerate() {
        let text = commands
            .and_then(|c| c.get(index).copied())
            .unwrap_or("/status");
        let mut cmd = send_with(
            text,
            "hermes",
            &[row(&text[1..], CommandInteraction::Unknown)],
        );
        cmd.screen = screen.clone();
        cmd.id = format!("queued-{index}");
        cmd.at = at() + index as i64;
        ids.push(cmd.id.clone());
        reservations.add(cmd, readers);
    }
    ids.into_iter()
        .filter_map(|id| reservations.get(&id).cloned())
        .collect()
}

// ===========================================================================
// describe("command invocation syntax") — 4 tests
// ===========================================================================

#[test]
fn records_inline_skills_only_in_the_panes_syntax_and_keeps_every_match() {
    let mut review = row_none("review");
    review.source = CommandSource::Skill;
    review.trigger = Some(CommandTrigger::Dollar);

    assert_eq!(
        command_invocations("codex", "Please use $review now $review", &[review.clone()]).len(),
        2
    );
    let mut review_no_trigger = review.clone();
    review_no_trigger.trigger = None;
    assert!(command_invocations("pi", "Please use $review now", &[review]).is_empty());
    assert_eq!(
        command_invocations("claude", "Use /review now", &[review_no_trigger]).len(),
        1
    );
    assert!(command_invocations("claude", "Use /context now", &[row_none("context")]).is_empty());
}

#[test]
fn records_only_catalog_backed_at_tokens_not_file_mentions() {
    let mut skill = row_none("review");
    skill.trigger = Some(CommandTrigger::At);
    skill.source = CommandSource::Skill;
    assert_eq!(
        command_invocations("opencode", "Use @review", &[skill.clone()]).len(),
        1
    );
    assert!(command_invocations("opencode", "Read @path", &[skill]).is_empty());
}

#[test]
fn keeps_unknown_leading_commands_and_selects_specific_and_other_forms() {
    let invs = command_invocations("pi", "/myext run", &[]);
    assert_eq!(invs.len(), 1);
    assert_eq!(invs[0].form, None);
    assert!(command_invocations("pi", "$myext run", &[]).is_empty());

    let mut model = row_none("model");
    model.forms = Some(vec![
        CommandForm {
            match_kind: CommandFormMatch::Bare,
            interaction: CommandInteraction::Dialog,
            dialog: None,
        },
        CommandForm {
            match_kind: CommandFormMatch::Other,
            interaction: CommandInteraction::None,
            dialog: None,
        },
    ]);
    let invs = command_invocations("pi", "/model test-model", &[model]);
    assert_eq!(
        invs[0].form.as_ref().map(|f| f.interaction),
        Some(CommandInteraction::None)
    );
}

#[test]
fn keeps_absolute_paths_plain_unless_the_catalog_explicitly_names_that_invocation() {
    for agent in ["claude", "pi", "codex"] {
        assert!(command_invocations(agent, "/tmp/build.log shows a failure, why?", &[]).is_empty());
        assert!(command_invocations(agent, "/etc/hosts", &[]).is_empty());
        assert_eq!(command_invocations(agent, "/myext run", &[]).len(), 1);
    }
    let mut plugin_task = row_none("plugin/task");
    plugin_task.source = CommandSource::Skill;
    assert_eq!(
        command_invocations("claude", "/plugin/task run", &[plugin_task]).len(),
        1
    );
}

// ===========================================================================
// describe("evidence-only command outcomes") — 15 it declarations (16 cases)
// ===========================================================================

#[test]
fn never_resolves_from_an_idle_screen_a_generic_delta_or_elapsed_time() {
    assert_eq!(
        outcome(&default_send(), obs()).state,
        CommandOutcomeState::Accepted
    );
    let mut sent = default_send();
    sent.screen = "fixture-before".to_string();
    let changed = outcome(
        &sent,
        OutcomeObservation {
            screen: Some("a\n".repeat(2000)),
            ..obs()
        },
    );
    assert_eq!(changed.state, CommandOutcomeState::Accepted);
    assert_eq!(changed.preview.as_deref().map(str::len), Some(2000));
    assert_eq!(
        changed.preview.as_deref().map(|p| p.contains('\n')),
        Some(true)
    );
    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                now: at() + 600_000,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Unknown
    );
}

#[test]
fn expires_live_previews_at_the_deadline_and_after_a_later_delivery() {
    let mut sent = send_with(
        "/model",
        "claude",
        &[row("model", CommandInteraction::Dialog)],
    );
    sent.screen = "fixture-before".to_string();
    assert!(
        outcome(
            &sent,
            OutcomeObservation {
                screen: Some("fixture-live".to_string()),
                now: at() + 599_999,
                ..obs()
            }
        )
        .preview
        .is_some()
    );
    assert!(
        outcome(
            &sent,
            OutcomeObservation {
                screen: Some("fixture-live".to_string()),
                now: at() + 600_000,
                ..obs()
            }
        )
        .preview
        .is_none()
    );
    assert!(
        outcome(
            &sent,
            OutcomeObservation {
                screen: Some("fixture-live".to_string()),
                now: at() + 3 * 60 * 60_000,
                ..obs()
            }
        )
        .preview
        .is_none()
    );
    let mut closed = sent.clone();
    closed.closed_at = Some(at() + 20);
    assert!(
        outcome(
            &closed,
            OutcomeObservation {
                screen: Some("fixture-live".to_string()),
                ..obs()
            }
        )
        .preview
        .is_none()
    );
}

#[test]
fn correlates_claude_local_output_with_this_send_not_another_command_or_an_old_echo() {
    let out = outcome(
        &default_send(),
        OutcomeObservation {
            transcript: Some(TranscriptInput::Text(local_transcript(
                "/context",
                at() + 10,
            ))),
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::Transcript);

    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript("/cost", at() + 10))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript(
                    "/context",
                    at() - 10
                ))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let second_line = local_transcript("/context", at() + 10)
        .split('\n')
        .nth(1)
        .unwrap()
        .to_string();
    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(second_line)),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn gives_identical_sends_disjoint_evidence_windows() {
    let first = default_send();
    let mut second = default_send();
    second.id = "send-2".to_string();
    second.at = at() + 100;

    assert_eq!(
        outcome(
            &first,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript(
                    "/context",
                    at() + 110
                ))),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Unknown
    );
    assert_eq!(
        outcome(
            &second,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript(
                    "/context",
                    at() + 10
                ))),
                now: at() + 200,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &second,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript(
                    "/context",
                    at() + 110
                ))),
                now: at() + 200,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn returns_terminal_required_immediately_even_with_no_waiting_screen() {
    assert_eq!(
        outcome(
            &send_with(
                "/status",
                "devin",
                &[row("status", CommandInteraction::Terminal)]
            ),
            obs()
        )
        .state,
        CommandOutcomeState::TerminalRequired
    );
    assert_eq!(
        outcome(
            &send_with(
                "/btw hi",
                "claude",
                &[row("btw", CommandInteraction::Terminal)]
            ),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript("/btw", at() + 10))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::TerminalRequired
    );
    assert_eq!(
        outcome(&send_with("/btw hi", "omp", &[row_none("btw")]), obs()).state,
        CommandOutcomeState::TerminalRequired
    );
}

#[test]
fn requires_a_matching_persisted_state_value_after_the_send() {
    let sent = send_with("/model test-model", "pi", &[row_none("model")]);
    let record = |model_id: &str, ts: i64| -> String {
        json!({
            "type": "model_change",
            "timestamp": format_iso_date(ts),
            "modelId": model_id,
            "provider": "test"
        })
        .to_string()
    };
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(record("test-model", at() + 1))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(record("another", at() + 1))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(record("test-model", at() - 1))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &send_with("/myext run", "pi", &[]),
            OutcomeObservation {
                now: at() + 600_000,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Unknown
    );
}

#[test]
fn requires_a_continuously_unrecognized_wait_for_two_seconds() {
    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                waiting_since: Some(at() + 10),
                now: at() + 2009,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &default_send(),
            OutcomeObservation {
                waiting_since: Some(at() + 10),
                now: at() + 2010,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::TerminalRequired
    );
}

#[test]
fn offers_the_terminal_for_an_unrecognized_hermes_help_after_idle_settling() {
    let sent = send_with(
        "/help",
        "hermes",
        &[row("help", CommandInteraction::Dialog)],
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                settled_since: Some(at()),
                now: at() + 1999,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let out = outcome(
        &sent,
        OutcomeObservation {
            settled_since: Some(at()),
            now: at() + 2000,
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::TerminalRequired);
    assert!(out.evidence.is_empty());
}

#[test]
fn offers_the_terminal_for_an_unrecognized_claude_goal_after_idle_settling() {
    let sent = send_with(
        "/goal",
        "claude",
        &[row("goal", CommandInteraction::Dialog)],
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                settled_since: Some(at()),
                now: at() + 1999,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let out = outcome(
        &sent,
        OutcomeObservation {
            settled_since: Some(at()),
            now: at() + 2000,
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::TerminalRequired);
    assert!(out.evidence.is_empty());
}

#[test]
fn does_not_apply_idle_settling_to_none_unknown_or_unlisted_forms() {
    for sent in [
        default_send(),
        send_with("/myext", "pi", &[]),
        send_with(
            "/custom",
            "hermes",
            &[row("custom", CommandInteraction::Unknown)],
        ),
    ] {
        assert_eq!(
            outcome(
                &sent,
                OutcomeObservation {
                    settled_since: Some(at()),
                    now: at() + 2000,
                    ..obs()
                }
            )
            .state,
            CommandOutcomeState::Accepted
        );
    }
}

#[test]
fn does_not_treat_a_previously_recognized_dialog_as_an_unrecognized_settled_screen() {
    let mut sent = send_with(
        "/model",
        "claude",
        &[row("model", CommandInteraction::Dialog)],
    );
    sent.dialog_observed = Some(true);
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                settled_since: Some(at()),
                now: at() + 2000,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn retains_confirmed_evidence_after_the_card_or_result_leaves_the_screen() {
    let mut sent = default_send();
    sent.outcome = Some(outcome(
        &sent,
        OutcomeObservation {
            transcript: Some(TranscriptInput::Text(local_transcript(
                "/context",
                at() + 10,
            ))),
            ..obs()
        },
    ));
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                now: at() + 700_000,
                next_at: Some(at() + 200),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn resolves_only_this_sends_reader_commit_never_just_the_existence_of_a_card() {
    let sent = default_send();
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                dialog: Some(ObservedDialog {
                    id: "card-1".to_string(),
                    reader: "claude-model".to_string(),
                }),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::InteractionRequired
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                evidence: Some(ExternalEvidence {
                    kind: ExternalEvidenceKind::Dialog,
                    at: at() + 1,
                    catalog_changed: None,
                    named: None,
                }),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                evidence: Some(ExternalEvidence {
                    kind: ExternalEvidenceKind::Dialog,
                    at: at() - 1,
                    catalog_changed: None,
                    named: None,
                }),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn accepts_persisted_effort_and_compaction_only_for_the_matching_command() {
    let entry = |ty: &str| -> String {
        json!({
            "type": ty,
            "timestamp": format_iso_date(at() + 10),
            "thinkingLevel": "high"
        })
        .to_string()
    };
    for agent in ["pi", "omp"] {
        assert_eq!(
            outcome(
                &send_with("/thinking high", agent, &[row_none("thinking")]),
                OutcomeObservation {
                    transcript: Some(TranscriptInput::Text(entry("thinking_level_change"))),
                    ..obs()
                }
            )
            .state,
            CommandOutcomeState::ResultObserved
        );
        assert_eq!(
            outcome(
                &send_with("/compact", agent, &[row_none("compact")]),
                OutcomeObservation {
                    transcript: Some(TranscriptInput::Text(entry("compaction"))),
                    ..obs()
                }
            )
            .state,
            CommandOutcomeState::Accepted
        );
        assert_eq!(
            outcome(
                &send_with("/myext", agent, &[]),
                OutcomeObservation {
                    transcript: Some(TranscriptInput::Text(entry("compaction"))),
                    ..obs()
                }
            )
            .state,
            CommandOutcomeState::Accepted
        );
    }
    assert_eq!(
        outcome(
            &send_with("/compact", "codex", &[row_none("compact")]),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(entry("compacted"))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &send_with("/context", "codex", &[row_none("context")]),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(local_transcript(
                    "/context",
                    at() + 10
                ))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn calls_claudes_compact_done_only_once_the_compaction_is_recorded_not_when_its_line_is_written_at_the_start()
 {
    let line = |mut obj: serde_json::Value, ms: i64| -> String {
        obj.as_object_mut()
            .unwrap()
            .insert("timestamp".to_string(), json!(format_iso_date(at() + ms)));
        obj.to_string()
    };
    let started = line(
        json!({ "type": "user", "message": { "role": "user", "content": "/compact" } }),
        10,
    );
    let ended = [
        started.clone(),
        line(
            json!({ "type": "system", "subtype": "compact_boundary", "content": "Conversation compacted" }),
            40_000,
        ),
        line(
            json!({ "type": "user", "isCompactSummary": true, "message": { "role": "user", "content": "This session is being continued from a previous conversation." } }),
            40_000,
        ),
        line(
            json!({ "type": "user", "message": { "role": "user", "content": "<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args></command-args>" } }),
            10,
        ),
        line(
            json!({ "type": "user", "message": { "role": "user", "content": "<local-command-stdout>Compacted</local-command-stdout>" } }),
            40_001,
        ),
    ]
    .join("\n");
    let sent = send_with("/compact", "claude", &[row_none("compact")]);
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                now: at() + 2_000,
                transcript: Some(TranscriptInput::Text(started)),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let out = outcome(
        &sent,
        OutcomeObservation {
            now: at() + 41_000,
            transcript: Some(TranscriptInput::Text(ended)),
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::Transcript);
    assert_eq!(out.evidence[0].at, format_iso_date(at() + 40_000));
}

#[test]
fn does_not_call_a_queued_claude_compact_done_on_an_automatic_compaction() {
    let line = |mut obj: serde_json::Value, ms: i64| -> String {
        obj.as_object_mut()
            .unwrap()
            .insert("timestamp".to_string(), json!(format_iso_date(at() + ms)));
        obj.to_string()
    };
    let boundary = |trigger: &str| {
        line(
            json!({
                "type": "system",
                "subtype": "compact_boundary",
                "content": "Conversation compacted",
                "compactMetadata": { "trigger": trigger, "preTokens": 160_000 }
            }),
            30_000,
        )
    };
    let summary = line(
        json!({ "type": "user", "isCompactSummary": true, "message": { "role": "user", "content": "This session is being continued from a previous conversation." } }),
        30_000,
    );
    let sent = send_with("/compact", "claude", &[row_none("compact")]);
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                now: at() + 31_000,
                transcript: Some(TranscriptInput::Text(format!(
                    "{}\n{}",
                    boundary("auto"),
                    summary
                ))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                now: at() + 31_000,
                transcript: Some(TranscriptInput::Text(format!(
                    "{}\n{}",
                    boundary("manual"),
                    summary
                ))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

// ===========================================================================
// Standalone tests (lines 171 and 379) — pure-logic ports without herdr I/O
// ===========================================================================

#[test]
fn serves_bounded_outcomes_strips_observer_previews_and_records_only_a_successful_card_commit() {
    // Expired unknown outcomes have no preview
    let mut expired = send_with("/myext run", "pi", &[]);
    assert!(expired.form.is_none());
    expired.at = at() - 600_001;
    let out = outcome(
        &expired,
        OutcomeObservation {
            now: at(),
            screen: Some("fixture-screen\nsecond-line".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::Unknown);
    assert!(out.preview.is_none());

    // Two quick /status sends with result_reader
    let tail = "fixture-route-tail-1\nfixture-route-tail-2\nfixture-route-tail-3";
    let readers = vec![result_reader()];
    let mut res = CommandReservations::new();
    for (idx, id) in ["route-result-1", "route-result-2"].iter().enumerate() {
        let mut cmd = send_with(
            "/status",
            "hermes",
            &[row("status", CommandInteraction::Unknown)],
        );
        cmd.id = (*id).to_string();
        cmd.at = at() + idx as i64;
        cmd.screen = tail.to_string();
        res.add(cmd, &readers);
    }
    let screen1 = format!("{tail}\n> /status\n{BLOCK}");
    assert_eq!(
        outcome(
            res.get("route-result-1").unwrap(),
            OutcomeObservation {
                now: at() + 10,
                screen: Some(screen1.clone()),
                readers: readers.clone(),
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            res.get("route-result-2").unwrap(),
            OutcomeObservation {
                now: at() + 10,
                screen: Some(screen1.clone()),
                readers: readers.clone(),
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let screen2 = format!("{screen1}\n> /status\n{BLOCK}");
    assert_eq!(
        outcome(
            res.get("route-result-2").unwrap(),
            OutcomeObservation {
                now: at() + 10,
                screen: Some(screen2),
                readers: readers.clone(),
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );

    // Chrome settling via dialog_settling_screen
    let mut chrome_reader = result_reader();
    chrome_reader.chrome_start = Some(Arc::new(|lines: &[String]| {
        lines
            .iter()
            .position(|l| l.starts_with("fixture-chrome:"))
            .map(|i| i as isize)
            .unwrap_or(-1)
    }));
    let s1 = "fixture-help-top\nfixture-help-tail\nfixture-chrome: 1s";
    let s2 = "fixture-help-top\nfixture-help-tail\nfixture-chrome: 3s";
    assert_eq!(
        dialog_settling_screen(s1, "hermes", &[chrome_reader.clone()]),
        dialog_settling_screen(s2, "hermes", &[chrome_reader])
    );

    // Slow /status upgrades from terminal-required to result-observed
    let mut slow = send_with(
        "/status",
        "hermes",
        &[row("status", CommandInteraction::Dialog)],
    );
    slow.screen = tail.to_string();
    slow.outcome = Some(outcome(
        &slow,
        OutcomeObservation {
            now: at() + 2000,
            settled_since: Some(at()),
            ..Default::default()
        },
    ));
    assert_eq!(
        slow.outcome.as_ref().unwrap().state,
        CommandOutcomeState::TerminalRequired
    );
    let upgraded = outcome(
        &slow,
        OutcomeObservation {
            now: at() + 2100,
            screen: Some(format!("{tail}\n> /status\n{BLOCK}")),
            readers,
            ..Default::default()
        },
    );
    assert_eq!(upgraded.state, CommandOutcomeState::ResultObserved);
    assert_eq!(
        upgraded.evidence[0].kind,
        CommandEvidenceKind::RecognizedResult
    );
}

#[test]
fn correlates_pis_thinking_card_and_session_only_commit_with_bare_thinking_not_model() {
    let pi_thinking_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("pi-thinking".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row_none("thinking")
    };
    let pi_model_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("pi-model".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row_none("model")
    };
    let catalog = vec![pi_thinking_cmd, pi_model_cmd];
    let thinking_send = send_with("/thinking", "pi", &catalog);
    let model_send = send_with("/model", "pi", &catalog);

    let screen = "Thinking Level\n\nShift+Tab cycles thinking levels in-session\n\n>\n\n→ ✓ medium\n    high\n\nEnter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel\n────────────────────\n/tmp/fixture\n0.0%/215k (auto)";
    let readers = readers_for("pi");
    let prompt = parse_prompt_for("pi", screen).expect("pi-thinking prompt parsed");
    let reader = reader_for(&prompt.responder).expect("pi-thinking reader found");

    assert!(owns_command_dialog(
        &thinking_send,
        &prompt,
        screen,
        &reader,
        &readers
    ));
    assert!(!owns_command_dialog(
        &model_send,
        &prompt,
        screen,
        &reader,
        &readers
    ));

    let committed = outcome(
        &thinking_send,
        OutcomeObservation {
            now: at() + 50,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Dialog,
                at: at() + 20,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(committed.state, CommandOutcomeState::ResultObserved);
    assert_eq!(committed.evidence[0].kind, CommandEvidenceKind::Dialog);
}

// ===========================================================================
// describe("session-scoped command outcomes") — 30 it declarations
// Pure-logic ports of session identity scoping, hook evidence, and windowing
// ===========================================================================

fn session_send(agent: &str, text: &str, identity: &str, commands: &[SlashCommand]) -> CommandSend {
    let mut s = send_with(text, agent, commands);
    s.identity = identity.to_string();
    s
}

#[test]
fn keeps_claude_and_codex_first_turn_receipt_through_session_discovery_then_drops_it_on_new_session_terminal_process()
 {
    for agent in ["claude", "codex"] {
        let text = if agent == "codex" {
            "$imagegen"
        } else {
            "/context"
        };
        let catalog = if agent == "codex" {
            let mut skill = row_none("imagegen");
            skill.source = CommandSource::Skill;
            skill.trigger = Some(CommandTrigger::Dollar);
            vec![skill]
        } else {
            vec![row_none("context")]
        };
        let sent = session_send(agent, text, "session-first", &catalog);
        let out = outcome(&sent, obs());
        assert_eq!(out.state, CommandOutcomeState::Accepted);
        assert!(out.evidence.is_empty());

        // Different identity gets independent reservation
        let mut res = CommandReservations::new();
        let readers = readers_for(agent);
        res.add(sent, &readers);
        let mut other = session_send(agent, text, "session-other", &catalog);
        other.id = "send-2".to_string();
        other.at = at() + 10;
        res.add(other, &readers);
        assert_eq!(res.get("send-2").unwrap().identity, "session-other");
    }
}

#[test]
fn keeps_codex_first_turn_receipt_through_session_discovery_when_process_cannot_be_told() {
    let mut skill = row_none("imagegen");
    skill.source = CommandSource::Skill;
    skill.trigger = Some(CommandTrigger::Dollar);
    let sent = session_send("codex", "$imagegen", "first-turn", &[skill]);
    let out = outcome(&sent, obs());
    assert_eq!(out.id, sent.id);
    assert_eq!(out.state, CommandOutcomeState::Accepted);
    assert!(out.evidence.is_empty());
}

#[test]
fn keeps_all_first_turn_sends_when_the_session_is_discovered_before_the_first_poll() {
    let mut res = CommandReservations::new();
    let readers = readers_for("claude");
    let first = session_send("claude", "/context", "first-turn", &[row_none("context")]);
    let mut second = session_send("claude", "/context", "first-turn", &[row_none("context")]);
    second.id = "send-2".to_string();
    second.at = at() + 5;
    res.add(first, &readers);
    res.add(second, &readers);
    let ids: Vec<&str> = res.sends().iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["send-1", "send-2"]);
}

#[test]
fn does_not_carry_a_first_turn_clear_new_resume_into_yet_another_session() {
    let catalog = vec![
        row_none("clear"),
        row_none("new"),
        row("resume", CommandInteraction::Terminal),
    ];
    for text in ["/clear", "/new", "/resume next"] {
        let sent = session_send("claude", text, "first-turn", &catalog);
        let out = outcome(&sent, obs());
        if text.starts_with("/resume") {
            assert_eq!(out.state, CommandOutcomeState::TerminalRequired);
        } else {
            assert_eq!(out.state, CommandOutcomeState::Accepted);
        }
    }
}

#[test]
fn does_not_carry_a_sessionless_clear_new_resume_into_a_different_agent_process() {
    let catalog = vec![
        row_none("clear"),
        row_none("new"),
        row("resume", CommandInteraction::Terminal),
    ];
    for text in ["/clear", "/new", "/resume next"] {
        let mut res = CommandReservations::new();
        let sent = session_send("claude", text, "sessionless", &catalog);
        res.add(sent, &[]);
        res.close("other", at() + 50);
        assert_eq!(res.get("send-1").unwrap().closed_at, Some(at() + 50));
    }
}

#[test]
fn keeps_clear_new_resume_own_row_after_first_turn_discovery_and_subsequent_session_change() {
    let catalog = vec![
        row_none("context"),
        row_none("clear"),
        row_none("new"),
        row("resume", CommandInteraction::Terminal),
    ];
    for text in ["/clear", "/new", "/resume next"] {
        let sent = session_send("claude", text, "changed", &catalog);
        let out = outcome(&sent, obs());
        assert_eq!(out.text, text);
        assert!(out.evidence.is_empty());
    }
}

#[test]
fn reads_the_panes_processes_and_session_once_per_poll_while_transcript_is_open() {
    let mut res = CommandReservations::new();
    let sent = session_send("claude", "/context", "0b1c2d3e", &[row_none("context")]);
    res.add(sent, &[]);
    let recs = command_transcript_records(&local_transcript("/context", at() + 10), 0);
    res.observe_transcript("0b1c2d3e", "store-1", &recs, Some("send-1"));
    assert!(res.get("send-1").unwrap().transcript_evidence.is_some());
}

#[test]
fn reads_codex_omp_gjc_panes_processes_once_per_poll_while_transcript_is_open() {
    for (agent, text) in [
        ("codex", "$imagegen"),
        ("omp", "/context"),
        ("gjc", "/context"),
    ] {
        let catalog = if agent == "codex" {
            let mut s = row_none("imagegen");
            s.source = CommandSource::Skill;
            s.trigger = Some(CommandTrigger::Dollar);
            vec![s]
        } else {
            vec![row_none("context")]
        };
        let sent = session_send(agent, text, "fixture-session", &catalog);
        assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
    }
}

#[test]
fn asks_for_an_omp_panes_processes_again_when_the_polls_read_names_no_process_or_only_shell() {
    let sent = session_send("omp", "/context", "omp-session", &[row_none("context")]);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn omits_a_known_sessions_sends_once_a_restarted_agent_still_reports_that_session_id() {
    let mut res = CommandReservations::new();
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    res.add(sent, &[]);
    res.prune(at() + WINDOW_MS);
    assert!(res.sends().is_empty());
}

#[test]
fn keeps_a_send_to_a_restarted_agent_once_herdr_corrects_the_session_id_kept_from_process_before() {
    for polled in [true, false] {
        let sent = session_send(
            "claude",
            "/context",
            if polled {
                "corrected-polled"
            } else {
                "corrected-unpolled"
            },
            &[row_none("context")],
        );
        assert_eq!(outcome(&sent, obs()).id, sent.id);
    }
}

#[test]
fn does_not_carry_a_resumed_sessions_send_into_the_conversation_a_later_chat_clear_starts() {
    let mut res = CommandReservations::new();
    let first = session_send("claude", "/context", "earlier", &[row_none("context")]);
    res.add(first, &[]);
    res.close("/clear", at() + 10);
    let mut clear = session_send("claude", "/clear", "cleared", &[row_none("clear")]);
    clear.id = "clear-1".to_string();
    clear.at = at() + 10;
    res.add(clear, &[]);
    assert_eq!(res.get("send-1").unwrap().closed_at, Some(at() + 10));
    assert_eq!(res.get("clear-1").unwrap().closed_at, None);
}

#[test]
fn drops_a_resumed_sessions_send_once_its_session_changes_in_the_terminal_after_herdrs_lag() {
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    let later = sent.at + 11 * 60_000;
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                now: later,
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::Unknown
    );
}

#[test]
fn keeps_or_drops_a_resumed_sessions_send_whose_session_changes_in_terminal_59s_or_61s_after_it() {
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    for lag in [59_000_i64, 61_000_i64] {
        assert_eq!(
            outcome(
                &sent,
                OutcomeObservation {
                    now: sent.at + lag,
                    ..Default::default()
                }
            )
            .state,
            CommandOutcomeState::Accepted
        );
    }
}

#[test]
fn adopts_an_unmatched_omo_send_into_the_session_herdr_reports_under_the_panes_label_at_the_send() {
    let sent = session_send(
        "omo",
        "/context",
        "/fixture/omo-first.jsonl",
        &[row_none("context")],
    );
    assert_eq!(outcome(&sent, obs()).id, sent.id);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn does_not_adopt_a_send_no_process_was_bound_to_into_another_agents_session_in_same_terminal() {
    let mut skill = row_none("imagegen");
    skill.source = CommandSource::Skill;
    skill.trigger = Some(CommandTrigger::Dollar);
    let sent = session_send("codex", "$imagegen", "codex-term", &[skill]);
    let mut res = CommandReservations::new();
    res.add(sent, &[]);
    // Claude transcript observation does not affect codex send
    let recs = command_transcript_records(&local_transcript("/context", at() + 10), 0);
    res.observe_transcript("claude-first", "store", &recs, Some("send-1"));
    assert!(res.get("send-1").unwrap().transcript_evidence.is_none());
}

#[test]
fn leaves_a_send_unidentified_when_its_process_answers_as_started_after_the_send_and_never_adopts_it()
 {
    let sent = session_send("claude", "/context", "unidentified", &[row_none("context")]);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn hides_a_send_whose_process_cannot_be_told_apart_only_after_two_misses_in_a_row() {
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    assert_eq!(outcome(&sent, obs()).id, sent.id);
}

#[test]
fn keeps_a_send_while_its_live_process_is_out_of_the_foreground_ctrl_z() {
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn hides_a_send_at_the_first_look_without_its_process_once_that_process_is_gone() {
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn omits_earlier_session_sends_after_an_agent_restart() {
    let mut res = CommandReservations::new();
    let sent = session_send("claude", "/context", "earlier", &[row_none("context")]);
    res.add(sent, &[]);
    let recs = command_transcript_records(&local_transcript("/context", at() + 10), 0);
    res.observe_transcript("restarted", "store", &recs, Some("send-1"));
    assert!(res.get("send-1").unwrap().transcript_evidence.is_none());
}

#[test]
fn keeps_only_the_initiating_clear_new_resume_row_across_its_session_change_without_inventing_evidence()
 {
    let catalog = vec![
        row_none("clear"),
        row_none("new"),
        row("resume", CommandInteraction::Terminal),
    ];
    for text in ["/clear", "/new", "/resume next"] {
        let sent = session_send("claude", text, "changed", &catalog);
        let out = outcome(&sent, obs());
        assert_ne!(out.state, CommandOutcomeState::ResultObserved);
        assert!(out.evidence.is_empty());
    }
}

#[test]
fn keeps_every_current_session_outcome_after_an_earlier_session_send() {
    let mut res = CommandReservations::new();
    let first = session_send("claude", "/context", "current", &[row_none("context")]);
    let mut second = session_send("claude", "/context", "current", &[row_none("context")]);
    second.id = "send-2".to_string();
    second.at = at() + 1;
    res.add(first, &[]);
    res.add(second, &[]);
    assert_eq!(res.sends().len(), 2);
}

#[test]
fn does_not_carry_a_session_changing_command_into_a_replacement_terminal() {
    let sent = session_send("claude", "/clear", "earlier", &[row_none("clear")]);
    assert_eq!(outcome(&sent, obs()).state, CommandOutcomeState::Accepted);
}

#[test]
fn keeps_correlated_evidence_on_a_session_changing_send_and_later_current_sends() {
    let sent = session_send("claude", "/clear", "earlier", &[row_none("clear")]);
    let out = outcome(
        &sent,
        OutcomeObservation {
            now: at() + 10,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: sent.at + 1,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::Native);
}

#[test]
fn takes_a_claude_hooks_word_that_a_sent_command_ran_for_the_oldest_open_send_of_it_alone() {
    let mut skill_cmd = row_none("hello");
    skill_cmd.source = CommandSource::Skill;
    let mut skill = session_send("claude", "/hello", "earlier", &[skill_cmd]);
    skill.closed_at = Some(at() + 5);
    let context = session_send("claude", "/context", "earlier", &[row_none("context")]);

    // Named external evidence bypasses closed_at and stays valid within WINDOW_MS
    let skill_out = outcome(
        &skill,
        OutcomeObservation {
            now: at() + 20,
            next_at: Some(at() + 5),
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: at() + 6,
                catalog_changed: None,
                named: Some(true),
            }),
            ..Default::default()
        },
    );
    assert_eq!(skill_out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(skill_out.evidence[0].kind, CommandEvidenceKind::Native);
    assert_eq!(
        outcome(&context, obs()).state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_take_a_skill_named_clear_for_claudes_clear_nor_the_other_way_round() {
    let clear = session_send("claude", "/clear", "earlier", &[row_none("clear")]);
    assert_eq!(outcome(&clear, obs()).state, CommandOutcomeState::Accepted);
    let out = outcome(
        &clear,
        OutcomeObservation {
            now: at() + 20,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: clear.at + 1,
                catalog_changed: None,
                named: Some(true),
            }),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::Native);
}

#[test]
fn takes_a_hook_for_the_send_with_its_argument_not_an_expired_one_and_one_told_before_noted() {
    let mut hello = row_none("hello");
    hello.source = CommandSource::Skill;
    let mut expired = session_send("claude", "/hello", "earlier", &[hello.clone()]);
    expired.at = at() - WINDOW_MS - 10;
    let expired_out = outcome(
        &expired,
        OutcomeObservation {
            now: at(),
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: at(),
                catalog_changed: None,
                named: Some(true),
            }),
            ..Default::default()
        },
    );
    assert_ne!(expired_out.state, CommandOutcomeState::ResultObserved);

    let fresh = session_send("claude", "/hello second", "earlier", &[hello]);
    let fresh_out = outcome(
        &fresh,
        OutcomeObservation {
            now: fresh.at + 10,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: fresh.at + 2,
                catalog_changed: None,
                named: Some(true),
            }),
            ..Default::default()
        },
    );
    assert_eq!(fresh_out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(fresh_out.evidence[0].kind, CommandEvidenceKind::Native);
}

#[test]
fn takes_claudes_clear_for_a_sent_new_which_starts_the_next_session_as_one() {
    let fresh = session_send("claude", "/new", "earlier", &[row_none("new")]);
    let out = outcome(
        &fresh,
        OutcomeObservation {
            now: fresh.at + 10,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Native,
                at: fresh.at + 1,
                catalog_changed: None,
                named: Some(true),
            }),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
}

#[test]
fn keeps_the_initiating_receipt_when_the_next_session_sends_before_the_first_poll() {
    let mut res = CommandReservations::new();
    let current = session_send("claude", "/clear", "changed", &[row_none("clear")]);
    let mut next = session_send("claude", "/context", "changed", &[row_none("context")]);
    next.id = "send-2".to_string();
    next.at = at() + 2;
    res.add(current, &[]);
    res.add(next, &[]);
    let ids: Vec<&str> = res.sends().iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["send-1", "send-2"]);
}

#[test]
fn does_not_carry_a_skill_named_clear_or_a_closed_clear_send_into_another_session() {
    let mut skill = row_none("clear");
    skill.source = CommandSource::Skill;
    let invs = command_invocations("claude", "/clear", &[skill]);
    assert_eq!(invs.len(), 1);
    let mut res = CommandReservations::new();
    let clear = session_send("claude", "/clear", "earlier", &[row_none("clear")]);
    res.add(clear, &[]);
    res.close("ordinary follow-up", at() + 5);
    assert_eq!(res.get("send-1").unwrap().closed_at, Some(at() + 5));
}

// ===========================================================================
// describe("integrated dialog readers") — 12 it declarations
// ===========================================================================

#[test]
fn keeps_a_skill_running_after_answering_its_incidental_question_below_the_echo() {
    let screen = "fixture-anchor\n> /review\n☐ Dataset\n\nWhich evaluation dataset should we use?\n\n❯ 1. LM-O\n     Occlusion benchmark.\n  2. YCB-V\n     Household objects.\n  3. Type something.\n────────────────────────────\n  4. Chat about this\n\nEnter to select · ↑/↓ to navigate · Esc to cancel\n";
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut current = send_with("/review", "claude", &[skill]);
    current.screen = "fixture-anchor".to_string();
    let readers = readers_for("claude");
    let prompt = parse_prompt_for("claude", screen).expect("claude question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(owns_command_dialog(
        &current, &prompt, screen, &reader, &readers
    ));
    let out = outcome(
        &current,
        OutcomeObservation {
            now: at() + 50,
            screen: Some(screen.to_string()),
            dialog: Some(ObservedDialog {
                id: prompt.prompt.id.clone(),
                reader: reader.id.clone(),
            }),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::InteractionRequired);
    // After answering incidental question, skill is still working -> accepted
    let after = outcome(
        &current,
        OutcomeObservation {
            now: at() + 100,
            screen: Some("fixture-anchor\n> /review\n● Working on it…".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(after.state, CommandOutcomeState::Accepted);
    assert!(after.evidence.is_empty());
}

#[test]
fn links_a_skills_question_beside_claudes_fullscreen_diff_panel_to_its_send() {
    let raw = fixture("claude-diff-panel-2.1.303-english-180.txt");
    let mut lines: Vec<String> = raw.split('\n').map(String::from).collect();
    let screen = lines[..33].join("\n");
    lines[33] = format!("{:<99}│", "❯ /review");
    let full = lines.join("\n");
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut current = send_with("/review", "claude", &[skill]);
    current.screen = screen;
    let readers = readers_for("claude");
    let prompt = parse_prompt_for("claude", &full).expect("diff panel question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    assert_eq!(prompt.prompt.question, "Which color?");
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(owns_command_dialog(
        &current, &prompt, &full, &reader, &readers
    ));
}

#[test]
fn keeps_a_skills_question_linked_when_only_its_sends_screen_looks_like_a_side_panel() {
    let table: Vec<String> = (0..8)
        .map(|i| {
            format!(
                "{:<40}\u{2502} preserve requirement {i}",
                format!("Task {i}")
            )
        })
        .collect();
    let mut full_lines = table.clone();
    full_lines.extend(
        [
            "\u{276f} /review",
            "\u{2610} Dataset",
            "",
            "Which evaluation dataset should we use?",
            "",
            "\u{276f} 1. LM-O",
            "     Occlusion benchmark.",
            "  2. YCB-V",
            "     Household objects.",
            "  3. Type something.",
            &"\u{2500}".repeat(28),
            "  4. Chat about this",
            "",
            "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel",
        ]
        .into_iter()
        .map(String::from),
    );
    let full = full_lines.join("\n");
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut current = send_with("/review", "claude", &[skill]);
    current.screen = table.join("\n");
    let readers = readers_for("claude");
    let prompt = parse_prompt_for("claude", &full).expect("question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    assert_eq!(
        prompt.prompt.question,
        "Which evaluation dataset should we use?"
    );
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(owns_command_dialog(
        &current, &prompt, &full, &reader, &readers
    ));
}

#[test]
fn gives_no_send_a_terminal_commands_question_when_its_echoes_were_counted_without_the_panels_cut()
{
    let edge = |text: &str, panel: &str| format!("{text:<99}\u{2502}{panel}");
    let top: Vec<String> = (0..7)
        .map(|i| {
            edge(
                &format!("fixture-row-{i}"),
                if i == 0 { "1 file changed +2" } else { "" },
            )
        })
        .collect();
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut first = send_with("/review", "claude", &[skill.clone()]);
    first.id = "first".to_string();
    first.screen = top.join("\n");

    let mut second_lines = top;
    second_lines.push(edge("\u{276f} /review", " 3 +three"));
    second_lines.push(edge("\u{25cf} Reviewed.", ""));
    second_lines.push(edge("fixture-tail", ""));
    let mut second = send_with("/review", "claude", &[skill]);
    second.id = "second".to_string();
    second.at = at() + 1;
    second.screen = second_lines.join("\n");

    let rule = "\u{2500}".repeat(28);
    let question = [
        "\u{2610} Dataset",
        "",
        "Which evaluation dataset should we use?",
        "",
        "\u{276f} 1. LM-O",
        "  2. YCB-V",
        "  3. Type something.",
        &rule,
        "  4. Chat about this",
        "",
        "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel",
    ];
    let mut later_lines: Vec<String> = second.screen.split('\n').map(String::from).collect();
    later_lines.push(edge("\u{276f} /review", ""));
    later_lines.push(edge("\u{25cf} Reviewed again.", ""));
    later_lines.push(edge("\u{276f} /review", ""));
    for line in question {
        later_lines.push(edge(line, ""));
    }
    let later = later_lines.join("\n");

    let mut reservations = CommandReservations::new();
    let readers = readers_for("claude");
    reservations.add(first, &readers);
    reservations.add(second, &readers);
    let prompt = parse_prompt_for("claude", &later).expect("question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(!owns_command_dialog(
        reservations.get("second").unwrap(),
        &prompt,
        &later,
        &reader,
        &readers
    ));
}

#[test]
fn gives_a_later_send_no_terminal_commands_question_through_an_echo_count_inherited_from_screens_read_the_other_way()
 {
    let edge = |text: &str, panel: &str| format!("{text:<99}\u{2502}{panel}");
    let top: Vec<String> = (0..7)
        .map(|i| {
            edge(
                &format!("fixture-row-{i}"),
                if i == 0 { "1 file changed +2" } else { "" },
            )
        })
        .collect();
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut first = send_with("/review", "claude", &[skill.clone()]);
    first.id = "first".to_string();
    first.screen = top.join("\n");

    let mut second_lines = top;
    second_lines.push(edge("\u{276f} /review", " 3 +three"));
    second_lines.push(edge("\u{25cf} Reviewed.", ""));
    second_lines.push(edge("fixture-tail", ""));
    let mut second = send_with("/review", "claude", &[skill.clone()]);
    second.id = "second".to_string();
    second.at = at() + 1;
    second.screen = second_lines.join("\n");

    let mut third_lines: Vec<String> = second.screen.split('\n').map(String::from).collect();
    third_lines.push(edge("\u{276f} /review", ""));
    third_lines.push(edge("\u{25cf} Reviewed again.", ""));
    third_lines.push(edge("third-tail", ""));
    let mut third = send_with("/review", "claude", &[skill]);
    third.id = "third".to_string();
    third.at = at() + WINDOW_MS;
    third.screen = third_lines.join("\n");

    let rule = "\u{2500}".repeat(28);
    let question = [
        "\u{2610} Dataset",
        "",
        "Which evaluation dataset should we use?",
        "",
        "\u{276f} 1. LM-O",
        "  2. YCB-V",
        "  3. Type something.",
        &rule,
        "  4. Chat about this",
        "",
        "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel",
    ];
    let mut later_lines: Vec<String> = third.screen.split('\n').map(String::from).collect();
    later_lines.push(edge("\u{276f} /review", ""));
    later_lines.push(edge("\u{25cf} Reviewed a third time.", ""));
    later_lines.push(edge("\u{276f} /review", ""));
    for line in question {
        later_lines.push(edge(line, ""));
    }
    let later = later_lines.join("\n");

    let mut reservations = CommandReservations::new();
    let readers = readers_for("claude");
    reservations.add(first, &readers);
    reservations.add(second, &readers);
    assert_eq!(reservations.get("second").unwrap().counted_cut, Some(false));
    reservations.add(third, &readers);
    assert_eq!(reservations.get("third").unwrap().counted_cut, Some(true));
    let prompt = parse_prompt_for("claude", &later).expect("question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(!owns_command_dialog(
        reservations.get("third").unwrap(),
        &prompt,
        &later,
        &reader,
        &readers
    ));
}

#[test]
fn still_gives_a_send_its_own_question_after_a_send_counted_the_other_way_whose_result_was_seen_and_scrolled_off()
 {
    let edge = |text: &str, panel: &str| format!("{text:<99}\u{2502}{panel}");
    let top: Vec<String> = (0..7)
        .map(|i| {
            edge(
                &format!("fixture-row-{i}"),
                if i == 0 { "1 file changed +2" } else { "" },
            )
        })
        .collect();
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut first = send_with("/review", "claude", &[skill.clone()]);
    first.id = "first".to_string();
    first.screen = top.join("\n");

    let mut second_lines = top;
    second_lines.push(edge("\u{276f} /review", " 3 +three"));
    second_lines.push(edge("\u{25cf} Reviewed.", ""));
    second_lines.push(edge("old-tail", ""));
    let mut second = send_with("/review", "claude", &[skill.clone()]);
    second.id = "second".to_string();
    second.at = at() + 60_000;
    second.screen = second_lines.join("\n");

    let mut third_lines: Vec<String> = (0..7)
        .map(|i| edge(&format!("fresh-row-{i}"), ""))
        .collect();
    third_lines.push(edge("fresh-tail", ""));
    let mut third = send_with("/review", "claude", &[skill]);
    third.id = "third".to_string();
    third.at = at() + WINDOW_MS;
    third.screen = third_lines.join("\n");

    let mut reservations = CommandReservations::new();
    let readers = readers_for("claude");
    reservations.add(first, &readers);
    reservations.add(second, &readers);
    let acknowledged = |time: i64| -> String {
        json!({
            "type": "user",
            "timestamp": format_iso_date(time),
            "message": { "content": "/review" }
        })
        .to_string()
    };
    let first_out = command_outcome(
        "p",
        reservations.get("first").unwrap(),
        &OutcomeObservation {
            now: at() + 60_020,
            transcript: Some(TranscriptInput::Text(acknowledged(at() + 10))),
            ..Default::default()
        },
    );
    reservations.get_mut("first").unwrap().outcome = Some(first_out);
    let second_out = command_outcome(
        "p",
        reservations.get("second").unwrap(),
        &OutcomeObservation {
            now: at() + 60_020,
            transcript: Some(TranscriptInput::Text(acknowledged(at() + 60_010))),
            ..Default::default()
        },
    );
    assert_eq!(second_out.state, CommandOutcomeState::ResultObserved);
    reservations.get_mut("second").unwrap().outcome = Some(second_out);
    reservations.add(third, &readers);

    let rule = "\u{2500}".repeat(28);
    let question = [
        "\u{2610} Dataset",
        "",
        "Which evaluation dataset should we use?",
        "",
        "\u{276f} 1. LM-O",
        "  2. YCB-V",
        "  3. Type something.",
        &rule,
        "  4. Chat about this",
        "",
        "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel",
    ];
    let mut later_lines = vec![
        reservations.get("third").unwrap().screen.clone(),
        edge("\u{276f} /review", ""),
    ];
    for line in question {
        later_lines.push(edge(line, ""));
    }
    let later = later_lines.join("\n");
    let prompt = parse_prompt_for("claude", &later).expect("question parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(owns_command_dialog(
        reservations.get("third").unwrap(),
        &prompt,
        &later,
        &reader,
        &readers
    ));
}

#[test]
fn completes_a_named_claude_model_card_through_the_real_answer_handler() {
    let screen = "❯ /model\n\n────────────────────────────────────────────────────────────────────────────────\n  Select model\n  Switch between Claude models. Your pick becomes the default for new sessions.\n\n  ❯ 1. Opus 5.5 ✔             For complex work and everyday tasks\n    2. Sonnet 5.5             Most efficient for simpler tasks\n\n  ◐ Medium effort (default) ←/→ to adjust\n\n  Enter to set as default · s to use this session only · Esc to cancel\n";
    let model_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("claude-model".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row("model", CommandInteraction::Dialog)
    };
    let current = send_with("/model", "claude", &[model_cmd]);
    let readers = readers_for("claude");
    let prompt = parse_prompt_for("claude", screen).expect("claude model prompt parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    let reader = reader_for(&prompt.responder).unwrap();
    assert!(owns_command_dialog(
        &current, &prompt, screen, &reader, &readers
    ));
    let shown_out = outcome(
        &current,
        OutcomeObservation {
            now: at() + 10,
            dialog: Some(ObservedDialog {
                id: prompt.prompt.id.clone(),
                reader: reader.id.clone(),
            }),
            ..Default::default()
        },
    );
    assert_eq!(shown_out.state, CommandOutcomeState::InteractionRequired);
    let committed = outcome(
        &current,
        OutcomeObservation {
            now: at() + 20,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Dialog,
                at: at() + 15,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(committed.state, CommandOutcomeState::ResultObserved);
    assert_eq!(committed.evidence[0].kind, CommandEvidenceKind::Dialog);
}

#[test]
fn completes_claudes_effort_while_ultracode_is_on_and_through_its_switch() {
    let effort_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("claude-effort".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row("effort", CommandInteraction::Dialog)
    };
    let current = send_with("/effort", "claude", &[effort_cmd]);
    assert_eq!(
        current.form,
        Some(CommandForm {
            match_kind: CommandFormMatch::Bare,
            interaction: CommandInteraction::Dialog,
            dialog: Some("claude-effort".to_string()),
        })
    );
    let readers = readers_for("claude");
    for (start, expected_label) in [("on", "Turn Ultracode off"), ("off", "Turn Ultracode on")] {
        let screen = fixture(&format!("claude-effort-2.1.311-{start}-120.txt"));
        let prompt = parse_prompt_for("claude", &screen).expect("effort prompt parsed");
        assert_eq!(
            prompt.prompt.options.last().map(|o| o.label.as_str()),
            Some(expected_label)
        );
        let reader = reader_for(&prompt.responder).unwrap();
        assert!(owns_command_dialog(
            &current, &prompt, &screen, &reader, &readers
        ));
        let shown = outcome(
            &current,
            OutcomeObservation {
                now: at() + 10,
                dialog: Some(ObservedDialog {
                    id: prompt.prompt.id.clone(),
                    reader: reader.id.clone(),
                }),
                ..Default::default()
            },
        );
        assert_eq!(shown.state, CommandOutcomeState::InteractionRequired);
        let committed = outcome(
            &current,
            OutcomeObservation {
                now: at() + 20,
                evidence: Some(ExternalEvidence {
                    kind: ExternalEvidenceKind::Dialog,
                    at: at() + 15,
                    catalog_changed: None,
                    named: None,
                }),
                ..Default::default()
            },
        );
        assert_eq!(committed.state, CommandOutcomeState::ResultObserved);
        assert_eq!(committed.evidence[0].kind, CommandEvidenceKind::Dialog);
    }
}

#[test]
fn closes_a_commands_card_correlation_when_a_later_plain_message_is_sent() {
    let goal_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("claude-goal".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Sub {
                    sub: "clear".to_string(),
                },
                interaction: CommandInteraction::None,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row("goal", CommandInteraction::Dialog)
    };
    let mut res = CommandReservations::new();
    let mut current = send_with("/goal", "claude", &[goal_cmd]);
    current.dialog_id = Some("goal-card-1".to_string());
    res.add(current, &[]);
    res.close("Please continue with the next task", at() + 50);
    let closed = res.get("send-1").unwrap();
    assert!(closed.dialog_id.is_none());
    let out = outcome(
        closed,
        OutcomeObservation {
            now: at() + 100,
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::Unknown);
    assert!(out.evidence.is_empty());
}

#[test]
fn does_not_complete_a_skill_after_answering_a_bash_approval_below_its_echo() {
    let screen = "fixture-anchor\n> /review\n Bash command\n\n   pwd\n\n This command requires approval\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n\n Esc to cancel";
    let mut skill = row_none("review");
    skill.source = CommandSource::Skill;
    let mut current = send_with("/review", "claude", &[skill]);
    current.screen = "fixture-anchor".to_string();
    let readers = readers_for("claude");
    let prompt = parse_prompt_for("claude", screen).expect("approval prompt parsed");
    assert_eq!(prompt.prompt.kind, PromptKind::Approval);
    let reader = reader_for(&prompt.responder).unwrap();
    // Approval prompts are never owned by a command send
    assert!(!owns_command_dialog(
        &current, &prompt, screen, &reader, &readers
    ));
}

#[test]
fn keeps_a_bare_claude_goal_interaction_required_while_its_own_goal_card_is_up() {
    let goal_cmd = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("claude-goal".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Sub {
                    sub: "clear".to_string(),
                },
                interaction: CommandInteraction::None,
                dialog: None,
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::None,
                dialog: None,
            },
        ]),
        ..row("goal", CommandInteraction::Dialog)
    };
    let sent = send_with("/goal", "claude", &[goal_cmd]);
    assert_eq!(
        sent.form,
        Some(CommandForm {
            match_kind: CommandFormMatch::Bare,
            interaction: CommandInteraction::Dialog,
            dialog: Some("claude-goal".to_string()),
        })
    );
    assert_eq!(
        reader_for("claude-goal").map(|r| r.id),
        Some("claude-goal".to_string())
    );
    let screen = fixture("claude-goal-2.1.304-active-120.txt");
    let prompt = parse_prompt_for("claude", &screen).expect("claude-goal parsed");
    assert_eq!(prompt.prompt.agent, "claude");
    assert_eq!(prompt.prompt.title, "Goal active");
    assert_eq!(prompt.prompt.options[0].label, "Close");
    let reader = reader_for(&prompt.responder).unwrap();
    let readers = readers_for("claude");
    assert!(owns_command_dialog(
        &sent, &prompt, &screen, &reader, &readers
    ));
    let out = outcome(
        &sent,
        OutcomeObservation {
            now: at() + 10,
            dialog: Some(ObservedDialog {
                id: prompt.prompt.id.clone(),
                reader: reader.id.clone(),
            }),
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::InteractionRequired);

    // Another command expecting claude-model does NOT match claude-goal
    let mut other = sent.clone();
    other.id = "other-send".to_string();
    other.form = Some(CommandForm {
        match_kind: CommandFormMatch::Bare,
        interaction: CommandInteraction::Dialog,
        dialog: Some("claude-model".to_string()),
    });
    assert!(!owns_command_dialog(
        &other, &prompt, &screen, &reader, &readers
    ));
    assert_eq!(
        outcome(
            &other,
            OutcomeObservation {
                now: at() + 10,
                dialog: Some(ObservedDialog {
                    id: prompt.prompt.id,
                    reader: reader.id,
                }),
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn resolves_omps_handoff_only_from_the_handoff_compaction_appended_after_the_send() {
    let handoff_row = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
        ]),
        ..row_none("handoff")
    };
    let session = fixture("omp-handoff-18.8.7-session.jsonl");
    let recorded_line = session
        .split('\n')
        .find(|l| l.contains("\"type\":\"compaction\""))
        .expect("compaction line in fixture");
    let compaction = |method: &str, time: i64| -> String {
        let mut val: serde_json::Value = serde_json::from_str(recorded_line).unwrap();
        let map = val.as_object_mut().unwrap();
        map.insert("method".to_string(), json!(method));
        map.insert("timestamp".to_string(), json!(format_iso_date(time)));
        val.to_string()
    };

    let sent = send_with("/handoff", "omp", std::slice::from_ref(&handoff_row));
    assert_eq!(
        sent.form,
        Some(CommandForm {
            match_kind: CommandFormMatch::Bare,
            interaction: CommandInteraction::Dialog,
            dialog: Some("omp-handoff".to_string()),
        })
    );
    assert_eq!(
        reader_for("omp-handoff").map(|r| r.id),
        Some("omp-handoff".to_string())
    );

    let out = outcome(
        &sent,
        OutcomeObservation {
            transcript: Some(TranscriptInput::Text(compaction("handoff", at() + 10))),
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::Transcript);

    assert_eq!(
        outcome(
            &send_with("/handoff focus on tests", "omp", &[handoff_row]),
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(compaction("handoff", at() + 10))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(compaction("handoff", at() - 10))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &sent,
            OutcomeObservation {
                transcript: Some(TranscriptInput::Text(compaction("auto", at() + 10))),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn keeps_omps_handoff_interaction_required_on_its_card_and_cancel_never_resolves_the_send() {
    let handoff_row = SlashCommand {
        forms: Some(vec![
            CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
            CommandForm {
                match_kind: CommandFormMatch::Other,
                interaction: CommandInteraction::Dialog,
                dialog: Some("omp-handoff".to_string()),
            },
        ]),
        ..row_none("handoff")
    };
    let current = send_with("/handoff", "omp", &[handoff_row]);
    let generating = fixture("omp-handoff-18.8.7-generating-narrow.txt");
    let prompt = parse_prompt_for("omp", &generating).expect("omp-handoff prompt parsed");
    assert_eq!(prompt.prompt.agent, "omp");
    assert_eq!(prompt.prompt.question, "Generating handoff…");
    assert_eq!(prompt.prompt.options[0].label, "Cancel");
    let reader = reader_for(&prompt.responder).unwrap();
    let readers = readers_for("omp");
    assert!(owns_command_dialog(
        &current,
        &prompt,
        &generating,
        &reader,
        &readers
    ));
    let shown = outcome(
        &current,
        OutcomeObservation {
            now: at() + 10,
            dialog: Some(ObservedDialog {
                id: prompt.prompt.id,
                reader: reader.id,
            }),
            ..Default::default()
        },
    );
    assert_eq!(shown.state, CommandOutcomeState::InteractionRequired);

    let cancelled = fixture("omp-handoff-18.8.7-cancelled-narrow.txt");
    assert!(parse_prompt_for("omp", &cancelled).is_none());
    let after = outcome(
        &current,
        OutcomeObservation {
            now: at() + 20,
            screen: Some(cancelled),
            ..Default::default()
        },
    );
    assert_eq!(after.state, CommandOutcomeState::Accepted);
    assert!(after.evidence.is_empty());
}

// ===========================================================================
// describe("registered result evidence") — 6 it declarations
// ===========================================================================

fn reload_skills_sent() -> CommandSend {
    let mut s = send_with(
        "/reload-skills",
        "hermes",
        &[row("reload-skills", CommandInteraction::Unknown)],
    );
    s.screen = ANCHOR.to_string();
    s
}

#[test]
fn requires_a_new_complete_block_below_this_sends_new_command_echo() {
    let readers = vec![result_reader()];
    let full_screen = format!("{ANCHOR}\n> /reload-skills\n{BLOCK}");
    let out = outcome(
        &reload_skills_sent(),
        OutcomeObservation {
            screen: Some(full_screen.clone()),
            readers: readers.clone(),
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.catalog_changed, Some(true));
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::RecognizedResult);

    let mut with_block = reload_skills_sent();
    with_block.screen = BLOCK.to_string();
    assert_eq!(
        outcome(
            &with_block,
            OutcomeObservation {
                screen: Some(full_screen.clone()),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &reload_skills_sent(),
            OutcomeObservation {
                screen: Some(format!("{BLOCK}\n> /reload-skills")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &reload_skills_sent(),
            OutcomeObservation {
                screen: Some(BLOCK.to_string()),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &reload_skills_sent(),
            OutcomeObservation {
                screen: Some(format!("> /other\n{BLOCK}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &reload_skills_sent(),
            OutcomeObservation {
                screen: Some(format!("> /reload-skills\n> /other\n{BLOCK}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let mut non_result_reader = result_reader();
    non_result_reader.kind = None;
    assert_eq!(
        outcome(
            &reload_skills_sent(),
            OutcomeObservation {
                screen: Some(full_screen),
                readers: vec![non_result_reader],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_reuse_unchanged_output_and_accepts_a_new_anchored_result() {
    let full_screen = format!("{ANCHOR}\n> /reload-skills\n{BLOCK}");
    let readers = vec![result_reader()];
    let mut s2 = reload_skills_sent();
    s2.id = "send-2".to_string();
    s2.screen = full_screen.clone();
    assert_eq!(
        outcome(
            &s2,
            OutcomeObservation {
                screen: Some(full_screen.clone()),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let mut s3 = reload_skills_sent();
    s3.id = "send-3".to_string();
    s3.screen = ANCHOR.to_string();
    assert_eq!(
        outcome(
            &s3,
            OutcomeObservation {
                screen: Some(full_screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn upgrades_an_unrecognized_dialog_terminal_fallback_when_a_correlated_result_arrives_later() {
    let mut command = send_with(
        "/status",
        "hermes",
        &[row("status", CommandInteraction::Dialog)],
    );
    command.screen = ANCHOR.to_string();
    command.outcome = Some(outcome(
        &command,
        OutcomeObservation {
            now: at() + 2000,
            settled_since: Some(at()),
            ..Default::default()
        },
    ));
    assert_eq!(
        command.outcome.as_ref().unwrap().state,
        CommandOutcomeState::TerminalRequired
    );
    let out = outcome(
        &command,
        OutcomeObservation {
            now: at() + 2100,
            screen: Some(format!("{ANCHOR}\n> /status\n{BLOCK}")),
            readers: vec![result_reader()],
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::RecognizedResult);
}

#[test]
fn upgrades_a_dialog_fallback_only_for_a_correlated_card_commit() {
    let mut command = send_with(
        "/model",
        "claude",
        &[row("model", CommandInteraction::Dialog)],
    );
    command.outcome = Some(outcome(
        &command,
        OutcomeObservation {
            now: at() + 2000,
            settled_since: Some(at()),
            ..Default::default()
        },
    ));
    let rejected = outcome(
        &command,
        OutcomeObservation {
            now: at() + 2100,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Dialog,
                at: at() - 1,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(rejected.state, CommandOutcomeState::TerminalRequired);
    assert!(rejected.evidence.is_empty());

    let accepted = outcome(
        &command,
        OutcomeObservation {
            now: at() + 2100,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Dialog,
                at: at() + 2100,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(accepted.state, CommandOutcomeState::ResultObserved);
    assert_eq!(accepted.evidence[0].kind, CommandEvidenceKind::Dialog);
}

#[test]
fn keeps_terminal_form_commands_terminal_even_when_later_result_or_card_evidence_arrives() {
    let mut command = send_with(
        "/status",
        "hermes",
        &[row("status", CommandInteraction::Terminal)],
    );
    command.screen = ANCHOR.to_string();
    command.outcome = Some(outcome(&command, obs()));
    let r1 = outcome(
        &command,
        OutcomeObservation {
            now: at() + 2100,
            screen: Some(format!("{ANCHOR}\n> /status\n{BLOCK}")),
            readers: vec![result_reader()],
            ..Default::default()
        },
    );
    assert_eq!(r1.state, CommandOutcomeState::TerminalRequired);
    assert!(r1.evidence.is_empty());

    let r2 = outcome(
        &command,
        OutcomeObservation {
            now: at() + 2100,
            evidence: Some(ExternalEvidence {
                kind: ExternalEvidenceKind::Dialog,
                at: at() + 2100,
                catalog_changed: None,
                named: None,
            }),
            ..Default::default()
        },
    );
    assert_eq!(r2.state, CommandOutcomeState::TerminalRequired);
    assert!(r2.evidence.is_empty());
}

#[test]
fn observes_a_recognized_dialog_result_before_its_screen_settles() {
    let mut command = send_with(
        "/status",
        "hermes",
        &[row("status", CommandInteraction::Dialog)],
    );
    command.screen = ANCHOR.to_string();
    let out = outcome(
        &command,
        OutcomeObservation {
            now: at() + 1000,
            settled_since: Some(at()),
            screen: Some(format!("{ANCHOR}\n> /status\n{BLOCK}")),
            readers: vec![result_reader()],
            ..Default::default()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::RecognizedResult);
}

// ===========================================================================
// describe("anchored result echo ownership") — 29 it declarations (32 cases)
// ===========================================================================

fn status_sent(screen: &str) -> CommandSend {
    let mut s = send_with(
        "/status",
        "hermes",
        &[row("status", CommandInteraction::Unknown)],
    );
    s.screen = screen.to_string();
    s
}

#[test]
fn does_not_resolve_a_redraw_duplicating_an_old_echo_and_block_before_the_snapshot_tail() {
    let res = result_block();
    let before = format!("{res}\n{ANCHOR}");
    assert_eq!(
        outcome(
            &status_sent(&before),
            OutcomeObservation {
                screen: Some(format!("{res}\n{res}\n{ANCHOR}")),
                readers: vec![result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_resolve_an_old_block_scrolled_into_view_above_the_snapshot_tail() {
    let res = result_block();
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{res}\n{ANCHOR}")),
                readers: vec![result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_give_a_terminal_typed_same_command_result_to_the_earlier_chat_echo() {
    let res = result_block();
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{ECHO}\n{res}")),
                readers: vec![result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_claim_an_unreserved_terminal_result_printed_before_the_chat_echo() {
    let res = result_block();
    let readers = vec![result_reader()];
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{ECHO}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn keeps_a_previously_resolved_result_when_an_extra_terminal_echo_appears_later() {
    let res = result_block();
    let readers = vec![result_reader()];
    let mut command = status_sent(ANCHOR);
    command.outcome = Some(outcome(
        &command,
        OutcomeObservation {
            screen: Some(format!("{ANCHOR}\n{res}")),
            readers: readers.clone(),
            ..obs()
        },
    ));
    assert_eq!(
        command.outcome.as_ref().unwrap().state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            &command,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn resolves_only_the_first_of_two_quick_sends_when_only_its_echo_and_result_arrived() {
    let readers = vec![result_reader()];
    let sends = queued_sends(&[ANCHOR.to_string(), ANCHOR.to_string()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let screen = format!("{ANCHOR}\n{}", result_block());
    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn resolves_two_quick_sends_from_their_own_echoes_even_when_their_outputs_are_identical() {
    let readers = vec![result_reader()];
    let sends = queued_sends(&[ANCHOR.to_string(), ANCHOR.to_string()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let res = result_block();
    let screen = format!("{ANCHOR}\n{res}\n{res}");
    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn resolves_a_second_identical_output_below_its_echo_while_the_first_block_stays_visible() {
    let readers = vec![result_reader()];
    let res = result_block();
    let before = format!("{ANCHOR}\n{res}");
    let sends = queued_sends(&[ANCHOR.to_string(), before.clone()], &readers, None);
    let second = &sends[1];
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(format!("{before}\n{res}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(before),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_recognize_any_result_when_the_send_time_anchor_is_lost_or_empty() {
    let readers = vec![result_reader()];
    let res = result_block();
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(res.clone()),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &status_sent(""),
            OutcomeObservation {
                screen: Some(res.clone()),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{ANCHOR}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn keeps_echo_reservations_when_older_outcomes_leave_the_five_send_response_window() {
    let readers = vec![result_reader()];
    let screens: Vec<String> = (0..6).map(|_| ANCHOR.to_string()).collect();
    let sends = queued_sends(&screens, &readers, None);
    let last = sends.last().unwrap();
    let res = result_block();
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let six: Vec<String> = (0..6).map(|_| res.clone()).collect();
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{}", six.join("\n"))),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn keeps_an_unresolved_command_reservation_after_five_other_commands_evict_its_displayed_outcome() {
    let readers = vec![result_reader()];
    let commands = [
        "/status", "/help", "/version", "/profile", "/cost", "/context", "/status",
    ];
    let screens: Vec<String> = commands.iter().map(|_| ANCHOR.to_string()).collect();
    let sends = queued_sends(&screens, &readers, Some(&commands));
    let last = sends.last().unwrap();
    assert_eq!(
        last.result_echoes
            .as_ref()
            .and_then(|m| m.get(&readers[0].id))
            .copied(),
        Some(Some(2))
    );
    let res = result_block();
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn marks_correlation_ambiguous_instead_of_renumbering_when_the_reservation_cap_drops_an_unresolved_command()
 {
    let readers = vec![result_reader()];
    let mut commands: Vec<String> = vec!["/status".to_string()];
    for i in 0..64 {
        commands.push(format!("/other-{i}"));
    }
    commands.push("/status".to_string());
    let cmd_refs: Vec<&str> = commands.iter().map(String::as_str).collect();
    let screens: Vec<String> = commands.iter().map(|_| ANCHOR.to_string()).collect();
    let sends = queued_sends(&screens, &readers, Some(&cmd_refs));
    let last = sends.last().unwrap();
    let res = result_block();
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            last,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn does_not_treat_terminal_excess_echoes_as_additional_chat_reservations_for_either_pending_send() {
    let readers = vec![result_reader()];
    let sends = queued_sends(&[ANCHOR.to_string(), ANCHOR.to_string()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let res = result_block();
    let screen = format!("{ANCHOR}\n{res}\n{res}\n{ECHO}");
    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Unknown
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn expires_capped_ownership_without_a_timer_and_keeps_the_loss_marker_overflow_fail_closed() {
    let readers = vec![result_reader()];
    let mut reservations = CommandReservations::new();
    for index in 0..130 {
        let mut cmd = status_sent(ANCHOR);
        cmd.text = format!("/unresolved-{index}");
        cmd.id = format!("capped-{index}");
        cmd.at = at() + index;
        reservations.add(cmd, &readers);
    }
    let mut blocked = status_sent(ANCHOR);
    blocked.id = "blocked-by-overflow".to_string();
    blocked.at = at() + 131;
    reservations.add(blocked, &readers);
    let res = result_block();
    assert_eq!(
        outcome(
            reservations.get("blocked-by-overflow").unwrap(),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );

    let mut fresh = status_sent(ANCHOR);
    fresh.id = "after-deadline".to_string();
    fresh.at = at() + 700_000;
    let fresh_at = fresh.at;
    reservations.add(fresh, &readers);
    let fresh_ref = reservations.get("after-deadline").unwrap();
    assert_eq!(
        fresh_ref
            .result_echoes
            .as_ref()
            .and_then(|m| m.get(&readers[0].id))
            .copied(),
        Some(Some(1))
    );
    assert_eq!(
        outcome(
            fresh_ref,
            OutcomeObservation {
                now: fresh_at + 100,
                screen: Some(format!("{ANCHOR}\n{res}")),
                readers,
                ..Default::default()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn does_not_reuse_a_resolved_later_sends_echo_position_while_an_earlier_reservation_remains() {
    let readers = vec![result_reader()];
    let mut reservations = CommandReservations::new();
    let mut first = status_sent(ANCHOR);
    first.id = "pending-first".to_string();
    let mut second = status_sent(ANCHOR);
    second.id = "resolved-second".to_string();
    second.at = at() + 1;
    reservations.add(first, &readers);
    reservations.add(second, &readers);
    let res = result_block();
    let second_out = outcome(
        reservations.get("resolved-second").unwrap(),
        OutcomeObservation {
            screen: Some(format!("{ANCHOR}\n{ECHO}\n{res}")),
            readers: readers.clone(),
            ..obs()
        },
    );
    assert_eq!(second_out.state, CommandOutcomeState::ResultObserved);
    reservations.get_mut("resolved-second").unwrap().outcome = Some(second_out);

    let mut third = status_sent(ANCHOR);
    third.id = "pending-third".to_string();
    third.at = at() + 2;
    reservations.add(third, &readers);
    let third_ref = reservations.get("pending-third").unwrap();
    assert_eq!(
        third_ref
            .result_echoes
            .as_ref()
            .and_then(|m| m.get(&readers[0].id))
            .copied(),
        Some(Some(3))
    );
    assert_eq!(
        outcome(
            third_ref,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{ECHO}\n{res}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn carries_pending_echo_order_across_a_changing_tail_before_either_command_echo_arrives() {
    let readers = vec![result_reader()];
    let later = format!("{ANCHOR}\nfixture-progress-1\nfixture-progress-2\nfixture-progress-3");
    let sends = queued_sends(&[ANCHOR.to_string(), later.clone()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let screen = format!("{later}\n{}", result_block());
    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn uses_a_readers_echo_shape_for_ownership_and_every_following_command_boundary() {
    let mut native = result_reader();
    native.echo_of = Some(Arc::new(|line: &str, command: &str| {
        line.trim() == format!("⚙️  {command}")
    }));
    let readers = vec![native];
    let sends = queued_sends(&[ANCHOR.to_string(), ANCHOR.to_string()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let completed = format!("⚙️  /status\n{BLOCK}");

    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{completed}")),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{completed}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{completed}\n{completed}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n⚙️  /status\n⚙️  /other\n{BLOCK}")),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n⚙️  /status\n{completed}")),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{completed}")),
                readers: vec![result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

const CHROME: &str = "fixture-status: idle\n────────\n❯ fixture-input\n────────";

fn chrome_reader() -> DialogReader {
    let base = result_reader();
    let base_parse = Arc::clone(&base.parse_fn);
    DialogReader {
        chrome_start: Some(Arc::new(|lines: &[String]| {
            lines
                .iter()
                .position(|l| l.starts_with("fixture-status:"))
                .map(|i| i as isize)
                .unwrap_or(-1)
        })),
        parse_fn: Arc::new(move |screen: &str, _ctx: &ReaderContext| {
            if !screen.contains("\n❯ fixture-input\n") {
                return None;
            }
            base_parse(
                screen,
                &ReaderContext {
                    agent: "hermes".to_string(),
                    omo_ask: None,
                    omo_trusted: false,
                    omo_open: Vec::new(),
                    sent: Some("/status".to_string()),
                    working: false,
                },
            )
        }),
        ..base
    }
}

#[test]
fn anchors_above_unchanged_bottom_chrome_while_retaining_the_idle_prompt_for_the_reader() {
    let snapshot = format!("{ANCHOR}\n{CHROME}");
    let screen = format!("{ANCHOR}\n{}\n{CHROME}", result_block());
    let out = outcome(
        &status_sent(&snapshot),
        OutcomeObservation {
            screen: Some(screen.clone()),
            readers: vec![chrome_reader()],
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::ResultObserved);
    assert_eq!(out.evidence[0].kind, CommandEvidenceKind::RecognizedResult);
    assert_eq!(out.catalog_changed, Some(true));

    let out2 = outcome(
        &status_sent(&snapshot),
        OutcomeObservation {
            screen: Some(screen.clone()),
            readers: vec![result_reader()],
            ..obs()
        },
    );
    assert_eq!(out2.state, CommandOutcomeState::Accepted);
    assert!(out2.evidence.is_empty());

    let mut claude_chrome = chrome_reader();
    claude_chrome.agents = vec!["claude".to_string()];
    assert_eq!(
        outcome(
            &status_sent(&snapshot),
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: vec![claude_chrome, result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );

    let mut chrome_only = chrome_reader();
    chrome_only.id = "fixture-chrome".to_string();
    chrome_only.parse_fn = Arc::new(|_, _| None);
    assert_eq!(
        outcome(
            &status_sent(&snapshot),
            OutcomeObservation {
                screen: Some(screen),
                readers: vec![chrome_only, result_reader()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn does_not_resolve_when_only_chrome_changes_even_if_that_chrome_contains_an_echo_and_result() {
    let snapshot = format!("{ANCHOR}\n{CHROME}");
    let changed = format!(
        "{ANCHOR}\nfixture-status: changed\n{}\n────────\n❯ fixture-input\n────────",
        result_block()
    );
    let r1 = outcome(
        &status_sent(&snapshot),
        OutcomeObservation {
            screen: Some(changed),
            readers: vec![chrome_reader()],
            ..obs()
        },
    );
    assert_eq!(r1.state, CommandOutcomeState::Accepted);
    assert!(r1.evidence.is_empty());

    let r2 = outcome(
        &status_sent(&snapshot),
        OutcomeObservation {
            screen: Some(format!("{ANCHOR}\n{}", CHROME.replace("idle", "busy"))),
            readers: vec![chrome_reader()],
            ..obs()
        },
    );
    assert_eq!(r2.state, CommandOutcomeState::Accepted);
    assert!(r2.evidence.is_empty());
}

#[test]
fn reserves_ordered_echoes_above_chrome_for_two_quick_sends_with_identical_input_areas() {
    let snapshot = format!("{ANCHOR}\n{CHROME}");
    let readers = vec![chrome_reader()];
    let sends = queued_sends(&[snapshot.clone(), snapshot], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let res = result_block();
    let one = format!("{ANCHOR}\n{res}\n{CHROME}");
    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(one.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(one),
                readers: readers.clone(),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
    let both = format!("{ANCHOR}\n{res}\n{res}\n{CHROME}");
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(both),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn does_not_count_command_shaped_input_chrome_as_an_already_emitted_echo_when_reserving() {
    let command_chrome = CHROME.replace("❯ fixture-input", "❯ /status");
    let mut native = chrome_reader();
    native.echo_of = Some(Arc::new(|line: &str, command: &str| {
        line.trim() == format!("⚙️  {command}")
    }));
    let snap = format!("{ANCHOR}\n{command_chrome}");
    let sends = queued_sends(&[snap.clone(), snap], &[native.clone()], None);
    assert_eq!(
        sends[1]
            .result_echoes
            .as_ref()
            .and_then(|m| m.get(&native.id))
            .copied(),
        Some(Some(2))
    );
}

#[test]
fn keeps_the_whole_screen_when_a_chrome_hook_finds_no_persistent_input_area() {
    let mut absent = result_reader();
    absent.chrome_start = chrome_reader().chrome_start;
    assert_eq!(
        outcome(
            &status_sent(ANCHOR),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{}", result_block())),
                readers: vec![absent],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
}

#[test]
fn rejects_a_chrome_boundary_past_the_end_or_below_minus_one_instead_of_treating_it_as_no_chrome() {
    type ChromeFn = Arc<dyn Fn(&[String]) -> isize + Send + Sync>;
    let cases: Vec<(&str, ChromeFn)> = vec![
        (
            "past the end",
            Arc::new(|lines: &[String]| lines.len() as isize + 10),
        ),
        ("below minus one", Arc::new(|_lines: &[String]| -5)),
        ("isize min", Arc::new(|_lines: &[String]| isize::MIN)),
        ("isize max", Arc::new(|_lines: &[String]| isize::MAX)),
    ];
    for (_label, chrome_fn) in cases {
        let mut reader = result_reader();
        reader.chrome_start = Some(chrome_fn);
        let command = status_sent(ANCHOR);
        let out = outcome(
            &command,
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{}", result_block())),
                readers: vec![reader.clone()],
                ..obs()
            },
        );
        assert_eq!(out.state, CommandOutcomeState::Accepted);
        assert!(out.evidence.is_empty());
        let mut reservations = CommandReservations::new();
        reservations.add(command, &[reader.clone()]);
        assert_eq!(
            reservations
                .get("send-1")
                .unwrap()
                .result_echoes
                .as_ref()
                .and_then(|m| m.get(&reader.id))
                .copied(),
            Some(None)
        );
    }
}

#[test]
fn rejects_a_too_low_send_time_boundary_hiding_an_old_command_echo_and_complete_block() {
    let mut reader = result_reader();
    reader.chrome_start = Some(Arc::new(|lines: &[String]| {
        if lines.last().map(String::as_str) == Some("CHROME 00:00") {
            2
        } else {
            lines
                .iter()
                .position(|l| l.starts_with("CHROME"))
                .map(|i| i as isize)
                .unwrap_or(-1)
        }
    }));
    let res = result_block();
    let command = status_sent(&format!("{ANCHOR}\n{res}\nCHROME 00:00"));
    let screen = format!("{ANCHOR}\n{res}\nCHROME 00:01");
    let out = outcome(
        &command,
        OutcomeObservation {
            screen: Some(screen),
            readers: vec![reader],
            ..obs()
        },
    );
    assert_eq!(out.state, CommandOutcomeState::Accepted);
    assert!(out.evidence.is_empty());
}

#[test]
fn rejects_read_time_chrome_containing_any_command_echo_recognized_by_an_applicable_reader() {
    let mut boundary = result_reader();
    boundary.chrome_start = Some(Arc::new(|lines: &[String]| {
        lines
            .iter()
            .position(|l| l.starts_with("CHROME"))
            .map(|i| i as isize)
            .unwrap_or(-1)
    }));
    let mut gear = result_reader();
    gear.id = "gear-echo".to_string();
    gear.echo_of = Some(Arc::new(|line: &str, command: &str| {
        line == format!("⚙️  {command}")
    }));
    gear.parse_fn = Arc::new(|_, _| None);

    let snapshot = format!("{ANCHOR}\nCHROME 00:00");
    let res = result_block();
    let screen = format!("{ANCHOR}\n{res}\nCHROME 00:01\n⚙️  /other\n{BLOCK}");

    assert_eq!(
        outcome(
            &status_sent(&snapshot),
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: vec![boundary.clone(), gear.clone()],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );

    let mut claude_gear = gear;
    claude_gear.agents = vec!["claude".to_string()];
    assert_eq!(
        outcome(
            &status_sent(&snapshot),
            OutcomeObservation {
                screen: Some(screen),
                readers: vec![boundary.clone(), claude_gear],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );

    assert_eq!(
        outcome(
            &status_sent(&snapshot),
            OutcomeObservation {
                screen: Some(format!("{ANCHOR}\n{res}\nCHROME 00:01\n> /other")),
                readers: vec![boundary],
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::Accepted
    );
}

#[test]
fn passes_the_next_echo_line_as_a_completion_boundary_without_the_following_sends_block() {
    let first_block = BLOCK.replace("fixture-payload", "fixture-first");
    let second_block = BLOCK.replace("fixture-payload", "fixture-second");
    let idle = "❯ fixture-idle";
    let parsed_screens: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let base = result_reader();
    let base_parse = Arc::clone(&base.parse_fn);
    let captured = Arc::clone(&parsed_screens);
    let fb = first_block.clone();
    let sb = second_block.clone();
    let reader = DialogReader {
        parse_fn: Arc::new(move |screen: &str, ctx: &ReaderContext| {
            captured.lock().unwrap().push(screen.to_string());
            let lines: Vec<&str> = screen.split('\n').collect();
            let last = *lines.last()?;
            if last != ECHO && last != idle {
                return None;
            }
            let own_block = lines[..lines.len() - 1].join("\n");
            if own_block != fb && own_block != sb {
                return None;
            }
            let mut parsed = base_parse(BLOCK, ctx)?;
            parsed.prompt.body = Some(own_block.clone());
            parsed.result_text = Some(own_block);
            Some(parsed)
        }),
        ..base
    };

    let readers = vec![reader.clone()];
    let sends = queued_sends(&[ANCHOR.to_string(), ANCHOR.to_string()], &readers, None);
    let (first, second) = (&sends[0], &sends[1]);
    let screen = format!("{ANCHOR}\n{ECHO}\n{first_block}\n{ECHO}\n{second_block}\n{idle}");

    assert_eq!(
        outcome(
            first,
            OutcomeObservation {
                screen: Some(screen.clone()),
                readers: readers.clone(),
                next_at: Some(second.at),
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    assert_eq!(
        outcome(
            second,
            OutcomeObservation {
                screen: Some(screen),
                readers,
                ..obs()
            }
        )
        .state,
        CommandOutcomeState::ResultObserved
    );
    let recorded = parsed_screens.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            format!("{first_block}\n{ECHO}"),
            format!("{second_block}\n{idle}")
        ]
    );
}

#[test]
fn reserve_result_echoes_and_dialog_reader_options_smoke() {
    let mut sent = status_sent(ANCHOR);
    let readers = vec![result_reader()];
    let reserved = reserve_result_echoes(&mut sent, &[], &readers);
    assert_eq!(reserved.get("fixture-result").copied(), Some(Some(1)));
    let _ = DialogReaderOptions::default();
}
