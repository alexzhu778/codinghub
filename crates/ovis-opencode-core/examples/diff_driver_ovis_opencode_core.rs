//! NDJSON stdin/stdout differential test driver for `ovis-opencode-core`.
//!
//! Covers all 3 core submodules (`opencode`, `opencode_native`, `opencode_prompt`).

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use ovis_grok_omp_acp_readers::opencode_skill_attach::PromptPiece;
use ovis_opencode_core::{
    OpenCodePromptState, RowMeta, open_code_prompt_texts, opencode_database_path,
    opencode_read_key, opencode_record_inline, opencode_session_id, opencode_session_on_screen,
    opencode_tabs_on_with_reader, opencode_terminal_title, opencode_turns, page_start,
    skills_not_attached,
};
use ovis_outcome::CommandSend;
use ovis_pane_state::HerdrPane;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Deserialize)]
struct RecordInput {
    id: String,
    #[serde(rename = "type")]
    row_type: String,
    data: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct RowMetaInput {
    id: String,
    seq: i64,
    #[serde(rename = "type")]
    row_type: String,
    updated: i64,
    size: usize,
    #[serde(default, rename = "partsUpdated")]
    parts_updated: Option<String>,
    #[serde(default, rename = "partsMaxUpdated")]
    parts_max_updated: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    OpencodeDatabasePath {
        env: HashMap<String, String>,
        home: String,
    },
    OpencodeTerminalTitle {
        title: String,
    },
    OpencodeTabsOn {
        env: HashMap<String, String>,
        home: String,
    },
    OpencodeSessionId {
        pane: HerdrPane,
    },
    OpencodeSessionOnScreen {
        pane: HerdrPane,
    },
    OpencodeReadKey {
        path: String,
        session_id: String,
    },
    OpencodeTurns {
        rows: Vec<RecordInput>,
    },
    PageStart {
        rows: Vec<RowMetaInput>,
        floor: i64,
        widen: bool,
        window: usize,
        page_prompts: usize,
    },
    OpenCodePromptTexts {
        prompt: Vec<PromptPiece>,
    },
    SkillsNotAttached {
        sent: Box<CommandSend>,
        missed: Vec<String>,
    },
    PromptReset,
    PromptBegin {
        pane_id: String,
        session_id: String,
        now_ms: i64,
    },
    PromptReconcile {
        panes: Vec<HerdrPane>,
        now_ms: i64,
        #[serde(default)]
        bump_pane: Option<String>,
    },
    PromptPrune {
        now_ms: i64,
    },
    PromptForget {
        pane_id: String,
    },
    PromptClear,
}

#[derive(Debug, Serialize)]
struct PromptEntrySnapshot {
    pane_id: String,
    session_id: String,
    revision: u64,
    updated_at: i64,
}

#[derive(Debug, Serialize)]
struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn snapshot_prompt_state(state: &OpenCodePromptState) -> Vec<PromptEntrySnapshot> {
    state
        .entries
        .iter()
        .map(|(pane_id, entry)| PromptEntrySnapshot {
            pane_id: pane_id.clone(),
            session_id: entry.session_id.clone(),
            revision: entry.revision,
            updated_at: entry.updated_at,
        })
        .collect()
}

fn handle_request(req: Request, prompt_state: &mut OpenCodePromptState) -> Result<Value, String> {
    match req {
        Request::OpencodeDatabasePath { env, home } => {
            serde_json::to_value(opencode_database_path(&env, &home)).map_err(|e| e.to_string())
        }
        Request::OpencodeTerminalTitle { title } => {
            serde_json::to_value(opencode_terminal_title(&title)).map_err(|e| e.to_string())
        }
        Request::OpencodeTabsOn { env, home } => {
            let val = opencode_tabs_on_with_reader(&env, &home, |_| None);
            serde_json::to_value(val).map_err(|e| e.to_string())
        }
        Request::OpencodeSessionId { pane } => {
            serde_json::to_value(opencode_session_id(&pane)).map_err(|e| e.to_string())
        }
        Request::OpencodeSessionOnScreen { pane } => {
            serde_json::to_value(opencode_session_on_screen(&pane)).map_err(|e| e.to_string())
        }
        Request::OpencodeReadKey { path, session_id } => {
            serde_json::to_value(opencode_read_key(&path, &session_id)).map_err(|e| e.to_string())
        }
        Request::OpencodeTurns { rows } => {
            let records: Vec<_> = rows
                .iter()
                .map(|r| opencode_record_inline(&r.id, &r.row_type, &r.data))
                .collect();
            let turns = opencode_turns(&records);
            serde_json::to_value(turns).map_err(|e| e.to_string())
        }
        Request::PageStart {
            rows,
            floor,
            widen,
            window,
            page_prompts,
        } => {
            let meta: Vec<RowMeta> = rows
                .into_iter()
                .map(|r| RowMeta {
                    id: r.id,
                    seq: r.seq,
                    row_type: r.row_type,
                    updated: r.updated,
                    size: r.size,
                    parts_updated: r.parts_updated,
                    parts_max_updated: r.parts_max_updated,
                })
                .collect();
            let start = page_start(meta.iter(), floor, widen, window, page_prompts);
            serde_json::to_value(start).map_err(|e| e.to_string())
        }
        Request::OpenCodePromptTexts { prompt } => {
            let mut texts = open_code_prompt_texts(&prompt);
            texts.sort();
            serde_json::to_value(texts).map_err(|e| e.to_string())
        }
        Request::SkillsNotAttached { sent, missed } => {
            let updated = skills_not_attached(*sent, &missed);
            serde_json::to_value(updated).map_err(|e| e.to_string())
        }
        Request::PromptReset => {
            *prompt_state = OpenCodePromptState::new();
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
        Request::PromptBegin {
            pane_id,
            session_id,
            now_ms,
        } => {
            let _ = prompt_state.begin(&pane_id, &session_id, now_ms);
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
        Request::PromptReconcile {
            panes,
            now_ms,
            bump_pane,
        } => {
            let cp = prompt_state.checkpoint();
            if let Some(pid) = bump_pane
                && let Some(entry) = prompt_state.entries.get_mut(&pid)
            {
                entry.revision += 1;
            }
            prompt_state.reconcile(&panes, &cp, now_ms);
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
        Request::PromptPrune { now_ms } => {
            prompt_state.prune(now_ms);
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
        Request::PromptForget { pane_id } => {
            prompt_state.forget(&pane_id);
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
        Request::PromptClear => {
            prompt_state.clear();
            serde_json::to_value(snapshot_prompt_state(prompt_state)).map_err(|e| e.to_string())
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut prompt_state = OpenCodePromptState::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(req) => match handle_request(req, &mut prompt_state) {
                Ok(result) => Response {
                    ok: true,
                    result: Some(result),
                    error: None,
                },
                Err(error) => Response {
                    ok: false,
                    result: None,
                    error: Some(error),
                },
            },
            Err(err) => Response {
                ok: false,
                result: None,
                error: Some(format!("parse error: {err}")),
            },
        };
        if let Ok(encoded) = serde_json::to_string(&response) {
            let _ = writeln!(out, "{encoded}");
        }
    }
    let _ = out.flush();
}
