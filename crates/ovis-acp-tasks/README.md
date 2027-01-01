# ovis-acp-tasks

`ovis-acp-tasks` 是 Ovis `v0.5.16` ACP 子会话注册表、提问表单、问题队列、keeper 进程/二进制探测与后台任务追踪 8 个模块的 1:1 纯 Rust 移植库。

## 做什么 / 不做什么

- **做什么**：
  - `acp::children`：管理 `ovis-acp-keeper` 子会话的启动参数构造、标签生成、ROOT 权限/所有权校验、启动失败回滚、按父 pane 查询、停止与重启恢复（`AcpChildren`）。
  - `acp::question_form` 与 `acp::questions`：复用基线 `ovis-core-connections` 完成结构化 `elicitation/create` 表单校验、30 秒父级窗口与人工接管（`KeeperQuestions` / `respond_with`）。
  - `acp::keeper_bin` 与 `acp::keeper_process`：通过可注入 `BinaryProbe` 与 `ProcessProbe` 完成 `OVIS_ACP_KEEPER_BIN` 校验、SHA-256 安装凭证核验与 `process.json` 存活检测。
  - `agent_tasks` 与 `agent_task_session`：面向 9 家支持引擎（`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`）执行后台任务计数、增量 JSONL 读取、失败退避与会话解析；裁剪 `muse`/`copilot`/`letta`/`gjc` 等非支持引擎。
  - `background_agent`：处理 `GET /api/pane/background-agent`，复用 `ovis-claude-subagents` 执行输入校验、前后会话一致性检查（`409 background_target_changed`）与受限详情读取。
- **不做什么**：
  - 不拉起任何外部宿主进程，不发起网络连接，不依赖 `build.rs`，不包含任何 `unsafe` 代码。

## 主要输入与返回值

- `AcpChildren::start(&mut self, start: &AcpStart) -> Result<String, AcpTasksError>`：返回新子会话 12 位十六进制 ID。
- `question_form(harness: &str, params: &Map<String, Value>) -> Option<ValidatedQuestionForm>`：返回受众（`person` / `parent`）与有序字段列表。
- `respond_with(&mut KeeperQuestions, receipt, parent_mode, &QuestionInput, now_ms, send) -> QuestionRespondResult`：返回 `Answered` / `Changed` / `Invalid`。
- `resolve_acp_keeper_bin(env, paths, package_json, built_version, probe) -> Result<PathBuf, KeeperBinError>`：按环境变量覆盖 → 已凭证安装版 → 本地构建版顺序解析 keeper 路径。
- `keeper_running(root: &Path, probe: &dyn ProcessProbe) -> bool`：判定 `<root>/process.json` 中记录的 keeper PID 是否存活。
- `AgentTaskStatus::begin_track` / `finish_track` / `track_with` / `poll`：输出 `AgentTaskEvent::Change` 与 `AgentTaskEvent::Reset`。
- `handle_background_agent_request(&BackgroundAgentRequest, &mut dyn BackgroundAgentDeps) -> BackgroundAgentResponse`：返回 `200`/`400`/`404`/`409`/`501`/`503` 响应结构。

## 错误列表

- `AcpTasksError::Unavailable(AcpUnavailable)`：`not_local`、`no_keeper`、`path_too_long`。
- `AcpTasksError::StartFailed(AcpStartFailed)`：`no_socket`、`no_session`、`agent_exited`、`refused`（含可选 `agent_code`）。
- `AcpTasksError::KeeperBin(KeeperBinError)`：`EnvOverrideRejected`、`NotFound`。
- `AcpTasksError::NotOwnedDirectory`：状态目录非当前账户所有的真实目录（或为符号链接）。
- `AcpTasksError::HcCall`：`herdr-core` RPC 调用失败。
- `AcpTasksError::Client` / `UnsupportedEngine` / `InvalidJson` / `Io`。

## 前置条件

- Rust `1.94.1`（edition 2024），离线依赖由 workspace 锁定。
- 调用方需注入本地路径、`AcpHc`、`ProcessProbe`、`BinaryProbe` 及 `BackgroundAgentDeps` 实现。

## 最小可运行示例

```rust
use ovis_acp_tasks::{
    AnswerOutcome, KeeperQuestions, QuestionInput, QuestionRespondResult, Row,
    has_question_forms, is_task_agent, question_form, respond_with,
};
use serde_json::json;

let params = json!({
    "mode": "form",
    "toolCallId": "tool-1",
    "message": "Red or blue?",
    "requestedSchema": {
        "type": "object",
        "properties": {
            "question_0": {
                "type": "string",
                "oneOf": [{ "const": "Blue", "title": "Blue" }]
            }
        }
    }
});
let obj = params.as_object().expect("json object");
assert!(has_question_forms("claude"));
assert!(!has_question_forms("gjc"));
assert!(is_task_agent(Some("agy")));
assert!(is_task_agent(Some("muse")));
assert!(!is_task_agent(Some("gjc")));

let validated = question_form("claude", obj).expect("valid claude form");
assert_eq!(validated.fields[0].choices[0].value, "Blue");

let mut queue = KeeperQuestions::new();
let row = Row {
    seq: 1,
    dir: "from-agent".to_owned(),
    ts: Some(1_700_000_000_000),
    client: None,
    raw: params.to_string(),
};
queue.add("claude", &row, "q1", obj, true, 1_700_000_000_000);
let current = queue.current(1_700_000_000_000).expect("active question");
let res = respond_with(
    &mut queue,
    &current.id,
    Some("default"),
    &QuestionInput { indices: vec![0], text: None },
    1_700_000_000_500,
    |_id, _reply, _mode| AnswerOutcome::Won,
);
assert_eq!(res, QuestionRespondResult::Answered);
```
