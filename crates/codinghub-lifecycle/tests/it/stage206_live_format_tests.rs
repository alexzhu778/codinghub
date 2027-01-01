//! Stage 206-S1 r3 live-format regression tests (Fixes 1-5, real sanitized transcripts).

use codinghub_lifecycle::rotate::blue_green::{BlueGreenCtx, is_blocking_modal_screen, run_same_engine_blue_green};
use codinghub_lifecycle::rotate::{RotateDeps, RotateTermObs, noop_log, surgery::ExecSurgeryOutcome};
use codinghub_lifecycle::traits::{
    MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest,
    ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_mail::hc::HcResult as MailHcResult;
use codinghub_mail::pty_lock::PasteOutcome as MailPasteOutcome;
use codinghub_mail::steps::screen::ScreenTransport;
use codinghub_rpc_types::CoreRpcError;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const OLD_TERM: &str = "t-coder-0";
const FIRST_CLAUDE: &str = "[会话新生] 你刚经历会话新生";
const FIRST_CODEX: &str = "[会话新生] 多行真测";

const ROSTER_TMPL: &str = "\
mode: M

## 成员

| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | local | — | |
| leader | leader | claude | t-leader | sess-leader-1 | — | sp-1 | local | 在岗 | |
| coder | coder | claude | t-coder-0 | sess-old-1 | — | sp-1 | local | 在岗 | |

## subcli

| 名字 | 父级名字 | 父级终端 | 引擎 | hc终端 | 状态 |
|---|---|---|---|---|---|
| sub-b | coder | t-coder-0 | codex | t-sub-b | 在岗 |

## 席位环境

| 名字 | 引擎 | 原生会话id | 账号主目录 | 实例目录 |
|---|---|---|---|---|
| coder | claude | sess-old-1 | ~/.claude-coder | — |
";

const CLAUDE_REAL_NORMAL: &str = r###"{"parentUuid": "d49944d8-31bd-4890-9e43-148465972493", "isSidechain": false, "promptId": "198420d0-780c-4e94-b9c7-6ce3355e6a4c", "type": "user", "message": {"role": "user", "content": "[会话新生] 你刚经历会话新生（原会话 47c186bf 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：\n1. 必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md（项目 leader 含 ~/.config/codinghub/workflow.md）；\n2. 读取 work/handoffs/tester/LATEST.md 并用 git status/diff 核对漂移；\n3. 输出大字喊话：# ✅ 会话新生完成，已接棒就绪；\n4. 执行 codinghub rotate tester --complete 解标与冲刷信箱。"}, "uuid": "a034d9de-2d43-4bf3-b728-caa5c90ae0d6", "timestamp": "2026-12-28T03:36:34.661Z", "permissionMode": "bypassPermissions", "origin": {"kind": "human"}, "promptSource": "typed", "turnOrigin": "human", "turnPromptId": "198420d0-780c-4e94-b9c7-6ce3355e6a4c", "turnPosition": {"promptIndex": 1, "turnIndex": 1}, "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "57989386-f670-4d72-8d0d-9c327105c32e", "version": "2.1.354", "gitBranch": "HEAD"}
{"parentUuid": "f6071801-4e1e-4441-8452-30d6ca2ca699", "isSidechain": false, "message": {"model": "claude-haiku-4-5-20251001", "id": "msg_011CiTRaieNGdCevNTD8kZ27", "type": "message", "role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "SIG_REDACTED"}], "container": null, "stop_reason": "tool_use", "stop_sequence": null, "stop_details": null, "usage": {"input_tokens": 10, "cache_creation_input_tokens": 5384, "cache_read_input_tokens": 17737, "output_tokens": 365, "output_tokens_details": {"thinking_tokens": 251}, "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0}, "service_tier": "standard", "cache_creation": {"ephemeral_1h_input_tokens": 5384, "ephemeral_5m_input_tokens": 0}, "inference_geo": "not_available", "iterations": [], "speed": "standard", "fallback_credit": null}, "input_transformations": [], "diagnostics": null, "context_management": null}, "thinkingDurationMs": 1939, "thinkingDisplay": "updates", "apiBlockIndex": 0, "requestId": "req_011CiTRaibeAxGc5yqDUiAgB", "requestRef": "16372f23-217a-4613-b29a-0a019a10b9a2", "requestedModel": "claude-haiku-4-5-20251001", "promptCacheRequested": "1h", "type": "assistant", "uuid": "f03e29f6-c25f-40c6-98ec-4d3e3bc9e646", "timestamp": "2026-12-28T03:36:38.711Z", "perTurnEffort": null, "madeBy": "model", "session_id": "57989386-f670-4d72-8d0d-9c327105c32e", "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "57989386-f670-4d72-8d0d-9c327105c32e", "version": "2.1.354", "gitBranch": "HEAD"}
{"parentUuid": "f03e29f6-c25f-40c6-98ec-4d3e3bc9e646", "isSidechain": false, "message": {"model": "claude-haiku-4-5-20251001", "id": "msg_011CiTRaieNGdCevNTD8kZ27", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "I'll start the session handoff process. Let me first check the project structure and read the required files."}], "container": null, "stop_reason": "tool_use", "stop_sequence": null, "stop_details": null, "usage": {"input_tokens": 10, "cache_creation_input_tokens": 5384, "cache_read_input_tokens": 17737, "output_tokens": 365, "output_tokens_details": {"thinking_tokens": 251}, "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0}, "service_tier": "standard", "cache_creation": {"ephemeral_1h_input_tokens": 5384, "ephemeral_5m_input_tokens": 0}, "inference_geo": "not_available", "iterations": [], "speed": "standard", "fallback_credit": null}, "input_transformations": [], "diagnostics": null, "context_management": null}, "apiBlockIndex": 1, "requestId": "req_011CiTRaibeAxGc5yqDUiAgB", "requestRef": "16372f23-217a-4613-b29a-0a019a10b9a2", "requestedModel": "claude-haiku-4-5-20251001", "promptCacheRequested": "1h", "type": "assistant", "uuid": "cea554cf-ddcb-40ee-bdd4-f667aea6476d", "timestamp": "2026-12-28T03:36:39.057Z", "perTurnEffort": null, "madeBy": "model", "session_id": "57989386-f670-4d72-8d0d-9c327105c32e", "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "57989386-f670-4d72-8d0d-9c327105c32e", "version": "2.1.354", "gitBranch": "HEAD"}
{"parentUuid": "cea554cf-ddcb-40ee-bdd4-f667aea6476d", "isSidechain": false, "message": {"model": "claude-haiku-4-5-20251001", "id": "msg_011CiTRaieNGdCevNTD8kZ27", "type": "message", "role": "assistant", "content": [{"type": "tool_use", "id": "toolu_01KiBdhqFHA4upFvcWnRhbzm", "name": "Bash", "input": {"command": "ls -la /tmp/test-proj/ 2>&1 | head -20"}, "caller": {"type": "direct"}}], "container": null, "stop_reason": "tool_use", "stop_sequence": null, "stop_details": null, "usage": {"input_tokens": 10, "cache_creation_input_tokens": 5384, "cache_read_input_tokens": 17737, "output_tokens": 365, "output_tokens_details": {"thinking_tokens": 251}, "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0}, "service_tier": "standard", "cache_creation": {"ephemeral_1h_input_tokens": 5384, "ephemeral_5m_input_tokens": 0}, "inference_geo": "not_available", "iterations": [], "speed": "standard", "fallback_credit": null}, "toolInputStreamMs": 544, "wireToolInputs": {"toolu_01KiBdhqFHA4upFvcWnRhbzm": {"command": "ls -la /tmp/test-proj/ 2>&1 | head -20"}}, "apiBlockIndex": 2, "requestId": "req_011CiTRaibeAxGc5yqDUiAgB", "requestRef": "16372f23-217a-4613-b29a-0a019a10b9a2", "requestedModel": "claude-haiku-4-5-20251001", "promptCacheRequested": "1h", "type": "assistant", "uuid": "dff456c4-c378-414b-8ae6-f6b16241ddae", "timestamp": "2026-12-28T03:36:39.603Z", "perTurnEffort": null, "madeBy": "model", "session_id": "57989386-f670-4d72-8d0d-9c327105c32e", "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "57989386-f670-4d72-8d0d-9c327105c32e", "version": "2.1.354", "gitBranch": "HEAD"}
"###;

const CLAUDE_REAL_BAD_MODEL: &str = r###"{"parentUuid": "c1b8a8f9-b465-420d-9ed5-ab4091ed2d45", "isSidechain": false, "promptId": "d128fe22-8bd7-4502-be95-cc32cb31bdee", "type": "user", "message": {"role": "user", "content": "[会话新生] 你刚经历会话新生（原会话 f265e9d5 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：\n1. 必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md（项目 leader 含 ~/.config/codinghub/workflow.md）；\n2. 读取 work/handoffs/tester/LATEST.md 并用 git status/diff 核对漂移；\n3. 输出大字喊话：# ✅ 会话新生完成，已接棒就绪；\n4. 执行 codinghub rotate tester --complete 解标与冲刷信箱。"}, "uuid": "2c06f0ee-5526-4f0c-bc7d-541d89c0ee6c", "timestamp": "2026-12-28T03:27:36.206Z", "permissionMode": "bypassPermissions", "origin": {"kind": "human"}, "promptSource": "typed", "turnOrigin": "human", "turnPromptId": "d128fe22-8bd7-4502-be95-cc32cb31bdee", "turnPosition": {"promptIndex": 1, "turnIndex": 1}, "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "56870dc3-fa9a-4c27-83d4-dae3d36adf10", "version": "2.1.354", "gitBranch": "HEAD"}
{"parentUuid": "32581892-2b2d-49b8-9bd3-ff81cdf95af4", "isSidechain": false, "type": "assistant", "uuid": "5fffa5df-38eb-48c9-aac5-e15cb13e0c32", "timestamp": "2026-12-28T03:27:38.203Z", "message": {"diagnostics": null, "id": "9cff1039-4c01-4a4b-a72d-0c5412b4f820", "container": null, "model": "<synthetic>", "role": "assistant", "stop_details": null, "stop_reason": "stop_sequence", "stop_sequence": "", "type": "message", "usage": {"output_tokens_details": null, "input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0}, "service_tier": null, "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0}, "inference_geo": null, "iterations": null, "speed": null, "fallback_credit": null}, "content": [{"type": "text", "text": "There's an issue with the selected model (claude-nonexistent-s206-model). It may not exist or you may not have access to it. Run /model to pick a different model."}], "context_management": null}, "requestId": "req_011CiTQu3ESydigD11B3qX2a", "error": "model_not_found", "isApiErrorMessage": true, "apiErrorStatus": 404, "apiErrorType": "not_found_error", "perTurnEffort": null, "failedResponseHadNoToolCall": true, "madeBy": "model", "session_id": "56870dc3-fa9a-4c27-83d4-dae3d36adf10", "userType": "external", "entrypoint": "cli", "cwd": "/tmp/test-proj", "sessionId": "56870dc3-fa9a-4c27-83d4-dae3d36adf10", "version": "2.1.354", "gitBranch": "HEAD"}
"###;

const CODEX_REAL_NORMAL: &str = r###"{"timestamp": "2026-12-28T01:48:00.806Z", "ordinal": 12, "type": "response_item", "payload": {"type": "message", "id": "msg_01a2ba55-47a6-7cf3-b484-7e14ea66641e", "role": "user", "content": [{"type": "input_text", "text": "[会话新生] 多行真测（原会话 `d153-ml` 已归档），核对 \"AGENTS.md\" 与 'roster.md'，不展开 $CODINGHUB_WATCH_SCRIPT：\n1. 直接回复一句 D153_ML_OK；\n2. 保持交互界面待命。"}], "internal_chat_message_metadata_passthrough": {"turn_id": "01a2ba55-3bad-7500-9cf4-28194be8727b", "create_time": 1798422480.8061256, "content_item_kinds": ["user.text"], "content_item_metadata": [{"provenance": {"type": "user"}}]}}, "metadata": {"history_sequence": 7, "sampled_through_sequence": 0, "retained_source": {"id": {"message_id": "msg_01a2ba55-47a6-7cf3-b484-7e14ea66641e", "turn_id": "01a2ba55-3bad-7500-9cf4-28194be8727b", "role": "user"}, "revision": "retained_01a2ba55-47a6-7cf3-b484-7e24b65a83b1", "complete": true}, "client_authored": false, "user_input_order": 0}}
{"timestamp": "2026-12-28T01:48:03.677Z", "ordinal": 17, "type": "response_item", "payload": {"type": "message", "status": "completed", "id": "msg_0317beafbc6a5b8f016b31bfd37bc887d18a5f35a5b580cb9b", "role": "assistant", "content": [{"type": "output_text", "text": "D153_ML_OK", "annotations": [], "logprobs": []}], "phase": "final_answer", "internal_chat_message_metadata_passthrough": {"turn_id": "01a2ba55-3bad-7500-9cf4-28194be8727b", "create_time": 1798422483.4875767, "content_item_kinds": ["unknown"]}}, "metadata": {"history_sequence": 9, "sampled_through_sequence": 7, "retained_source": {"id": {"message_id": "msg_0317beafbc6a5b8f016b31bfd37bc887d18a5f35a5b580cb9b", "turn_id": "01a2ba55-3bad-7500-9cf4-28194be8727b", "role": "assistant"}, "revision": "retained_01a2ba55-52dd-7082-b4d8-60e7419a5b1e", "complete": true}, "client_authored": false, "user_input_order": 1}}
"###;

const AGY_REAL_NORMAL: &str = r###"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-28T03:31:46Z","content":"<USER_REQUEST>\n[会话新生] 你刚经历会话新生（原会话 cf07b8f4 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：\n1. 必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md（项目 leader 含 ~/.config/codinghub/workflow.md）；\n2. 读取 work/handoffs/tester/LATEST.md 并用 git status/diff 核对漂移；\n3. 输出大字喊话：# ✅ 会话新生完成，已接棒就绪；\n4. 执行 codinghub rotate tester --complete 解标与冲刷信箱。\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-28T11:31:46+08:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Gemini Neon (High). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T03:31:46Z","model":"gemini-4-neon-high","input_tokens":14004,"cache_read_tokens":0,"output_tokens":538,"thinking":"Session initialization triggers loading of core workflow rules, operational guidelines, and role-specific documentation to establish testing parameters. Checking task ledgers and recent handoff notes alongside repository status to identify uncommitted changes or state drift before proceeding.\n\n","tool_calls":[{"name":"read_file","args":{"Path":"\"/tmp/test-proj/AGENTS.md\""}},{"name":"read_file","args":{"Path":"\"/tmp/test-proj/.agents/skills/codinghub-discipline/SKILL.md\""}},{"name":"read_file","args":{"Path":"\"/tmp/test-proj/ledger/roster.md\""}},{"name":"read_file","args":{"Path":"\"/tmp/test-proj/ledger/tasks.md\""}},{"name":"read_file","args":{"Path":"\"/tmp/test-proj/work/handoffs/tester/LATEST.md\""}},{"name":"run_command","args":{"CommandLine":"\"ls -la .agents/skills/ && git status && git diff --stat\"","WaitMsBeforeAsync":"5000","toolSummary":"\"List skills and check git status\""}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"file does not exist","created_at":"2026-12-28T03:31:53Z","content":"Created At: 2026-12-28T11:31:53+08:00\nCompleted At: 2026-12-28T11:31:55+08:00\nEncountered error in step execution: file does not exist"}
"###;

#[derive(Default)]
struct IoState {
    terms: BTreeMap<String, TerminalSnapshot>,
    screens: BTreeMap<String, String>,
    stopped: Vec<String>,
    started: Vec<TerminalStartRequest>,
}

struct TestIo(Arc<Mutex<IoState>>);

impl TerminalIo for TestIo {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.0.lock().unwrap().terms.values().cloned().collect())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let g = self.0.lock().unwrap();
        Ok(g.terms.get(term).cloned())
    }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> {
        Ok(self.0.lock().unwrap().screens.get(term).cloned().unwrap_or_else(|| empty_screen("claude")))
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn send_keys(&self, _term: &str, _key: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        if let Some(t) = self.0.lock().unwrap().terms.get_mut(term) {
            if value.is_empty() { t.labels.remove(key); } else { t.labels.insert(key.into(), value.into()); }
        }
        Ok(())
    }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut g = self.0.lock().unwrap();
        g.started.push(req.clone());
        let name = req.hc_term.clone().unwrap_or_else(|| "coder-r000001".into());
        let eng = req.labels.get("codinghub.engine").cloned().unwrap_or_else(|| "claude".into());
        let snap = TerminalSnapshot { name: Some(name.clone()), hc_term: name.clone(), role: req.role.clone(), live: true, state: Some("live".into()), pid: Some(3000), fg_pid: Some(3001), fg_argv: vec![eng.clone()], labels: req.labels.clone(), ..Default::default() };
        g.terms.insert(name.clone(), snap.clone());
        g.screens.insert(name, empty_screen(&eng));
        Ok(TerminalStartOutcome { exit_code: 0, stdout: String::new(), stderr: String::new(), terminal: Some(snap) })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        let mut g = self.0.lock().unwrap();
        g.stopped.push(term.into());
        g.terms.remove(term);
        Ok(())
    }
}

struct NoopMail;
impl MailSender for NoopMail {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult { mail_id: "m1".into() })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _root: &Path, _to: &str) -> Result<(), MailSendError> { Ok(()) }
}

struct ZoneTransport { old_term: String, old_screen: String, engine: String }
impl ScreenTransport for ZoneTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> MailHcResult {
        let cmd = args.first().map(String::as_str).unwrap_or("");
        let term = args.get(1).map(String::as_str).unwrap_or("");
        match cmd {
            "get" => MailHcResult { status: 0, out: json!({"state":"live","address":term,"name":term,"status":{"state":"idle"}}).to_string(), err: String::new(), error: None },
            "read" => {
                let text = if term == self.old_term { self.old_screen.clone() } else { empty_screen(&self.engine) };
                MailHcResult { status: 0, out: json!({"text":text,"complete":true}).to_string(), err: String::new(), error: None }
            }
            _ => MailHcResult { status: 0, out: String::new(), err: String::new(), error: None },
        }
    }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_ms(&self) -> i64 { 1_770_000_000_000 }
    fn paste_no_enter(&self, _term: &str, text: &str) -> MailPasteOutcome {
        MailPasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 80, rows: 24 }
    }
}

struct Fixture { dir: tempfile::TempDir, io: Arc<Mutex<IoState>>, deps: RotateDeps, g0: RotateTermObs }

fn write_f(p: &Path, s: &str) {
    if let Some(parent) = p.parent() { std::fs::create_dir_all(parent).unwrap(); }
    std::fs::write(p, s).unwrap();
}

fn empty_screen(engine: &str) -> String {
    match engine {
        "codex" => "› \n\n? for shortcuts\n".into(),
        "agy" => "────────────\n> \n────────────\n".into(),
        _ => "────────────\n❯ \n────────────\n".into(),
    }
}

fn setup(engine: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_f(&root.join("ledger/roster.md"), &ROSTER_TMPL.replace("claude", engine));
    std::fs::create_dir_all(root.join("work/handoffs/coder")).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    let io = Arc::new(Mutex::new(IoState::default()));
    io.lock().unwrap().terms.insert(OLD_TERM.into(), TerminalSnapshot {
        name: Some(OLD_TERM.into()), hc_term: OLD_TERM.into(), role: "coder".into(), live: true,
        state: Some("live".into()), pid: Some(1000), fg_pid: Some(1001), fg_argv: vec![engine.into()],
        labels: BTreeMap::from([("codinghub.engine".into(), engine.into())]), ..Default::default()
    });
    io.lock().unwrap().screens.insert(OLD_TERM.into(), empty_screen(engine));
    let mut deps = RotateDeps::new(Arc::new(TestIo(Arc::clone(&io))), Arc::new(NoopMail));
    deps.env.insert("CODINGHUB_TEST".into(), "1".into());
    deps.env.insert("HOME".into(), root.join("home").to_string_lossy().to_string());
    deps.env.insert("ROTATE_FIRST_SENTENCE_EVIDENCE_WAIT_MS".into(), "80".into());
    deps.env.insert("ROTATE_RESPONSE_EVIDENCE_WAIT_MS".into(), "80".into());
    deps.engine_wait_ms_fn = Some(Arc::new(|| 150));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 150));
    deps.ready_settle_ms_fn = Some(Arc::new(|| 10));
    deps.poll_ms_fn = Some(Arc::new(|| 10));
    deps.agy_rearm_timeout_ms = Some(10);
    let n = Arc::new(AtomicUsize::new(0));
    deps.list_engine_session_ids = Some(Arc::new(move |_, _| {
        if n.fetch_add(1, Ordering::SeqCst) == 0 { vec!["sess-old-1".into()] } else { vec!["sess-old-1".into(), "sess-new-1".into()] }
    }));
    deps.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Ok(None)));
    let g0 = RotateTermObs {
        error: false, state: Some("live".into()), fg_argv: engine.into(), pid: Some(1000), fg_pid: Some(1001),
        status: Some(json!({"state": "idle"})), cwd: Some(root.to_string_lossy().into()),
        labels: BTreeMap::from([("codinghub.engine".into(), engine.into())]), ..Default::default()
    };
    Fixture { dir, io, deps, g0 }
}

fn old_running(engine: &str, root: &Path) -> RotateTermObs {
    RotateTermObs {
        error: false, state: Some("live".into()), fg_argv: engine.into(), pid: Some(1000), fg_pid: Some(1001),
        status: Some(json!({"state": "idle"})), cwd: Some(root.to_string_lossy().into()),
        labels: BTreeMap::from([("codinghub.engine".into(), engine.into())]), ..Default::default()
    }
}

fn green_working(engine: &str, root: &Path) -> RotateTermObs {
    RotateTermObs {
        error: false, state: Some("live".into()), fg_argv: format!("{engine} --dangerously-skip-permissions"),
        pid: Some(3000), fg_pid: Some(3001), status: Some(json!({"state": "working"})),
        cwd: Some(root.to_string_lossy().into()),
        labels: BTreeMap::from([("codinghub.engine".into(), engine.into())]), ..Default::default()
    }
}

fn install_get(fx: &mut Fixture, old: RotateTermObs, green: RotateTermObs) {
    fx.deps.hc_get = Some(Arc::new(move |term: &str| {
        if term == OLD_TERM { old.clone() } else { green.clone() }
    }));
}

fn set_transcript(deps: &mut RotateDeps, root: &Path, raw: &str) {
    let tf = root.join("transcript.jsonl");
    write_f(&tf, raw);
    let tf_c = tf.clone();
    deps.resolve_transcript_path = Some(Arc::new(move |_, _, _| Some(tf_c.clone())));
}

fn set_no_transcript(deps: &mut RotateDeps) {
    deps.resolve_transcript_path = Some(Arc::new(|_, _, _| None));
}

fn run_bg(fx: &Fixture, engine: &str, first: &str, rotate_id: &str) -> ExecSurgeryOutcome {
    let root = fx.dir.path();
    let hdir = root.join("work/handoffs/coder");
    run_same_engine_blue_green(BlueGreenCtx {
        root, role: "coder", old_term: OLD_TERM, engine, launch_engine: engine,
        explicit_agent_choice: false, old_native_id: Some("sess-old-1"), prior_native_id: Some("sess-old-1"),
        g0: &fx.g0, extra_args: &[], full_access: true, disable_native: false,
        first_sentence: first, rotate_id, handoff_dir: &hdir, switch_start_ms: 1_770_000_000_000,
        pre_existing_ids: None, target_profile_id: "", resolved_profile: None,
        deps: &fx.deps, on_log: &noop_log(),
    })
}

#[test]
fn fix1_claude_working_status_never_idle_passes_full_rotation() {
    let mut fx = setup("claude");
    let root = fx.dir.path().to_path_buf();
    let old = old_running("claude", &root);
    let green = RotateTermObs {
        error: false, state: Some("live".into()),
        fg_argv: "claude --dangerously-skip-permissions --model claude-haiku-4-5-20251001".into(),
        pid: Some(3000), fg_pid: Some(3001), status: Some(json!({"state": "working"})),
        cwd: Some(root.to_string_lossy().into()),
        labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]), ..Default::default()
    };
    let green_polls = Arc::new(AtomicUsize::new(0));
    let gp = Arc::clone(&green_polls);
    fx.deps.hc_get = Some(Arc::new(move |term: &str| {
        if term == OLD_TERM { old.clone() } else { gp.fetch_add(1, Ordering::SeqCst); green.clone() }
    }));
    set_transcript(&mut fx.deps, &root, CLAUDE_REAL_NORMAL);
    let out = run_bg(&fx, "claude", FIRST_CLAUDE, "rot-fix1");
    assert!(out.ok && out.exit_code == 0, "working status must pass full rotation: {out:?}");
    assert!(!out.reason.as_deref().unwrap_or("").contains("status 未就绪"), "must not fail on working status: {out:?}");
    assert!(green_polls.load(Ordering::SeqCst) > 0);
    assert_eq!(fx.io.lock().unwrap().stopped, vec![OLD_TERM.to_string()]);
}

#[test]
fn fix2_real_transcripts_claude_codex_agy_pass() {
    for (engine, first, raw) in [
        ("claude", FIRST_CLAUDE, CLAUDE_REAL_NORMAL),
        ("codex", FIRST_CODEX, CODEX_REAL_NORMAL),
        ("agy", FIRST_CLAUDE, AGY_REAL_NORMAL),
    ] {
        let mut fx = setup(engine);
        let root = fx.dir.path().to_path_buf();
        install_get(&mut fx, old_running(engine, &root), green_working(engine, &root));
        set_transcript(&mut fx.deps, &root, raw);
        let out = run_bg(&fx, engine, first, &format!("rot-real-{engine}"));
        assert!(out.ok && out.exit_code == 0, "{engine} real transcript must pass: {out:?}");
        assert!(fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()), "{engine}: cutover tail must complete");
    }
}

#[test]
fn fix2_real_transcript_errors_are_rejected() {
    let agy_status_err = AGY_REAL_NORMAL.replace(
        "\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\"",
        "\"type\":\"PLANNER_RESPONSE\",\"status\":\"ERROR\"",
    );
    let agy_err_field = AGY_REAL_NORMAL.replace(
        "\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\"",
        "\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"error\":\"upstream overloaded\"",
    );
    let codex_type_err = format!("{}\n{}\n", CODEX_REAL_NORMAL.trim_end(), json!({"type": "error", "message": "boom"}));
    let codex_payload_err = format!(
        "{}\n{}\n",
        CODEX_REAL_NORMAL.trim_end(),
        json!({"type": "response_item", "payload": {"type": "error", "message": "boom"}})
    );
    let claude_err_after_ok = format!(
        "{}\n{}\n",
        CLAUDE_REAL_NORMAL.trim_end(),
        json!({"type": "assistant", "isApiErrorMessage": true, "message": {"role": "assistant", "content": "API Error: 401"}})
    );
    let agy_user = AGY_REAL_NORMAL.lines().next().unwrap();
    let agy_generic_resource = format!("{}\n{}\n", agy_user, json!({"source": "MODEL", "type": "GENERIC", "status": "ERROR", "error": "RESOURCE_EXHAUSTED"}));
    let agy_generic_quota = format!("{}\n{}\n", agy_user, json!({"source": "MODEL", "type": "GENERIC", "status": "ERROR", "error": "quota exceeded"}));
    let codex_user = CODEX_REAL_NORMAL.lines().next().unwrap();
    let codex_turn_failed = format!("{}\n{}\n", codex_user, json!({"type": "turn.failed", "error": {"message": "boom"}}));
    let codex_stream_error = format!("{}\n{}\n", codex_user, json!({"type": "event_msg", "payload": {"type": "stream_error"}}));
    let codex_turn_aborted = format!("{}\n{}\n", codex_user, json!({"type": "event_msg", "payload": {"type": "turn_aborted"}}));
    let cases = vec![
        ("claude_bad_model", "claude", FIRST_CLAUDE, CLAUDE_REAL_BAD_MODEL.to_string()),
        ("claude_error_after_ok", "claude", FIRST_CLAUDE, claude_err_after_ok),
        ("agy_status_error", "agy", FIRST_CLAUDE, agy_status_err),
        ("agy_error_field", "agy", FIRST_CLAUDE, agy_err_field),
        ("agy_generic_resource", "agy", FIRST_CLAUDE, agy_generic_resource),
        ("agy_generic_quota", "agy", FIRST_CLAUDE, agy_generic_quota),
        ("codex_type_error", "codex", FIRST_CODEX, codex_type_err),
        ("codex_payload_error", "codex", FIRST_CODEX, codex_payload_err),
        ("codex_turn_failed", "codex", FIRST_CODEX, codex_turn_failed),
        ("codex_stream_error", "codex", FIRST_CODEX, codex_stream_error),
        ("codex_turn_aborted", "codex", FIRST_CODEX, codex_turn_aborted),
    ];
    for (name, engine, first, raw) in cases {
        let mut fx = setup(engine);
        let root = fx.dir.path().to_path_buf();
        install_get(&mut fx, old_running(engine, &root), green_working(engine, &root));
        set_transcript(&mut fx.deps, &root, &raw);
        let out = run_bg(&fx, engine, first, &format!("rot-err-{name}"));
        assert!(!out.ok, "{name}: must reject: {out:?}");
        assert!(
            out.reason.as_deref().unwrap_or("").contains("green_session_api_error"),
            "{name}: expected green_session_api_error, got {:?}",
            out.reason
        );
        assert!(!fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()), "{name}: old term must stay alive");
    }
}

#[test]
fn fix3_ephemeral_launch_scripts_are_not_idle_shell_and_not_killed_after_3s() {
    for (engine, first, raw, script_argv) in [
        ("claude", FIRST_CLAUDE, CLAUDE_REAL_NORMAL, "bash /tmp/proj/work/handoffs/coder/.rotate-launch-abc.sh"),
        ("codex", FIRST_CODEX, CODEX_REAL_NORMAL, "/bin/bash /opt/scripts/codex-pane-launch.sh codex --model gpt-6.2-sol"),
    ] {
        let mut fx = setup(engine);
        let root = fx.dir.path().to_path_buf();
        let old = old_running(engine, &root);
        let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
        let cl = Arc::clone(&clock);
        fx.deps.now_fn = Some(Arc::new(move || cl.load(Ordering::SeqCst)));
        fx.deps.sleep_fn = Some(Arc::new(|_| {}));
        fx.deps.engine_wait_ms_fn = Some(Arc::new(|| 120_000));
        fx.deps.new_id_timeout_ms_fn = Some(Arc::new(|| 5_000));
        let greens = Arc::new(AtomicUsize::new(0));
        let gs = Arc::clone(&greens);
        let gclock = Arc::clone(&clock);
        let root_s = root.to_string_lossy().to_string();
        let eng_s = engine.to_string();
        let script_s = script_argv.to_string();
        fx.deps.hc_get = Some(Arc::new(move |term: &str| {
            if term == OLD_TERM { return old.clone(); }
            let n = gs.fetch_add(1, Ordering::SeqCst);
            let labels = BTreeMap::from([("codinghub.engine".into(), eng_s.clone())]);
            if n < 4 {
                gclock.fetch_add(1_500, Ordering::SeqCst);
                RotateTermObs {
                    error: false, state: Some("live".into()), fg_argv: script_s.clone(),
                    pid: Some(3000), fg_pid: Some(3001), status: None,
                    cwd: Some(root_s.clone()), labels, ..Default::default()
                }
            } else {
                RotateTermObs {
                    error: false, state: Some("live".into()),
                    fg_argv: format!("{eng_s} --dangerously-skip-permissions"),
                    pid: Some(3000), fg_pid: Some(3001), status: Some(json!({"state": "working"})),
                    cwd: Some(root_s.clone()), labels, ..Default::default()
                }
            }
        }));
        set_transcript(&mut fx.deps, &root, raw);
        let out = run_bg(&fx, engine, first, &format!("rot-fix3-{engine}"));
        assert!(out.ok && out.exit_code == 0, "{engine}: launch script must not be killed as idle shell: {out:?}");
        assert!(
            !out.reason.as_deref().unwrap_or("").contains("green_engine_exited_to_shell"),
            "{engine}: script argv must not be treated as idle shell: {out:?}"
        );
        assert!(greens.load(Ordering::SeqCst) >= 4, "{engine}: test must poll script foreground before engine");
    }
}

#[test]
fn fix3_true_idle_shells_still_fail_fast_as_idle_shell() {
    for (name, fg_argv, pid, fg_pid) in [
        ("bash", "bash", Some(1000), Some(1001)),
        ("dash_login", "-bash", Some(1000), Some(1001)),
        ("zsh_interactive", "/bin/zsh -i", Some(1000), Some(1001)),
        ("fg_is_main_empty_argv", "", Some(1000), Some(1000)),
    ] {
        let mut fx = setup("claude");
        let root = fx.dir.path().to_path_buf();
        let old = old_running("claude", &root);
        let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
        let cl = Arc::clone(&clock);
        fx.deps.now_fn = Some(Arc::new(move || cl.fetch_add(1_200, Ordering::SeqCst)));
        fx.deps.sleep_fn = Some(Arc::new(|_| {}));
        fx.deps.engine_wait_ms_fn = Some(Arc::new(|| 120_000));
        let green = RotateTermObs {
            error: false, state: Some("live".into()), fg_argv: fg_argv.into(),
            pid, fg_pid, status: None, cwd: Some(root.to_string_lossy().into()),
            labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]), ..Default::default()
        };
        install_get(&mut fx, old, green);
        set_transcript(&mut fx.deps, &root, CLAUDE_REAL_NORMAL);
        let out = run_bg(&fx, "claude", FIRST_CLAUDE, &format!("rot-fix3-idle-{name}"));
        assert!(!out.ok, "{name}: idle shell must fail");
        assert!(
            out.reason.as_deref().unwrap_or("").contains("green_engine_exited_to_shell"),
            "{name}: expected green_engine_exited_to_shell, got {:?}",
            out.reason
        );
        assert!(!fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()));
    }
}

#[test]
fn fix4_real_response_with_error_like_text_and_quoted_handoff_passes_all_checks() {
    let mut fx = setup("claude");
    let root = fx.dir.path().to_path_buf();
    install_get(&mut fx, old_running("claude", &root), green_working("claude", &root));
    let extra = json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": "error: 429 You've hit your usage limit; see LATEST.md\n1. Read AGENTS.md\n2. Confirm status and approve"}
    }).to_string();
    let raw = format!("{}\n{}\n", CLAUDE_REAL_NORMAL.trim_end(), extra);
    set_transcript(&mut fx.deps, &root, &raw);
    let scary = "error: 429\nYou've hit your usage limit\nSee work/handoffs/coder/LATEST.md\n1. Read AGENTS.md\n2. Confirm status and approve\n".to_string();
    let reads = Arc::new(AtomicUsize::new(0));
    let rd = Arc::clone(&reads);
    fx.deps.hc_read = Some(Arc::new(move |term: &str| {
        if term == OLD_TERM { return empty_screen("claude"); }
        if rd.fetch_add(1, Ordering::SeqCst) == 0 { empty_screen("claude") } else { scary.clone() }
    }));
    let out = run_bg(&fx, "claude", FIRST_CLAUDE, "rot-fix4-ok");
    assert!(out.ok && out.exit_code == 0, "normal transcript must not be killed by text heuristics: {out:?}");
    assert!(
        fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()),
        "old term must be stopped => cutover-tail health check passed"
    );
}

#[test]
fn fix4_screen_errors_and_retired_modal_rejected_without_transcript() {
    for (name, screen, expect) in [
        ("quota", "You've hit your usage limit\nresets at 10pm", "quota_exhausted_screen_detected"),
        ("api401", "API Error: 401 authentication_error", "green_session_api_error"),
        ("retired_modal", "Try new model\n1. Switch\n2. Keep\nPress enter to confirm", "first_sentence_delivery_unverified"),
    ] {
        let mut fx = setup("claude");
        let root = fx.dir.path().to_path_buf();
        install_get(&mut fx, old_running("claude", &root), green_working("claude", &root));
        set_no_transcript(&mut fx.deps);
        let sc = screen.to_string();
        fx.deps.hc_read = Some(Arc::new(move |term: &str| {
            if term == OLD_TERM { empty_screen("claude") } else { sc.clone() }
        }));
        let out = run_bg(&fx, "claude", FIRST_CLAUDE, &format!("rot-fix4-bad-{name}"));
        assert!(!out.ok, "{name}: must reject: {out:?}");
        assert!(
            out.reason.as_deref().unwrap_or("").contains(expect),
            "{name}: expected {expect}, got {:?}",
            out.reason
        );
        assert!(!fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()), "{name}: old term must stay alive");
    }
}

#[test]
fn fix5_old_idle_shell_or_exited_passes_precheck_and_skips_stash() {
    for (name, state, fg_argv, pid, fg_pid, status) in [
        ("live_shell", "live", "bash", Some(1000), Some(1000), None),
        ("exited", "exited", "claude", Some(1000), Some(1001), Some(json!({"state": "working"}))),
    ] {
        let mut fx = setup("claude");
        let root = fx.dir.path().to_path_buf();
        let old = RotateTermObs {
            error: false, state: Some(state.into()), fg_argv: fg_argv.into(), pid, fg_pid, status,
            cwd: Some(root.to_string_lossy().into()),
            labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]), ..Default::default()
        };
        install_get(&mut fx, old, green_working("claude", &root));
        fx.deps.screen_transport = Some(Arc::new(ZoneTransport {
            old_term: OLD_TERM.into(),
            old_screen: "Model deprecated\n1. Switch\n2. Keep\nPress enter to confirm".into(),
            engine: "claude".into(),
        }));
        fx.deps.stash_old_draft_fn = Some(Arc::new(|_, _, _, _| Err("stash_must_be_skipped_for_idle_shell".into())));
        set_transcript(&mut fx.deps, &root, CLAUDE_REAL_NORMAL);
        let out = run_bg(&fx, "claude", FIRST_CLAUDE, &format!("rot-fix5-{name}"));
        assert!(out.ok && out.exit_code == 0, "{name}: idle/exited old term must pass precheck & skip stash: {out:?}");
        assert_eq!(fx.io.lock().unwrap().started.len(), 1, "{name}: must spawn t_new");
    }
}

#[test]
fn b2_transcript_without_user_row_is_not_record_ok() {
    let mut fx = setup("claude");
    let root = fx.dir.path().to_path_buf();
    install_get(&mut fx, old_running("claude", &root), green_working("claude", &root));
    let assistant_only = json!({"type": "assistant", "message": {"role": "assistant", "content": "done reading LATEST.md"}}).to_string();
    set_transcript(&mut fx.deps, &root, &format!("{assistant_only}\n"));
    let passed_gate = Arc::new(AtomicBool::new(false));
    let pg = Arc::clone(&passed_gate);
    fx.deps.stash_old_draft_fn = Some(Arc::new(move |_, _, _, _| { pg.store(true, Ordering::SeqCst); Ok(None) }));
    let pg2 = Arc::clone(&passed_gate);
    let normal = format!("{FIRST_CLAUDE}\n{}", empty_screen("claude"));
    fx.deps.hc_read = Some(Arc::new(move |term: &str| {
        if term == OLD_TERM { return empty_screen("claude"); }
        if pg2.load(Ordering::SeqCst) { "API Error: 401 authentication_error".into() } else { normal.clone() }
    }));
    let out = run_bg(&fx, "claude", FIRST_CLAUDE, "rot-b2");
    assert!(!out.ok, "assistant-only transcript without user row must not set record_ok: {out:?}");
    assert!(
        out.reason.as_deref().unwrap_or("").contains("api_error_screen_detected"),
        "expected api_error_screen_detected, got {:?}", out.reason
    );
    assert!(!fx.io.lock().unwrap().stopped.contains(&OLD_TERM.to_string()));
}

#[test]
fn m2_box_prefixed_overwrite_menu_is_blocking_modal() {
    assert!(is_blocking_modal_screen("Do you want to overwrite this file?\n│ ❯ 1. Yes\n│   2. Yes, and always allow"));
    assert!(!is_blocking_modal_screen("1. Read AGENTS.md\n2. Confirm status and approve"));
    let mut spaced = String::from("Model deprecated\n");
    for i in 0..16 { spaced.push_str(&format!("line {i}\n")); }
    assert!(is_blocking_modal_screen(&spaced), "tail window must cover 18 lines");
}

#[test]
fn m3_pid_equal_and_dash_lc_are_not_idle_shell() {
    for (name, fg_argv, pid, fg_pid) in [
        ("pid_eq_fg_claude", "claude --dangerously-skip-permissions", 3000, 3000),
        ("bash_dash_lc", "bash -lc\"exec claude\"", 3000, 3001),
    ] {
        let mut fx = setup("claude");
        let root = fx.dir.path().to_path_buf();
        let old = old_running("claude", &root);
        let green = RotateTermObs {
            error: false, state: Some("live".into()), fg_argv: fg_argv.into(),
            pid: Some(pid), fg_pid: Some(fg_pid), status: None,
            cwd: Some(root.to_string_lossy().into()),
            labels: BTreeMap::from([("codinghub.engine".into(), "claude".into())]), ..Default::default()
        };
        install_get(&mut fx, old, green);
        set_transcript(&mut fx.deps, &root, CLAUDE_REAL_NORMAL);
        let out = run_bg(&fx, "claude", FIRST_CLAUDE, &format!("rot-m3-{name}"));
        assert!(out.ok && out.exit_code == 0, "{name}: must not be treated as idle shell: {out:?}");
    }
}

#[test]
fn fix5_old_engine_running_modal_or_unknown_still_rejects_without_spawn() {
    for (name, old_screen) in [
        ("modal", "Model deprecated\n1. Switch\n2. Keep\nPress enter to confirm"),
        ("unknown", "Loading claude...\nno prompt here"),
    ] {
        let mut fx = setup("claude");
        let root = fx.dir.path().to_path_buf();
        let old = old_running("claude", &root);
        install_get(&mut fx, old, green_working("claude", &root));
        fx.deps.screen_transport = Some(Arc::new(ZoneTransport {
            old_term: OLD_TERM.into(), old_screen: old_screen.into(), engine: "claude".into(),
        }));
        set_transcript(&mut fx.deps, &root, CLAUDE_REAL_NORMAL);
        let out = run_bg(&fx, "claude", FIRST_CLAUDE, &format!("rot-fix5-bad-{name}"));
        assert!(
            !out.ok && out.reason.as_deref().unwrap_or("").contains("old_input_precheck_failed"),
            "{name}: engine-running unreadable old term must reject precheck: {out:?}"
        );
        assert!(fx.io.lock().unwrap().started.is_empty(), "{name}: must NOT spawn t_new");
    }
}
