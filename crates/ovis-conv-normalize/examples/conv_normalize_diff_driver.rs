//! NDJSON stdio differential test driver for `ovis-conv-normalize`.
//!
//! Reads one JSON command per line from stdin and writes one JSON response per line
//! to stdout for 1:1 comparison against `ovis/server/conversation.ts` and
//! `ovis/server/conversation-metadata.ts`.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_conv_normalize::{
    ConversationMetadata, ConversationPage, ConversationSource, DEFAULT_PAGE_PROMPTS,
    MAX_PAGE_PROMPTS, MetadataFold, ParseTurnsOptions, RecognizedConversation, RevisionStat,
    RevisionTracker, StreamSource, ToldMode, claude_setting, metadata_head_text, page_prompts,
    parse_conversation_metadata, parse_turns, scan_history_boundary, with_told_mode,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    ParseMetadata {
        source: String,
        text: String,
        before: Option<ConversationMetadata>,
        pi_provider: Option<String>,
    },
    ClaudeSetting {
        entry: Value,
    },
    WithToldMode {
        answer: Box<RecognizedConversation>,
        told: Option<ToldMode>,
        session: String,
    },
    ParseTurns {
        source: String,
        text: String,
        max_turns: Option<usize>,
    },
    PagePrompts {
        prompts: Option<f64>,
    },
    RevisionCheck {
        path: String,
        #[serde(default)]
        reset: bool,
    },
    MetadataHeadParse {
        source: String,
        path: String,
        visible_start: usize,
    },
}

fn handle(cmd: Command, tracker: &mut RevisionTracker) -> Result<Value, String> {
    match cmd {
        Command::ParseMetadata {
            source,
            text,
            before,
            pi_provider,
        } => {
            let src = ConversationSource::parse(&source).map_err(|e| e.to_string())?;
            let mut fold = MetadataFold { pi_provider };
            let metadata =
                parse_conversation_metadata(&text, src, before.as_ref(), None, Some(&mut fold));
            Ok(json!({
                "metadata": metadata,
                "pi_provider": fold.pi_provider,
            }))
        }
        Command::ClaudeSetting { entry } => {
            let set = claude_setting(&entry);
            Ok(json!({
                "model": set.model,
                "has_effort": set.effort.is_some(),
                "effort": set.effort.flatten(),
            }))
        }
        Command::WithToldMode {
            answer,
            told,
            session,
        } => {
            let prev_version = answer.version.clone();
            let updated = with_told_mode(*answer, told.as_ref(), &session);
            Ok(json!({
                "metadata": updated.metadata,
                "version_changed": updated.version != prev_version,
            }))
        }
        Command::ParseTurns {
            source,
            text,
            max_turns,
        } => {
            let src = StreamSource::parse(&source).map_err(|e| e.to_string())?;
            let mut opts = ParseTurnsOptions {
                max_turns: max_turns.unwrap_or(usize::MAX),
                ..ParseTurnsOptions::unbounded()
            };
            let turns = parse_turns(src, None, &text, &mut opts).map_err(|e| e.to_string())?;
            Ok(json!({ "turns": turns }))
        }
        Command::PagePrompts { prompts } => {
            let page = ConversationPage {
                prompts,
                ..Default::default()
            };
            Ok(json!({
                "prompts": page_prompts(&page),
                "max": MAX_PAGE_PROMPTS,
                "default": DEFAULT_PAGE_PROMPTS,
            }))
        }
        Command::RevisionCheck { path, reset } => {
            if reset {
                tracker.clear();
            }
            let p = Path::new(&path);
            let stat = RevisionStat::from_path(p).map_err(|e| e.to_string())?;
            let history_id = tracker.history_identity(p, stat);
            Ok(json!({ "history_id": history_id }))
        }
        Command::MetadataHeadParse {
            source,
            path,
            visible_start,
        } => {
            let src = StreamSource::parse(&source).map_err(|e| e.to_string())?;
            let bytes = fs::read(&path).map_err(|e| e.to_string())?;
            let scan = scan_history_boundary(src, &bytes);
            let start = visible_start.min(bytes.len());
            let head = metadata_head_text(src, &bytes, &scan, start);
            let visible = String::from_utf8_lossy(&bytes[start..]);
            let combined = format!("{head}\n{visible}");
            let metadata = parse_conversation_metadata(&combined, src.into(), None, None, None);
            Ok(json!({
                "metadata": metadata,
                "floor": scan.floor,
            }))
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut tracker = RevisionTracker::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Command>(&line) {
            Ok(cmd) => match handle(cmd, &mut tracker) {
                Ok(result) => json!({ "ok": true, "result": result }),
                Err(error) => json!({ "ok": false, "error": error }),
            },
            Err(err) => json!({ "ok": false, "error": format!("decode error: {err}") }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
