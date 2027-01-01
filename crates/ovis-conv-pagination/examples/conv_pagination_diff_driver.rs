//! JSONL stdin/stdout differential test driver for `ovis-conv-pagination`.

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::rc::Rc;

use ovis_conv_pagination::{
    ConvPaginationError, ConversationDeltaCoalescer, ConversationDeltaEvent,
    ConversationDeltaMessage, ConversationPage, DeltaKind, StreamSource, TranscriptState,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    TranscriptPage {
        source: String,
        path: String,
        #[serde(default)]
        before: Option<String>,
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        prompts: Option<f64>,
        #[serde(default)]
        codex_home: Option<String>,
        #[serde(default)]
        pi_agent_dir_null: bool,
    },
    PiPageCacheUsage,
    LiveTurnCacheUsage,
    ForgetTranscriptState,
    ForgetPaneTranscriptState {
        pane_id: String,
    },
    RememberPaneRead {
        pane_id: String,
        path: String,
    },
    DeltaCoalesce {
        delay_ms: i64,
        max_bytes: usize,
        ops: Vec<DeltaOp>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DeltaOp {
    PushDelta {
        pane_id: String,
        kind: DeltaKind,
        delta: String,
        item_id: Option<String>,
        now_ms: i64,
    },
    PushReset {
        pane_id: String,
        kind: Option<DeltaKind>,
        is_final: bool,
        now_ms: i64,
    },
    Tick {
        now_ms: i64,
    },
    Stop,
}

fn handle_command(state: &mut TranscriptState, cmd: Command) -> Value {
    match cmd {
        Command::TranscriptPage {
            source,
            path,
            before,
            since,
            from,
            prompts,
            codex_home,
            pi_agent_dir_null,
        } => {
            let Ok(parsed_source) = StreamSource::parse(&source) else {
                return json!({ "error_kind": "unsupported_engine" });
            };
            let page = ConversationPage {
                before,
                since,
                from,
                history_id: None,
                prompts,
            };
            let codex_path = codex_home.map(PathBuf::from);
            let pi_dir = if pi_agent_dir_null { Some(None) } else { None };
            match state.transcript_page(
                parsed_source,
                PathBuf::from(&path).as_path(),
                &page,
                codex_path.as_deref(),
                pi_dir,
            ) {
                Ok(conv) => json!({
                    "error_kind": Value::Null,
                    "source": conv.source,
                    "turns": conv.turns,
                    "metadata": conv.metadata,
                    "cursor": conv.cursor,
                    "history_id": conv.history_id,
                    "abandoned": conv.abandoned,
                    "transcript_bytes": conv.transcript_bytes,
                }),
                Err(err) => {
                    let kind = match err {
                        ConvPaginationError::HistoryChanged => "history_changed",
                        ConvPaginationError::ConversationReadPending => "read_pending",
                        ConvPaginationError::ConversationUnavailable { .. } => "unavailable",
                        _ => "other_error",
                    };
                    json!({ "error_kind": kind, "message": err.to_string() })
                }
            }
        }
        Command::PiPageCacheUsage => {
            let usage = state.pi_page_cache_usage();
            json!({
                "pages": usage.pages,
                "settled": usage.settled,
                "within_budget": usage.within_budget,
            })
        }
        Command::LiveTurnCacheUsage => {
            let mut usage = state.live_turn_cache_usage();
            usage.paths.sort();
            json!({
                "paths": usage.paths,
                "within_budget": usage.within_budget,
            })
        }
        Command::ForgetTranscriptState => {
            state.forget_transcript_state();
            json!({ "forgotten": true })
        }
        Command::ForgetPaneTranscriptState { pane_id } => {
            state.forget_pane_transcript_state(&pane_id);
            json!({ "forgotten": true })
        }
        Command::RememberPaneRead { pane_id, path } => {
            state.remember_pane_read(&pane_id, &path);
            json!({ "remembered": true })
        }
        Command::DeltaCoalesce {
            delay_ms,
            max_bytes,
            ops,
        } => {
            let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> =
                Rc::new(RefCell::new(Vec::new()));
            let sink = Rc::clone(&frames);
            let mut coalescer = ConversationDeltaCoalescer::with_options(
                move |frame| sink.borrow_mut().push(frame),
                delay_ms,
                max_bytes,
            );
            for op in ops {
                match op {
                    DeltaOp::PushDelta {
                        pane_id,
                        kind,
                        delta,
                        item_id,
                        now_ms,
                    } => coalescer.push(
                        &pane_id,
                        ConversationDeltaEvent::Delta {
                            kind,
                            delta,
                            item_id,
                        },
                        now_ms,
                    ),
                    DeltaOp::PushReset {
                        pane_id,
                        kind,
                        is_final,
                        now_ms,
                    } => coalescer.push(
                        &pane_id,
                        ConversationDeltaEvent::Reset { kind, is_final },
                        now_ms,
                    ),
                    DeltaOp::Tick { now_ms } => coalescer.tick(now_ms),
                    DeltaOp::Stop => coalescer.stop(),
                }
            }
            let emitted = frames.borrow().clone();
            json!({ "frames": emitted })
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut state = TranscriptState::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Command>(&line) {
            Ok(cmd) => json!({ "ok": true, "result": handle_command(&mut state, cmd) }),
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        };
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}
