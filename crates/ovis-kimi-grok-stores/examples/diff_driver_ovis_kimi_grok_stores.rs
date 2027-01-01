//! NDJSON stdin/stdout differential test driver for `ovis-kimi-grok-stores`.
//!
//! Covers all 4 ported submodules: `kimi`, `grok_store`, `sqlite_snapshot`, and
//! `transcript_turns`.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::str::FromStr;

use ovis_herdr_client::PaneProcessInfo;
use ovis_kimi_grok_stores::error::StoreError;
use ovis_kimi_grok_stores::grok_store::{
    grok_active_session, grok_home_from_environment, grok_lsof_evidence, grok_pane_processes,
    grok_transcript_path, is_grok_executable,
};
use ovis_kimi_grok_stores::kimi::{
    KimiUndo, follow_kimi_undo, kimi_prompt, kimi_tool_output, parse_kimi_transcript,
};
use ovis_kimi_grok_stores::sqlite_snapshot::{
    CopyMode, HashMapSnapshotCache, SqliteOpenOptions, SqliteOpener, read_sqlite_snapshot,
};
use ovis_kimi_grok_stores::transcript_turns::{
    ClaudeBranch, PromptChain, StreamSource, TurnOpen, claude_command_echo_record, claude_forks,
    follow_claude_branch, opens_turn, turn_starts,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ParseKimiTranscript {
        text: String,
    },
    KimiPrompt {
        record: Value,
    },
    FollowKimiUndo {
        lines: Vec<String>,
    },
    KimiToolOutput {
        path: String,
        tool_ref: String,
        max_chars: usize,
    },
    IsGrokExecutable {
        exe_path: String,
    },
    GrokPaneProcesses {
        info: PaneProcessInfo,
    },
    GrokHomeFromEnv {
        environment: String,
    },
    GrokLsofEvidence {
        text: String,
    },
    GrokTranscriptPath {
        home: String,
        session: String,
    },
    GrokActiveSession {
        home: String,
        pid: u64,
        pid_start: u64,
    },
    SqliteSnapshotRead {
        db_path: String,
        max_bytes: u64,
        copy: String,
        mutate_during_read: bool,
    },
    OpensTurn {
        source: String,
        line: String,
    },
    TurnStarts {
        source: String,
        text: String,
    },
    ClaudeCommandEcho {
        entry: Value,
    },
    FollowClaudeBranch {
        lines: Vec<String>,
        floor: usize,
    },
}

struct BytesOpener;

impl SqliteOpener for BytesOpener {
    type Connection = (usize, bool);

    fn open(&self, options: &SqliteOpenOptions) -> Result<Self::Connection, StoreError> {
        let data = fs::read(&options.path).map_err(|e| StoreError::io(&options.path, e))?;
        Ok((data.len(), options.immutable))
    }
}

fn handle(req: Request) -> Value {
    match req {
        Request::ParseKimiTranscript { text } => {
            let turns = parse_kimi_transcript(&text);
            json!({ "ok": true, "turns": turns })
        }
        Request::KimiPrompt { record } => {
            let parts = kimi_prompt(&record);
            json!({ "ok": true, "parts": parts })
        }
        Request::FollowKimiUndo { lines } => {
            let mut undo = KimiUndo::default();
            let mut offset = 0usize;
            for line in &lines {
                let start = offset;
                let end = offset + line.len() + 1;
                follow_kimi_undo(&mut undo, line.as_bytes(), start, end);
                offset = end;
            }
            json!({
                "ok": true,
                "anchors": undo.anchors,
                "undone": undo.undone,
            })
        }
        Request::KimiToolOutput {
            path,
            tool_ref,
            max_chars,
        } => match kimi_tool_output(Path::new(&path), &tool_ref, max_chars) {
            Ok(val) => json!({ "ok": true, "output": val }),
            Err(_) => json!({ "ok": true, "output": Value::Null }),
        },
        Request::IsGrokExecutable { exe_path } => {
            json!({ "ok": true, "value": is_grok_executable(&exe_path) })
        }
        Request::GrokPaneProcesses { info } => {
            json!({ "ok": true, "pids": grok_pane_processes(&info) })
        }
        Request::GrokHomeFromEnv { environment } => {
            let home =
                grok_home_from_environment(&environment).map(|p| p.to_string_lossy().into_owned());
            json!({ "ok": true, "home": home })
        }
        Request::GrokLsofEvidence { text } => match grok_lsof_evidence(&text) {
            Ok(ev) => json!({ "ok": true, "evidence": ev }),
            Err(_) => json!({ "ok": true, "evidence": Value::Null }),
        },
        Request::GrokTranscriptPath { home, session } => {
            let path = grok_transcript_path(Path::new(&home), &session)
                .ok()
                .flatten()
                .map(|p| p.to_string_lossy().into_owned());
            json!({ "ok": true, "path": path })
        }
        Request::GrokActiveSession {
            home,
            pid,
            pid_start,
        } => {
            let id = grok_active_session(Path::new(&home), pid, pid_start)
                .ok()
                .flatten();
            json!({ "ok": true, "session_id": id })
        }
        Request::SqliteSnapshotRead {
            db_path,
            max_bytes,
            copy,
            mutate_during_read,
        } => {
            let mode = if copy == "always" {
                CopyMode::Always
            } else {
                CopyMode::Wal
            };
            let db_p = Path::new(&db_path);
            let res = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<(usize, bool)>, _>(
                db_p,
                &BytesOpener,
                |conn| {
                    if mutate_during_read {
                        let _ = fs::write(db_p, vec![0u8; conn.0 + 16]);
                    }
                    Ok(*conn)
                },
                None,
                max_bytes,
                None,
                mode,
            );
            match res {
                Ok((len, immutable)) => {
                    json!({ "ok": true, "available": true, "size": len, "immutable": immutable })
                }
                Err(_) => json!({ "ok": true, "available": false }),
            }
        }
        Request::OpensTurn { source, line } => match StreamSource::from_str(&source) {
            Ok(src) => {
                let open = match opens_turn(src, &line, None) {
                    TurnOpen::No => Value::Bool(false),
                    TurnOpen::Yes => Value::Bool(true),
                    TurnOpen::Inline => Value::String("inline".to_owned()),
                };
                json!({ "ok": true, "opens": open })
            }
            Err(_) => json!({ "ok": false, "error": "unsupported_engine" }),
        },
        Request::TurnStarts { source, text } => match StreamSource::from_str(&source) {
            Ok(src) => {
                let mut chain = PromptChain::default();
                let starts = turn_starts(text.as_bytes(), src, &mut chain, None);
                json!({ "ok": true, "starts": starts })
            }
            Err(_) => json!({ "ok": false, "error": "unsupported_engine" }),
        },
        Request::ClaudeCommandEcho { entry } => {
            json!({ "ok": true, "echo": claude_command_echo_record(&entry) })
        }
        Request::FollowClaudeBranch { lines, floor } => {
            let mut branch = ClaudeBranch::default();
            let mut offset = 0usize;
            for line in &lines {
                let start = offset;
                let end = offset + line.len() + 1;
                follow_claude_branch(&mut branch, line.as_bytes(), start, end, floor);
                offset = end;
            }
            json!({
                "ok": true,
                "last": branch.last,
                "forks": claude_forks(&branch),
            })
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(e) => json!({ "ok": false, "error": format!("parse_error: {e}") }),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
