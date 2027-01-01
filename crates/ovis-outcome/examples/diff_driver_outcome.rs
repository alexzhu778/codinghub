use std::io::{self, BufRead, Write};
use std::sync::Arc;

use ovis_dialogs_core::claude::readers as claude_readers;
use ovis_dialogs_core::shared::{
    CardWords, DialogReader, DialogReaderKind, HashedOverrides, ListMode, PromptDraft,
    PromptInternal, PromptKind, ReaderContext, RereadMode, finish_prompt,
};
use ovis_dialogs_core::without_claude_side_panel;
use ovis_outcome::{
    CommandOutcome, CommandReservations, CommandSend, CommandTranscriptRecord, ExternalEvidence,
    ObservedDialog, OutcomeObservation, SlashCommand, TranscriptInput, command_invocations,
    command_outcome, command_transcript_records, dialog_settling_screen, owns_command_dialog,
    reserve_result_echoes,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const BLOCK: &str = "RESULT-BEGIN\nfixture-payload\nRESULT-END";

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
        parse_fn: Arc::new(move |screen: &str, ctx: &ReaderContext| {
            if !screen.contains("\n❯ fixture-input\n") {
                return None;
            }
            base_parse(screen, ctx)
        }),
        ..base
    }
}

fn custom_echo_reader() -> DialogReader {
    let mut r = result_reader();
    r.echo_of = Some(Arc::new(|line: &str, command: &str| {
        line.trim() == format!("⚙️  {command}")
    }));
    r
}

fn readers_for_profile(profile: &str) -> Vec<DialogReader> {
    match profile {
        "claude" => {
            let mut r = claude_readers();
            r.sort_by_key(|x| x.priority);
            r
        }
        "result" => vec![result_reader()],
        "chrome" => vec![chrome_reader()],
        "custom_echo" => vec![custom_echo_reader()],
        _ => Vec::new(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObservationWire {
    now: i64,
    next_at: Option<i64>,
    screen: Option<String>,
    result_screen: Option<String>,
    top: Option<i64>,
    transcript: Option<TranscriptInput>,
    transcript_at: Option<i64>,
    dialog: Option<ObservedDialog>,
    waiting_since: Option<i64>,
    settled_since: Option<i64>,
    evidence: Option<ExternalEvidence>,
}

#[derive(Deserialize)]
#[serde(tag = "op")]
enum Request {
    #[serde(rename = "reset")]
    Reset,
    #[serde(rename = "commandInvocations")]
    CommandInvocations {
        agent: String,
        text: String,
        commands: Vec<SlashCommand>,
    },
    #[serde(rename = "commandTranscriptRecords")]
    CommandTranscriptRecords { text: String, start: usize },
    #[serde(rename = "dialogSettlingScreen")]
    DialogSettlingScreen {
        screen: String,
        agent: String,
        #[serde(rename = "readerProfile")]
        reader_profile: String,
    },
    #[serde(rename = "reserveResultEchoes")]
    ReserveResultEchoes {
        sent: Box<CommandSend>,
        previous: Vec<CommandSend>,
        #[serde(rename = "readerProfile")]
        reader_profile: String,
    },
    #[serde(rename = "res_add")]
    ResAdd {
        sent: Box<CommandSend>,
        #[serde(rename = "readerProfile")]
        reader_profile: String,
    },
    #[serde(rename = "res_prune")]
    ResPrune { now: i64 },
    #[serde(rename = "res_close")]
    ResClose { text: String, at: i64 },
    #[serde(rename = "res_observeTranscript")]
    ResObserveTranscript {
        identity: String,
        store: String,
        records: Vec<CommandTranscriptRecord>,
        through: Option<String>,
    },
    #[serde(rename = "res_setOutcome")]
    ResSetOutcome { id: String, outcome: CommandOutcome },
    #[serde(rename = "ownsCommandDialog")]
    OwnsCommandDialog {
        sent: Box<CommandSend>,
        screen: String,
        agent: String,
        #[serde(rename = "readerProfile")]
        reader_profile: String,
    },
    #[serde(rename = "commandOutcome")]
    CommandOutcome {
        #[serde(rename = "paneId")]
        pane_id: String,
        sent: Box<CommandSend>,
        observation: Box<ObservationWire>,
        #[serde(rename = "readerProfile")]
        reader_profile: String,
    },
}

#[derive(Serialize)]
struct SendSnapshot<'a> {
    id: &'a str,
    #[serde(rename = "resultEchoes")]
    result_echoes: &'a Option<indexmap::IndexMap<String, Option<usize>>>,
    #[serde(rename = "resultEchoLimit")]
    result_echo_limit: &'a Option<indexmap::IndexMap<String, Option<usize>>>,
    #[serde(rename = "countedCut")]
    counted_cut: Option<bool>,
    #[serde(rename = "closedAt")]
    closed_at: Option<i64>,
    #[serde(rename = "transcriptClosedAt")]
    transcript_closed_at: Option<i64>,
    #[serde(rename = "dialogId")]
    dialog_id: &'a Option<String>,
    #[serde(rename = "transcriptStore")]
    transcript_store: &'a Option<String>,
    #[serde(rename = "transcriptEcho")]
    transcript_echo: Option<usize>,
    #[serde(rename = "transcriptEvidence")]
    transcript_evidence: &'a Option<ovis_outcome::TranscriptEvidence>,
    #[serde(rename = "transcriptAmbiguous")]
    transcript_ambiguous: Option<bool>,
}

fn snapshot_sends(res: &CommandReservations) -> Value {
    let list: Vec<SendSnapshot<'_>> = res
        .sends()
        .iter()
        .map(|s| SendSnapshot {
            id: &s.id,
            result_echoes: &s.result_echoes,
            result_echo_limit: &s.result_echo_limit,
            counted_cut: s.counted_cut,
            closed_at: s.closed_at,
            transcript_closed_at: s.transcript_closed_at,
            dialog_id: &s.dialog_id,
            transcript_store: &s.transcript_store,
            transcript_echo: s.transcript_echo,
            transcript_evidence: &s.transcript_evidence,
            transcript_ambiguous: s.transcript_ambiguous,
        })
        .collect();
    serde_json::to_value(list).unwrap_or(Value::Null)
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut reservations = CommandReservations::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(err) => {
                let _ = writeln!(out, "{}", json!({ "error": err.to_string() }));
                let _ = out.flush();
                continue;
            }
        };

        let resp: Value = match req {
            Request::Reset => {
                reservations = CommandReservations::new();
                json!({ "ok": true })
            }
            Request::CommandInvocations {
                agent,
                text,
                commands,
            } => serde_json::to_value(command_invocations(&agent, &text, &commands))
                .unwrap_or(Value::Null),
            Request::CommandTranscriptRecords { text, start } => {
                serde_json::to_value(command_transcript_records(&text, start))
                    .unwrap_or(Value::Null)
            }
            Request::DialogSettlingScreen {
                screen,
                agent,
                reader_profile,
            } => {
                let readers = readers_for_profile(&reader_profile);
                Value::String(dialog_settling_screen(&screen, &agent, &readers))
            }
            Request::ReserveResultEchoes {
                mut sent,
                previous,
                reader_profile,
            } => {
                let readers = readers_for_profile(&reader_profile);
                let reserved = reserve_result_echoes(&mut sent, &previous, &readers);
                json!({
                    "reservations": reserved,
                    "countedCut": sent.counted_cut,
                })
            }
            Request::ResAdd {
                sent,
                reader_profile,
            } => {
                let readers = readers_for_profile(&reader_profile);
                reservations.add(*sent, &readers);
                snapshot_sends(&reservations)
            }
            Request::ResPrune { now } => {
                reservations.prune(now);
                snapshot_sends(&reservations)
            }
            Request::ResClose { text, at } => {
                reservations.close(&text, at);
                snapshot_sends(&reservations)
            }
            Request::ResObserveTranscript {
                identity,
                store,
                records,
                through,
            } => {
                reservations.observe_transcript(&identity, &store, &records, through.as_deref());
                snapshot_sends(&reservations)
            }
            Request::ResSetOutcome { id, outcome } => {
                if let Some(sent) = reservations.get_mut(&id) {
                    sent.outcome = Some(outcome);
                }
                snapshot_sends(&reservations)
            }
            Request::OwnsCommandDialog {
                sent,
                screen,
                agent,
                reader_profile,
            } => {
                let readers = readers_for_profile(&reader_profile);
                let cut;
                let parse_screen = if agent == "claude" {
                    cut = without_claude_side_panel(&screen);
                    cut.as_str()
                } else {
                    screen.as_str()
                };
                let ctx = ReaderContext {
                    agent: agent.clone(),
                    omo_ask: None,
                    omo_trusted: false,
                    omo_open: Vec::new(),
                    sent: None,
                    working: false,
                };
                let mut found: Option<(ovis_dialogs_core::ParsedPrompt, DialogReader)> = None;
                for r in &readers {
                    if r.kind == Some(DialogReaderKind::Result) {
                        continue;
                    }
                    if let Some(p) = r.parse(parse_screen, &ctx) {
                        found = Some((p, r.clone()));
                        break;
                    }
                }
                match found {
                    Some((prompt, reader)) => {
                        let owned = owns_command_dialog(&sent, &prompt, &screen, &reader, &readers);
                        json!({ "hasPrompt": true, "owned": owned })
                    }
                    None => json!({ "hasPrompt": false, "owned": false }),
                }
            }
            Request::CommandOutcome {
                pane_id,
                sent,
                observation,
                reader_profile,
            } => {
                let readers = readers_for_profile(&reader_profile);
                let obs = OutcomeObservation {
                    now: observation.now,
                    next_at: observation.next_at,
                    screen: observation.screen,
                    result_screen: observation.result_screen,
                    top: observation.top,
                    transcript: observation.transcript,
                    transcript_at: observation.transcript_at,
                    readers,
                    dialog: observation.dialog,
                    waiting_since: observation.waiting_since,
                    settled_since: observation.settled_since,
                    evidence: observation.evidence,
                };
                serde_json::to_value(command_outcome(&pane_id, &sent, &obs)).unwrap_or(Value::Null)
            }
        };

        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
