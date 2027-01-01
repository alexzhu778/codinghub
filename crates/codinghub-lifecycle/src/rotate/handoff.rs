//! Handoff directory, pending-handoff QC, transcript cleaning, git
//! anchor, LATEST assembly and first-sentence construction
//! (rotate.mjs:119-132, 803-825, 1106-1686 portions).
//!
//! Transcript cleaning redacts through the unified
//! `codinghub_subcli::redact` module (C1419) before returning —
//! `redact_secrets` is idempotent, so the surgery path (which
//! redacts again at write time, mirroring JS `redactForArchiveWrite`)
//! keeps byte-identical results.

use super::*;
use crate::error::invalid_params;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// JS `getHandoffDir(root, role)` (rotate.mjs:803): role must be a
/// safe token (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`), else an error.
pub fn get_handoff_dir(
    root: &Path,
    role: &str,
) -> Result<PathBuf, codinghub_rpc_types::CoreRpcError> {
    let ok = regex::Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,63}$")
        .map(|re| re.is_match(role))
        .unwrap_or(false);
    if !ok {
        return Err(invalid_params(format!("非法角色名: {role}")));
    }
    Ok(root.join("work").join("handoffs").join(role))
}

/// JS `pendingHandoffPath(root, role)` (rotate.mjs:809).
pub fn pending_handoff_path(
    root: &Path,
    role: &str,
) -> Result<PathBuf, codinghub_rpc_types::CoreRpcError> {
    Ok(get_handoff_dir(root, role)?.join(PENDING_HANDOFF_FILENAME))
}

/// JS `ensureHandoffDirs(root, role)` (internal, rotate.mjs:813):
/// create `archive/` + `.inbox/` under the handoff dir.
pub fn ensure_handoff_dirs(
    root: &Path,
    role: &str,
) -> Result<PathBuf, codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_root(root, "rotate.handoffDirs", None)?;
    let dir = get_handoff_dir(root, role)?;
    std::fs::create_dir_all(dir.join("archive"))
        .map_err(|e| crate::error::internal(format!("创建归档目录失败: {e}")))?;
    std::fs::create_dir_all(dir.join(".inbox"))
        .map_err(|e| crate::error::internal(format!("创建收件箱目录失败: {e}")))?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Write instruction (rotate.mjs:119)
// ---------------------------------------------------------------------------

/// JS `buildRotateWriteInstruction(role, {mode, limitMinutes})`
/// (rotate.mjs:119). `prepare_timeout_min` supplies the settings
/// fallback for force mode when no limit is given (JS reads the
/// global rotate settings); callers that pass an explicit limit
/// (cmdForce always does) never touch it.
pub fn build_rotate_write_instruction_with(
    role: &str,
    mode: &str,
    limit_minutes: Option<f64>,
    prepare_timeout_min: Option<i64>,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    vars.insert("seat".to_string(), role.to_string());
    if mode == "force" {
        let limit = match limit_minutes.filter(|v| v.is_finite()) {
            Some(v) => v.round() as i64,
            None => {
                let minutes = prepare_timeout_min.unwrap_or_else(|| {
                    crate::rotate_config::read_rotate_settings_default().prepare_timeout_min
                });
                ((minutes as f64 * 60_000.0) / 60_000.0).round().max(1.0) as i64
            }
        };
        vars.insert("limit_min".to_string(), limit.to_string());
        vars.insert(
            "pending_file".to_string(),
            PENDING_HANDOFF_FILENAME.to_string(),
        );
        codinghub_project::system_prompts::render_system_prompt(
            "rotate_instruct_force",
            &vars,
            &codinghub_project::system_prompts::RenderOptions::default(),
        )
    } else {
        codinghub_project::system_prompts::render_system_prompt(
            "rotate_instruct_auto",
            &vars,
            &codinghub_project::system_prompts::RenderOptions::default(),
        )
    }
}

/// [`build_rotate_write_instruction_with`] with global-settings
/// fallback (JS default path).
pub fn build_rotate_write_instruction(
    role: &str,
    mode: &str,
    limit_minutes: Option<f64>,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    build_rotate_write_instruction_with(role, mode, limit_minutes, None)
}

// ---------------------------------------------------------------------------
// Pending-handoff QC (rotate.mjs:1106-1136)
// ---------------------------------------------------------------------------

/// One pending-section rule (JS `PENDING_SECTIONS`).
pub struct PendingSection {
    /// Section key.
    pub key: &'static str,
    /// Regex pattern.
    pub pattern: &'static str,
    /// Whether the section is required.
    pub required: bool,
}

/// JS `PENDING_SECTIONS` (rotate.mjs:1106).
pub const PENDING_SECTIONS: &[PendingSection] = &[
    PendingSection {
        key: "breakpoint",
        required: true,
        pattern: r"(?i)目标|断点|接下来|下一步|任务|continuation|next steps",
    },
    PendingSection {
        key: "preferences",
        required: false,
        pattern: r"(?i)偏好|约定|习惯|preference",
    },
    PendingSection {
        key: "changes",
        required: false,
        pattern: r"(?i)已改|改动|修改|变更|已验证|验证现状|changed|verified",
    },
    PendingSection {
        key: "deadends",
        required: false,
        pattern: r"(?i)死胡同|被否|走不通|不可行|放弃|dead.?end|rejected",
    },
    PendingSection {
        key: "guardrails",
        required: false,
        pattern: r"(?i)护栏|红线|严禁|务必|注意|guardrail|hard.?rules",
    },
];

/// Pending validation outcome (JS `{ok, sizeBytes, hits?, reasons?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidatePendingOutcome {
    /// Whether the pending handoff passes QC.
    pub ok: bool,
    /// UTF-8 byte size.
    pub size_bytes: usize,
    /// Hit section keys (empty on empty/oversize early returns,
    /// matching JS which omits `hits` there; callers only read it
    /// on the section-check paths).
    pub hits: Vec<String>,
    /// Failure reasons.
    pub reasons: Vec<String>,
}

/// JS `validatePendingHandoff(text, opts)` (rotate.mjs:1118).
pub fn validate_pending_handoff(text: &str, max_bytes: Option<usize>) -> ValidatePendingOutcome {
    let max = max_bytes.unwrap_or(PENDING_MAX_BYTES);
    let size_bytes = text.len();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ValidatePendingOutcome {
            ok: false,
            size_bytes,
            hits: Vec::new(),
            reasons: vec!["文件为空".to_string()],
        };
    }
    if size_bytes > max {
        return ValidatePendingOutcome {
            ok: false,
            size_bytes,
            hits: Vec::new(),
            reasons: vec![format!("体积 {size_bytes} 字节超上限 {max}")],
        };
    }
    let mut hits: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for sec in PENDING_SECTIONS {
        let hit = regex::Regex::new(sec.pattern)
            .map(|re| re.is_match(trimmed))
            .unwrap_or(false);
        if hit {
            hits.push(sec.key.to_string());
        } else {
            missing.push(sec.key.to_string());
        }
    }
    if !hits.iter().any(|h| h == "breakpoint") {
        return ValidatePendingOutcome {
            ok: false,
            size_bytes,
            hits: hits.clone(),
            reasons: vec![
                format!("缺核心主题段落（{}/5）", hits.len()),
                "缺少必选「目标与精确断点」段".to_string(),
            ],
        };
    }
    if hits.len() < 3 {
        let hit_count = hits.len();
        return ValidatePendingOutcome {
            ok: false,
            size_bytes,
            hits,
            reasons: vec![
                format!("核心主题段落不足（{hit_count}/5，需 ≥3）"),
                format!("未命中: {}", missing.join("、")),
            ],
        };
    }
    ValidatePendingOutcome {
        ok: true,
        size_bytes,
        hits,
        reasons: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Transcript cleaning (rotate.mjs:1144-1295)
// ---------------------------------------------------------------------------

struct CleanPiece {
    kind: &'static str, // "text" | "tool"
    role: String,
    text: String,
}

/// Clean options (JS `opts` subset).
#[derive(Clone, Default)]
pub struct CleanTranscriptOpts {
    /// Max input file bytes (default `TRANSCRIPT_MAX_FILE_BYTES`).
    pub max_file_bytes: Option<u64>,
    /// Stats callback (JS `opts.onStats`).
    pub on_stats: Option<I64PairFn>,
}

fn truncate_tool_output(text: &str, max: usize) -> String {
    // JS lengths are UTF-16 code units; counting chars matches for
    // the BMP-heavy transcripts this guard serves, and slice is by
    // chars (Array.from semantics in JS callers use code points).
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n…[工具输出已剥离 {} 字符]", count - max)
}

fn content_item_text(item: &Value) -> Option<String> {
    if item.is_null() {
        return None;
    }
    if let Some(s) = item.as_str() {
        return Some(s.to_string());
    }
    if !item.is_object() {
        return None;
    }
    if let Some(t) = item.get("text").and_then(Value::as_str) {
        return Some(t.to_string());
    }
    if let Some(c) = item.get("content").and_then(Value::as_str) {
        return Some(c.to_string());
    }
    None
}

fn strip_agy_envelope(text: &str) -> String {
    if !text.starts_with("<USER_REQUEST>") {
        return text.to_string();
    }
    if let Some(end) = text.rfind("</USER_REQUEST>")
        && end > 0 {
            let inner = &text["<USER_REQUEST>".len()..end];
            return inner
                .strip_prefix('\n')
                .unwrap_or(inner)
                .strip_suffix('\n')
                .unwrap_or(inner)
                .to_string();
        }
    text.to_string()
}

fn clean_line(obj: &Value) -> Option<CleanPiece> {
    if !obj.is_object() {
        return None;
    }
    let obj_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    // agy transcript_full.jsonl
    if matches!(
        obj_type,
        "USER_INPUT" | "PLANNER_RESPONSE" | "GENERIC" | "SYSTEM_MESSAGE"
    ) {
        if let Some(status) = obj.get("status").and_then(Value::as_str)
            && status != "DONE" {
                return None;
            }
        let content = obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if obj_type == "USER_INPUT" {
            return Some(CleanPiece {
                kind: "text",
                role: "user".to_string(),
                text: strip_agy_envelope(&content),
            });
        }
        if obj_type == "SYSTEM_MESSAGE" {
            return None;
        }
        if obj_type == "GENERIC" {
            return if content.is_empty() {
                None
            } else {
                Some(CleanPiece {
                    kind: "tool",
                    role: "tool".to_string(),
                    text: content,
                })
            };
        }
        let text_piece = if content.is_empty() {
            None
        } else {
            Some(CleanPiece {
                kind: "text",
                role: "assistant".to_string(),
                text: content,
            })
        };
        let calls: Vec<Value> = obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if text_piece.is_none() && calls.is_empty() {
            return None;
        }
        if !calls.is_empty() {
            let names: Vec<String> = calls
                .iter()
                .filter_map(|c| c.get("name").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            return Some(text_piece.unwrap_or(CleanPiece {
                kind: "tool",
                role: "tool".to_string(),
                text: format!("[工具调用] {}", names.join("、")),
            }));
        }
        return text_piece;
    }
    // codex rollout
    if obj_type == "response_item"
        && let Some(p) = obj.get("payload").filter(|v| v.is_object()) {
            let p_type = p.get("type").and_then(Value::as_str).unwrap_or("");
            if p_type == "message" {
                let arr = p.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
                let text: Vec<String> = arr.iter().filter_map(content_item_text).filter(|s| !s.is_empty()).collect();
                if text.is_empty() {
                    return None;
                }
                let role = if p.get("role").and_then(Value::as_str) == Some("assistant") {
                    "assistant"
                } else {
                    "user"
                };
                return Some(CleanPiece {
                    kind: "text",
                    role: role.to_string(),
                    text: text.join("\n"),
                });
            }
            if p_type == "function_call" {
                let name = p.get("name").and_then(Value::as_str).unwrap_or("?");
                let args = value_to_js_string(p.get("arguments"));
                return Some(CleanPiece {
                    kind: "tool",
                    role: "tool".to_string(),
                    text: format!("[工具调用] {name} {args}"),
                });
            }
            if p_type == "function_call_output" {
                return Some(CleanPiece {
                    kind: "tool",
                    role: "tool".to_string(),
                    text: value_to_js_string(p.get("output")),
                });
            }
            return None;
        }
    // kimi wire.jsonl
    if obj_type == "context.append_message"
        && let Some(msg) = obj.get("message").filter(|v| v.is_object()) {
            let msg_role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            let role = match msg_role {
                "assistant" => "assistant",
                "tool" => "tool",
                _ => "user",
            };
            let mut prose: Vec<String> = Vec::new();
            let mut tools: Vec<String> = Vec::new();
            match msg.get("content") {
                Some(Value::String(s)) => {
                    if !s.is_empty() {
                        prose.push(s.clone());
                    }
                }
                Some(Value::Array(items)) => {
                    for it in items {
                        if !it.is_object() {
                            continue;
                        }
                        let t = it.get("type").and_then(Value::as_str).unwrap_or("");
                        if t == "thinking" || t == "reasoning" {
                            continue;
                        }
                        if let Some(text) = content_item_text(it)
                            && !text.is_empty() {
                                prose.push(text);
                            }
                    }
                }
                _ => {}
            }
            if let Some(calls) = msg.get("toolCalls").and_then(Value::as_array) {
                let names: Vec<String> = calls
                    .iter()
                    .filter_map(|c| {
                        c.get("name")
                            .or_else(|| c.get("toolName"))
                            .and_then(Value::as_str)
                    })
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if !names.is_empty() {
                    tools.push(format!("[工具调用] {}", names.join("、")));
                }
            }
            if !prose.is_empty() {
                return Some(CleanPiece {
                    kind: "text",
                    role: role.to_string(),
                    text: prose.join("\n"),
                });
            }
            if !tools.is_empty() {
                return Some(CleanPiece {
                    kind: "tool",
                    role: role.to_string(),
                    text: tools.join("\n"),
                });
            }
            return None;
        }
    // claude / pi / generic message envelope
    let msg_owned: Value;
    let msg: &Value = if let Some(m) = obj.get("message").filter(|v| v.is_object()) {
        m
    } else if obj.get("role").and_then(Value::as_str).is_some() {
        msg_owned = obj.clone();
        &msg_owned
    } else {
        return None;
    };
    let msg_role = msg.get("role").and_then(Value::as_str)?;
    let role = match msg_role {
        "assistant" => "assistant",
        "tool" => "tool",
        _ => "user",
    };
    let is_tool_item = |it: &Value| -> bool {
        if !it.is_object() {
            return false;
        }
        let t = it
            .get("type")
            .or_else(|| it.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        regex::Regex::new(r"^(tool_use|toolCall|function_call|tool_result|toolResult|function_call_output|tool)$")
            .map(|re| re.is_match(t))
            .unwrap_or(false)
    };
    match msg.get("content") {
        Some(Value::String(s)) => {
            if s.is_empty() {
                None
            } else {
                Some(CleanPiece {
                    kind: if role == "tool" { "tool" } else { "text" },
                    role: role.to_string(),
                    text: s.clone(),
                })
            }
        }
        Some(Value::Array(items)) => {
            let mut prose: Vec<String> = Vec::new();
            let mut tools: Vec<String> = Vec::new();
            for it in items {
                if !it.is_object() {
                    continue;
                }
                let t = it.get("type").and_then(Value::as_str).unwrap_or("");
                if t == "thinking" || t == "reasoning" {
                    continue;
                }
                if is_tool_item(it) {
                    let text = content_item_text(it);
                    let label = if t == "tool_use" || t == "toolCall" || t == "function_call" {
                        let name = it.get("name").and_then(Value::as_str).unwrap_or("");
                        let input = it
                            .get("input")
                            .or_else(|| it.get("arguments"))
                            .map(|v| serde_json::to_string(v).unwrap_or_default())
                            .unwrap_or_else(|| "undefined".to_string());
                        // JS JSON.stringify(undefined) -> undefined
                        // rendered empty-ish; keep the literal for
                        // absent input as JS template `${}` does
                        // ("undefined" via String(undefined) in
                        // template interpolation of the value).
                        let input = if it.get("input").is_none() && it.get("arguments").is_none() {
                            "undefined".to_string()
                        } else {
                            input
                        };
                        format!("[工具调用] {name} {input}")
                    } else {
                        text.unwrap_or_default()
                    };
                    tools.push(label);
                } else if let Some(text) = content_item_text(it)
                    && !text.is_empty() {
                        prose.push(text);
                    }
            }
            if !prose.is_empty() {
                Some(CleanPiece {
                    kind: "text",
                    role: role.to_string(),
                    text: prose.join("\n"),
                })
            } else if !tools.is_empty() {
                Some(CleanPiece {
                    kind: "tool",
                    role: role.to_string(),
                    text: tools.join("\n"),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn value_to_js_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// JS `cleanTranscriptToMarkdown(engine, jsonlPath, opts)`
/// (rotate.mjs:1260). Returns `None` for missing/oversize/no-usable
/// lines. The result is passed through the unified redactor
/// (`codinghub_subcli::redact::redact_secrets`) per C1419.
pub fn clean_transcript_to_markdown(
    engine: &str,
    jsonl_path: &Path,
    opts: &CleanTranscriptOpts,
) -> Option<String> {
    if jsonl_path.as_os_str().is_empty() {
        return None;
    }
    let meta = std::fs::metadata(jsonl_path).ok()?;
    let max_bytes = opts.max_file_bytes.unwrap_or(TRANSCRIPT_MAX_FILE_BYTES);
    if meta.len() > max_bytes {
        return None;
    }
    // C1448 §4.10: bad bytes in a transcript are lossy-replaced
    // and cleaning continues (JS readFileSync utf8 parity), never
    // a whole-transcript failure.
    let raw_bytes = std::fs::read(jsonl_path).ok()?;
    let raw = String::from_utf8_lossy(&raw_bytes).to_string();
    let basename = jsonl_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let header = format!(
        "# 对话清洗稿 · {engine} · {basename}\n\n- 清洗自：`{}`\n- 规则：巨型工具输出（> {TOOL_OUTPUT_MAX_CHARS} 字符）仅保留头部并标注剥离量；人机对话原话不删改。开局绝不整篇加载，按需 `grep` 追溯。\n\n---\n\n",
        jsonl_path.display()
    );
    let mut out: Vec<String> = Vec::new();
    let mut tools: i64 = 0;
    let mut turns: i64 = 0;
    for line in raw.split('\n') {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        let Some(piece) = clean_line(&obj) else {
            continue;
        };
        let body = if piece.kind == "tool" {
            truncate_tool_output(&piece.text, TOOL_OUTPUT_MAX_CHARS)
        } else {
            piece.text.clone()
        };
        if piece.kind == "tool" {
            tools += 1;
        } else {
            turns += 1;
        }
        let who = if piece.kind == "tool" {
            "tool".to_string()
        } else {
            piece.role.clone()
        };
        out.push(format!("**{who}**: {body}"));
    }
    if out.is_empty() {
        return None;
    }
    if let Some(f) = &opts.on_stats {
        f(turns, tools);
    }
    let markdown = format!("{header}{}\n", out.join("\n\n"));
    // C1419: unified redaction (single implementation in
    // codinghub-subcli). Idempotent, so surgery-path re-redaction
    // at write time (JS parity) is a no-op on already-clean text.
    Some(codinghub_subcli::redact::redact_secrets(&markdown))
}

// ---------------------------------------------------------------------------
// Git drift anchor (rotate.mjs:1312)
// ---------------------------------------------------------------------------

/// Git info snapshot (JS `collectGitInfo` result).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitInfo {
    /// Directory inspected (`repo/` when it has `.git`, else root).
    pub dir: Option<PathBuf>,
    /// Current branch.
    pub branch: Option<String>,
    /// Short HEAD.
    pub head: Option<String>,
    /// `git status --short` output.
    pub status: Option<String>,
    /// `git diff --stat` output.
    pub diff_stat: Option<String>,
}

const GIT_CHAR_BUDGET: usize = 4000;

/// `git` subprocess timeout (C1448 §4.8).
pub const GIT_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn git_run(dir: &Path, args: &[&str]) -> Option<String> {
    git_run_with_timeout(dir, args, GIT_RUN_TIMEOUT)
}

pub fn git_run_with_timeout(
    dir: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<String> {
    // C1448 §4.8: every git invocation is time-bounded (15s);
    // a hung git is killed instead of stalling the surgery.
    let mut child = std::process::Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    };
    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    use std::io::Read as _;
    stdout.read_to_end(&mut buf).ok()?;
    if !status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let trimmed = text.trim();
    Some(trimmed.chars().take(GIT_CHAR_BUDGET).collect())
}

/// JS `collectGitInfo(root)` (rotate.mjs:1312). Non-git environments
/// return all-`None` (the JS branch-null early return included).
pub fn collect_git_info(root: &Path) -> GitInfo {
    let candidate = root.join("repo");
    let dir = if candidate.join(".git").exists() {
        candidate
    } else {
        root.to_path_buf()
    };
    let Some(branch) = git_run(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return GitInfo::default();
    };
    GitInfo {
        dir: Some(dir.clone()),
        branch: Some(branch),
        head: git_run(&dir, &["rev-parse", "--short", "HEAD"]),
        status: git_run(&dir, &["status", "--short"]),
        diff_stat: git_run(&dir, &["diff", "--stat"]),
    }
}

// ---------------------------------------------------------------------------
// LATEST assembly helpers (rotate.mjs:1333-1503)
// ---------------------------------------------------------------------------

/// JS `yamlField(key, value)` (internal, rotate.mjs:1333).
pub fn yaml_field(key: &str, value: Option<&str>) -> String {
    match value {
        None | Some("") => format!("{key}: ''"),
        Some(s) if s.contains('\n') => {
            let body: Vec<String> = s.split('\n').map(|l| format!("  {l}")).collect();
            format!("{key}: |-\n{}", body.join("\n"))
        }
        Some(s) => format!("{key}: '{}'", s.replace('\'', "''")),
    }
}

fn fmt_kb(file: &Path) -> String {
    match std::fs::metadata(file) {
        Ok(m) => format!("{:.1}KB", m.len() as f64 / 1024.0),
        Err(_) => "?KB".to_string(),
    }
}

/// JS `archiveIndexCell` (internal, rotate.mjs:1349).
pub fn archive_index_cell(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        if c == '|' || c == '\r' || c == '\n' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// JS `firstTopicSentence(text, max)` (internal, rotate.mjs:1354).
pub fn first_topic_sentence(text: &str, max: usize) -> String {
    let max = if max == 0 { 80 } else { max };
    for raw_line in text.split('\n') {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("<!--")
            || line.starts_with('#')
            || line.starts_with("---")
            || line.starts_with('|')
            || line.starts_with('>')
            || line.starts_with("```")
        {
            continue;
        }
        let mut cleaned = line.to_string();
        for prefix in ["- ", "* ", "+ "] {
            if let Some(rest) = cleaned.strip_prefix(prefix) {
                cleaned = rest.to_string();
                break;
            }
        }
        // numbered list "1. " / "1) "
        if let Some(idx) = cleaned.find(['.', ')']) {
            let (num, rest) = cleaned.split_at(idx);
            if !num.is_empty()
                && num.chars().all(|c| c.is_ascii_digit())
                && rest[1..].starts_with(char::is_whitespace)
            {
                cleaned = rest[1..].trim_start().to_string();
            }
        }
        cleaned = cleaned.replace("**", "").trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        let sentence_end = cleaned
            .find(['。', '！', '？', '!', '?'])
            .map(|i| i + cleaned[i..].chars().next().map(char::len_utf8).unwrap_or(1));
        let sentence = match sentence_end {
            Some(end) => cleaned[..end].trim().to_string(),
            None => cleaned.clone(),
        };
        let chars: Vec<char> = sentence.chars().collect();
        if chars.len() > max {
            let head: String = chars.iter().take(max.saturating_sub(1)).collect();
            return format!("{head}…");
        }
        return sentence;
    }
    String::new()
}

/// JS `appendArchiveIndexRow` (internal, rotate.mjs:1369).
pub fn append_archive_index_row(
    handoff_dir: &Path,
    ts: &str,
    id8: &str,
    engine: &str,
    git_head: &str,
    topic: &str,
    handoff_file: &str,
) -> Result<bool, codinghub_rpc_types::CoreRpcError> {
    let file = handoff_dir.join("archive").join("INDEX.md");
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    if text.trim().is_empty() {
        text = [
            "# 归档轻量索引（一行一班次；codinghub rotate 归档时自动追加，最新在底部；--search 倒序按需检索，永不整篇加载）",
            "",
            "| ts | id8 | engine | git_head | topic | handoff |",
        ]
        .join("\n");
    }
    let line = format!(
        "| {} | {} | {} | {} | {} | {} |",
        archive_index_cell(ts),
        archive_index_cell(id8),
        archive_index_cell(engine),
        archive_index_cell(git_head),
        archive_index_cell(topic),
        archive_index_cell(handoff_file)
    );
    if text.split('\n').any(|l| l == line) {
        return Ok(false);
    }
    let base = text.trim_end();
    // C1448 §3.2: index write failures propagate (the surgery
    // treats them as archive-write failures and aborts pre-stop).
    lock::atomic_write_text(&file, &format!("{base}\n{line}\n"))?;
    Ok(true)
}

#[allow(dead_code)]
struct ArchiveIndexRow {
    id8: String,
    engine: String,
    git_head: String,
    topic: String,
    handoff_file: String,
}

fn read_archive_index_rows(archive_dir: &Path) -> HashMap<String, ArchiveIndexRow> {
    let mut map: HashMap<String, ArchiveIndexRow> = HashMap::new();
    let Ok(text) = std::fs::read_to_string(archive_dir.join("INDEX.md")) else {
        return map;
    };
    let row_re = regex::Regex::new(
        r"^\|\s*(\d{4}-\d{2}-\d{2}-\d{4})\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|\s*([^|]*?)\s*\|$",
    );
    let Ok(row_re) = row_re else {
        return map;
    };
    for line in text.split('\n') {
        let Some(caps) = row_re.captures(line) else {
            continue;
        };
        map.insert(
            caps[1].to_string(),
            ArchiveIndexRow {
                id8: caps[2].to_string(),
                engine: caps[3].to_string(),
                git_head: caps[4].to_string(),
                topic: caps[5].to_string(),
                handoff_file: caps[6].to_string(),
            },
        );
    }
    map
}

/// JS `buildArchiveIndex(archiveDir, excludeStamps)` (internal,
/// rotate.mjs:1403): recent-5 round lines.
pub fn build_archive_index(archive_dir: &Path, exclude_stamps: &HashSet<String>) -> Vec<String> {
    let name_re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}-\d{4}-.+-(handoff|transcript)\.md$");
    let round_re = regex::Regex::new(r"^(\d{4}-\d{2}-\d{2}-\d{4})-(.+)-(handoff|transcript)\.md$");
    let (Ok(name_re), Ok(round_re)) = (name_re, round_re) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(archive_dir) else {
        return Vec::new();
    };
    let mut files: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| name_re.is_match(f))
        .collect();
    files.sort();
    let mut rounds: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for f in &files {
        let Some(caps) = round_re.captures(f) else {
            continue;
        };
        let stamp = format!("{}-{}", &caps[1], &caps[2]);
        if exclude_stamps.contains(&stamp) {
            continue;
        }
        let entry = rounds.entry(stamp.clone()).or_insert_with(|| {
            order.push(stamp.clone());
            (None, None)
        });
        let size = fmt_kb(&archive_dir.join(f));
        if &caps[3] == "handoff" {
            entry.0 = Some(size);
        } else {
            entry.1 = Some(size);
        }
    }
    let index_rows = read_archive_index_rows(archive_dir);
    let mut stamps: Vec<String> = rounds.keys().cloned().collect();
    stamps.sort_by(|a, b| b.cmp(a));
    stamps.truncate(5);
    stamps
        .iter()
        .map(|stamp| {
            let (handoff, transcript) = rounds.get(stamp).cloned().unwrap_or((None, None));
            let handoff = handoff.as_deref().unwrap_or("—");
            let transcript = transcript.as_deref().unwrap_or("—");
            match index_rows.get(stamp) {
                Some(idx) => {
                    let mid_parts: Vec<&str> = [idx.engine.as_str(), idx.topic.as_str()]
                        .iter()
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .collect();
                    let mid = mid_parts.join(" · ");
                    if mid.is_empty() {
                        format!("- {stamp} · handoff {handoff} · transcript {transcript}")
                    } else {
                        format!("- {stamp} · {mid} · handoff {handoff} · transcript {transcript}")
                    }
                }
                None => format!("- {stamp} · handoff {handoff} · transcript {transcript}"),
            }
        })
        .collect()
}

/// JS `truncateUtf8(text, maxBytes)` (internal, rotate.mjs:1430).
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    // JS Buffer subarray may split a codepoint (U+FFFD tail
    // acceptable); char-boundary truncation is the Rust-safe
    // equivalent and never panics.
    format!("{}…[主观正文超长已截断，完整快照见 archive/]", &text[..end])
}

/// Assemble options (JS `assembleHandoffMarkdown` opts).
#[derive(Clone, Default)]
pub struct AssembleOpts {
    /// Archive stamp (`YYYY-MM-DD-HHMM`).
    pub ts: String,
    /// ISO generation time.
    pub iso: String,
    /// Role.
    pub role: String,
    /// Launch engine (YAML `engine`).
    pub engine: String,
    /// Previous engine (YAML `previous_engine`, cross-engine only).
    pub previous_engine: String,
    /// Rotate mode (`auto` default).
    pub mode: String,
    /// Old session id.
    pub old_session_id: String,
    /// New session id (empty at assemble time).
    pub new_session_id: String,
    /// Old transcript path.
    pub jsonl_path: String,
    /// Storage measurement.
    pub storage: Option<StorageInfo>,
    /// Git info.
    pub git: GitInfo,
    /// Subjective body text.
    pub subjective: String,
    /// Hard-fallback flag.
    pub hard_fallback: bool,
    /// Handoff dir.
    pub handoff_dir: PathBuf,
    /// Archive dir (default `<handoffDir>/archive`).
    pub archive_dir: Option<PathBuf>,
    /// Handoff snapshot filename.
    pub handoff_file: Option<String>,
    /// Transcript snapshot filename.
    pub transcript_file: Option<String>,
    /// Total byte budget (default `LATEST_MAX_BYTES`).
    pub max_bytes: Option<usize>,
}

fn storage_yaml(storage: &Option<StorageInfo>, key: &str) -> String {
    let Some(s) = storage else {
        return String::new();
    };
    match key {
        "displayLabel" => s.display_label.clone().unwrap_or_default(),
        "dbBytes" => s.db_bytes.map(|v| v.to_string()).unwrap_or_default(),
        "jsonlBytes" => s.jsonl_bytes.map(|v| v.to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// JS `assembleHandoffMarkdown(opts)` (rotate.mjs:1442).
pub fn assemble_handoff_markdown(opts: &AssembleOpts) -> String {
    let max_bytes = opts.max_bytes.unwrap_or(LATEST_MAX_BYTES);
    let role_disp = if opts.role.is_empty() { "?" } else { &opts.role };
    let mode = if opts.mode.is_empty() { "auto" } else { &opts.mode };
    fn opt_str(s: &Option<String>) -> Option<&str> {
        s.as_deref().filter(|v| !v.is_empty())
    }
    let git_dir = opts.git.dir.as_ref().map(|p| p.to_string_lossy().to_string());
    let head_lines = [
        "---".to_string(),
        yaml_field("generated_at", Some(&opts.iso)),
        yaml_field("rotate_mode", Some(mode)),
        yaml_field("role", Some(&opts.role)),
        yaml_field("engine", Some(&opts.engine)),
        yaml_field("previous_engine", Some(&opts.previous_engine)),
        yaml_field("old_session_id", Some(&opts.old_session_id)),
        yaml_field("new_session_id", Some(&opts.new_session_id)),
        yaml_field("old_jsonl_path", Some(&opts.jsonl_path)),
        yaml_field("old_storage", Some(&storage_yaml(&opts.storage, "displayLabel"))),
        yaml_field("old_db_bytes", Some(&storage_yaml(&opts.storage, "dbBytes"))),
        yaml_field("old_jsonl_bytes", Some(&storage_yaml(&opts.storage, "jsonlBytes"))),
        yaml_field("git_dir", git_dir.as_deref()),
        yaml_field("git_branch", opts.git.branch.as_deref()),
        yaml_field("git_head", opts.git.head.as_deref()),
        yaml_field("git_status_short", opts.git.status.as_deref()),
        yaml_field("git_diff_stat", opts.git.diff_stat.as_deref()),
        yaml_field("handoff_snapshot", opt_str(&opts.handoff_file)),
        yaml_field("transcript_snapshot", opt_str(&opts.transcript_file)),
        "---".to_string(),
        String::new(),
        format!("# 会话新生交接 · {role_disp} · {}", opts.ts),
        String::new(),
    ];
    let head = head_lines.join("\n");

    let subjective = if opts.hard_fallback {
        let transcript_line = match &opts.transcript_file {
            Some(f) if !f.is_empty() => format!("archive/{f}"),
            _ => "（本轮无可用 transcript，未生成）".to_string(),
        };
        [
            "## 客观简报（脚本硬兜底自动生成）".to_string(),
            String::new(),
            format!(
                "上一班未在限时内产出合格 `.pending-handoff.md`，本节由脚本按客观事实代笔；**请先阅读清洗稿 archive/ 内本轮 transcript，补写本文件的主观段落，再执行 codinghub rotate {} --complete**。",
                opts.role
            ),
            String::new(),
            "- Git 漂移锚点见 YAML 头（branch/head/status/diffstat），接棒后先 `git status` 核对。".to_string(),
            format!("- 清洗稿：{transcript_line}"),
            "- 上一班主观交接：无（硬兜底）。".to_string(),
        ]
        .join("\n")
    } else {
        let body = opts.subjective.trim();
        let body = if body.is_empty() {
            "（上一班未留正文）"
        } else {
            body
        };
        format!(
            "<!-- 以下为上一班会话自写的主观热记忆（来自 .pending-handoff.md，质检吸收后原文保留） -->\n\n{body}"
        )
    };

    let archive_dir = opts
        .archive_dir
        .clone()
        .unwrap_or_else(|| opts.handoff_dir.join("archive"));
    let index_lines = build_archive_index(&archive_dir, &HashSet::new());
    let mut foot_lines: Vec<String> = vec![
        String::new(),
        "## 归档索引（最近 5 班；按需 grep、永不整篇加载）".to_string(),
        String::new(),
    ];
    if index_lines.is_empty() {
        foot_lines.push("（暂无更早归档）".to_string());
    } else {
        foot_lines.extend(index_lines);
    }
    foot_lines.push(String::new());
    let foot = foot_lines.join("\n");

    let used = head.len() + foot.len() + 64;
    let budget = max_bytes.saturating_sub(used);
    let body = truncate_utf8(&subjective, budget);
    format!("{head}{body}\n{foot}")
}

/// JS `sessionId8(nativeId)` (internal, rotate.mjs:1506).
pub fn session_id8(native_id: Option<&str>) -> String {
    let cleaned: String = native_id
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if cleaned.is_empty() {
        "nosess".to_string()
    } else {
        cleaned.chars().take(8).collect()
    }
}

/// JS `archiveStamp(now)` (internal, rotate.mjs:1511): local
/// `YYYY-MM-DD-HHMM` from epoch ms.
pub fn archive_stamp(now_ms: i64) -> String {
    use chrono::TimeZone;
    let dt = chrono::Local.timestamp_millis_opt(now_ms).single();
    match dt {
        Some(dt) => dt.format("%Y-%m-%d-%H%M").to_string(),
        None => {
            let dt = chrono::Utc.timestamp_millis_opt(now_ms).single();
            match dt {
                Some(dt) => dt.format("%Y-%m-%d-%H%M").to_string(),
                None => "1970-01-01-0000".to_string(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recent subjective archive reuse (rotate.mjs:1522-1586)
// ---------------------------------------------------------------------------

/// JS `SUBJECTIVE_ARCHIVE_MARKER` (internal const).
pub const SUBJECTIVE_ARCHIVE_MARKER: &str = "<!-- 以下为上一班会话自写的主观热记忆";
/// JS `INHERITED_SUBJECTIVE_NOTE_PREFIX` (internal const).
pub const INHERITED_SUBJECTIVE_NOTE_PREFIX: &str = "> ⚠️ 更早一班交接（非刚结束一班）：";

/// Recent subjective archive hit (JS return object).
#[derive(Debug, Clone, PartialEq)]
pub struct RecentSubjectiveArchive {
    /// File name.
    pub name: String,
    /// Full path.
    pub path: PathBuf,
    /// File text.
    pub text: String,
    /// mtime epoch ms.
    pub mtime_ms: i64,
}

/// JS `findRecentSubjectiveArchive(handoffDir, oldId8, nowMs, maxAgeMs)`
/// (rotate.mjs:1522).
pub fn find_recent_subjective_archive(
    handoff_dir: &Path,
    old_id8: &str,
    now_ms: i64,
    max_age_ms: i64,
) -> Option<RecentSubjectiveArchive> {
    if old_id8.is_empty() || old_id8 == "nosess" {
        return None;
    }
    let archive = handoff_dir.join("archive");
    let suffix = format!("-{old_id8}-handoff.md");
    let entries = std::fs::read_dir(&archive).ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| f.ends_with(&suffix))
        .collect();
    names.sort();
    let mut best: Option<RecentSubjectiveArchive> = None;
    for name in names {
        let path = archive.join(&name);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let age = now_ms - mtime_ms;
        if age < 0 || age > max_age_ms {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains(SUBJECTIVE_ARCHIVE_MARKER) {
            continue;
        }
        let replace = match &best {
            Some(b) => mtime_ms > b.mtime_ms,
            None => true,
        };
        if replace {
            best = Some(RecentSubjectiveArchive {
                name,
                path,
                text,
                mtime_ms,
            });
        }
    }
    best
}

/// JS `extractSubjectiveFromSnapshot(text)` (internal,
/// rotate.mjs:1550).
pub fn extract_subjective_from_snapshot(text: &str) -> String {
    let Some(start) = text.find(SUBJECTIVE_ARCHIVE_MARKER) else {
        return String::new();
    };
    let Some(line_end_rel) = text[start..].find('\n') else {
        return String::new();
    };
    let mut body = &text[start + line_end_rel + 1..];
    if let Some(idx) = body.find("## 归档索引") {
        body = &body[..idx];
    }
    body.trim().to_string()
}

/// JS `readHandoffHeadField(text, key)` (internal, rotate.mjs:1566).
pub fn read_handoff_head_field(text: &str, key: &str) -> String {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&format!("{key}:")) {
            let value = rest.trim();
            let bytes = value.as_bytes();
            if bytes.len() >= 2
                && ((bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
                    || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'))
            {
                return value[1..value.len() - 1].to_string();
            }
            return value.to_string();
        }
    }
    String::new()
}

/// JS `annotateInheritedSubjective(body, oldLatestText)`
/// (rotate.mjs:1578).
pub fn annotate_inherited_subjective(body: &str, old_latest_text: &str) -> String {
    let b = body.trim();
    if b.is_empty() {
        return String::new();
    }
    if b.starts_with(INHERITED_SUBJECTIVE_NOTE_PREFIX) {
        return b.to_string();
    }
    let old_sid = {
        let v = read_handoff_head_field(old_latest_text, "old_session_id");
        if v.is_empty() {
            "未知旧会话".to_string()
        } else {
            v
        }
    };
    let old_gen = {
        let v = read_handoff_head_field(old_latest_text, "generated_at");
        if v.is_empty() {
            "未知时间".to_string()
        } else {
            v
        }
    };
    let note = format!(
        "{INHERITED_SUBJECTIVE_NOTE_PREFIX}本主观正文继承自旧稿旧会话 `{old_sid}`（generated_at {old_gen}），刚结束的这一班没有写交接；当前状态须以 `codinghub mail read`、`git status` 核对，勿直接当作最新断点。"
    );
    format!("{note}\n\n{b}")
}

// ---------------------------------------------------------------------------
// First sentence (rotate.mjs:2679-2693 portions)
// ---------------------------------------------------------------------------
//
// C1507: `StarterPathOpts` / `resolve_starter_rotate_path` deleted. The
// only production callers were the hard-fallback body and
// `build_first_sentence`, both of which now render the installed
// `codinghub rotate <role> --complete` command directly (retired
// `scripts/rotate.mjs` no longer exists), so resolving a starter
// script path served no purpose; the sole remaining users were the
// C1482 parity tests for the JS `resolveStarterRotatePath` port,
// removed together with the function.

/// First-sentence options (JS `opts` subset).
///
/// C1507: the starter script-path fields (`mode`, `rotate_script_path`,
/// `starter_opts`) were removed with `resolve_starter_rotate_path`;
/// the first sentence always invokes `codinghub rotate <role>
/// --complete`. The (now empty) struct is retained so existing call
/// sites keep compiling with `FirstSentenceOpts::default()`.
#[derive(Clone, Default)]
pub struct FirstSentenceOpts {}

/// JS `buildFirstSentence(role, root, oldId8, hardFallback, transcriptFile, opts)`
/// (rotate.mjs:2679).
pub fn build_first_sentence(
    role: &str,
    root: &Path,
    old_id8: &str,
    hard_fallback: bool,
    transcript_file: Option<&str>,
    opts: &FirstSentenceOpts,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let _ = root;
    let _ = opts;
    // C1448 §4.9 / C1507: the first sentence invokes the installed
    // `codinghub` CLI — no dependence on a project-local
    // `scripts/rotate.mjs` (retired and deleted).
    let rotate_cmd = format!("codinghub rotate {role} --complete");
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    vars.insert("seat".to_string(), role.to_string());
    vars.insert("old_id8".to_string(), old_id8.to_string());
    let fallback_line = if hard_fallback {
        let mut fb_vars: BTreeMap<String, String> = BTreeMap::new();
        fb_vars.insert("seat".to_string(), role.to_string());
        fb_vars.insert(
            "transcript_file".to_string(),
            transcript_file.unwrap_or("").to_string(),
        );
        let rendered = codinghub_project::system_prompts::render_system_prompt(
            "rotate_first_sentence_fallback",
            &fb_vars,
            &codinghub_project::system_prompts::RenderOptions::default(),
        )?;
        format!("{rendered}\n")
    } else {
        String::new()
    };
    vars.insert("fallback_line".to_string(), fallback_line);
    vars.insert("rotate_cmd".to_string(), rotate_cmd);
    codinghub_project::system_prompts::render_system_prompt(
        "rotate_first_sentence",
        &vars,
        &codinghub_project::system_prompts::RenderOptions::default(),
    )
}

// ---------------------------------------------------------------------------
// Stashed-draft restore (rotate.mjs:4921-5024)
// ---------------------------------------------------------------------------

/// Restore outcome (JS `{restored}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreDraftOutcome {
    /// Whether a draft was restored.
    pub restored: bool,
}

struct MailStash {
    stash_id: String,
    text: String,
}

fn list_mail_restore_stashes(root: &Path, role: &str) -> Vec<MailStash> {
    let dir = root
        .join("work")
        .join("mail")
        .join(lock::sanitize_role(role))
        .join(".stash");
    let mut out: Vec<MailStash> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .collect();
    names.sort();
    for name in names {
        let stash_id = name.strip_suffix(".json").unwrap_or("").to_string();
        let Ok(meta_text) = std::fs::read_to_string(dir.join(&name)) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&meta_text) else {
            continue;
        };
        let state = meta.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "pending_restore" && state != "manual_clear" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{stash_id}.md"))) else {
            continue;
        };
        out.push(MailStash { stash_id, text });
    }
    out
}

fn delete_mail_stash_files(root: &Path, role: &str, stash_id: &str) {
    let dir = root
        .join("work")
        .join("mail")
        .join(lock::sanitize_role(role))
        .join(".stash");
    for suffix in [".md", ".json"] {
        let _ = std::fs::remove_file(dir.join(format!("{stash_id}{suffix}")));
    }
    let _ = lock::append_mail_log(root, role, "stash_deleted", "", role, stash_id, "rotate_restored", None);
}

/// JS `restoreStashedDraftIfAny(root, role, term, deps, onLog, engine)`
/// (rotate.mjs:4921). Paste goes through `deps.paste_no_enter`;
/// absent that closure the draft is preserved untouched
/// (fail-safe: never loses the stash, never blocks the caller).
pub fn restore_stashed_draft_if_any(
    root: &Path,
    role: &str,
    term: &str,
    deps: &RotateDeps,
    on_log: &LogFn,
    _engine: Option<&str>,
) -> RestoreDraftOutcome {
    let _ = lock::migrate_legacy_handoffs(root, role);
    let stashes = list_mail_restore_stashes(root, role);
    let paste = |text: &str, deps: &RotateDeps| -> PasteOutcome {
        match &deps.paste_no_enter {
            Some(f) => f(term, text),
            None => PasteOutcome {
                ok: false,
                skipped: true,
                reason: Some("paste_not_configured".to_string()),
                error: None,
            },
        }
    };
    if !stashes.is_empty() {
        let joined = stashes
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let res = paste(&joined, deps);
        if res.ok {
            for s in &stashes {
                delete_mail_stash_files(root, role, &s.stash_id);
            }
            on_log(
                "已无回车还回 PTY 草稿（邮局暂存）",
                &format!("{} 字符", joined.chars().count()),
            );
            return RestoreDraftOutcome { restored: true };
        }
        let why = if res.skipped {
            format!("跳过（{}）", res.reason.as_deref().unwrap_or("unknown"))
        } else {
            format!("失败（{}）", res.error.as_deref().unwrap_or("unknown"))
        };
        on_log(
            "PTY 草稿还回未完成",
            &format!("{why}；邮局暂存保留（{} 字符）不丢数据", joined.chars().count()),
        );
        return RestoreDraftOutcome { restored: false };
    }
    // Legacy `.stashed-draft.txt` fallback.
    let Ok(hdir) = get_handoff_dir(root, role) else {
        return RestoreDraftOutcome { restored: false };
    };
    let stash_path = hdir.join(".stashed-draft.txt");
    let Ok(stashed) = std::fs::read_to_string(&stash_path) else {
        return RestoreDraftOutcome { restored: false };
    };
    if stashed.is_empty() {
        return RestoreDraftOutcome { restored: false };
    }
    let res = paste(&stashed, deps);
    if res.ok {
        let _ = std::fs::remove_file(&stash_path);
        on_log("已无回车还回 PTY 草稿", &format!("{} 字符", stashed.chars().count()));
        return RestoreDraftOutcome { restored: true };
    }
    let why = if res.skipped {
        format!("跳过（{}）", res.reason.as_deref().unwrap_or("unknown"))
    } else {
        format!("失败（{}）", res.error.as_deref().unwrap_or("unknown"))
    };
    on_log(
        "PTY 草稿还回未完成",
        &format!("{why}；暂存保留（{} 字符）不丢数据", stashed.chars().count()),
    );
    RestoreDraftOutcome { restored: false }
}

/// JS `parseLatestYamlHead(handoffDir)` (internal, rotate.mjs:4831):
/// single-quoted YAML scalars from the first block; missing/corrupt
/// yields an empty map.
pub fn parse_latest_yaml_head(handoff_dir: &Path) -> BTreeMap<String, String> {
    let mut meta: BTreeMap<String, String> = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(handoff_dir.join("LATEST.md")) else {
        return meta;
    };
    // JS: indexOf('\n---', 4) — first YAML block end.
    let head_end = text[4.min(text.len())..]
        .find("\n---")
        .map(|i| 4 + i)
        .unwrap_or(text.len());
    let head = &text[..head_end];
    let re = regex::Regex::new(r"^([A-Za-z_][A-Za-z0-9_]*): '(.*)'\s*$");
    let Ok(re) = re else {
        return meta;
    };
    for line in head.lines() {
        if let Some(caps) = re.captures(line) {
            meta.insert(
                caps[1].to_string(),
                caps[2].replace("''", "'"),
            );
        }
    }
    meta
}
