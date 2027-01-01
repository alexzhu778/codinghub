//! Result card (`card.md`, <= 1200 chars) and full result (`result.md`)
//! generation. Ported from `scripts/subcli/card.mjs`; both outputs are
//! passed through the secret redactor before hitting disk.

use crate::jobs::{JobPaths, write_file_atomic};
use crate::redact::redact_secrets;
use codinghub_rpc_types::subcli::SubcliJobMeta;
use std::path::Path;

/// Maximum card length in chars (JS counts UTF-16 units; chars here).
pub const CARD_MAX_CHARS: usize = 1200;
/// Maximum conclusion length in chars.
pub const CONCLUSION_MAX_CHARS: usize = 400;

fn opt_str(value: &Option<Option<String>>) -> Option<&str> {
    value.as_ref().and_then(|inner| inner.as_deref())
}

fn sanitize_single_line(text: &str) -> String {
    let joined: String = text
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if max_chars == 0 {
        return String::new();
    }
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let taken: String = text.chars().take(max_chars - 1).collect();
    format!("{taken}…")
}

fn parse_iso_secs(value: &str) -> Option<i64> {
    crate::jobs::parse_timestamp_ms(value).map(|ms| ms / 1000)
}

fn format_duration(meta: &SubcliJobMeta) -> String {
    let start = opt_str(&meta.started_at).and_then(parse_iso_secs);
    let end = opt_str(&meta.ended_at)
        .and_then(parse_iso_secs)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let diff_sec = match start {
        Some(s) if end >= s => end - s,
        _ => 0,
    };
    format!("{}m{}s", diff_sec / 60, diff_sec % 60)
}

fn extract_first_paragraph(final_text: &str, error_message: Option<&str>, reason: &str) -> String {
    let raw = final_text.trim();
    if !raw.is_empty() {
        // C1410 #12: split on blank lines including space/tab-only
        // and CRLF lines (`\r?\n[ \t]*\r?\n`), take the first chunk.
        let first_chunk = raw
            .lines()
            .take_while(|line| !line.trim_matches([' ', '\t', '\r']).is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut para = sanitize_single_line(&first_chunk);
        if para.is_empty() {
            para = sanitize_single_line(raw);
        }
        return truncate_text(&para, CONCLUSION_MAX_CHARS);
    }
    if let Some(err) = error_message {
        let cleaned = sanitize_single_line(err);
        if !cleaned.is_empty() {
            return truncate_text(&cleaned, CONCLUSION_MAX_CHARS);
        }
    }
    truncate_text(
        &sanitize_single_line(if reason.is_empty() {
            "无正文输出"
        } else {
            reason
        }),
        CONCLUSION_MAX_CHARS,
    )
}

fn build_changes_line(meta: &SubcliJobMeta) -> String {
    if meta.role.as_str() != "write" {
        return "改动：无（只读角色）".to_string();
    }
    let branch = opt_str(&meta.branch)
        .map(str::to_string)
        .unwrap_or_else(|| format!("subcli/{}", meta.job));
    let base7 = opt_str(&meta.base_sha)
        .map(|s| s.chars().take(7).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let stat_text = sanitize_single_line(&meta.diff_stat);
    let stat_text = if stat_text.is_empty() {
        "无文件改动".to_string()
    } else {
        stat_text
    };
    let mut parts = vec![format!("分支 {branch}（基于 {base7}）"), stat_text];
    if !meta.out_of_scope_files.is_empty() {
        parts.push(format!("越界 ⚠ {}", meta.out_of_scope_files.join(", ")));
    }
    if meta.dirty_base {
        parts.push("⚠ 主树有未提交改动，worktree 基于 HEAD".to_string());
    }
    format!("改动：{}", parts.join("；"))
}

fn build_verify_line(meta: &SubcliJobMeta) -> String {
    if meta.verify_results.is_empty() {
        return "验收（复跑）：无".to_string();
    }
    let items: Vec<String> = meta
        .verify_results
        .iter()
        .map(|r| format!("{} → exit {}", sanitize_single_line(&r.cmd), r.exit_code))
        .collect();
    format!("验收（复跑）：{}", items.join("；"))
}

fn build_next_step_line(meta: &SubcliJobMeta, project_root: &Path, subcli_path: &str) -> String {
    let status = if meta.status.is_empty() {
        "failed"
    } else {
        &meta.status
    };
    let job = &meta.job;
    let attempts = meta.attempts;
    // C1410 #12: cards use the installed `codinghub subcli`
    // command surface, never a relative `scripts/subcli.mjs` path.
    let _ = subcli_path;
    let cmd_base = "codinghub subcli".to_string();
    let root_arg = format!("--project-root \"{}\"", project_root.display());
    let is_write = meta.role.as_str() == "write";
    match status {
        "done" => {
            if is_write {
                format!(
                    "下一步：{cmd_base} merge {job} {root_arg} 或 {cmd_base} discard {job} {root_arg}"
                )
            } else {
                format!("下一步：无需合并；查看 {cmd_base} status {job} {root_arg}")
            }
        }
        "needs_context" => {
            if is_write {
                format!(
                    "下一步：{cmd_base} resume {job} --message \"<答复>\" {root_arg} 或 {cmd_base} discard {job} {root_arg}"
                )
            } else {
                format!("下一步：{cmd_base} resume {job} --message \"<答复>\" {root_arg}")
            }
        }
        "quota_exhausted" => {
            if is_write {
                format!(
                    "下一步：额度已耗尽；{cmd_base} discard {job} {root_arg} 或 {cmd_base} merge {job} --force {root_arg}"
                )
            } else {
                "下一步：额度已耗尽，请更换模型/配额后重新派发".to_string()
            }
        }
        "cancelled" => {
            if is_write {
                format!("下一步：任务已取消；{cmd_base} discard {job} {root_arg}")
            } else {
                "下一步：任务已取消".to_string()
            }
        }
        _ => {
            let hint = format!("已自动尝试 {attempts} 次；按 skill，改用原生子代理或拆小任务。");
            if is_write {
                format!(
                    "下一步：{hint}{cmd_base} discard {job} {root_arg}（或 {cmd_base} merge {job} --force {root_arg} / {cmd_base} resume {job} --message \"<指示>\" {root_arg}）"
                )
            } else {
                format!("下一步：{hint}{cmd_base} resume {job} --message \"<指示>\" {root_arg}")
            }
        }
    }
}

/// Formats the <=1200-char result card.
pub fn format_card_markdown(
    meta: &SubcliJobMeta,
    project_root: &Path,
    final_text: &str,
    subcli_script_path: &str,
) -> String {
    let status = if meta.status.is_empty() {
        "failed"
    } else {
        &meta.status
    };
    let reason = opt_str(&meta.reason).unwrap_or(status);
    let effort_part = if meta.effort.is_empty() {
        String::new()
    } else {
        format!(" {}", meta.effort)
    };
    let duration = format_duration(meta);
    let attempts = meta.attempts;
    let max_attempts = if meta.max_attempts == 0 {
        1
    } else {
        meta.max_attempts
    };
    let header_line = format!(
        "[from: {}] [SUBCLI_DONE {}] 状态={}（原因 {}）｜角色={}｜{} {}{}｜用时 {}｜尝试 {}/{}",
        meta.subcli,
        meta.job,
        status,
        reason,
        meta.role.as_str(),
        meta.cli,
        meta.model,
        effort_part,
        duration,
        attempts,
        max_attempts
    );
    let task_line = format!("任务：{}", sanitize_single_line(&meta.title));
    let changes_line = build_changes_line(meta);
    let verify_line = build_verify_line(meta);
    let next_line = build_next_step_line(meta, project_root, subcli_script_path);
    let footer_line = format!(
        "全文：work/subcli/jobs/{}/result.md ｜ 日志：work/subcli/jobs/{}/pane.log",
        meta.job, meta.job
    );
    let mut conclusion = extract_first_paragraph(final_text, opt_str(&meta.error_message), reason);
    let assemble = |c: &str, ch_line: &str, v_line: &str| -> String {
        [
            header_line.clone(),
            task_line.clone(),
            format!("结论：{c}"),
            ch_line.to_string(),
            v_line.to_string(),
            next_line.clone(),
            footer_line.clone(),
        ]
        .join("\n")
    };
    let max_body = CARD_MAX_CHARS.saturating_sub(1);
    let char_len = |s: &str| s.chars().count();
    let mut card = assemble(&conclusion, &changes_line, &verify_line);
    if char_len(&card) > max_body {
        let fixed_len = char_len(&assemble("", &changes_line, &verify_line));
        let budget = max_body.saturating_sub(fixed_len);
        conclusion = truncate_text(&conclusion, CONCLUSION_MAX_CHARS.min(budget));
        card = assemble(&conclusion, &changes_line, &verify_line);
    }
    if char_len(&card) > max_body {
        let base_without_var = char_len(&assemble(&conclusion, "", ""));
        let remaining = max_body.saturating_sub(base_without_var);
        let v_budget = remaining / 2;
        let ch_budget = remaining - v_budget;
        let v_line = if char_len(&verify_line) > v_budget {
            truncate_text(&verify_line, v_budget.max(10))
        } else {
            verify_line.clone()
        };
        let ch_line = if char_len(&changes_line) > ch_budget {
            truncate_text(&changes_line, ch_budget.max(10))
        } else {
            changes_line.clone()
        };
        card = assemble(&conclusion, &ch_line, &v_line);
    }
    if char_len(&card) > max_body {
        let overflow = char_len(&card) - max_body;
        let trimmed_v = truncate_text(
            &verify_line,
            char_len(&verify_line).saturating_sub(overflow).max(8),
        );
        card = assemble(&conclusion, &changes_line, &trimmed_v);
    }
    format!("{}\n", redact_secrets(&card))
}

/// Formats the full `result.md` document.
pub fn format_result_markdown(
    meta: &SubcliJobMeta,
    final_text: &str,
    verify_log_text: &str,
) -> String {
    let usage = &meta.usage;
    let cost = usage.cost.as_f64().unwrap_or(0.0);
    let cost_text = if cost.fract() == 0.0 && cost.abs() < 9.007_199_254_740_992e15 {
        format!("{}", cost as i64)
    } else {
        format!("{cost}")
    };
    let mut lines: Vec<String> = vec![
        format!("# subcli 任务结果：{}", meta.job),
        String::new(),
        "## 基本信息".to_string(),
        format!("- **任务号**：`{}`", meta.job),
        format!(
            "- **subcli**：`{}`（父级：`{}`）",
            meta.subcli, meta.parent_name
        ),
        format!(
            "- **CLI / 模型 / 思考**：`{}` / `{}` / `{}`",
            meta.cli,
            meta.model,
            if meta.effort.is_empty() {
                "default"
            } else {
                &meta.effort
            }
        ),
        format!("- **角色**：`{}`", meta.role.as_str()),
        format!("- **标题**：{}", meta.title),
        format!(
            "- **状态**：`{}`（原因：`{}`）",
            meta.status,
            opt_str(&meta.reason).unwrap_or("")
        ),
        format!("- **尝试次数**：{} / {}", meta.attempts, meta.max_attempts),
        format!(
            "- **用时**：{}（{} → {}）",
            format_duration(meta),
            opt_str(&meta.started_at).unwrap_or("—"),
            opt_str(&meta.ended_at).unwrap_or("—")
        ),
        format!(
            "- **sessionId**：`{}`",
            opt_str(&meta.session_id).unwrap_or("—")
        ),
        String::new(),
        "## 用量统计".to_string(),
        format!(
            "- input={}, output={}, cacheRead={}, cacheWrite={}, reasoning={}, totalTokens={}, cost={}",
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write,
            usage.reasoning,
            usage.total_tokens,
            cost_text
        ),
        String::new(),
    ];
    if meta.role.as_str() == "write" {
        lines.push("## 改动与范围核对".to_string());
        lines.push(format!(
            "- **分支**：`{}`（baseSha: `{}`）",
            opt_str(&meta.branch).unwrap_or(""),
            opt_str(&meta.base_sha).unwrap_or("")
        ));
        lines.push(format!(
            "- **worktree**：`{}`",
            opt_str(&meta.worktree).unwrap_or("")
        ));
        lines.push(format!(
            "- **dirtyBase**：{}",
            if meta.dirty_base {
                "是（⚠ 主树有未提交改动，worktree 基于 HEAD）"
            } else {
                "否"
            }
        ));
        lines.push(format!(
            "- **diffStat**：{}",
            if meta.diff_stat.is_empty() {
                "无文件改动"
            } else {
                &meta.diff_stat
            }
        ));
        lines.push(format!("- **改动文件（{}）**：", meta.changed_files.len()));
        if meta.changed_files.is_empty() {
            lines.push("  - （无）".to_string());
        } else {
            for f in &meta.changed_files {
                lines.push(format!("  - `{f}`"));
            }
        }
        lines.push(format!(
            "- **越界文件（{}）**：",
            meta.out_of_scope_files.len()
        ));
        if meta.out_of_scope_files.is_empty() {
            lines.push("  - （无）".to_string());
        } else {
            for f in &meta.out_of_scope_files {
                lines.push(format!("  - ⚠ `{f}`"));
            }
        }
        lines.push(String::new());
    }
    lines.push("## 验收命令（复跑）".to_string());
    if meta.verify_results.is_empty() {
        lines.push("- （无）".to_string());
        lines.push(String::new());
    } else {
        for r in &meta.verify_results {
            lines.push(format!(
                "- `{}` → exit `{}`{} ({}ms)",
                r.cmd,
                r.exit_code,
                if r.timed_out { " (timeout)" } else { "" },
                r.duration_ms
            ));
        }
        lines.push(String::new());
        if !verify_log_text.trim().is_empty() {
            lines.push("### 验收输出明细".to_string());
            lines.push("```text".to_string());
            lines.push(verify_log_text.trim_end().to_string());
            lines.push("```".to_string());
            lines.push(String::new());
        }
    }
    if let Some(err) = opt_str(&meta.error_message) {
        lines.push("## 错误信息".to_string());
        lines.push("```text".to_string());
        lines.push(err.to_string());
        lines.push("```".to_string());
        lines.push(String::new());
    }
    lines.push("## 最终回答全文".to_string());
    lines.push(String::new());
    lines.push(if final_text.trim().is_empty() {
        "（无最终回答输出）".to_string()
    } else {
        final_text.trim().to_string()
    });
    lines.push(String::new());
    redact_secrets(&lines.join("\n"))
}

/// Writes `result.md` and `card.md` for a job (redacted, atomic).
pub fn write_job_outputs(
    paths: &JobPaths,
    meta: &SubcliJobMeta,
    final_text: &str,
    verify_log_text: &str,
    project_root: &Path,
    subcli_script_path: &str,
) -> crate::error::SubcliResult<(String, String)> {
    let result_text = redact_secrets(&format_result_markdown(meta, final_text, verify_log_text));
    let card_text = redact_secrets(&format_card_markdown(
        meta,
        project_root,
        final_text,
        subcli_script_path,
    ));
    write_file_atomic(&paths.result, &result_text)?;
    write_file_atomic(&paths.card, &card_text)?;
    Ok((result_text, card_text))
}
