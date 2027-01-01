//! Native MCP stdio service (JSON-RPC 2.0) + portable client config
//! rendering. Tool names are frozen: `codinghub_mail_read`,
//! `codinghub_send`, `codinghub_subcli`. Mirrors `cli/mcp-server.mjs`.

use crate::parse::{Ctx, parse_cli};
use crate::rpc_client::{self, RpcCallError};
use serde_json::{Map, Value};
use std::io::{BufRead, Write};

/// Supported MCP protocol versions (first is the default reply).
pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
/// Supported config engines.
pub const MCP_SUPPORTED_ENGINES: &[&str] = &["agy", "claude", "codex", "opencode", "generic"];
/// The frozen tool names, in catalog order.
pub const TOOL_NAMES: &[&str] = &["codinghub_mail_read", "codinghub_send", "codinghub_subcli"];

const SEND_FORBIDDEN_FIELDS: &[&str] = &["freeText", "from", "force", "bypassRotateQueue"];
const SUBCLI_BLOCKED: &[&str] = &["attach", "_pane"];
const SNIPPET_ROLES: &[&str] = &["leader", "supervisor", "verifier"];
const PROJECT_RESOLVE_TIMEOUT_MS: u64 = 3_000;

const SUBCLI_FORBIDDEN_TEXT: &str = "[SUBCLI_FORBIDDEN] subcli 任务内禁止调用 CodingHub MCP 工具";
const CORE_UNAVAILABLE_TEXT: &str = "[CORE_UNAVAILABLE] 测试隔离态（CODINGHUB_TEST=1）禁止默认连向宿主机 socket；请显式设置 CODINGHUB_CORE_SOCK";
const SEND_FORBIDDEN_TEXT: &str = "[INVALID_PARAMS] codinghub_send 禁止传入 freeText / from / force / bypassRotateQueue";
const SUBCLI_ARGS_TEXT: &str = "[INVALID_PARAMS] codinghub_subcli 需要非空的 args 字符串数组（如 [\"status\",\"--json\"]）";
const SUBCLI_INTERACTIVE_TEXT: &str = "[INVALID_PARAMS] 交互式或内部子命令不支持经 MCP 调用，请在终端使用 codinghub subcli attach";
const SUBCLI_VERIFIER_TEXT: &str = "[FORBIDDEN] verifier 席位禁止调用 codinghub_subcli";
const SUBCLI_UNCONFIRMED_TEXT: &str = "无法确认当前席位身份（project.resolve 不可用或未映射），已按 Fail-Closed 策略拒绝执行 subcli。";
const PROTOCOL_UNSUPPORTED_FALLBACK: &str = "协议版本不兼容；请重启 codinghub.service 或升级客户端";

fn tool_response(id: &Value, text: &str, is_error: bool) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": text}],
            "isError": is_error
        }
    })
}

fn jsonrpc_error(id: &Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

fn opt_text(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Value::String(s.trim().to_string()),
        _ => Value::Null,
    }
}

fn opt_scalar(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() { Value::Null } else { Value::String(trimmed.to_string()) }
        }
        Some(Value::Number(n)) => {
            if n.as_f64().is_some_and(|f| f.is_finite()) {
                Value::Number(n.clone())
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

fn obj(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// Builds the three tool catalog entries.
pub fn mail_read_tool() -> Value {
    serde_json::json!({
        "name": "codinghub_mail_read",
        "description": "读取并签收当前席位未读邮局信件，返回正文与续挂提示（空信箱返回提示文本）。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "projectRoot": {"type": "string", "description": "项目根目录，缺省按调用方 cwd 经内核解析"},
                "role": {"type": "string", "description": "宿主机代读席位角色；终端内席位只能读本人信箱"}
            },
            "additionalProperties": false
        }
    })
}

/// `codinghub_send` catalog entry.
pub fn send_tool() -> Value {
    serde_json::json!({
        "name": "codinghub_send",
        "description": "向项目邮局投递协议信件，返回内核投递回执；nextId=true 时改为原子领取协调编号（C###）。字段语义同 codinghub send，不接受自由文本或越权字段。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": {"type": "string", "description": "目标职位名（roster 成员名）"},
                "type": {"type": "string", "description": "信件类型枚举，需与 stage 配对合法"},
                "stage": {"type": "string", "description": "阶段号，如 109"},
                "id": {"type": "string", "description": "协调编号，如 C349"},
                "round": {"type": "string", "description": "轮次编号"},
                "verdict": {"type": "string", "description": "评审结论枚举值"},
                "pass": {"type": "string", "description": "通过条目汇总"},
                "fail": {"type": "string", "description": "失败条目汇总"},
                "block": {"type": "string", "description": "阻塞项汇总"},
                "code": {"type": "string", "description": "错误码或退出码标识"},
                "metric": {"type": "string", "description": "度量指标摘要"},
                "role": {"type": "string", "description": "代发信件的席位角色"},
                "file": {"type": "string", "description": "指向已落盘文档路径（仅支持 reply / response / query / notify）"},
                "wait": {"type": "boolean", "description": "等待回信投递完成"},
                "nextId": {"type": "boolean", "description": "true 时领取协调编号而非寄信"},
                "idempotencyKey": {"type": "string", "description": "幂等回执键，同键重试不重复副作用"},
                "projectRoot": {"type": "string", "description": "项目根目录，缺省按调用方 cwd 解析"}
            },
            "additionalProperties": false
        }
    })
}

/// `codinghub_subcli` catalog entry.
pub fn subcli_tool() -> Value {
    serde_json::json!({
        "name": "codinghub_subcli",
        "description": "经统一内核执行 codinghub subcli 子命令并返回 stdout / stderr：spawn / run / resume / status / cancel / merge / rollback / discard / adopt / gc；交互式 attach 与内部 _pane 仅限终端。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "args": {"type": "array", "items": {"type": "string"}, "description": "子命令与参数，如 [\"status\",\"--json\"] 或 [\"spawn\",\"--task\",\"task.md\"]"},
                "projectRoot": {"type": "string", "description": "项目根目录，缺省按调用方 cwd 解析"},
                "idempotencyKey": {"type": "string", "description": "幂等回执键，同键重试不重复副作用"},
                "timeoutMs": {"type": "integer", "description": "子命令超时毫秒，缺省 120000"}
            },
            "required": ["args"],
            "additionalProperties": false
        }
    })
}

/// Tools visible for a position (`None` = all three, verifier = first two).
pub fn tool_catalog(position: Option<&str>, in_subcli: bool) -> Vec<Value> {
    if in_subcli {
        return Vec::new();
    }
    if position == Some("verifier") {
        return vec![mail_read_tool(), send_tool()];
    }
    vec![mail_read_tool(), send_tool(), subcli_tool()]
}

/// Renders the read-only MCP client config snippet for an engine.
pub fn render_config_snippet(engine: &str, command: &str, role: Option<&str>) -> Result<Value, String> {
    let chosen = engine.trim();
    if !MCP_SUPPORTED_ENGINES.contains(&chosen) {
        return Err(format!("不支持的 MCP 引擎：{engine}（允许：{}）", MCP_SUPPORTED_ENGINES.join(" / ")));
    }
    let normalized_role = match role {
        None => None,
        Some(r) if r.trim().is_empty() => None,
        Some(r) => {
            let trimmed = r.trim();
            if !SNIPPET_ROLES.contains(&trimmed) {
                return Err(format!("MCP role 只支持 leader / supervisor / verifier（或留空）：{trimmed}"));
            }
            Some(trimmed.to_string())
        }
    };
    let base_command = command.trim();
    if base_command.is_empty() {
        return Err("MCP 配置需要非空的启动命令（默认 codinghub）".to_string());
    }
    let args: Vec<String> = match &normalized_role {
        Some(r) => vec!["mcp".to_string(), "--role".to_string(), r.clone()],
        None => vec!["mcp".to_string()],
    };
    let args_json: Vec<Value> = args.iter().map(|a| Value::String(a.clone())).collect();
    if chosen == "codex" {
        let args_toml = format!("[{}]", args.iter().map(|a| serde_json::to_string(a).unwrap_or_default()).collect::<Vec<_>>().join(", "));
        return Ok(serde_json::json!({
            "engine": chosen,
            "configPathHint": "~/.codex/config.toml",
            "format": "toml",
            "snippet": Value::Null,
            "content": format!("[mcp_servers.codinghub]\ncommand = {}\nargs = {args_toml}\n", serde_json::to_string(base_command).unwrap_or_default())
        }));
    }
    let (snippet, hint) = match chosen {
        "claude" => (serde_json::json!({"mcpServers": {"codinghub": {"type": "stdio", "command": base_command, "args": args_json}}}), "~/.claude.json"),
        "opencode" => {
            let mut cmd = vec![Value::String(base_command.to_string())];
            cmd.extend(args_json.clone());
            (serde_json::json!({"mcp": {"codinghub": {"type": "local", "command": cmd}}}), "opencode.json")
        }
        "agy" => (serde_json::json!({"mcpServers": {"codinghub": {"command": base_command, "args": args_json}}}), "~/.gemini/config/mcp_config.json"),
        _ => (serde_json::json!({"mcpServers": {"codinghub": {"command": base_command, "args": args_json}}}), "mcp_config.json"),
    };
    let content = format!("{}\n", serde_json::to_string_pretty(&snippet).map_err(|e| e.to_string())?);
    Ok(serde_json::json!({
        "engine": chosen,
        "format": "json",
        "snippet": snippet,
        "content": content,
        "configPathHint": hint
    }))
}

/// Stateful MCP session over stdio.
pub struct McpSession {
    ctx: Ctx,
    role_override: Option<String>,
    /// `None` outer = unresolved; `Some(pos)` cached (pos may itself be None
    /// only when an explicit override was supplied as None... transient
    /// resolve failures are deliberately not cached, matching the JS).
    cached_position: Option<Option<String>>,
}

impl McpSession {
    /// Creates a session bound to the given context and role override.
    pub fn new(ctx: Ctx, role_override: Option<String>) -> Self {
        let cached = role_override.clone().map(Some);
        Self { ctx, role_override, cached_position: cached }
    }

    fn subcli_job(&self) -> String {
        self.ctx.env.get("CODINGHUB_SUBCLI_JOB").map(|s| s.trim().to_string()).unwrap_or_default()
    }

    fn call(&self, socket: &std::path::Path, method: &str, params: Value, timeout_ms: Option<u64>, idem: Option<String>) -> Result<Value, RpcCallError> {
        rpc_client::call_rpc(&self.ctx.env, socket, method, params, timeout_ms, idem, &self.ctx.lang, &self.ctx.cwd)
    }

    fn resolve_position(&mut self, socket: Option<&std::path::Path>) -> Option<String> {
        if let Some(cached) = &self.cached_position {
            return cached.clone();
        }
        if let Some(override_role) = &self.role_override {
            self.cached_position = Some(Some(override_role.clone()));
            return Some(override_role.clone());
        }
        let socket = socket?;
        let result = self.call(socket, "project.resolve", serde_json::json!({"projectRoot": null}), Some(PROJECT_RESOLVE_TIMEOUT_MS), None);
        if let Ok(result) = result {
            let caller = result.get("caller").cloned().unwrap_or(Value::Null);
            let position = caller.get("position").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let role = caller.get("role").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let resolved = position.or_else(|| if role.as_deref() == Some("human") { Some("human".to_string()) } else { None });
            if let Some(resolved) = resolved {
                self.cached_position = Some(Some(resolved.clone()));
                return Some(resolved);
            }
        }
        // Transient failures are not cached; the next call retries.
        None
    }

    fn require_result(&self, result: Result<Value, RpcCallError>) -> Result<Value, (String, String)> {
        match result {
            Ok(v) => Ok(v),
            Err(RpcCallError::Rpc { code, message, .. }) => Err((code, message)),
            Err(RpcCallError::Transport { code, message }) => Err((code, message)),
        }
    }

    fn tool_error(id: &Value, code: &str, message: &str) -> Value {
        let msg = if message.trim().is_empty() {
            if code == "PROTOCOL_UNSUPPORTED" { PROTOCOL_UNSUPPORTED_FALLBACK.to_string() } else { "内核返回失败".to_string() }
        } else {
            message.to_string()
        };
        tool_response(id, &format!("[{code}] {msg}"), true)
    }

    fn handle_tools_list(&mut self, id: &Value) -> Value {
        if !self.subcli_job().is_empty() {
            return serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}});
        }
        let socket = rpc_client::resolve_socket(&self.ctx.env);
        let position = self.resolve_position(socket.as_deref());
        let tools = tool_catalog(position.as_deref(), false);
        serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}})
    }

    fn handle_tools_call(&mut self, id: &Value, params: &Value) -> Value {
        let name_value = params.get("name");
        let name = name_value.and_then(Value::as_str).unwrap_or("");
        if !TOOL_NAMES.contains(&name) {
            let shown = if name.is_empty() {
                params.get("name").map_or_else(String::new, |v| v.to_string())
            } else {
                name.to_string()
            };
            return jsonrpc_error(id, -32602, &format!("Unknown tool: {shown}"));
        }
        if !self.subcli_job().is_empty() {
            return tool_response(id, SUBCLI_FORBIDDEN_TEXT, true);
        }
        let Some(socket) = rpc_client::resolve_socket(&self.ctx.env) else {
            return tool_response(id, CORE_UNAVAILABLE_TEXT, true);
        };
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        let args_obj = obj(&args);
        let dispatch = match name {
            "codinghub_mail_read" => self.call_mail_read(&socket, &args_obj),
            "codinghub_send" => self.call_send(&socket, &args_obj),
            _ => self.call_subcli(&socket, &args_obj),
        };
        match dispatch {
            Ok(value) => value,
            Err((code, message)) => Self::tool_error(id, &code, &message),
        }
    }

    fn rpc_or_tool_error(&self, result: Result<Value, RpcCallError>) -> Result<Value, (String, String)> {
        self.require_result(result)
    }

    fn call_mail_read(&self, socket: &std::path::Path, args: &Map<String, Value>) -> Result<Value, (String, String)> {
        let params = serde_json::json!({
            "projectRoot": opt_text(args.get("projectRoot")),
            "role": opt_text(args.get("role"))
        });
        let result = self.rpc_or_tool_error(self.call(socket, "mail.read", params, Some(rpc_client::DEFAULT_RPC_TIMEOUT_MS), None))?;
        let output = result.get("output").and_then(Value::as_str).unwrap_or("");
        Ok(tool_response(
            &Value::Null,
            if output.is_empty() { "(邮箱为空)" } else { output },
            false,
        ))
    }

    fn call_send(&self, socket: &std::path::Path, args: &Map<String, Value>) -> Result<Value, (String, String)> {
        for field in SEND_FORBIDDEN_FIELDS {
            if args.contains_key(*field) {
                return Ok(tool_response(&Value::Null, SEND_FORBIDDEN_TEXT, true));
            }
        }
        if args.get("nextId").and_then(Value::as_bool) == Some(true) {
            let idem = match args.get("idempotencyKey").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                _ => None,
            };
            let params = serde_json::json!({
                "projectRoot": opt_text(args.get("projectRoot")),
                "idempotencyKey": opt_text(args.get("idempotencyKey"))
            });
            let result = self.rpc_or_tool_error(self.call(socket, "coord.nextId", params, Some(rpc_client::DEFAULT_RPC_TIMEOUT_MS), idem))?;
            let coord = result.get("coordId").and_then(Value::as_str).unwrap_or("");
            return Ok(tool_response(&Value::Null, coord, false));
        }
        let wait = args.get("wait").and_then(Value::as_bool) == Some(true);
        let idem = match args.get("idempotencyKey").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        };
        let params = serde_json::json!({
            "to": opt_text(args.get("to")),
            "type": opt_text(args.get("type")),
            "stage": opt_scalar(args.get("stage")),
            "id": opt_scalar(args.get("id")),
            "round": opt_scalar(args.get("round")),
            "verdict": opt_scalar(args.get("verdict")),
            "pass": opt_scalar(args.get("pass")),
            "fail": opt_scalar(args.get("fail")),
            "block": opt_scalar(args.get("block")),
            "code": opt_scalar(args.get("code")),
            "metric": opt_scalar(args.get("metric")),
            "role": opt_scalar(args.get("role")),
            "file": opt_text(args.get("file")),
            "wait": wait,
            "idempotencyKey": opt_text(args.get("idempotencyKey")),
            "projectRoot": opt_text(args.get("projectRoot"))
        });
        let timeout = if wait { rpc_client::DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS } else { rpc_client::DEFAULT_RPC_TIMEOUT_MS };
        let result = self.rpc_or_tool_error(self.call(socket, "mail.send", params, Some(timeout), idem))?;
        let output = result.get("output").and_then(Value::as_str).unwrap_or("");
        let text = if !output.is_empty() {
            output.to_string()
        } else {
            serde_json::to_string(&result).unwrap_or_default()
        };
        Ok(tool_response(&Value::Null, &text, false))
    }

    fn call_subcli(&mut self, socket: &std::path::Path, args: &Map<String, Value>) -> Result<Value, (String, String)> {
        let raw_args = args.get("args").and_then(Value::as_array).cloned();
        let Some(raw_args) = raw_args else {
            return Ok(tool_response(&Value::Null, SUBCLI_ARGS_TEXT, true));
        };
        if raw_args.is_empty() || raw_args.iter().any(|a| !a.is_string()) {
            return Ok(tool_response(&Value::Null, SUBCLI_ARGS_TEXT, true));
        }
        let sub_args: Vec<String> = raw_args.iter().filter_map(Value::as_str).map(str::to_string).collect();
        if SUBCLI_BLOCKED.contains(&sub_args[0].as_str()) {
            return Ok(tool_response(&Value::Null, SUBCLI_INTERACTIVE_TEXT, true));
        }
        let position = self.resolve_position(Some(socket));
        if position.as_deref() == Some("verifier") {
            return Ok(tool_response(&Value::Null, SUBCLI_VERIFIER_TEXT, true));
        }
        if position.is_none() {
            return Ok(tool_response(&Value::Null, SUBCLI_UNCONFIRMED_TEXT, true));
        }
        let explicit_timeout = args.get("timeoutMs").and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }).filter(|n| n.is_finite() && *n > 0.0).map(|n| n as u64);
        let requested = explicit_timeout.unwrap_or(120_000);
        let ops_timeout = requested;
        let rpc_timeout = std::cmp::max(120_000u64, requested.saturating_add(10_000));
        let project_root = match args.get("projectRoot").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        };
        let idem = match args.get("idempotencyKey").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            _ => None,
        };

        // Native dispatch through the shared subcli parser first; older
        // cores that only expose ops.exec get a fallback for parity.
        let mut cli_args: Vec<String> = vec!["subcli".to_string()];
        cli_args.extend(sub_args.iter().cloned());
        if let Some(root) = &project_root {
            cli_args.push("--project-root".to_string());
            cli_args.push(root.clone());
        }
        let parsed = parse_cli(&self.ctx, &cli_args);
        match parsed {
            crate::parse::Action::Rpc(rpc_action) => {
                let timeout = if explicit_timeout.is_some() {
                    rpc_timeout
                } else {
                    rpc_action.timeout_ms.unwrap_or(rpc_timeout)
                };
                match self.call(socket, &rpc_action.method, rpc_action.params, Some(timeout), idem.clone()) {
                    Ok(result) => Ok(self.subcli_tool_response(&result)),
                    Err(RpcCallError::Rpc { code, .. }) if code == "UNKNOWN_METHOD" || code == "METHOD_NOT_FOUND" => {
                        let params = serde_json::json!({
                            "op": "subcli",
                            "args": sub_args,
                            "projectRoot": opt_text(args.get("projectRoot")),
                            "idempotencyKey": opt_text(args.get("idempotencyKey")),
                            "timeoutMs": ops_timeout
                        });
                        let result = self.rpc_or_tool_error(self.call(socket, "ops.exec", params, Some(rpc_timeout), idem))?;
                        Ok(self.ops_tool_response(&result))
                    }
                    Err(e) => Err((e.code().to_string(), e.message().to_string())),
                }
            }
            crate::parse::Action::Error { message, .. } => Ok(tool_response(&Value::Null, &format!("[INVALID_PARAMS] {message}"), true)),
            crate::parse::Action::SubcliAttach { .. } => Ok(tool_response(&Value::Null, SUBCLI_INTERACTIVE_TEXT, true)),
            _ => Ok(tool_response(&Value::Null, SUBCLI_ARGS_TEXT, true)),
        }
    }

    fn subcli_tool_response(&self, result: &Value) -> Value {
        if result.get("stdout").and_then(Value::as_str).is_some() {
            return self.ops_tool_response(result);
        }
        let text = result
            .get("output")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .or_else(|| result.get("message").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string))
            .unwrap_or_else(|| serde_json::to_string_pretty(result).unwrap_or_default());
        let trimmed = text.trim_end().to_string();
        let final_text = if trimmed.trim().is_empty() { "(无输出)".to_string() } else { trimmed };
        tool_response(&Value::Null, &final_text, false)
    }

    fn ops_tool_response(&self, result: &Value) -> Value {
        let stdout = result.get("stdout").and_then(Value::as_str).unwrap_or("");
        let stderr = result.get("stderr").and_then(Value::as_str).unwrap_or("");
        let mut parts: Vec<String> = Vec::new();
        if !stdout.trim().is_empty() {
            parts.push(stdout.trim_end().to_string());
        }
        if !stderr.trim().is_empty() {
            parts.push(stderr.trim_end().to_string());
        }
        let is_error = result.get("exitCode").and_then(Value::as_i64).unwrap_or(0) != 0;
        let joined = if parts.is_empty() {
            "(无输出)".to_string()
        } else {
            parts.join("\n")
        };
        tool_response(&Value::Null, &joined, is_error)
    }

    /// Handles one JSON-RPC message; `None` means no frame is emitted.
    pub fn handle_message(&mut self, msg: &Value) -> Option<Value> {
        if !msg.is_object() {
            return Some(jsonrpc_error(&Value::Null, -32600, "Invalid Request"));
        }
        if !msg.as_object().is_some_and(|m| m.contains_key("id")) {
            return None;
        }
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return Some(jsonrpc_error(&id, -32600, "Invalid Request"));
        };
        match method {
            "notifications/initialized" => None,
            "initialize" => {
                let requested = msg.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or("").trim();
                let version = if MCP_PROTOCOL_VERSIONS.contains(&requested) { requested } else { MCP_PROTOCOL_VERSIONS[0] };
                Some(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "codinghub", "version": "1.0.0"}
                    }
                }))
            }
            "ping" => Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            "tools/list" => Some(self.handle_tools_list(&id)),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                // Re-dispatch preserving the request id in tool responses:
                // handle_tools_call builds responses with the real id.
                Some(self.handle_tools_call_with_id(&id, &params))
            }
            other => Some(jsonrpc_error(&id, -32601, &format!("Method not found: {other}"))),
        }
    }

    fn handle_tools_call_with_id(&mut self, id: &Value, params: &Value) -> Value {
        // The inner call_* helpers emit tool responses with a placeholder
        // id; rewrite it to the real request id here.
        let mut response = self.handle_tools_call_inner(params);
        if let Some(map) = response.as_object_mut() {
            map.insert("id".to_string(), id.clone());
        }
        response
    }

    fn handle_tools_call_inner(&mut self, params: &Value) -> Value {
        self.handle_tools_call(&Value::Null, params)
    }
}

/// Serves the MCP stdio loop until EOF; always exits 0 at EOF.
pub fn run_mcp_stdio(ctx: Ctx, role_override: Option<String>) -> i32 {
    let mut session = McpSession::new(ctx, role_override);
    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = std::io::BufWriter::new(stdout.lock());
    let mut raw_line: Vec<u8> = Vec::new();
    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                // Lossy UTF-8 decode matches Node so a single bad byte emits
                // `-32700` instead of aborting the MCP session (`C1414` #12).
                let decoded = String::from_utf8_lossy(&raw_line);
                let text = decoded.trim();
                if text.is_empty() {
                    continue;
                }
                let response = match serde_json::from_str::<Value>(text) {
                    Ok(msg) => session.handle_message(&msg),
                    Err(_) => Some(jsonrpc_error(&Value::Null, -32700, "Parse error")),
                };
                if let Some(response) = response {
                    let encoded = serde_json::to_string(&response).unwrap_or_default();
                    if writeln!(writer, "{encoded}").is_err() {
                        eprintln!("codinghub mcp: 响应帧写出失败");
                        break;
                    }
                    let _ = writer.flush();
                }
            }
            Err(e) => {
                eprintln!("codinghub mcp: 输入流异常：{e}");
                break;
            }
        }
    }
    0
}
