//! Atomic 3-table roster cutover for Stage 206-S1 blue-green rotation.
//!
//! Atomically updates `## 成员`, `## subcli` (`父级终端`), and `## 席位环境`
//! in a single temp file + `sync_all()` + `fs::rename` write.

use crate::path_util::homedir_with_env;
use crate::roster::{
    ParseRosterOptions, SeatEnv, SectionKind, atomic_tmp_path, build_member_col_map,
    build_subcli_col_map, cell_at, detect_heading_section, engine_safe, h2_heading_text,
    is_h2_with_prefix, is_separator_row, merge_seat_env_in_memory, native_id_safe,
    parse_roster_content_with_env, split_pipe_cells, strip_html_comments_by_line,
};
use crate::test_guard::assert_writable_root_with_env;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

fn atomic_write_synced(target: &Path, content: &str) -> Result<(), String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let base = target.file_name().and_then(|s| s.to_str()).unwrap_or("roster.md");
    let tmp = atomic_tmp_path(parent, base);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Parameters for atomic 3-table blue-green roster cutover (Stage 206-S1).
#[derive(Debug, Clone, Default)]
pub struct RosterCutoverParams {
    pub role: String,
    pub old_term: String,
    pub new_term: String,
    pub new_native_id: String,
    pub engine: Option<String>,
    pub seat_env: Option<SeatEnv>,
    pub home_dir: Option<PathBuf>,
}

/// Result of [`commit_roster_cutover_with_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterCutoverResult {
    pub ok: bool,
    pub matched_member: bool,
    pub updated_subcli_rows: usize,
    pub updated_seat_env: bool,
    pub error: Option<String>,
}

/// Thin shell delegating to [`commit_roster_cutover_with_env`].
pub fn commit_roster_cutover(
    root: &Path,
    params: &RosterCutoverParams,
) -> anyhow::Result<RosterCutoverResult> {
    commit_roster_cutover_with_env(root, params, &crate::test_guard::process_env())
}

/// Atomically updates `## 成员` (`hc终端` + `原生会话id` + optional `引擎`),
/// `## subcli` (`父级终端`), and `## 席位环境` in a single temp+`sync_all`+rename.
pub fn commit_roster_cutover_with_env(
    root: &Path,
    params: &RosterCutoverParams,
    env: &HashMap<String, String>,
) -> anyhow::Result<RosterCutoverResult> {
    assert_writable_root_with_env(root, "roster.cutover", env).map_err(anyhow::Error::msg)?;
    let fail = |error: String| RosterCutoverResult {
        ok: false, matched_member: false, updated_subcli_rows: 0, updated_seat_env: false,
        error: Some(error),
    };
    let role = params.role.trim();
    if role.is_empty() || role == "human" {
        return Ok(fail(format!("非法成员名: {}", params.role)));
    }
    let new_term = params.new_term.trim();
    if new_term.is_empty() || new_term.contains('|') || new_term.contains('\r') || new_term.contains('\n') {
        return Ok(fail(format!("非法新终端名: {}", params.new_term)));
    }
    let new_id = params.new_native_id.trim();
    if !native_id_safe(new_id) {
        return Ok(fail(format!("非法会话 id: {new_id}")));
    }
    if let Some(eng) = params.engine.as_deref()
        && !engine_safe(eng)
    {
        return Ok(fail(format!("非法引擎: {eng}")));
    }
    let rp = root.join("ledger").join("roster.md");
    let before = match std::fs::read_to_string(&rp) {
        Ok(v) => v,
        Err(e) => return Ok(fail(e.to_string())),
    };
    let eol = if before.contains("\r\n") { "\r\n" } else { "\n" };
    let (raw_lines, eff_lines) = strip_html_comments_by_line(&before);
    let has_members_h2 = eff_lines.iter().any(|l| is_h2_with_prefix(l.trim(), "成员"));
    let (mut section, mut at_top) = (SectionKind::Other, true);
    let (mut member_col, mut subcli_col) = (None, None);
    let (mut matched_member, mut updated_subcli_rows) = (false, 0usize);
    let mut out_lines: Vec<String> = Vec::with_capacity(raw_lines.len());

    for (idx, line) in raw_lines.iter().enumerate() {
        let trimmed = eff_lines[idx].trim();
        if trimmed.is_empty() {
            out_lines.push(line.clone());
            continue;
        }
        if let Some(h) = h2_heading_text(trimmed) {
            section = detect_heading_section(&h);
            at_top = false;
            if section == SectionKind::Members { member_col = None; }
            else if section == SectionKind::Subcli { subcli_col = None; }
            out_lines.push(line.clone());
            continue;
        }
        if section == SectionKind::Subcli && trimmed.starts_with('|') {
            let cells = split_pipe_cells(trimmed);
            if !is_separator_row(&cells) {
                if subcli_col.is_none() {
                    if cells.iter().any(|c| c == "名字" || c == "父级名字") {
                        subcli_col = Some(build_subcli_col_map(&cells));
                    }
                } else if let Some(col) = subcli_col
                    && let (Some(pn), Some(pt)) = (col.parent_name, col.parent_term)
                    && cell_at(&cells, pn) == role
                {
                    let mut parts: Vec<String> = line.split('|').map(str::to_string).collect();
                    if 1 + pt + 1 < parts.len() {
                        parts[1 + pt] = format!(" {new_term} ");
                        updated_subcli_rows += 1;
                        out_lines.push(parts.join("|"));
                        continue;
                    }
                }
            }
            out_lines.push(line.clone());
            continue;
        }
        let allow_member = if has_members_h2 { section == SectionKind::Members } else { at_top || section == SectionKind::Mode };
        if allow_member && trimmed.starts_with('|') {
            let cells = split_pipe_cells(trimmed);
            if !is_separator_row(&cells) {
                if member_col.is_none() {
                    if cell_at(&cells, 0) == "名字" || cell_at(&cells, 0) == "职位"
                        || ((cells.iter().any(|c| c == "名字") || cells.iter().any(|c| c == "职位"))
                            && cells.iter().any(|c| c == "引擎"))
                    {
                        member_col = Some(build_member_col_map(&cells));
                    }
                } else if !matched_member
                    && let Some(col) = member_col
                    && let Some(key_idx) = col.name.or(col.position)
                    && cell_at(&cells, key_idx) == role
                {
                    let mut parts: Vec<String> = line.split('|').map(str::to_string).collect();
                    let mut touched = false;
                    for (ci, val) in [
                        (col.hc_term, Some(new_term)),
                        (col.native_id, Some(new_id)),
                        (col.engine, params.engine.as_deref()),
                    ] {
                        if let (Some(c), Some(v)) = (ci, val) && 1 + c + 1 < parts.len() {
                            parts[1 + c] = format!(" {v} ");
                            touched = true;
                        }
                    }
                    if touched {
                        matched_member = true;
                        out_lines.push(parts.join("|"));
                        continue;
                    }
                }
            }
        }
        out_lines.push(line.clone());
    }
    if !matched_member {
        return Ok(fail(format!("未找到非注释 {role} 行")));
    }
    let mid = out_lines.join(eol);
    let home_dir = params.home_dir.clone().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| homedir_with_env(env));
    let mut updated_seat_env = false;
    let has_seat_env_payload = params.seat_env.as_ref().is_some_and(|se| {
        se.account_home.as_deref().is_some_and(|s| !s.trim().is_empty())
            || se.instance_dir.as_deref().is_some_and(|s| !s.trim().is_empty())
    });
    let final_text = if has_seat_env_payload {
        let mut entry = params.seat_env.clone().unwrap();
        entry.name = role.to_string();
        entry.native_id = new_id.to_string();
        if let Some(eng) = &params.engine { entry.engine = eng.clone(); }
        let (after, _) = merge_seat_env_in_memory(&mid, &[entry], &home_dir, eol, env);
        updated_seat_env = after != mid;
        after
    } else {
        let parsed = parse_roster_content_with_env(
            &mid,
            &ParseRosterOptions { include_human: true, home_dir: Some(home_dir.clone()), ..Default::default() },
            env,
        );
        let cur_has_payload = parsed.seat_envs.iter().find(|s| s.name == role).is_some_and(|s| {
            s.account_home.as_deref().is_some_and(|v| !v.trim().is_empty())
                || s.instance_dir.as_deref().is_some_and(|v| !v.trim().is_empty())
        });
        if cur_has_payload && let Some(mut cur) = parsed.seat_envs.into_iter().find(|s| s.name == role) {
            cur.native_id = new_id.to_string();
            if let Some(eng) = &params.engine { cur.engine = eng.clone(); }
            let (after, _) = merge_seat_env_in_memory(&mid, &[cur], &home_dir, eol, env);
            updated_seat_env = after != mid;
            after
        } else {
            mid
        }
    };
    if let Err(e) = atomic_write_synced(&rp, &final_text) {
        return Ok(fail(e));
    }
    Ok(RosterCutoverResult { ok: true, matched_member: true, updated_subcli_rows, updated_seat_env, error: None })
}
