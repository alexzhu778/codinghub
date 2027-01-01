//! Roster rendering (port of `initializer/src/render.mjs`, 175 lines):
//! `rosterMd`, `parseRosterText`, `sanitizeTableCell` /
//! `sanitizeSingleLine`, and the `DEFAULT_WRITE` role templates.
//!
//! The shared parse kernel lives in [`crate::roster`]; this module keeps
//! the JS `render.mjs` entry points (and their exact option sets) so call
//! sites port 1:1.

use crate::roster::{
    ParseRosterOptions, RoleDef, RosterMember, SeatEnv, SubcliConfig, SubcliRow,
    default_subcli_config, derive_verifier_mode, is_local_seat, normalize_seat_runtime,
    parse_roster_content, render_seat_env_section,
};
use std::path::PathBuf;

/// JS `sanitizeTableCell(value)`: collapse CR/LF runs to one space,
/// replace ASCII `|` with fullwidth `｜`, then trim. Legitimate values
/// (no newlines, pipes, or surrounding space) pass through unchanged.
pub fn sanitize_table_cell(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_run = false;
    for c in value.chars() {
        if c == '\r' || c == '\n' {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else if c == '|' {
            in_run = false;
            out.push('｜');
        } else {
            in_run = false;
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// JS `sanitizeSingleLine` (alias of `sanitizeTableCell`).
pub fn sanitize_single_line(value: &str) -> String {
    sanitize_table_cell(value)
}

fn sanitize_opt(value: &Option<String>) -> String {
    sanitize_table_cell(value.as_deref().unwrap_or(""))
}

/// JS `DEFAULT_WRITE` for a position (`None` for unknown positions).
pub fn default_write(position: &str) -> Option<&'static [&'static str]> {
    match position {
        "leader" => Some(&[
            "ledger/",
            "work/stages/*/contract.md",
            "work/status/<名字>.md",
            "work/coordination/*-{reply,query}.md",
            "work/handoffs/<名字>/",
        ]),
        "architect" => Some(&[
            "work/architecture/",
            "ledger/decisions.md（仅受锁追加/补勘误）",
            "work/status/<名字>.md",
            "work/coordination/*-{request,response,notify}.md",
            "work/handoffs/<名字>/",
        ]),
        "supervisor" => Some(&[
            "work/stages/*/execution*.md",
            "work/stages/*/submission*.md",
            "work/status/<名字>.md",
            "work/coordination/*-{request,response,notify}.md",
            "work/handoffs/<名字>/",
        ]),
        "verifier" => Some(&[
            "work/status/<名字>.md",
            "work/verification/",
            "work/coordination/*-{request,response,notify}.md",
            "work/handoffs/<名字>/",
        ]),
        _ => None,
    }
}

fn positive_int_or(value: Option<u32>, fallback: u32) -> u32 {
    match value {
        Some(v) if v > 0 => v,
        _ => fallback,
    }
}

fn format_worktree_seed(cfg: Option<&SubcliConfig>) -> String {
    let Some(cfg) = cfg else {
        return "worktree_seed:".to_string();
    };
    if cfg.worktree_seed.is_empty() {
        return "worktree_seed:".to_string();
    }
    let items: Vec<String> = cfg
        .worktree_seed
        .iter()
        .filter(|s| (s.mode == "link" || s.mode == "copy") && !s.path.is_empty())
        .map(|s| format!("{} {}", s.mode, sanitize_single_line(&s.path)))
        .collect();
    if items.is_empty() {
        "worktree_seed:".to_string()
    } else {
        format!("worktree_seed: {}", items.join(" · "))
    }
}

/// Options for [`roster_md`] (JS `opts` of `rosterMd`). Defaults follow
/// JS: `full_access` defaults to `true` (`opts.fullAccess !== false`).
#[derive(Debug, Clone)]
pub struct RosterRenderOptions {
    /// `fullAccess` (default `true`).
    pub full_access: bool,
    /// Explicit `verifierMode`; derived from members when invalid/absent.
    pub verifier_mode: Option<String>,
    /// Force the 运行归属 column.
    pub include_runtime_column: bool,
    /// `subcliConfig` object; numeric fields fall back per-field like JS.
    pub subcli_config: Option<SubcliConfig>,
    /// `## subcli` rows.
    pub subclis: Vec<SubcliRow>,
    /// `## 席位环境` rows (rendered only when non-empty after filtering).
    pub seat_envs: Vec<SeatEnv>,
    /// Home dir for seat-env `~` compression.
    pub home_dir: Option<PathBuf>,
}

impl Default for RosterRenderOptions {
    fn default() -> Self {
        Self {
            full_access: true,
            verifier_mode: None,
            include_runtime_column: false,
            subcli_config: None,
            subclis: Vec::new(),
            seat_envs: Vec::new(),
            home_dir: None,
        }
    }
}

/// JS `rosterMd(mode, members, roleDefs, opts)` — byte-identical output
/// for the same inputs (member fields are read through the JS
/// `value || fallback` lens: empty/`None` falls back).
pub fn roster_md(
    mode: Option<&str>,
    members: &[RosterMember],
    role_defs: &[RoleDef],
    opts: &RosterRenderOptions,
) -> String {
    let eff_mode = match mode {
        Some(m) if !m.is_empty() => m.to_uppercase(),
        _ => "M".to_string(),
    };
    let legacy_s = eff_mode == "S";
    let full_access = opts.full_access;
    let verifier_mode = derive_verifier_mode(members, opts.verifier_mode.as_deref());
    let include_runtime_col =
        opts.include_runtime_column || members.iter().any(|m| !is_local_seat(m));

    let mut rows: Vec<String> = if include_runtime_col {
        vec![
            "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |"
                .to_string(),
            "|---|---|---|---|---|---|---|---|---|---|".to_string(),
            "| human | human | — | — | — | — | — | — | — | 决策者 |".to_string(),
        ]
    } else {
        vec![
            "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |".to_string(),
            "|---|---|---|---|---|---|---|---|---|".to_string(),
            "| human | human | — | — | — | — | — | — | 决策者 |".to_string(),
        ]
    };
    for m in members {
        let name_raw = if !m.name.is_empty() { &m.name } else { &m.role };
        let position_raw = if !m.position.is_empty() {
            &m.position
        } else {
            &m.role
        };
        let name = sanitize_table_cell(name_raw);
        let position = sanitize_table_cell(position_raw);
        let note = sanitize_table_cell(if legacy_s {
            "S 模式唯一执行者"
        } else {
            &m.note
        });
        let status_raw = m.status.as_deref().unwrap_or("");
        let st = sanitize_table_cell(if !status_raw.trim().is_empty() {
            status_raw.trim()
        } else {
            "🟢"
        });
        let or_dash = |v: &Option<String>| -> String {
            match v {
                Some(s) if !s.is_empty() => sanitize_table_cell(s),
                _ => sanitize_table_cell("—"),
            }
        };
        if include_runtime_col {
            let rt = sanitize_table_cell(&normalize_seat_runtime(&m.runtime));
            rows.push(format!(
                "| {name} | {position} | {} | {} | {} | {} | {} | {rt} | {st} | {note} |",
                sanitize_opt(&m.engine),
                or_dash(&m.hc_term),
                or_dash(&m.native_id),
                or_dash(&m.home),
                or_dash(&m.space),
            ));
        } else {
            rows.push(format!(
                "| {name} | {position} | {} | {} | {} | {} | {} | {st} | {note} |",
                sanitize_opt(&m.engine),
                or_dash(&m.hc_term),
                or_dash(&m.native_id),
                or_dash(&m.home),
                or_dash(&m.space),
            ));
        }
    }

    let mut defs = String::new();
    if !legacy_s {
        let mut blocks: Vec<String> = Vec::new();
        for m in members {
            let m_name: &str = if !m.name.is_empty() { &m.name } else { &m.role };
            let m_pos: &str = if !m.position.is_empty() {
                &m.position
            } else {
                &m.role
            };
            let canonical_seat = m_name == m_pos;
            let def: Option<&RoleDef> = role_defs
                .iter()
                .find(|x| x.role == m_name)
                .or_else(|| {
                    if canonical_seat {
                        role_defs.iter().find(|x| x.role == m_pos)
                    } else {
                        None
                    }
                });
            let safe_name = sanitize_single_line(m_name);
            let mut base_write: Vec<String> = match def {
                Some(d) => d.write.clone(),
                None => default_write(m_pos)
                    .or_else(|| default_write(m_name))
                    .map(|list| list.iter().map(|s| s.to_string()).collect())
                    .unwrap_or_default(),
            };
            for w in base_write.iter_mut() {
                *w = w.replace("<名字>", &safe_name);
            }
            if ((verifier_mode == "leader" && m_pos == "leader")
                || (verifier_mode == "architect" && m_pos == "architect"))
                && !base_write.iter().any(|w| w == "work/verification/") {
                    base_write.push("work/verification/".to_string());
                }
            let write = sanitize_single_line(&base_write.join(" · "));
            let model = def.map(|d| d.model.as_str()).unwrap_or("");
            blocks.push(format!(
                "### {safe_name}\n- model: {}\n- write: {write}\n",
                sanitize_single_line(model)
            ));
        }
        defs = format!(
            "\n## 角色定义（写权限 / 模型档位；地址只在上方成员表，此处不放地址）\n\n{}",
            blocks.join("\n")
        );
    }

    let def_cfg = default_subcli_config();
    let cfg: Option<&SubcliConfig> = opts.subcli_config.as_ref();
    let max_running = positive_int_or(
        cfg.map(|c| c.max_running),
        def_cfg.max_running,
    );
    let timeout_minutes = positive_int_or(
        cfg.map(|c| c.timeout_minutes),
        def_cfg.timeout_minutes,
    );
    let stall_minutes = positive_int_or(
        cfg.map(|c| c.stall_minutes),
        def_cfg.stall_minutes,
    );
    let max_attempts = positive_int_or(
        cfg.map(|c| c.max_attempts),
        def_cfg.max_attempts,
    );
    let max_write = positive_int_or(cfg.map(|c| c.max_write), def_cfg.max_write);
    let gc_days = positive_int_or(cfg.map(|c| c.gc_days), def_cfg.gc_days);
    let seed_line = format_worktree_seed(cfg);
    let setup_line = match cfg.and_then(|c| c.worktree_setup.as_ref()) {
        Some(v) if !v.trim().is_empty() => {
            format!("worktree_setup: {}\n", sanitize_single_line(v))
        }
        _ => String::new(),
    };
    let teardown_line = match cfg.and_then(|c| c.worktree_teardown.as_ref()) {
        Some(v) if !v.trim().is_empty() => {
            format!("worktree_teardown: {}\n", sanitize_single_line(v))
        }
        _ => String::new(),
    };

    let mut subcli_rows: Vec<String> = vec![
        crate::roster::SUBCLI_TABLE_HEADER.to_string(),
        crate::roster::SUBCLI_TABLE_SEP.to_string(),
    ];
    for s in &opts.subclis {
        if s.name.is_empty() {
            continue;
        }
        let st = sanitize_table_cell(if !s.status.trim().is_empty() {
            s.status.trim()
        } else {
            "🟢"
        });
        subcli_rows.push(format!(
            "| {} | {} | {} | {} | {} | {} | {st} | {} |",
            sanitize_table_cell(&s.name),
            sanitize_table_cell(&s.parent_name),
            sanitize_table_cell(if s.parent_term.is_empty() {
                "—"
            } else {
                &s.parent_term
            }),
            sanitize_table_cell(&s.cli),
            sanitize_table_cell(&s.model),
            sanitize_table_cell(&s.effort),
            sanitize_table_cell(&s.note),
        ));
    }
    let subcli_sec = format!(
        "\n## subcli\n\nmax_running: {max_running}\ntimeout_minutes: {timeout_minutes}\nstall_minutes: {stall_minutes}\nmax_attempts: {max_attempts}\nmax_write: {max_write}\ngc_days: {gc_days}\n{seed_line}\n{setup_line}{teardown_line}\n{}\n",
        subcli_rows.join("\n")
    );

    // Optional `## 席位环境` passthrough (JS T449): only when explicitly
    // provided and non-empty after filtering to active non-human members.
    let seat_env_sec = if opts.seat_envs.is_empty() {
        String::new()
    } else {
        let mut active: Vec<String> = Vec::new();
        for m in members {
            let n_raw = if !m.name.is_empty() { &m.name } else { &m.role };
            let n = n_raw.trim();
            if !n.is_empty() && n != "human" && !active.iter().any(|a| a == n) {
                active.push(n.to_string());
            }
        }
        let kept: Vec<SeatEnv> = opts
            .seat_envs
            .iter()
            .filter(|s| active.iter().any(|a| a == s.name.trim()))
            .cloned()
            .collect();
        render_seat_env_section(
            &kept,
            &crate::roster::SeatEnvRenderOptions {
                home_dir: opts.home_dir.clone(),
                eol: "\n".to_string(),
            },
        )
    };

    let header: String = if legacy_s {
        "# roster（唯一配置文件 · 花名册 · 模式开关 · hc 终端地址簿 · 角色定义）\n\n> initializer 初始化时写入（选定 S/M 并锁定各成员 hc 终端名；原生会话 id 由 initializer 反查回填，专职 T020 watchdog 的 resume 映射）。\n> 模式切换自**下一个立项的阶段**生效；`work/stages/` 零搬迁，仅 submission/coordination/status 启停。\n> 传话桥路由依据（v3：投递走 hc 终端名）；事实校验用 `env -i HOME=\"$HOME\" PATH=\"$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin\" hc ls`（亦可用 `codinghub hc ls`）。\n\n".to_string()
    } else {
        "# roster（唯一配置文件 · 花名册 · hc 终端地址簿 · 角色定义）\n\n> initializer 初始化时写入（统一席位架构并锁定各成员 hc 终端名；原生会话 id 由 initializer 反查回填，专职 T020 watchdog 的 resume 映射）。\n> 统一席位编排：增减 supervisor/verifier 自下一个立项的阶段生效；`work/stages/` 零搬迁，仅 submission/coordination/status 启停。\n> 传话桥路由依据（v3：投递走 hc 终端名）；事实校验用 `env -i HOME=\"$HOME\" PATH=\"$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin\" hc ls`（亦可用 `codinghub hc ls`）。\n\n".to_string()
    };
    let verifier_part = if legacy_s {
        String::new()
    } else {
        format!("\nverifier_mode: {verifier_mode}")
    };
    let mut out = format!(
        "{header}## 模式\n\nmode: {eff_mode}\nfull_access: {full_access}{verifier_part}\n\n## 成员\n\n{}\n{defs}{subcli_sec}",
        rows.join("\n")
    );
    if !seat_env_sec.is_empty() {
        out.push('\n');
        out.push_str(&seat_env_sec);
    }
    out
}

/// JS `parseRosterText(text)` (render.mjs): no human, engine required,
/// default mode absent, paren stripping, role-defs included.
pub fn parse_roster_text(text: &str) -> crate::roster::Roster {
    parse_roster_content(text, &ParseRosterOptions::for_render_text())
}
