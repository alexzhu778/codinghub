//! `m1a`: 1:1 port of `scripts/mail-admin.mjs`.

use crate::mail::{
    LogFields, append_mail_log, delete_stashes_for_mail, kick_mail, list_mail_roles, list_queue,
    mail_paths, mail_ttl_ms, read_mail, transition_mail,
};
use crate::protocol::{now_ms, parse_roster};
use codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller};
use codinghub_rpc_types::error::{CoreRpcError, codes};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

pub const BLOCK: &str = "m1a";
pub const JS_SOURCE: &str = "scripts/mail-admin.mjs";

pub const IN_FLIGHT_STATES: &[&str] = &["claimed", "sending"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminCaller {
    pub mode: String,
    pub role: String,
    pub host: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndeliveredMailRow {
    pub id: String,
    pub to: String,
    pub from: Option<String>,
    #[serde(rename = "type")]
    pub msg_type: Option<String>,
    pub system: bool,
    pub state: String,
    pub hold: Option<String>,
    pub attempts: u64,
    pub notified_at: Option<i64>,
    pub waits_ms: i64,
    pub target_term: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminActionResult {
    pub ok: bool,
    pub error: Option<String>,
    pub state: Option<String>,
    pub dead_reason: Option<String>,
    pub already_read: bool,
    pub idempotent: bool,
    pub stashes_deleted: usize,
    pub record: Option<Value>,
}

impl AdminActionResult {
    fn err(code: &str) -> Self {
        Self {
            ok: false,
            error: Some(code.to_string()),
            state: None,
            dead_reason: None,
            already_read: false,
            idempotent: false,
            stashes_deleted: 0,
            record: None,
        }
    }
}

pub fn resolve_admin_caller(
    root: &Path,
    caller: Option<&VerifiedCaller>,
) -> Result<AdminCaller, CoreRpcError> {
    let vc = require_verified_caller(caller)?;
    vc.require_not_subcli()?;
    if vc.is_external {
        return Err(CoreRpcError::new(
            codes::ROLE_FORBIDDEN,
            "forbidden_external",
            2,
        ));
    }
    let roster = parse_roster(root)
        .map_err(|_| CoreRpcError::new(codes::ROLE_UNMAPPED, "roster_unreadable", 2))?;
    let mode = roster.effective_mode();

    if vc.is_verified_host_human() {
        return Ok(AdminCaller {
            mode,
            role: "human".to_string(),
            host: true,
        });
    }
    let seat = vc
        .seat
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoreRpcError::new(codes::ROLE_UNMAPPED, "not_in_roster", 2))?;
    let allowed = mode != "M" || vc.is_leader() || seat == "leader";
    if !allowed {
        return Err(CoreRpcError::new(
            codes::ROLE_FORBIDDEN,
            format!("forbidden_role ({seat}, mode={mode})"),
            2,
        ));
    }
    Ok(AdminCaller {
        mode,
        role: seat.to_string(),
        host: false,
    })
}

pub fn list_undelivered(
    root: &Path,
    caller: Option<&VerifiedCaller>,
    now: Option<i64>,
) -> Result<Vec<UndeliveredMailRow>, CoreRpcError> {
    let _ = resolve_admin_caller(root, caller)?;
    let ts_now = now.unwrap_or_else(now_ms);
    let mut rows = Vec::new();
    for role in list_mail_roles(root) {
        for letter in list_queue(root, &role) {
            let letter_ts = letter.get("ts").and_then(Value::as_i64).unwrap_or(ts_now);
            rows.push(UndeliveredMailRow {
                id: letter
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                to: role.clone(),
                from: letter.get("from").and_then(Value::as_str).map(str::to_string),
                msg_type: letter.get("type").and_then(Value::as_str).map(str::to_string),
                system: letter.get("system").and_then(Value::as_bool) == Some(true),
                state: letter
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                hold: letter
                    .get("holdReason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                attempts: letter.get("attempts").and_then(Value::as_u64).unwrap_or(0),
                notified_at: letter.get("notifiedAt").and_then(Value::as_i64),
                waits_ms: (ts_now - letter_ts).max(0),
                target_term: letter
                    .get("targetTerm")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    Ok(rows)
}

pub fn find_letter_role(root: &Path, id: &str) -> Result<String, CoreRpcError> {
    let hits: Vec<String> = list_mail_roles(root)
        .into_iter()
        .filter(|role| read_mail(root, role, id).is_some())
        .collect();
    match hits.len() {
        0 => Err(CoreRpcError::not_found("not_found")),
        1 => Ok(hits[0].clone()),
        _ => Err(CoreRpcError::invalid_params(format!(
            "ambiguous_id ({})",
            hits.join(", ")
        ))),
    }
}

pub fn recall_mail(
    root: &Path,
    role: &str,
    id: &str,
    caller: Option<&VerifiedCaller>,
) -> Result<AdminActionResult, CoreRpcError> {
    let _ = resolve_admin_caller(root, caller)?;
    let Some(record) = read_mail(root, role, id) else {
        return Ok(AdminActionResult::err("not_found"));
    };
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "delivered" {
        let stashes_deleted = delete_stashes_for_mail(root, role, id)?;
        return Ok(AdminActionResult {
            ok: true,
            error: None,
            state: Some("delivered".to_string()),
            dead_reason: None,
            already_read: true,
            idempotent: false,
            stashes_deleted,
            record: Some(record),
        });
    }
    if IN_FLIGHT_STATES.contains(&state) {
        let mut r = AdminActionResult::err("in_flight");
        r.state = Some(state.to_string());
        return Ok(r);
    }
    if state == "dead" {
        let dr = record.get("deadReason").and_then(Value::as_str);
        if dr == Some("recalled") {
            let stashes_deleted = delete_stashes_for_mail(root, role, id)?;
            return Ok(AdminActionResult {
                ok: true,
                error: None,
                state: Some("dead".to_string()),
                dead_reason: Some("recalled".to_string()),
                already_read: false,
                idempotent: true,
                stashes_deleted,
                record: Some(record),
            });
        }
        let mut r = AdminActionResult::err("already_dead");
        r.dead_reason = dr.map(str::to_string);
        return Ok(r);
    }
    let mut patch = Map::new();
    patch.insert("state".into(), Value::from("dead"));
    patch.insert("deadReason".into(), Value::from("recalled"));
    patch.insert("holdReason".into(), Value::Null);
    patch.insert("escalatedAt".into(), Value::Null);
    let Some(merged) = transition_mail(root, role, id, patch, Some("dead"))? else {
        return Ok(AdminActionResult::err("transition_refused"));
    };
    if merged.get("state").and_then(Value::as_str) != Some("dead") {
        return Ok(AdminActionResult::err("transition_refused"));
    }
    let stashes_deleted = delete_stashes_for_mail(root, role, id)?;
    let from = record.get("from").and_then(Value::as_str).unwrap_or("");
    if append_mail_log(
        root,
        role,
        "recalled",
        LogFields {
            from,
            to: role,
            id,
            reason: "dead",
            extra: "",
            now: None,
        },
        None,
    )
    .is_err()
    {
        return Ok(AdminActionResult {
            ok: false,
            error: Some("log_failed".to_string()),
            state: Some("dead".to_string()),
            dead_reason: Some("recalled".to_string()),
            already_read: false,
            idempotent: false,
            stashes_deleted,
            record: Some(merged),
        });
    }
    let _ = kick_mail(root, role);
    Ok(AdminActionResult {
        ok: true,
        error: None,
        state: Some("dead".to_string()),
        dead_reason: Some("recalled".to_string()),
        already_read: false,
        idempotent: false,
        stashes_deleted,
        record: Some(merged),
    })
}

pub fn retry_mail(
    root: &Path,
    role: &str,
    id: &str,
    caller: Option<&VerifiedCaller>,
    now: Option<i64>,
) -> Result<AdminActionResult, CoreRpcError> {
    let _ = resolve_admin_caller(root, caller)?;
    let Some(record) = read_mail(root, role, id) else {
        return Ok(AdminActionResult::err("not_found"));
    };
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "delivered" {
        return Ok(AdminActionResult::err("already_read"));
    }
    if state == "dead" {
        let mut r = AdminActionResult::err("dead_use_requeue");
        r.dead_reason = record
            .get("deadReason")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(r);
    }
    if IN_FLIGHT_STATES.contains(&state) {
        let mut r = AdminActionResult::err("in_flight");
        r.state = Some(state.to_string());
        return Ok(r);
    }
    let ts = now.unwrap_or_else(now_ms);
    let mut patch = Map::new();
    patch.insert("state".into(), Value::from("queued"));
    patch.insert("holdReason".into(), Value::Null);
    patch.insert("attempts".into(), Value::from(0));
    patch.insert("notifiedAt".into(), Value::Null);
    patch.insert("notificationId".into(), Value::Null);
    patch.insert("holdSince".into(), Value::Null);
    patch.insert("escalatedAt".into(), Value::Null);
    patch.insert("stuckResetAt".into(), Value::from(ts));
    patch.insert("lastNotifyAttemptAt".into(), Value::Null);
    patch.insert("unreadRemindStage".into(), Value::Null);
    patch.insert("unreadEscalatedAt".into(), Value::Null);
    let Some(merged) = transition_mail(root, role, id, patch, None)? else {
        return Ok(AdminActionResult::err("transition_refused"));
    };
    let from = record.get("from").and_then(Value::as_str).unwrap_or("");
    if append_mail_log(
        root,
        role,
        "queued",
        LogFields {
            from,
            to: role,
            id,
            reason: "retry",
            extra: "",
            now: Some(ts),
        },
        None,
    )
    .is_err()
    {
        return Ok(AdminActionResult {
            ok: false,
            error: Some("log_failed".to_string()),
            state: Some("queued".to_string()),
            dead_reason: None,
            already_read: false,
            idempotent: false,
            stashes_deleted: 0,
            record: Some(merged),
        });
    }
    let _ = kick_mail(root, role);
    Ok(AdminActionResult {
        ok: true,
        error: None,
        state: Some("queued".to_string()),
        dead_reason: None,
        already_read: false,
        idempotent: false,
        stashes_deleted: 0,
        record: Some(merged),
    })
}

pub fn requeue_mail(
    root: &Path,
    role: &str,
    id: &str,
    caller: Option<&VerifiedCaller>,
    now: Option<i64>,
    ttl_ms: Option<i64>,
) -> Result<AdminActionResult, CoreRpcError> {
    let _ = resolve_admin_caller(root, caller)?;
    let Some(record) = read_mail(root, role, id) else {
        return Ok(AdminActionResult::err("not_found"));
    };
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "delivered" {
        return Ok(AdminActionResult::err("already_read"));
    }
    if state != "dead" {
        let mut r = AdminActionResult::err("not_dead");
        r.state = Some(state.to_string());
        return Ok(r);
    }
    let ts = now.unwrap_or_else(now_ms);
    let mut patch = Map::new();
    patch.insert("state".into(), Value::from("queued"));
    patch.insert("attempts".into(), Value::from(0));
    patch.insert("holdReason".into(), Value::Null);
    patch.insert("deliveredAt".into(), Value::Null);
    patch.insert("deadReason".into(), Value::Null);
    patch.insert("via".into(), Value::Null);
    patch.insert("readAt".into(), Value::Null);
    patch.insert("notifiedAt".into(), Value::Null);
    patch.insert("notificationId".into(), Value::Null);
    patch.insert("holdSince".into(), Value::Null);
    patch.insert("escalatedAt".into(), Value::Null);
    patch.insert("stuckResetAt".into(), Value::from(ts));
    patch.insert("lastNotifyAttemptAt".into(), Value::Null);
    patch.insert("unreadRemindStage".into(), Value::Null);
    patch.insert("unreadEscalatedAt".into(), Value::Null);
    patch.insert("expiresAt".into(), Value::from(ts + mail_ttl_ms(ttl_ms)));
    let Some(merged) = transition_mail(root, role, id, patch, Some("queue"))? else {
        return Ok(AdminActionResult::err("transition_refused"));
    };
    let from = record.get("from").and_then(Value::as_str).unwrap_or("");
    if append_mail_log(
        root,
        role,
        "queued",
        LogFields {
            from,
            to: role,
            id,
            reason: "requeue",
            extra: "",
            now: Some(ts),
        },
        None,
    )
    .is_err()
    {
        return Ok(AdminActionResult {
            ok: false,
            error: Some("log_failed".to_string()),
            state: Some("queued".to_string()),
            dead_reason: None,
            already_read: false,
            idempotent: false,
            stashes_deleted: 0,
            record: Some(merged),
        });
    }
    let _ = kick_mail(root, role);
    Ok(AdminActionResult {
        ok: true,
        error: None,
        state: Some("queued".to_string()),
        dead_reason: None,
        already_read: false,
        idempotent: false,
        stashes_deleted: 0,
        record: Some(merged),
    })
}

pub fn stashes_for_mail(root: &Path, role: &str, mail_id: &str) -> Vec<String> {
    let dir = mail_paths(root, role).stash;
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    names.sort();
    let mut out = Vec::new();
    for f in names {
        if !f.ends_with(".json") || f.starts_with('.') {
            continue;
        }
        if let Ok(text) = fs::read_to_string(dir.join(&f))
            && let Ok(meta) = serde_json::from_str::<Value>(&text)
            && meta.get("mailId").and_then(Value::as_str) == Some(mail_id)
            && let Some(stem) = f.strip_suffix(".json")
        {
            out.push(stem.to_string());
        }
    }
    out
}
