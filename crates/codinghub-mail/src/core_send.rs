//! `m1a`: 1:1 port of `core/l2/send.mjs`.
//!
//! Uses core-verified [`VerifiedCaller`] directly (never reads `HC_TERMINAL_ID`,
//! `CODINGHUB_SUBCLI_JOB`, or `/proc`).

use crate::idempotency::{IdempotencyOptions, with_idempotency_async};
use crate::mail::{
    EnqueueMailRequest, EnqueueMailResult, enqueue_mail, kick_mail, normalize_native_id, read_mail,
};
use crate::protocol::{
    AGENT_TYPES_USAGE, AllocateCoordOpts, COORD_LOCK_STALE_MS, COORD_LOCK_WAIT_MS,
    EXTERNAL_MANAGED_TERMINAL_ERROR, ProtocolMessageOpts, allocate_under_lock,
    assert_writable_root, build_external_signed, build_protocol_message, coord_claims_dir,
    file_ino_meta, is_rotate_passable_letter, is_seat_hold_active_for_rotate, now_ms,
    parse_roster, remove_stale_coord_lock, sanitize_external_summary, validate_external_sender,
};
use codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller};
use codinghub_rpc_types::error::{CoreRpcError, codes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::Duration;

pub const BLOCK: &str = "m1a";
pub const JS_SOURCE: &str = "core/l2/send.mjs";

#[derive(Debug, Clone, Default)]
pub struct SendMailParams {
    pub to: String,
    pub msg_type: Option<String>,
    pub stage: Option<String>,
    pub id: Option<String>,
    pub round: Option<String>,
    pub verdict: Option<String>,
    pub pass: Option<String>,
    pub fail: Option<String>,
    pub block: Option<String>,
    pub code: Option<String>,
    pub metric: Option<String>,
    pub role: Option<String>,
    pub from: Option<String>,
    pub external_from: Option<String>,
    pub summary: Option<String>,
    pub file: Option<String>,
    pub free_text: Vec<String>,
    pub wait: bool,
    pub wait_timeout_ms: Option<i64>,
    pub wait_poll_ms: Option<i64>,
    pub bypass_rotate_queue: bool,
    pub session_scoped: bool,
    pub bound_native_id: Option<String>,
    pub urgent: bool,
    pub system_code: Option<String>,
    pub clear_draft: bool,
    pub force: bool,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocateCoordIdResult {
    pub project_root: String,
    pub coord_id: String,
    pub owner: Option<String>,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMailResult {
    pub project_root: String,
    pub id: String,
    pub mail_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc_mail_id: Option<String>,
    pub from: String,
    pub to: String,
    pub deduped: bool,
    pub deduplicated: bool,
    pub replayed: bool,
    pub target_live: Option<bool>,
    pub held_for_rotate: bool,
    pub wait_status: String,
    pub warnings: Vec<String>,
    pub output: String,
}

/// Async equivalent of `protocol::allocate_next_coord_id` using `tokio::time::sleep`
/// for lock contention backoff (1:1 port of `core/l2/send.mjs::allocateNextCoordIdAsync`).
pub async fn allocate_next_coord_id_async(
    root: &Path,
    opts: &AllocateCoordOpts<'_>,
) -> Result<String, String> {
    if root.as_os_str().is_empty() {
        return Err("allocateNextCoordIdAsync 需要项目根目录".to_string());
    }
    assert_writable_root(root, "protocol.allocateNextCoordIdAsync").map_err(|e| e.message)?;
    let owned_default = root.join("work").join("coordination");
    let coord_dir = opts.coordination_dir.unwrap_or(&owned_default);
    let stale_ms = opts.stale_lock_ms.unwrap_or(COORD_LOCK_STALE_MS);
    let wait_ms = opts.lock_wait_ms.unwrap_or(COORD_LOCK_WAIT_MS);
    let owner = opts.owner.map(str::trim).filter(|s| !s.is_empty());

    fs::create_dir_all(coord_dir).map_err(|e| e.to_string())?;
    let claims_dir = coord_claims_dir(coord_dir);
    fs::create_dir_all(&claims_dir).map_err(|e| e.to_string())?;

    let lock_path = coord_dir.join(".coord-id.lock");
    let deadline = now_ms() + wait_ms;
    let mut lock_file;
    let lock_ino: u64;
    loop {
        let mut lock_opts = OpenOptions::new();
        lock_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o644);
        }
        match lock_opts.open(&lock_path) {
            Ok(f) => {
                lock_ino = f.metadata().map(|m| file_ino_meta(&m)).unwrap_or(0);
                lock_file = f;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if remove_stale_coord_lock(&lock_path, stale_ms) {
                    continue;
                }
                if now_ms() >= deadline {
                    return Err(format!(
                        "协调编号领取超时：锁文件 {} 被占用超过 {wait_ms}ms",
                        lock_path.display()
                    ));
                }
                let jitter = 2 + (now_ms().unsigned_abs() % 9);
                tokio::time::sleep(Duration::from_millis(jitter)).await;
            }
            Err(e) => return Err(e.to_string()),
        }
    }

    let res = allocate_under_lock(coord_dir, &claims_dir, owner, &mut lock_file);
    drop(lock_file);
    if let Ok(meta) = fs::metadata(&lock_path)
        && file_ino_meta(&meta) == lock_ino
    {
        let _ = fs::remove_file(&lock_path);
    }
    res
}

/// Atomically allocates the next coordination ID (`C###`) asynchronously with optional idempotency.
pub async fn allocate_coord_id_core(
    project_root: &Path,
    caller: Option<&VerifiedCaller>,
    idempotency_key: Option<&str>,
) -> Result<AllocateCoordIdResult, CoreRpcError> {
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if project_root.as_os_str().is_empty() {
        return Err(CoreRpcError::invalid_params(
            "allocateCoordIdCore 需要非空 projectRoot",
        ));
    }
    if !project_root.join("ledger").join("roster.md").is_file() {
        return Err(CoreRpcError::new(
            codes::INVALID_PARAMS,
            format!(
                "找不到项目根（缺少 ledger/roster.md）：{}",
                project_root.display()
            ),
            2,
        ));
    }
    // When caller has no seat, fall back to terminal name (`hc_term`), then `"human"` for
    // verified host human, then position; NEVER record empty string `""`.
    let owner: Option<&str> = vc
        .seat
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            vc.hc_term
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            if vc.is_verified_host_human() {
                Some("human")
            } else {
                None
            }
        })
        .or_else(|| {
            vc.position
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let payload = json!({ "owner": owner });
    let opts = IdempotencyOptions::new("coord.nextId", idempotency_key, &payload);
    let root_owned = project_root.to_path_buf();
    let owner_owned = owner.map(str::to_string);
    let outcome = with_idempotency_async(
        project_root,
        &opts,
        |_| true,
        move || async move {
            allocate_next_coord_id_async(
                &root_owned,
                &AllocateCoordOpts {
                    owner: owner_owned.as_deref(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                CoreRpcError::new(
                    codes::COORD_ALLOCATE_FAILED,
                    format!("协调编号领取失败：{e}"),
                    4,
                )
            })
        },
    )
    .await?;
    Ok(AllocateCoordIdResult {
        project_root: project_root.display().to_string(),
        coord_id: outcome.value,
        owner: owner.map(str::to_string),
        replayed: outcome.replayed,
    })
}

fn active_stage_name(root: &Path) -> Option<String> {
    let stages = root.join("work").join("stages");
    let entries = fs::read_dir(&stages).ok()?;
    let mut best: Option<(i64, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "_template" {
            continue;
        }
        let num_part = name.split('-').next().unwrap_or("");
        if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if !entry.path().is_dir() {
            continue;
        }
        let num: i64 = num_part.parse().unwrap_or(0);
        let replace = match &best {
            None => true,
            Some((best_num, best_name)) => {
                num > *best_num || (num == *best_num && name > *best_name)
            }
        };
        if replace {
            best = Some((num, name));
        }
    }
    best.map(|(_, name)| name)
}

fn validate_and_read_send_file(
    project_root: &Path,
    resolved: &Path,
    raw: &str,
) -> Result<(String, String), CoreRpcError> {
    let meta = fs::metadata(resolved).map_err(|e| {
        CoreRpcError::invalid_params(format!("读取 --file \"{raw}\" 失败：{e}"))
    })?;
    if !meta.is_file() {
        return Err(CoreRpcError::invalid_params(format!(
            "--file \"{raw}\" 不是普通文件"
        )));
    }
    if meta.len() == 0 {
        return Err(CoreRpcError::invalid_params(format!(
            "--file \"{raw}\" 内容为空"
        )));
    }
    let canonical_file = fs::canonicalize(resolved).map_err(|e| {
        CoreRpcError::invalid_params(format!("解析 --file \"{raw}\" 真实路径失败：{e}"))
    })?;
    let canonical_root =
        fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let coord_dir = canonical_root.join("work").join("coordination");
    let canonical_coord = fs::canonicalize(&coord_dir).unwrap_or(coord_dir);
    let mut allowed = canonical_file.starts_with(&canonical_coord);
    if !allowed
        && let Some(active) = active_stage_name(&canonical_root)
    {
        let stage_dir = canonical_root.join("work").join("stages").join(active);
        let canonical_stage = fs::canonicalize(&stage_dir).unwrap_or(stage_dir);
        if canonical_file.starts_with(&canonical_stage) {
            allowed = true;
        }
    }
    if !allowed {
        return Err(CoreRpcError::invalid_params(format!(
            "--file \"{raw}\" 必须位于 work/coordination 或当前活跃 work/stages 目录内"
        )));
    }
    let content = fs::read_to_string(&canonical_file).map_err(|e| {
        CoreRpcError::invalid_params(format!("读取 --file \"{raw}\" 失败：{e}"))
    })?;
    if content.trim().is_empty() {
        return Err(CoreRpcError::invalid_params(format!("--file \"{raw}\" 内容为空")));
    }
    let rel = canonical_file.strip_prefix(&canonical_root).map_err(|e| {
        CoreRpcError::invalid_params(format!("解析 --file \"{raw}\" 相对路径失败：{e}"))
    })?;
    Ok((rel.to_string_lossy().replace('\\', "/"), content))
}

async fn run_blocking<T, F>(f: F) -> Result<T, CoreRpcError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, CoreRpcError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CoreRpcError::internal(format!("blocking task failed: {e}")))?
}

/// Validates, signs, enqueues, kicks, and optionally waits for delivery of a letter.
pub async fn send_mail_core(
    project_root: &Path,
    params: &SendMailParams,
    caller: Option<&VerifiedCaller>,
    is_terminal_live: Option<&(dyn Fn(&str) -> bool + Sync)>,
) -> Result<SendMailResult, CoreRpcError> {
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if project_root.as_os_str().is_empty() {
        return Err(CoreRpcError::invalid_params(
            "sendMailCore 需要非空 projectRoot",
        ));
    }
    if !project_root.join("ledger").join("roster.md").is_file() {
        return Err(CoreRpcError::new(
            codes::INVALID_PARAMS,
            format!(
                "找不到项目根（缺少 ledger/roster.md）：{}",
                project_root.display()
            ),
            2,
        ));
    }

    let in_hc = vc.hc_term.is_some();
    let external_requested = params.external_from.is_some();
    if external_requested && in_hc {
        return Err(CoreRpcError::invalid_params(EXTERNAL_MANAGED_TERMINAL_ERROR));
    }
    if in_hc && vc.seat.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return Err(CoreRpcError::new(
            codes::ROLE_UNMAPPED,
            "无法将调用方终端映射到项目 roster 席位，禁止发送消息",
            3,
        ));
    }
    let to_role = params.to.trim();
    if to_role.is_empty() {
        return Err(CoreRpcError::invalid_params(format!(
            "缺少目标职位。\n{AGENT_TYPES_USAGE}"
        )));
    }

    let root_owned = project_root.to_path_buf();
    let roster = run_blocking(move || {
        parse_roster(&root_owned).map_err(|e| {
            CoreRpcError::new(codes::ROLE_UNMAPPED, format!("读取 roster 失败：{e}"), 3)
        })
    })
    .await?;
    let target = roster
        .members
        .iter()
        .find(|m| m.role == to_role || m.name == to_role)
        .ok_or_else(|| {
            let existing: Vec<&str> = roster.members.iter().map(|m| m.role.as_str()).collect();
            CoreRpcError::new(
                codes::ROLE_UNMAPPED,
                format!(
                    "roster 无职位 \"{to_role}\"；现有: {}",
                    if existing.is_empty() {
                        "（空）".to_string()
                    } else {
                        existing.join(", ")
                    }
                ),
                3,
            )
        })?;
    if (target.runtime.is_empty() || target.runtime == "local")
        && let Err(reason) = crate::steps::identity::check_formal_seat_engine(target.engine.as_deref())
    {
        return Err(CoreRpcError::new(codes::INVALID_PARAMS, format!("目标席位 \"{to_role}\" {reason}"), 2));
    }
    let target_term = target.hc_term.as_deref().unwrap_or("").trim();
    if target_term.is_empty() || target_term == "—" {
        return Err(CoreRpcError::new(
            codes::ROLE_UNMAPPED,
            format!("职位 \"{to_role}\" 未锁定 hc 终端名（roster「hc终端」列）"),
            3,
        ));
    }

    let to_position = if target.position.is_empty() {
        target.role.as_str()
    } else {
        target.position.as_str()
    };

    let mut free_text_parts = params.free_text.clone();
    let from_role: String;
    let signed: String;
    let mut cc_leader_signed: Option<String> = None;
    let mut system_letter = false;
    let mut external_meta: Option<(String, String, String, String)> = None;
    let mut resolved_file_rel: Option<String> = None;

    if let Some(ref ext_from) = params.external_from {
        let source_val = json!({
            "type": params.msg_type,
            "stage": params.stage,
            "id": params.id,
            "round": params.round,
            "verdict": params.verdict,
            "pass": params.pass,
            "fail": params.fail,
            "block": params.block,
            "code": params.code,
            "metric": params.metric,
            "role": params.role,
            "urgent": params.urgent,
            "sessionScoped": params.session_scoped,
            "boundNativeId": params.bound_native_id,
            "bypassRotateQueue": params.bypass_rotate_queue,
            "idempotencyKey": params.idempotency_key,
        });
        let (peer, idem_key) = validate_external_sender(
            ext_from,
            params.from.as_deref(),
            in_hc,
            &roster.members,
            &source_val,
        )
        .map_err(|(exit, msg)| CoreRpcError::new(codes::INVALID_PARAMS, msg, exit))?;
        if let Some(ref file_arg) = params.file {
            let resolved = vc.resolve_path_checked(file_arg)?;
            let root_for_file = project_root.to_path_buf();
            let raw_arg = file_arg.clone();
            let (_, text) = run_blocking(move || {
                validate_and_read_send_file(&root_for_file, &resolved, &raw_arg)
            })
            .await?;
            free_text_parts.push(text);
        }
        let body_text = free_text_parts.join(" ");
        if body_text.trim().is_empty() {
            return Err(CoreRpcError::invalid_params(
                "外部发件人仅支持自由正文，正文不能为空（external sender requires free text body）",
            ));
        }
        let summary = sanitize_external_summary(params.summary.as_deref().unwrap_or(""));
        signed = build_external_signed(&peer, &body_text);
        from_role = peer.clone();
        external_meta = Some((peer, body_text, summary, idem_key));
    } else {
        if vc.is_external {
            return Err(CoreRpcError::new(
                codes::ROLE_FORBIDDEN,
                "外部调用方禁止伪造内部身份发信，请使用 --external-from",
                2,
            ));
        }
        let is_internal_sys_caller = !vc.is_external
            && !in_hc
            && matches!(vc.seat.as_deref(), Some("watchdog") | Some("system"));
        if let Some(ref raw_from) = params.from
            && !raw_from.trim().is_empty()
        {
            let exp = raw_from.trim();
            let own_seat_match = in_hc && vc.seat.as_deref() == Some(exp);
            if !vc.is_verified_host_human() && !is_internal_sys_caller && !own_seat_match {
                return Err(CoreRpcError::new(
                    codes::ROLE_FORBIDDEN,
                    format!(
                        "权限越界：仅宿主机已验证 human 或内部系统调用允许指定 --from（拒绝 --from {exp}）"
                    ),
                    2,
                ));
            }
        }
        from_role = if in_hc {
            vc.seat.clone().unwrap_or_default()
        } else if let Some(ref f) = params.from
            && !f.trim().is_empty()
        {
            f.trim().to_string()
        } else if vc.is_verified_host_human() {
            "human".to_string()
        } else {
            vc.seat.clone().unwrap_or_else(|| "unknown".to_string())
        };
        let from_position = roster
            .members
            .iter()
            .find(|m| m.role == from_role || m.name == from_role)
            .map(|m| m.position.as_str())
            .filter(|s| !s.is_empty())
            .or(vc.position.as_deref())
            .unwrap_or(from_role.as_str());

        let is_trusted_sys_caller = !in_hc
            && (from_role == "watchdog" || (from_role == "human" && vc.is_verified_host_human()));

        if (params.session_scoped || params.bound_native_id.is_some() || params.urgent)
            && !is_trusted_sys_caller
        {
            return Err(CoreRpcError::invalid_params(format!(
                "权限越界：--session-scoped / --bound-native-id / --urgent 仅供 watchdog 系统通道与宿主机 human（当前身份 \"{from_role}\"）"
            )));
        }
        if params.bypass_rotate_queue {
            if !is_trusted_sys_caller {
                return Err(CoreRpcError::invalid_params(format!(
                    "权限越界：--bypass-rotate-queue 仅供 watchdog 系统通道与宿主机 human 穿透新生信箱（当前身份 \"{from_role}\"）"
                )));
            }
            system_letter = true;
        }
        if let Some(ref file_arg) = params.file {
            let mut resolved = vc.resolve_path_checked(file_arg)?;
            if !resolved.exists() && !Path::new(file_arg).is_absolute() {
                resolved = project_root.join(file_arg);
            }
            let root_for_file = project_root.to_path_buf();
            let raw_arg = file_arg.clone();
            let (rel_path, text) = run_blocking(move || {
                validate_and_read_send_file(&root_for_file, &resolved, &raw_arg)
            })
            .await?;
            if params.msg_type.is_none() {
                free_text_parts.push(text);
            }
            resolved_file_rel = Some(rel_path);
        }
        let roster_mode = roster.effective_mode();
        let proto = build_protocol_message(&ProtocolMessageOpts {
            root: project_root,
            mode: &roster_mode,
            from_role: &from_role,
            to_role,
            from_position: Some(from_position),
            to_position: Some(to_position),
            in_hc_terminal: in_hc,
            explicit_from: params.from.as_deref(),
            msg_type: params.msg_type.as_deref(),
            stage: params.stage.as_deref(),
            id: params.id.as_deref(),
            round: params.round.as_deref(),
            verdict: params.verdict.as_deref(),
            pass_count: params.pass.as_deref(),
            fail_count: params.fail.as_deref(),
            block_count: params.block.as_deref(),
            code: params.code.as_deref(),
            metric: params.metric.as_deref(),
            role: params.role.as_deref(),
            file_rel: params.msg_type.as_ref().and(resolved_file_rel.as_deref()),
            free_text_parts: &free_text_parts,
        })?;
        signed = proto.signed;
        cc_leader_signed = proto.cc_leader_signed;
    }

    let mut output_lines = Vec::new();
    let mut warnings = Vec::new();
    if params.clear_draft || params.force {
        output_lines.push("ℹ --clear-draft / --force 已由邮局接管，参数无效（清空与草稿守卫由投递员暂存流程负责）".to_string());
    }

    let bound_native_id = if external_meta.is_some() {
        None
    } else {
        normalize_native_id(params.bound_native_id.as_deref())
    };
    let letter_system_code = if system_letter {
        params
            .system_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };

    let (idem_method, idem_key, payload): (&str, Option<String>, Value) =
        if let Some((ref peer, _, _, ref ek)) = external_meta {
            (
                "mail.send.external",
                if ek.is_empty() {
                    None
                } else {
                    Some(ek.clone())
                },
                json!({ "to": to_role, "from": peer, "origin": "external" }),
            )
        } else {
            (
                "mail.send",
                params
                    .idempotency_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                json!({
                    "to": to_role,
                    "from": from_role,
                    "type": params.msg_type,
                    "stage": params.stage,
                    "id": params.id,
                    "round": params.round,
                    "verdict": params.verdict,
                    "pass": params.pass,
                    "fail": params.fail,
                    "block": params.block,
                    "code": params.code,
                    "metric": params.metric,
                    "role": params.role,
                    "file": resolved_file_rel,
                    "freeText": free_text_parts,
                    "bypassRotateQueue": params.bypass_rotate_queue,
                    "sessionScoped": params.session_scoped,
                    "boundNativeId": bound_native_id,
                    "urgent": params.urgent,
                }),
            )
        };

    let req = if let Some((ref peer, ref body, ref summary, ref ek)) = external_meta {
        EnqueueMailRequest {
            from: peer.clone(),
            to: to_role.to_string(),
            msg_type: None,
            system: false,
            signed,
            origin: Some("external".to_string()),
            summary: Some(summary.clone()),
            body: Some(body.clone()),
            idempotency_key: if ek.is_empty() {
                None
            } else {
                Some(ek.clone())
            },
            ..Default::default()
        }
    } else {
        EnqueueMailRequest {
            from: from_role.clone(),
            to: to_role.to_string(),
            msg_type: params.msg_type.clone(),
            system: system_letter,
            system_code: letter_system_code.clone(),
            signed,
            session_scoped: params.session_scoped,
            bound_native_id,
            urgent: params.urgent,
            idempotency_key: idem_key.clone(),
            ..Default::default()
        }
    };

    let (cc_leader_role, cc_req) = match cc_leader_signed {
        Some(cc_signed) => match roster.members.iter().find(|m| (m.position == "leader" || m.role == "leader") && m.role != from_role && m.role != to_role) {
            Some(l) if l.hc_term.as_deref().map(str::trim).is_some_and(|t| !t.is_empty() && t != "—") => (
                Some(l.role.clone()),
                Some(EnqueueMailRequest { from: from_role.clone(), to: l.role.clone(), msg_type: Some("notify".into()), signed: cc_signed, idempotency_key: idem_key.as_ref().map(|k| format!("{k}:cc:{}", l.role)), ..Default::default() }),
            ),
            _ => {
                let w = "⚠ 同级知会未能自动抄送 leader：roster 中无可用 leader 或未绑定 hc 终端".to_string();
                warnings.push(w.clone());
                output_lines.push(w);
                (None, None)
            }
        },
        None => (None, None),
    };

    #[derive(Serialize, Deserialize)]
    struct EnqueueOutcome { #[serde(flatten)] primary: EnqueueMailResult, #[serde(default)] cc_id: Option<String> }

    let opts = IdempotencyOptions::new(idem_method, idem_key.as_deref(), &payload);
    let root_for_enq = project_root.to_path_buf();
    let outcome = with_idempotency_async::<EnqueueOutcome, _, _, _>(
        project_root,
        &opts,
        |_| true,
        move || async move {
            run_blocking(move || {
                let primary = enqueue_mail(&root_for_enq, &req)?;
                let cc_id = cc_req.and_then(|cc| enqueue_mail(&root_for_enq, &cc).ok().map(|r| r.id));
                Ok(EnqueueOutcome { primary, cc_id })
            }).await
        },
    )
    .await?;

    let mail_id = outcome.value.primary.id;
    let cc_mail_id = outcome.value.cc_id;
    let deduped = outcome.value.primary.deduped;
    let replayed = outcome.replayed;
    let deduplicated = deduped || replayed;
    let dup_suffix = if deduplicated {
        "（命中去重，复用既有信件）"
    } else {
        ""
    };
    output_lines.push(format!("✉ 已投入邮局：{mail_id}{dup_suffix}"));
    if let (Some(lr), Some(cid)) = (&cc_leader_role, &cc_mail_id) {
        output_lines.push(format!("✉ 已自动抄送 {lr}：{cid}"));
    }

    let passable = is_rotate_passable_letter(
        &from_role,
        system_letter,
        letter_system_code.as_deref(),
    );
    let root_for_post = project_root.to_path_buf();
    let to_role_owned = to_role.to_string();
    let cc_kick_role = cc_mail_id.as_ref().and(cc_leader_role);
    let target_native_owned = target.native_id.clone();
    let held_for_rotate = run_blocking(move || {
        let held = !passable
            && is_seat_hold_active_for_rotate(
                &root_for_post,
                &to_role_owned,
                target_native_owned.as_deref(),
                None,
                true,
            );
        let _ = kick_mail(&root_for_post, &to_role_owned);
        if let Some(ref lr) = cc_kick_role { let _ = kick_mail(&root_for_post, lr); }
        Ok(held)
    })
    .await?;
    if held_for_rotate {
        let msg = "对方等待重生，信已留存".to_string();
        warnings.push(msg.clone());
        output_lines.push(msg);
    }

    let target_live = is_terminal_live.map(|probe| {
        let live = probe(target_term);
        if !live {
            let w = format!("⚠ 终端 \"{target_term}\"（职位 {to_role}）当前不在场：信件留局，投递员按门禁留候，看门狗复活后自动投递");
            warnings.push(w.clone());
            output_lines.push(w);
        }
        live
    });

    let mut wait_status = "queued".to_string();
    if params.wait {
        let timeout_ms = params
            .wait_timeout_ms
            .or_else(|| {
                std::env::var("SEND_MAIL_WAIT_MS")
                    .ok()
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .filter(|&v| v >= 0)
            })
            .unwrap_or(600_000)
            .max(0);
        let poll_ms = params
            .wait_poll_ms
            .or_else(|| {
                std::env::var("SEND_MAIL_POLL_MS")
                    .ok()
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .filter(|&v| v > 0)
            })
            .unwrap_or(2_000)
            .max(1);
        let deadline = now_ms() + timeout_ms;
        loop {
            let root_for_read = project_root.to_path_buf();
            let to_for_read = to_role.to_string();
            let id_for_read = mail_id.clone();
            let record = run_blocking(move || Ok(read_mail(&root_for_read, &to_for_read, &id_for_read)))
                .await?;
            if let Some(record) = record {
                match record.get("state").and_then(Value::as_str) {
                    Some("delivered") => {
                        wait_status = "delivered".to_string();
                        output_lines.push(format!("✓ 信件 {mail_id} 已投递 → {to_role}"));
                        break;
                    }
                    Some("dead") => {
                        let dr = record
                            .get("deadReason")
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let prior_output = output_lines.join("\n");
                        let msg = format!(
                            "✗ 信件 {mail_id} 已入死信盒（原因 {dr}）；宿主机可用 codinghub mail retry {to_role} {mail_id} 重投"
                        );
                        return Err(CoreRpcError::new(codes::MAIL_DEAD, msg, 4).with_details(
                            json!({
                                "mailId": mail_id,
                                "to": to_role,
                                "deadReason": dr,
                                "output": prior_output,
                            }),
                        ));
                    }
                    _ => {}
                }
            }
            let remain = deadline - now_ms();
            if remain <= 0 {
                wait_status = "timeout".to_string();
                output_lines.push(format!(
                    "⏳ 等待超时（{} 秒），信件 {mail_id} 仍在排队（投递员按门禁分批投递），本命令先行退出",
                    (timeout_ms + 500) / 1000
                ));
                break;
            }
            tokio::time::sleep(Duration::from_millis(poll_ms.min(remain) as u64)).await;
        }
    }

    Ok(SendMailResult {
        project_root: project_root.display().to_string(),
        id: mail_id.clone(),
        mail_id,
        cc_mail_id,
        from: from_role,
        to: to_role.to_string(),
        deduped,
        deduplicated,
        replayed,
        target_live,
        held_for_rotate,
        wait_status,
        warnings,
        output: output_lines.join("\n"),
    })
}
