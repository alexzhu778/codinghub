//! `m1a`: 1:1 port of `scripts/send.mjs` CLI argument parser and entrypoint.

use crate::core_send::{SendMailParams, allocate_coord_id_core, send_mail_core};
use crate::protocol::AGENT_TYPES_USAGE;
use codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller};
use codinghub_rpc_types::error::CoreRpcError;
use std::path::PathBuf;

pub const BLOCK: &str = "m1a";
pub const JS_SOURCE: &str = "scripts/send.mjs";

/// Parsed command-line arguments matching `scripts/send.mjs`.
#[derive(Debug, Clone, Default)]
pub struct SendCliArgs {
    pub help: bool,
    pub next_id: bool,
    pub project_root: Option<String>,
    pub params: SendMailParams,
}

/// Output of [`run_send_cli`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendCliOutcome {
    pub exit_code: i32,
    pub stdout: String,
}

/// Parses `scripts/send.mjs` CLI flags (with flag-injection protection).
pub fn parse_send_cli_args(args: &[String]) -> Result<SendCliArgs, CoreRpcError> {
    let mut out = SendCliArgs::default();
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--help" | "-h" => {
                out.help = true;
                return Ok(out);
            }
            "--wait" => out.params.wait = true,
            "--clear-draft" => out.params.clear_draft = true,
            "--force" => out.params.force = true,
            "--bypass-rotate-queue" => out.params.bypass_rotate_queue = true,
            "--session-scoped" => out.params.session_scoped = true,
            "--urgent" => out.params.urgent = true,
            "--next-id" => out.next_id = true,
            "--from"
            | "--type"
            | "--stage"
            | "--id"
            | "--round"
            | "--verdict"
            | "--pass"
            | "--fail"
            | "--block"
            | "--code"
            | "--metric"
            | "--role"
            | "--project-root"
            | "--bound-native-id"
            | "--external-from"
            | "--summary"
            | "--idempotency-key"
            | "--system-code"
            | "--file" => {
                if i + 1 >= args.len() {
                    return Err(CoreRpcError::invalid_params(format!("{a} 缺少参数值")));
                }
                i += 1;
                let v = &args[i];
                if v.starts_with('-') {
                    return Err(CoreRpcError::invalid_params(format!(
                        "{a} 参数值不能以 '-' 开头（防旗标注入）：{v}"
                    )));
                }
                match a {
                    "--from" => out.params.from = Some(v.clone()),
                    "--type" => out.params.msg_type = Some(v.clone()),
                    "--stage" => out.params.stage = Some(v.clone()),
                    "--id" => out.params.id = Some(v.clone()),
                    "--round" => out.params.round = Some(v.clone()),
                    "--verdict" => out.params.verdict = Some(v.clone()),
                    "--pass" => out.params.pass = Some(v.clone()),
                    "--fail" => out.params.fail = Some(v.clone()),
                    "--block" => out.params.block = Some(v.clone()),
                    "--code" => out.params.code = Some(v.clone()),
                    "--metric" => out.params.metric = Some(v.clone()),
                    "--role" => out.params.role = Some(v.clone()),
                    "--project-root" => out.project_root = Some(v.clone()),
                    "--bound-native-id" => out.params.bound_native_id = Some(v.clone()),
                    "--external-from" => out.params.external_from = Some(v.clone()),
                    "--summary" => out.params.summary = Some(v.clone()),
                    "--idempotency-key" => out.params.idempotency_key = Some(v.clone()),
                    "--system-code" => out.params.system_code = Some(v.clone()),
                    "--file" => out.params.file = Some(v.clone()),
                    _ => {}
                }
            }
            other if other.starts_with('-') => {
                return Err(CoreRpcError::invalid_params(format!("未知选项 \"{other}\"")));
            }
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    if !pos.is_empty() {
        out.params.to = pos.remove(0);
        out.params.free_text = pos;
    }
    Ok(out)
}

/// Runs the `send.mjs` CLI flow using a core-verified [`VerifiedCaller`].
pub async fn run_send_cli(
    args: &[String],
    caller: Option<&VerifiedCaller>,
    is_terminal_live: Option<&(dyn Fn(&str) -> bool + Sync)>,
) -> Result<SendCliOutcome, CoreRpcError> {
    let mut parsed = parse_send_cli_args(args)?;
    if parsed.help {
        return Ok(SendCliOutcome {
            exit_code: 0,
            stdout: format!(
                "用法：codinghub send <目标职位> --type <枚举> [锚点参数] [--wait] [--bypass-rotate-queue]\n      codinghub send --next-id [--project-root <dir>]  # 原子领取下一个协调编号 C### 并打印\n{AGENT_TYPES_USAGE}"
            ),
        });
    }
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    let root: PathBuf = match parsed.project_root.as_deref() {
        Some(raw) => vc.resolve_path_checked(raw)?,
        None => vc.require_project_root()?.to_path_buf(),
    };
    if !root.join("ledger").join("roster.md").is_file() {
        return Err(CoreRpcError::new(
            codinghub_rpc_types::error::codes::INVALID_PARAMS,
            format!("找不到项目根（缺少 ledger/roster.md）：{}", root.display()),
            2,
        ));
    }
    if parsed.next_id {
        let res = allocate_coord_id_core(
            &root,
            Some(vc),
            parsed.params.idempotency_key.as_deref(),
        )
        .await?;
        return Ok(SendCliOutcome {
            exit_code: 0,
            stdout: res.coord_id,
        });
    }
    if parsed.params.wait_timeout_ms.is_none() {
        parsed.params.wait_timeout_ms = std::env::var("SEND_MAIL_WAIT_MS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&v| v >= 0);
    }
    if parsed.params.wait_poll_ms.is_none() {
        parsed.params.wait_poll_ms = std::env::var("SEND_MAIL_POLL_MS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&v| v > 0);
    }
    let res = send_mail_core(&root, &parsed.params, Some(vc), is_terminal_live).await?;
    Ok(SendCliOutcome {
        exit_code: 0,
        stdout: res.output,
    })
}
