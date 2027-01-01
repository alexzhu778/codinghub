//! NDJSON stdin/stdout differential test driver covering all 8 submodules of `ovis-pi-codex-readers`.

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use ovis_pi_codex_readers::Result;
use ovis_pi_codex_readers::codex_delivery::{
    CodexDeliveries, CodexDeliveryAnchor, capture_codex_delivery,
};
use ovis_pi_codex_readers::codex_question::{
    AnswerServedOutcome, CodexAsk, CodexQuestionAnswers, CodexServedQuestionsBackend, CodexParsedPrompt,
    CodexPromptAnswer, answer_served, question_closed, served_answers, with_served_ask,
};
use ovis_pi_codex_readers::codex_session_labels::{
    CodexLabelLimits, InMemoryThreadsStore, codex_indexed_names, codex_stored_labels,
};
use ovis_pi_codex_readers::codex_turn_ends::{
    AgentSession, CodexTurnEnd, CodexTurnEnds, CodexTurnEndsDeps, HerdrPane, PaneTranscriptInfo,
    ServedTurnState, SessionSnapshot, TranscriptSource, TurnEndOutcome,
};
use ovis_pi_codex_readers::pi_delivery::{
    DefaultReadObserver, PiDeliveryCandidate, PiDeliveryMatcher,
    capture_pi_delivery_anchor_attempt_with, pi_record_text,
};
use ovis_pi_codex_readers::pi_models::PiModelsCache;
use ovis_pi_codex_readers::pi_questionnaire::PiQuestionnaireCache;
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
struct StaticBackend {
    waiting: Vec<CodexAsk>,
    answered: Vec<CodexAsk>,
    waits_on_none: bool,
}

impl CodexServedQuestionsBackend for StaticBackend {
    fn served_questions(&self, _pane_id: &str) -> Vec<CodexAsk> {
        self.waiting.clone()
    }

    fn served_answered(&self, _pane_id: &str) -> Vec<CodexAsk> {
        self.answered.clone()
    }

    fn served_waits_on_none(&self, _pane_id: &str) -> bool {
        self.waits_on_none
    }

    fn answer_served_question(
        &mut self,
        _pane_id: &str,
        key: &str,
        _answers: &CodexQuestionAnswers,
    ) -> bool {
        if let Some(pos) = self.waiting.iter().position(|a| a.key == key) {
            let removed = self.waiting.remove(pos);
            self.answered.push(removed);
            true
        } else {
            false
        }
    }
}

struct SeqTurnDeps {
    served_state: Option<ServedTurnState>,
    rollout: PathBuf,
    source: TranscriptSource,
    next_end: CodexTurnEnd,
    told: Vec<String>,
    reads: usize,
}

impl CodexTurnEndsDeps for SeqTurnDeps {
    fn served(&self, _pane_id: &str) -> Option<ServedTurnState> {
        self.served_state
    }

    fn snapshot(&mut self) -> Result<SessionSnapshot> {
        Ok(SessionSnapshot {
            panes: vec![HerdrPane {
                pane_id: "p".to_string(),
                agent: Some("codex".to_string()),
                agent_session: None,
            }],
        })
    }

    fn transcript(
        &mut self,
        _pane_id: &str,
        _seen: &SessionSnapshot,
    ) -> Result<PaneTranscriptInfo> {
        Ok(PaneTranscriptInfo {
            source: self.source.clone(),
            path: self.rollout.clone(),
        })
    }

    fn last_turn_end(&mut self, _path: &Path) -> Result<CodexTurnEnd> {
        self.reads += 1;
        Ok(self.next_end)
    }

    fn ended(&mut self, pane_id: &str, end: TurnEndOutcome) {
        let label = match end {
            TurnEndOutcome::Answered => "answered",
            TurnEndOutcome::Failed => "failed",
        };
        self.told.push(format!("{pane_id} {label}"));
    }
}

fn parse_served_state(val: Option<&str>) -> Option<ServedTurnState> {
    match val {
        Some("running") => Some(ServedTurnState::Running),
        Some("answered") => Some(ServedTurnState::Answered),
        Some("failed") => Some(ServedTurnState::Failed),
        _ => None,
    }
}

fn parse_turn_end(val: Option<&str>) -> CodexTurnEnd {
    match val {
        Some("running") => CodexTurnEnd::Running,
        Some("answered") => CodexTurnEnd::Answered,
        Some("failed") => CodexTurnEnd::Failed,
        _ => CodexTurnEnd::Unknown,
    }
}

fn parse_source(val: Option<&str>) -> TranscriptSource {
    match val {
        Some("codex-transcript") => TranscriptSource::CodexTranscript,
        Some("claude-transcript") => TranscriptSource::ClaudeTranscript,
        Some("pi-transcript") => TranscriptSource::PiTranscript,
        Some("omp-transcript") => TranscriptSource::OmpTranscript,
        Some("grok-transcript") => TranscriptSource::GrokTranscript,
        Some("agy-transcript") => TranscriptSource::AgyTranscript,
        Some("kimi-transcript") => TranscriptSource::KimiTranscript,
        Some("opencode-transcript") => TranscriptSource::OpencodeTranscript,
        _ => TranscriptSource::ZcodeTranscript,
    }
}

fn handle_request(
    req: &Value,
    pi_tree_cache: &mut PiIndexCache,
    pi_q_cache: &mut PiQuestionnaireCache,
    pi_models_cache: &mut PiModelsCache,
    pi_delivery_matcher: &mut PiDeliveryMatcher,
) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "pi_tree_query" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            let size = req["size"].as_u64().unwrap_or(0);
            let segments = pi_tree_cache
                .branch_segments(path, size, None)
                .ok()
                .flatten();
            let abandoned = pi_tree_cache
                .abandoned_turns(path, size, None)
                .ok()
                .flatten();
            json!({ "ok": true, "result": { "segments": segments, "abandoned": abandoned } })
        }
        "pi_record_text" => {
            let text = req["text"].as_str().unwrap_or("");
            json!({ "ok": true, "result": pi_record_text(text) })
        }
        "pi_delivery_capture" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            let allow_missing = req["allow_missing"].as_bool().unwrap_or(false);
            let expected_session = req["expected_session"].as_str();
            let at = req["at"].as_i64().unwrap_or(0);
            let res = capture_pi_delivery_anchor_attempt_with(
                path,
                allow_missing,
                expected_session,
                at,
                &mut DefaultReadObserver,
            );
            json!({ "ok": true, "result": res })
        }
        "pi_delivery_match" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            let candidates: Vec<PiDeliveryCandidate> =
                serde_json::from_value(req["candidates"].clone()).unwrap_or_default();
            let mut consumed_entries: HashSet<String> =
                serde_json::from_value(req["consumed_entries"].clone()).unwrap_or_default();
            let res =
                pi_delivery_matcher.match_deliveries(path, &candidates, &mut consumed_entries);
            json!({
                "ok": true,
                "result": {
                    "match": res,
                    "consumed_entries_count": consumed_entries.len()
                }
            })
        }
        "pi_context_window" => {
            let model = req["model"].as_str().unwrap_or("");
            let provider = req["provider"].as_str();
            let agent_dir = Path::new(req["agent_dir"].as_str().unwrap_or(""));
            pi_models_cache.forget_all();
            let win = pi_models_cache.context_window(model, provider, agent_dir);
            json!({ "ok": true, "result": win })
        }
        "pi_questionnaire" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            pi_tree_cache.forget(path);
            pi_q_cache.clear();
            let res = pi_q_cache.pending(path, pi_tree_cache, None).ok().flatten();
            json!({ "ok": true, "result": res })
        }
        "codex_delivery_capture" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            let res = capture_codex_delivery(path).ok().flatten();
            json!({ "ok": true, "result": res })
        }
        "codex_delivery_reconcile" => {
            let path = Path::new(req["path"].as_str().unwrap_or(""));
            let pane = req["pane"].as_str().unwrap_or("p1");
            let verify_ok = req["verify_ok"].as_bool().unwrap_or(true);
            let mut deliveries = CodexDeliveries::<String>::new();
            if let Some(arr) = req["attempts"].as_array() {
                for item in arr {
                    let text = item["text"].as_str().unwrap_or("");
                    let anchor: Option<CodexDeliveryAnchor> =
                        serde_json::from_value(item["anchor"].clone()).ok();
                    let at = item["at"].as_i64().unwrap_or(0);
                    let value = item["value"].as_str().unwrap_or("").to_string();
                    let client_id = item["client_id"].as_str().unwrap_or("").to_string();
                    deliveries.add(pane, text, anchor, at, value, client_id);
                }
            }
            let confirmed = deliveries
                .reconcile(pane, path, Some(|| Ok(verify_ok)))
                .unwrap_or_default();
            let remaining: Vec<String> = deliveries.values(pane).into_iter().cloned().collect();
            json!({ "ok": true, "result": { "confirmed": confirmed, "remaining": remaining } })
        }
        "codex_turn_ends_seq" => {
            let rollout = PathBuf::from(req["rollout"].as_str().unwrap_or("/none"));
            let source = parse_source(req["source"].as_str());
            let served_state = parse_served_state(req["served"].as_str());
            let next_end = parse_turn_end(req["next_end"].as_str());
            let mut tracker = CodexTurnEnds::new(SeqTurnDeps {
                served_state,
                rollout,
                source,
                next_end,
                told: Vec::new(),
                reads: 0,
            });
            let mut read_epoch = 0_u64;
            let mut outputs: Vec<Value> = Vec::new();
            if let Some(actions) = req["actions"].as_array() {
                for act in actions {
                    let kind = act["kind"].as_str().unwrap_or("");
                    let pane_id = act["pane"].as_str().unwrap_or("p");
                    match kind {
                        "working" => {
                            let began = act["began"].as_bool().unwrap_or(true);
                            tracker.working(pane_id, began);
                        }
                        "note_session" => {
                            let session = act["session"].as_str().map(|s| AgentSession {
                                agent: "codex".to_string(),
                                value: s.to_string(),
                            });
                            tracker.note_session(&HerdrPane {
                                pane_id: pane_id.to_string(),
                                agent: Some("codex".to_string()),
                                agent_session: session,
                            });
                        }
                        "begin_read" => {
                            read_epoch = tracker.begin_read();
                        }
                        "fail" => tracker.fail(pane_id),
                        "answer" => {
                            let cleared = tracker.answer(pane_id);
                            outputs.push(json!({ "answered": cleared }));
                        }
                        "moved" => {
                            let to = act["to"].as_str().unwrap_or("q");
                            tracker.moved(pane_id, to);
                        }
                        "rest" => {
                            if let Some(ne) = act.get("next_end").and_then(Value::as_str) {
                                tracker.deps_mut().next_end = parse_turn_end(Some(ne));
                            }
                            tracker.rest(pane_id, None);
                        }
                        _ => {}
                    }
                    outputs.push(json!({
                        "turn": tracker.turn_of(pane_id),
                        "failed": tracker.failed(pane_id),
                        "anyFailed": tracker.any_failed(),
                        "failedBefore": if read_epoch > 0 { tracker.failed_before(pane_id, read_epoch) } else { false },
                        "unsettled": tracker.unsettled(pane_id),
                    }));
                }
            }
            json!({
                "ok": true,
                "result": {
                    "told": tracker.deps().told,
                    "reads": tracker.deps().reads,
                    "outputs": outputs
                }
            })
        }
        "codex_question_eval" => {
            let pane_id = req["pane_id"].as_str().unwrap_or("p_1");
            let card: CodexParsedPrompt =
                serde_json::from_value(req["card"].clone()).unwrap_or(CodexParsedPrompt {
                    id: String::new(),
                    responder: String::new(),
                    question: String::new(),
                    options: Vec::new(),
                    has_native_steps: false,
                    served_ask: None,
                });
            let ask: CodexAsk = serde_json::from_value(req["ask"].clone()).unwrap_or(CodexAsk {
                key: String::new(),
                thread_id: String::new(),
                turn_id: String::new(),
                item_id: String::new(),
                questions: Vec::new(),
            });
            let body: CodexPromptAnswer =
                serde_json::from_value(req["body"].clone()).unwrap_or_default();
            let mut backend = StaticBackend {
                waiting: serde_json::from_value(req["waiting"].clone()).unwrap_or_default(),
                answered: serde_json::from_value(req["answered"].clone()).unwrap_or_default(),
                waits_on_none: req["waits_on_none"].as_bool().unwrap_or(false),
            };
            let answers = served_answers(&ask, &body);
            let bound = with_served_ask(pane_id, &card, &backend);
            let closed = question_closed(pane_id, &bound, &backend);
            let outcome = match answer_served(pane_id, &bound, &body, &mut backend) {
                AnswerServedOutcome::Sent => Value::String("sent".to_string()),
                AnswerServedOutcome::Gone => Value::String("gone".to_string()),
                AnswerServedOutcome::DelegateToTui => Value::Null,
            };
            json!({
                "ok": true,
                "result": {
                    "answers": answers,
                    "boundId": bound.id,
                    "servedAsk": bound.served_ask,
                    "closed": closed,
                    "outcome": outcome
                }
            })
        }
        "codex_indexed_names" => {
            let lines: Vec<String> =
                serde_json::from_value(req["lines"].clone()).unwrap_or_default();
            let map = codex_indexed_names(&lines);
            json!({ "ok": true, "result": map })
        }
        "codex_stored_labels" => {
            let columns: Vec<String> =
                serde_json::from_value(req["columns"].clone()).unwrap_or_default();
            let rows_raw: Vec<Map<String, Value>> =
                serde_json::from_value(req["rows"].clone()).unwrap_or_default();
            let rows: Vec<IndexMap<String, Value>> = rows_raw
                .into_iter()
                .map(|m| m.into_iter().collect())
                .collect();
            let ids: Vec<String> = serde_json::from_value(req["ids"].clone()).unwrap_or_default();
            let limits = CodexLabelLimits {
                title: usize::try_from(req["limits"]["title"].as_u64().unwrap_or(0)).unwrap_or(0),
                message: usize::try_from(req["limits"]["message"].as_u64().unwrap_or(0))
                    .unwrap_or(0),
            };
            let store = InMemoryThreadsStore::new(columns, rows);
            let labels = codex_stored_labels(&store, &ids, limits).unwrap_or_default();
            json!({ "ok": true, "result": labels })
        }
        _ => json!({ "ok": false, "error": format!("unknown op: {op}") }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut pi_tree_cache = PiIndexCache::new();
    let mut pi_q_cache = PiQuestionnaireCache::new();
    let mut pi_models_cache = PiModelsCache::new();
    let mut pi_delivery_matcher = PiDeliveryMatcher::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(
                &req,
                &mut pi_tree_cache,
                &mut pi_q_cache,
                &mut pi_models_cache,
                &mut pi_delivery_matcher,
            ),
            Err(err) => json!({ "ok": false, "error": format!("invalid json: {err}") }),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
