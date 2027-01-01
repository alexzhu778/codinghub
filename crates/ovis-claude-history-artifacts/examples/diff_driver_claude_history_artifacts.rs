#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ovis_claude_history_artifacts::claude_artifacts::ClaudeArtifactsStore;
use ovis_claude_history_artifacts::claude_command_history::{
    CommandHistory, HistoryVersion, history_version, same_history,
};
use ovis_claude_history_artifacts::claude_input::{
    ScrollOffset, claude_box_rows, claude_clearable_draft, claude_input_box_content,
    claude_input_box_text, claude_input_draft, claude_input_empty, claude_restored_draft,
    claude_rewind_open, claude_send_anyway_box, folded_placeholder, history_end_shows_live,
    parse_claude_suggestion, shown_input_box, viewport_shows_live,
};
use ovis_claude_history_artifacts::claude_plan::claude_plan_file;
use ovis_claude_history_artifacts::claude_turn_ends::{
    ClaudeSessionRef, ClaudeTurnEnds, ClaudeTurnEndsDeps,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    HistoryVersion {
        path: String,
    },
    SameHistory {
        older: HistoryVersion,
        newer: HistoryVersion,
    },
    CommandHistoryWait {
        path: String,
        limit: u64,
        needed: Option<Vec<String>>,
    },
    CommandHistoryReset,
    ArtifactsRead {
        path: String,
    },
    ArtifactsForget,
    TurnEndsReset {
        dir: String,
    },
    TurnEndsOp {
        action: String,
        pane_id: String,
        to_pane_id: Option<String>,
        session_id: String,
        live: bool,
        wrapped: bool,
        now: i64,
    },
    ClaudePlanFile {
        transcript: String,
    },
    ClaudeInputEval {
        live: String,
        colors: Option<String>,
        sent: Option<String>,
        before: String,
        colors_after: String,
        lives: Vec<String>,
        scroll_before: Option<ScrollOffset>,
        scroll_after: Option<ScrollOffset>,
        from: Option<usize>,
        screen: String,
    },
}

#[derive(Default)]
struct TurnState {
    dir: PathBuf,
    session_id: String,
    live: bool,
    wrapped: bool,
    now: i64,
}

struct TurnDeps {
    state: Rc<RefCell<TurnState>>,
}

impl ClaudeTurnEndsDeps for TurnDeps {
    fn session(&self, _pane_id: &str) -> Option<ClaudeSessionRef> {
        let s = self.state.borrow();
        Some(ClaudeSessionRef {
            path: s.dir.join(format!("{}.jsonl", s.session_id)),
            live: s.live,
        })
    }

    fn session_id(&self, _pane_id: &str) -> Option<String> {
        Some(self.state.borrow().session_id.clone())
    }

    fn wrapped(&self, _pane_id: &str) -> bool {
        self.state.borrow().wrapped
    }

    fn now(&self) -> i64 {
        self.state.borrow().now
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    let mut history = CommandHistory::new();
    let mut artifacts = ClaudeArtifactsStore::new();
    let turn_state = Rc::new(RefCell::new(TurnState::default()));
    let mut turn_ends = ClaudeTurnEnds::new(TurnDeps {
        state: Rc::clone(&turn_state),
    });

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                writeln!(out, "{}", json!({ "error": e.to_string() }))?;
                out.flush()?;
                continue;
            }
        };

        let resp: Value = match req {
            Request::HistoryVersion { path } => match history_version(Path::new(&path)) {
                Some(v) => json!({ "id": v.id, "size": v.size }),
                None => Value::Null,
            },
            Request::SameHistory { older, newer } => {
                json!(same_history(&older, &newer))
            }
            Request::CommandHistoryWait {
                path,
                limit,
                needed,
            } => {
                let p = Path::new(&path);
                let ev = history.wait_command_history(p, limit, 10_000.0);
                let ev = if let Some(ref need) = needed {
                    let set: HashSet<String> = need.iter().cloned().collect();
                    history.command_history(p, limit, false, Some(&set), None)
                } else {
                    ev
                };
                match ev {
                    Some(e) => {
                        let ends: Vec<Value> = e
                            .ends
                            .into_iter()
                            .map(|end| {
                                json!({
                                    "id": end.id,
                                    "at": end.at,
                                    "status": end.status,
                                    "call": end.call,
                                    "from": end.from,
                                    "to": end.to,
                                })
                            })
                            .collect();
                        json!({
                            "through": e.through,
                            "complete": e.complete,
                            "ends": ends,
                        })
                    }
                    None => Value::Null,
                }
            }
            Request::CommandHistoryReset => {
                history.reset();
                json!({ "ok": true })
            }
            Request::ArtifactsRead { path } => {
                let list = artifacts.claude_artifacts(Path::new(&path));
                json!(list)
            }
            Request::ArtifactsForget => {
                artifacts.forget_artifacts();
                json!({ "ok": true })
            }
            Request::TurnEndsReset { dir } => {
                turn_state.borrow_mut().dir = PathBuf::from(dir);
                turn_ends = ClaudeTurnEnds::new(TurnDeps {
                    state: Rc::clone(&turn_state),
                });
                json!({ "ok": true })
            }
            Request::TurnEndsOp {
                action,
                pane_id,
                to_pane_id,
                session_id,
                live,
                wrapped,
                now,
            } => {
                {
                    let mut st = turn_state.borrow_mut();
                    st.session_id = session_id;
                    st.live = live;
                    st.wrapped = wrapped;
                    st.now = now;
                }
                match action.as_str() {
                    "began" => {
                        turn_ends.began(&pane_id);
                        json!({ "open": turn_ends.open(&pane_id) })
                    }
                    "rested" => {
                        turn_ends.rested(&pane_id);
                        json!({ "open": turn_ends.open(&pane_id) })
                    }
                    "rest" => {
                        let res = turn_ends.rest(&pane_id);
                        json!({ "rest": res, "open": turn_ends.open(&pane_id) })
                    }
                    "settled" => {
                        turn_ends.settled(&pane_id);
                        json!({ "open": turn_ends.open(&pane_id) })
                    }
                    "forget" => {
                        turn_ends.forget(&pane_id);
                        json!({ "open": turn_ends.open(&pane_id) })
                    }
                    "moved" => {
                        let to = to_pane_id.unwrap_or_else(|| pane_id.clone());
                        turn_ends.moved(&pane_id, &to);
                        json!({ "openFrom": turn_ends.open(&pane_id), "openTo": turn_ends.open(&to) })
                    }
                    _ => json!({ "error": format!("unknown action {action}") }),
                }
            }
            Request::ClaudePlanFile { transcript } => {
                match claude_plan_file(Path::new(&transcript)) {
                    Some(p) => json!({
                        "path": p.path.to_string_lossy(),
                        "text": p.text,
                    }),
                    None => Value::Null,
                }
            }
            Request::ClaudeInputEval {
                live,
                colors,
                sent,
                before,
                colors_after,
                lives,
                scroll_before,
                scroll_after,
                from,
                screen,
            } => {
                let colors_ref = colors.as_deref();
                let sent_ref = sent.as_deref();
                let lives_refs: Vec<&str> = lives.iter().map(String::as_str).collect();
                let mut map: HashMap<&str, Value> = HashMap::new();
                map.insert("suggestion", json!(parse_claude_suggestion(&screen)));
                map.insert("draft", json!(claude_input_draft(&live, colors_ref)));
                map.insert("empty", json!(claude_input_empty(&live, colors_ref)));
                map.insert(
                    "clearable",
                    json!(claude_clearable_draft(&live, colors_ref)),
                );
                map.insert("boxContent", json!(claude_input_box_content(&live)));
                map.insert("foldedStart", json!(folded_placeholder(&live, false)));
                map.insert("foldedWhole", json!(folded_placeholder(&live, true)));
                map.insert("sendAnyway", json!(claude_send_anyway_box(&live)));
                map.insert("rewindOpen", json!(claude_rewind_open(&screen)));
                map.insert("shown", json!(shown_input_box(&live)));
                map.insert("boxText", json!(claude_input_box_text(&live)));
                map.insert(
                    "restored",
                    json!(claude_restored_draft(&live, colors_ref, sent_ref)),
                );
                map.insert(
                    "viewportShowsLive",
                    json!(viewport_shows_live(
                        scroll_before,
                        scroll_after,
                        colors_ref.unwrap_or(""),
                        &before,
                        &live,
                        from
                    )),
                );
                map.insert("boxRows", json!(claude_box_rows(&live)));
                map.insert(
                    "historyEndShowsLive",
                    json!(history_end_shows_live(
                        colors_ref.unwrap_or(""),
                        &colors_after,
                        &lives_refs
                    )),
                );
                json!(map)
            }
        };

        writeln!(out, "{resp}")?;
        out.flush()?;
    }

    Ok(())
}
