//! System-prompt hot-reload + multi-code combo engine — faithful port
//! of `scripts/system-prompts.mjs` (796 lines, D-118 / C1135).
//!
//! Path priority: `$CODINGHUB_SYSTEM_PROMPTS_FILE` (non-empty) ->
//! `${XDG_CONFIG_HOME:-$HOME/.config}/codinghub/system-prompts.md`.
//! Per-entry fault isolation: a section that is syntactically broken,
//! uses undeclared placeholders, drops a required placeholder, trips a
//! spec guard, or exceeds its length cap falls back to the built-in
//! default text for that code only and records an issue; every other
//! entry keeps working. All 31 built-in specs below are verbatim from
//! the JS registry (zero external entries).

use crate::path_util::{js_len, now_ms};
use codinghub_rpc_types::CoreRpcError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// JS `SYSTEM_PROMPTS_ENV_VAR`.
pub const SYSTEM_PROMPTS_ENV_VAR: &str = "CODINGHUB_SYSTEM_PROMPTS_FILE";
/// JS `SYSTEM_PROMPTS_DEFAULT_SUBPATH` (`codinghub/system-prompts.md`).
pub const SYSTEM_PROMPTS_DEFAULT_SUBPATH: &str = "codinghub/system-prompts.md";
/// JS `MAX_COMBO_CODES`.
pub const MAX_COMBO_CODES: usize = 3;
/// JS `DEFAULT_MAX_SINGLE_CHARS`.
pub const DEFAULT_MAX_SINGLE_CHARS: usize = 240;
/// JS `DEFAULT_MAX_COMBO_CHARS`.
pub const DEFAULT_MAX_COMBO_CHARS: usize = 500;

/// One prompt-code validation issue (JS `{code, reason, detail}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptIssue {
    /// Prompt code the issue belongs to (`"*"` for whole-file problems,
    /// codes joined with `+` for combo truncations).
    pub code: String,
    /// Machine-readable reason (`missing_fence`, `unclosed_fence`,
    /// `empty_body`, `undeclared_var`, `missing_required_var`,
    /// `guard_failed`, `length_cap_exceeded`, `missing_entry`,
    /// `combo_limit_exceeded`, `read_error`, `not_a_file`).
    pub reason: String,
    /// Human-readable detail (JS wording kept verbatim).
    pub detail: String,
}

/// One row of the prompt-spec registry (JS `SYSTEM_PROMPT_SPECS` entry).
#[derive(Debug, Clone)]
pub struct PromptSpec {
    /// Prompt code (`## [<code>]` section name).
    pub code: &'static str,
    /// Category label (`rotate` / `watchdog` / `mail`).
    pub category: &'static str,
    /// Placeholders the template may use.
    pub allowed_vars: &'static [&'static str],
    /// Placeholders the template must keep.
    pub required_vars: &'static [&'static str],
    /// Built-in placeholder defaults.
    pub defaults: &'static [(&'static str, &'static str)],
    /// Per-code single-template character cap (JS `maxChars`).
    pub max_chars: Option<usize>,
    /// Optional extra guard (JS `validate(tpl)`), returning an error
    /// message on failure.
    pub validate: Option<fn(&str) -> Option<String>>,
    /// Built-in default template text.
    pub default_text: &'static str,
}

impl PromptSpec {
    fn default_for(&self, key: &str) -> Option<&'static str> {
        self.defaults.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }
}

fn validate_mail_notify_template(tpl: &str) -> Option<String> {
    if tpl.contains('\n') || tpl.contains('\r') {
        return Some("mail_notify 必须保持单行（不得包含换行符）".to_string());
    }
    if !tpl.starts_with("[邮局]") {
        return Some("mail_notify 必须以 [邮局] 开头".to_string());
    }
    None
}

fn validate_agy_watch_restart_template(tpl: &str) -> Option<String> {
    if !tpl.contains("$CODINGHUB_WATCH_SCRIPT") {
        return Some("agy_watch_restart 必须包含 $CODINGHUB_WATCH_SCRIPT 锚点".to_string());
    }
    None
}

/// All 31 built-in specs (JS `SYSTEM_PROMPT_SPECS`, verbatim texts).
pub fn system_prompt_specs() -> Vec<PromptSpec> {
    vec![
        PromptSpec {
            code: r#"rotate_advise"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"阈值"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话超限提醒] {{seat}} 当前会话存储达 {{metric}}；已超限，请在任务完成后立即重生，不要等（等他人或等 human 回复也算告一段落；执行 codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec）"#,
        },
        PromptSpec {
            code: r#"rotate_require"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[r#"seat"#, r#"metric"#],
            defaults: &[(r#"metric"#, r#"阈值（超阈值 10%）"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话超限硬性指令] {{seat}} 会话已达 {{metric}}（超硬线 10%）。严禁开启新派单或下一子步骤！本回合结束前必须立刻执行会话新生：codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec"#,
        },
        PromptSpec {
            code: r#"rotate_required_leader"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"阈值（超阈值 10%）"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话超限报备] {{seat}} 当前会话存储达 {{metric}}（已超限 10%），已通知其在任务完成后立即重生，不要等；要求信送达后暂停向其投递新业务信直至重生完成"#,
        },
        PromptSpec {
            code: r#"rotate_warn"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"阈值"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话体积警示] {{seat}} 当前会话存储达 {{metric}}，建议在本轮任务告一段落后执行会话新生（codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec）"#,
        },
        PromptSpec {
            code: r#"rotate_blocked"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#, r#"metric_note"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话新生阻塞] {{seat}} rotating_blocked{{metric_note}}，已暂停自动重试待人工/leader 介入"#,
        },
        PromptSpec {
            code: r#"rotate_retry"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"?"#)],
            max_chars: Some(320),
            validate: None,
            default_text: r#"[WATCHDOG 会话新生重试] {{seat}} .pending-handoff.md 写作超时（第 {{metric}} 次重试），已同壳拉活并重计时长，请立即写 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标断点/口头偏好/已改与验证/死胡同/硬护栏）完成后执行 codinghub rotate {{seat}} --exec"#,
        },
        PromptSpec {
            code: r#"rotate_escalate"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"metric"#, r#"metric_note"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 会话新生升级] {{seat}} 会话体积超标自动换会话未能完成{{metric_note}}（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"rotate_instruct_auto"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: Some(420),
            validate: None,
            default_text: r#"# 🔄 正在进行会话新生，请稍候约 1 分钟

[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），写完执行 codinghub rotate {{seat}} --exec。"#,
        },
        PromptSpec {
            code: r#"rotate_instruct_force"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"limit_min"#, r#"pending_file"#],
            required_vars: &[],
            defaults: &[],
            max_chars: Some(420),
            validate: None,
            default_text: r#"# 🔄 正在进行会话新生，请稍候约 1 分钟

[强制重生] 你已被强制进入会话新生流程（限时 {{limit_min}} 分钟，仅此一次写作机会）。请立即把交接写进 work/handoffs/{{seat}}/{{pending_file}}，核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏。写完即止，脚本会自动接手。"#,
        },
        PromptSpec {
            code: r#"rotate_first_sentence"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"old_id8"#, r#"fallback_line"#, r#"rotate_cmd"#],
            required_vars: &[r#"rotate_cmd"#],
            defaults: &[],
            max_chars: Some(500),
            validate: None,
            default_text: r#"[会话新生] 你刚经历会话新生（原会话 {{old_id8}} 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：
{{fallback_line}}1. 必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md（项目 leader 含 ~/.config/codinghub/workflow.md）；
2. 读取 work/handoffs/{{seat}}/LATEST.md 并用 git status/diff 核对漂移；
3. 输出大字喊话：# ✅ 会话新生完成，已接棒就绪；
4. 执行 {{rotate_cmd}} 解标与冲刷信箱。"#,
        },
        PromptSpec {
            code: r#"rotate_first_sentence_fallback"#,
            category: r#"rotate"#,
            allowed_vars: &[r#"seat"#, r#"transcript_file"#],
            required_vars: &[r#"transcript_file"#],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"0. 上一班未产出主观交接（硬兜底）：先读 work/handoffs/{{seat}}/archive/{{transcript_file}} 清洗稿，把 LATEST.md 主观段落补写完整；"#,
        },
        PromptSpec {
            code: r#"watchdog_inquiry"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 质询] 确认你在正常工作吗？请更新 work/status/{{seat}}.md 并继续；处理本消息即视为回应。"#,
        },
        PromptSpec {
            code: r#"watchdog_revived"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 自愈恢复] 你的会话已从断点恢复，请必读 AGENTS.md、.agents/skills/codinghub-discipline/SKILL.md、对应职位 SKILL.md、ledger/roster.md、ledger/tasks.md 与 work/status/{{seat}}.md（项目 leader 含 ~/.config/codinghub/workflow.md）并续推。"#,
        },
        PromptSpec {
            code: r#"watchdog_broken"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 映射断裂，详见 work/status/watchdog.md"#,
        },
        PromptSpec {
            code: r#"watchdog_survivor"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 原生进程幸存未入宿，详见 work/status/watchdog.md"#,
        },
        PromptSpec {
            code: r#"watchdog_down"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 死且自愈失败，详见 work/status/watchdog.md"#,
        },
        PromptSpec {
            code: r#"watchdog_alert_revived"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 已自愈复活，请核对当前阶段或未决请示并按需续推（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"watchdog_reconcile"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"检测到待处理交付/请示且当前空闲"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 对账提醒] {{metric}}，请核对阶段目录或 work/coordination/（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"watchdog_all_paused"#,
            category: r#"watchdog"#,
            allowed_vars: &[],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"全员死且自愈失败，项目已暂停（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"watchdog_blocked"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#, r#"metric"#, r#"metric_note"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} blocked{{metric_note}}（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"watchdog_stuck"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 疑似卡死/死循环，详见 work/status/watchdog.md"#,
        },
        PromptSpec {
            code: r#"watchdog_false_idle"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#, r#"metric"#, r#"metric_note"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 疑似假闲置{{metric_note}}：建议 hc read 核实并按需续推"#,
        },
        PromptSpec {
            code: r#"watchdog_rss_high"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#, r#"metric"#],
            required_vars: &[],
            defaults: &[(r#"metric"#, r#"阈值"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG] {{seat}} 进程 RSS 达 {{metric}}，建议在🟢闲空档运行 codinghub revive {{seat}} --recycle 回收"#,
        },
        PromptSpec {
            code: r#"seat_error"#,
            category: r#"watchdog"#,
            allowed_vars: &[r#"seat"#, r#"metric"#, r#"metric_note"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 席位报错] {{seat}} 持续处于 error 异常态{{metric_note}}（详见 work/status/watchdog.md）"#,
        },
        PromptSpec {
            code: r#"mail_notify"#,
            category: r#"mail"#,
            allowed_vars: &[r#"read_cmd"#, r#"marker"#],
            required_vars: &[r#"read_cmd"#, r#"marker"#],
            defaults: &[],
            max_chars: None,
            validate: Some(validate_mail_notify_template),
            default_text: r#"[邮局] 你有新信：{{read_cmd}} 读取 {{marker}}"#,
        },
        PromptSpec {
            code: r#"mail_dead"#,
            category: r#"mail"#,
            allowed_vars: &[r#"id"#, r#"orig_to"#, r#"reason"#],
            required_vars: &[r#"id"#],
            defaults: &[(r#"orig_to"#, r#"unknown"#), (r#"reason"#, r#"expired"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[MAIL_DEAD {{id}}] 死信通知：信件 {{id}}（原收件人 {{orig_to}}）已过期转入死信盒（原因 {{reason}}）。核查: codinghub mail list；重投: codinghub mail retry {{id}}"#,
        },
        PromptSpec {
            code: r#"mail_stuck"#,
            category: r#"mail"#,
            allowed_vars: &[r#"seat"#, r#"reason"#, r#"when"#, r#"ids"#],
            required_vars: &[],
            defaults: &[(r#"reason"#, r#"unknown"#)],
            max_chars: None,
            validate: None,
            default_text: r#"[WATCHDOG 卡信] 卡信 {{seat}}（原因 {{reason}}）{{when}}：{{ids}}；处置 codinghub mail retry|recall <ID>"#,
        },
        PromptSpec {
            code: r#"mail_circuit_open"#,
            category: r#"mail"#,
            allowed_vars: &[r#"term"#, r#"seat"#, r#"seat_note"#, r#"failures"#, r#"reason"#],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[投递熔断] 终端 {{term}}{{seat_note}} 连续 {{failures}} 次 hc 失败（{{reason}}），已暂停对该终端投递 5 分钟（信件保留在队列不丢；到期自动恢复尝试）"#,
        },
        PromptSpec {
            code: r#"mail_supervisor_subcli_tail"#,
            category: r#"mail"#,
            allowed_vars: &[],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[提醒：若本信需调查/跑测/改码，必须用 codinghub subcli（跑命令必用 role: write）拆分并行，遇退出码 6 或派发受阻报 leader 禁退回自带子代理]"#,
        },
        PromptSpec {
            code: r#"mail_supervisor_subagent_tail"#,
            category: r#"mail"#,
            allowed_vars: &[],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[提醒：若本信需调查/跑测/改码，默认按不重叠文件边界拆分子代理并行]"#,
        },
        PromptSpec {
            code: r#"mail_leader_rule_anchor"#,
            category: r#"mail"#,
            allowed_vars: &[],
            required_vars: &[],
            defaults: &[],
            max_chars: None,
            validate: None,
            default_text: r#"[leader 红线锚点]
1. 禁跑 cargo/构建/测试套件，禁直改 repo/ 业务源码；
2. 非独奏只许派 `role: read` 的 subcli，禁起原生子代理；
3. 无人值守输出 <=3 行/120 字（human 提问或要求详细时照常答）；
4. 超 100% 任务边界即刻手动 rotate。"#,
        },
        PromptSpec {
            code: r#"agy_watch_restart"#,
            category: r#"mail"#,
            allowed_vars: &[],
            required_vars: &[],
            defaults: &[],
            max_chars: Some(360),
            validate: Some(validate_agy_watch_restart_template),
            default_text: r#"立即使用后台运行工具 run_command（必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步、不等待）执行一次："$CODINGHUB_WATCH_SCRIPT"。该守望幂等，已在运行会自动退出，绝不重复堆积；启动后立刻结束本回合待命，不执行其他操作。"#,
        },
    ]
}

/// Legacy built-in defaults (pre-C1507) for the codes whose default
/// text changed when the retired `node .../*.mjs` commands became
/// `codinghub ...` commands.
///
/// Transparent upgrade: when a user-customised
/// `~/.config/codinghub/system-prompts.md` entry body is byte-identical
/// to the legacy default for its code, the user never modified that
/// entry, so rendering falls back to the *new* built-in default
/// (`usedCustom == false`) instead of the stale legacy text. Entries
/// that differ from the legacy default in any byte are treated as
/// genuine user customisations and rendered verbatim. The user's
/// file is never written back. Codes not listed here have identical
/// legacy and current defaults, so no upgrade is needed.
pub const LEGACY_DEFAULT_TEXTS: &[(&str, &str)] = &[
    (
        "rotate_warn",
        "[WATCHDOG 会话体积警示] {{seat}} 当前会话存储达 {{metric}}，建议在本轮任务告一段落后执行会话新生（rotate.mjs {{seat}} --prepare → 写 .pending-handoff.md → --exec）",
    ),
    (
        "rotate_retry",
        "[WATCHDOG 会话新生重试] {{seat}} .pending-handoff.md 写作超时（第 {{metric}} 次重试），已同壳拉活并重计时长，请立即写 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标断点/口头偏好/已改与验证/死胡同/硬护栏）完成后执行 rotate.mjs {{seat}} --exec",
    ),
    (
        "rotate_instruct_auto",
        "# 🔄 正在进行会话新生，请稍候约 1 分钟\n\n[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/{{seat}}/.pending-handoff.md（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），写完执行 rotate.mjs {{seat}} --exec。",
    ),
    (
        "watchdog_rss_high",
        "[WATCHDOG] {{seat}} 进程 RSS 达 {{metric}}，建议在🟢闲空档运行 revive.mjs {{seat}} --recycle 回收",
    ),
    (
        "mail_stuck",
        "[WATCHDOG 卡信] 卡信 {{seat}}（原因 {{reason}}）{{when}}：{{ids}}；处置 node scripts/mail-admin.mjs retry|recall <ID>",
    ),
    (
        "agy_watch_restart",
        r#"立即使用后台运行工具 run_command（必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步、不等待）执行一次：node "$CODINGHUB_WATCH_SCRIPT"。该守望幂等，已在运行会自动退出，绝不重复堆积；启动后立刻结束本回合待命，不执行其他操作。"#,
    ),
    (
        "rotate_require",
        "[WATCHDOG 会话超限警告] {{seat}} 当前会话存储达 {{metric}}；已超限 10%，请在任务完成后立即重生，不要等（等他人或等 human 回复也算告一段落；执行 codinghub rotate {{seat}} --prepare → 写 .pending-handoff.md → codinghub rotate {{seat}} --exec）",
    ),
    (
        "rotate_first_sentence",
        "[会话新生] 你刚经历会话新生（原会话 {{old_id8}} 已归档，本轮由脚本原壳换新原生 ID）。请立刻依次：\n{{fallback_line}}1. 读取 AGENTS.md 与 ledger/tasks.md（含当前任务指针）；\n2. 读取 work/handoffs/{{seat}}/LATEST.md（YAML 头含 Git 漂移锚点，请用 git status/diff 核对现状是否漂移）；\n3. 向对话窗输出大字喊话：# ✅ 会话新生完成，已接棒就绪；\n4. 执行 {{rotate_cmd}} 完成解标与信箱冲刷。",
    ),
    (
        "watchdog_revived",
        "[WATCHDOG 自愈恢复] 你的会话已从断点恢复，请按角色 skill「开局与上下文压缩恢复巡检」核对 ledger/tasks.md 与 work/status/{{seat}}.md 并继续推进。",
    ),
];

/// Legacy default text for `code`, when the code has one (see
/// [`LEGACY_DEFAULT_TEXTS`]).
pub fn legacy_default_text(code: &str) -> Option<&'static str> {
    LEGACY_DEFAULT_TEXTS
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, text)| *text)
}

/// `true` when `body` matches any recorded legacy default for `spec`'s code
/// and differs from the current default, so unmodified old defaults upgrade
/// transparently without overwriting earlier historical entries.
fn is_legacy_default(spec: &PromptSpec, body: &str) -> bool {
    LEGACY_DEFAULT_TEXTS
        .iter()
        .any(|(c, legacy)| *c == spec.code && *legacy == body && *legacy != spec.default_text)
}

// ---------------------------------------------------------------------------
// Markdown parsing (JS parsePromptMarkdown)
// ---------------------------------------------------------------------------

/// Result of `parsePromptMarkdown`: entries in first-seen order (a
/// repeated section overwrites the body, JS `Map` semantics) plus
/// parse issues.
#[derive(Debug, Clone, Default)]
pub struct PromptMarkdownParse {
    /// `(code, body)` entries.
    pub entries: Vec<(String, String)>,
    /// Structural issues found while parsing.
    pub issues: Vec<PromptIssue>,
}

impl PromptMarkdownParse {
    /// Body for a code, when present.
    pub fn get(&self, code: &str) -> Option<&str> {
        self.entries.iter().find(|(c, _)| c == code).map(|(_, b)| b.as_str())
    }

    fn set_entry(&mut self, code: &str, body: String) {
        if let Some(existing) = self.entries.iter_mut().find(|(c, _)| c == code) {
            existing.1 = body;
        } else {
            self.entries.push((code.to_string(), body));
        }
    }
}

fn section_code_of(line: &str) -> Option<String> {
    // JS: /^## \[([a-z0-9_]+)\](?:\s+.*)?$/
    let rest = line.strip_prefix("## [")?;
    let close = rest.find(']')?;
    let code = &rest[..close];
    if code.is_empty()
        || !code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let tail = &rest[close + 1..];
    if tail.is_empty() || tail.chars().next().is_some_and(|c| c.is_whitespace()) {
        Some(code.to_string())
    } else {
        None
    }
}

fn fence_open_of(line: &str) -> Option<String> {
    // JS: /^(`{3,})prompt[ \t]*$/
    let mut count = 0usize;
    for c in line.chars() {
        if c == '`' {
            count += 1;
        } else {
            break;
        }
    }
    if count < 3 {
        return None;
    }
    let rest = &line[count..];
    let after = rest.strip_prefix("prompt")?;
    if after.chars().all(|c| c == ' ' || c == '\t') {
        Some("`".repeat(count))
    } else {
        None
    }
}

fn is_fence_close(line: &str, fence: &str) -> bool {
    // JS: new RegExp(`^${openFence}[ \\t]*$`)
    match line.strip_prefix(fence) {
        Some(rest) => rest.chars().all(|c| c == ' ' || c == '\t'),
        None => false,
    }
}

/// JS `parsePromptMarkdown(rawText)`.
pub fn parse_prompt_markdown(raw_text: &str) -> PromptMarkdownParse {
    let normalized = raw_text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    struct Section {
        code: String,
        lines: Vec<String>,
    }
    let mut sections: Vec<Section> = Vec::new();
    let mut current: Option<Section> = None;
    for line in &lines {
        if let Some(code) = section_code_of(line) {
            if let Some(done) = current.take() {
                sections.push(done);
            }
            current = Some(Section {
                code,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(sec) = current.as_mut() {
            sec.lines.push((*line).to_string());
        }
    }
    if let Some(done) = current.take() {
        sections.push(done);
    }

    let mut out = PromptMarkdownParse::default();
    for sec in &sections {
        let mut open_fence: Option<String> = None;
        let mut body_lines: Vec<String> = Vec::new();
        let mut closed = false;
        for line in &sec.lines {
            let Some(fence) = open_fence.as_ref() else {
                if let Some(f) = fence_open_of(line) {
                    open_fence = Some(f);
                    body_lines = Vec::new();
                }
                continue;
            };
            if is_fence_close(line, fence) {
                closed = true;
                break;
            }
            body_lines.push(line.clone());
        }
        let Some(_fence) = open_fence else {
            out.issues.push(PromptIssue {
                code: sec.code.clone(),
                reason: "missing_fence".to_string(),
                detail: format!("章节 ## [{}] 缺少 ```prompt 围栏", sec.code),
            });
            continue;
        };
        if !closed {
            out.issues.push(PromptIssue {
                code: sec.code.clone(),
                reason: "unclosed_fence".to_string(),
                detail: format!("章节 ## [{}] 围栏未闭合", sec.code),
            });
            continue;
        }
        let body = body_lines.join("\n");
        if body.trim().is_empty() {
            out.issues.push(PromptIssue {
                code: sec.code.clone(),
                reason: "empty_body".to_string(),
                detail: format!("章节 ## [{}] 正文为空", sec.code),
            });
            continue;
        }
        out.set_entry(&sec.code, body);
    }
    out
}

// ---------------------------------------------------------------------------
// Interpolation (JS interpolatePrompt): single pass, never re-expands values
// ---------------------------------------------------------------------------

fn placeholder_inner_valid(inner: &str) -> bool {
    !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn interpolate_with_lookup(
    template: &str,
    vars: &BTreeMap<String, String>,
    defaults: &dyn Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'{') {
            match template[i + 2..].find("}}") {
                Some(rel_end) => {
                    let inner = &template[i + 2..i + 2 + rel_end];
                    if placeholder_inner_valid(inner) {
                        let val = vars.get(inner);
                        let replacement = match val {
                            Some(v) if !v.is_empty() => v.clone(),
                            Some(_empty) if defaults(inner).is_none() => {
                                // val === '' explicitly provided and no
                                // default registered -> stays empty (JS).
                                // `vars.contains` is implied by Some(_).
                                String::new()
                            }
                            _ => defaults(inner).unwrap_or_default(),
                        };
                        out.push_str(&replacement);
                        i += 2 + rel_end + 2;
                        continue;
                    }
                    // Invalid placeholder shape: JS replace leaves it as-is;
                    // emit the "{{" and keep scanning after it.
                    out.push_str("{{");
                    i += 2;
                    continue;
                }
                None => {
                    out.push_str(&template[i..]);
                    break;
                }
            }
        }
        // Push one full UTF-8 char.
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&template[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else {
        2
    }
}

/// JS `interpolatePrompt(template, vars = {}, defaults = {})`.
pub fn interpolate_prompt(
    template: &str,
    vars: &BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
) -> String {
    interpolate_with_lookup(template, vars, &|key| defaults.get(key).cloned())
}

fn interpolate_with_spec(
    template: &str,
    vars: &BTreeMap<String, String>,
    spec: &PromptSpec,
) -> String {
    interpolate_with_lookup(template, vars, &|key| {
        spec.default_for(key).map(str::to_string)
    })
}

/// Scan every `{{...}}` inner name in order (JS `PLACEHOLDER_SCAN_RE`).
fn scan_placeholder_inners(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        out.push(after[..end].to_string());
        rest = &after[end + 2..];
    }
    out
}

fn validate_custom_template(
    code: &str,
    body: &str,
    spec: &PromptSpec,
    default_max_single_chars: usize,
) -> Option<PromptIssue> {
    let mut found: HashSet<String> = HashSet::new();
    for var_name in scan_placeholder_inners(body) {
        if !placeholder_inner_valid(&var_name) || !spec.allowed_vars.contains(&var_name.as_str()) {
            return Some(PromptIssue {
                code: code.to_string(),
                reason: "undeclared_var".to_string(),
                detail: format!("代号 {code} 包含未声明占位符 {{{{{var_name}}}}}"),
            });
        }
        found.insert(var_name);
    }
    for req in spec.required_vars {
        if !found.contains(*req) {
            return Some(PromptIssue {
                code: code.to_string(),
                reason: "missing_required_var".to_string(),
                detail: format!("代号 {code} 缺少必留占位符 {{{{{req}}}}}"),
            });
        }
    }
    if let Some(validate) = spec.validate
        && let Some(guard_err) = validate(body)
    {
        return Some(PromptIssue {
            code: code.to_string(),
            reason: "guard_failed".to_string(),
            detail: guard_err,
        });
    }
    let max_chars = spec.max_chars.unwrap_or(default_max_single_chars);
    if js_len(body) > max_chars {
        return Some(PromptIssue {
            code: code.to_string(),
            reason: "length_cap_exceeded".to_string(),
            detail: format!(
                "代号 {code} 自定义模板长度 {} 超过上限 {max_chars}",
                js_len(body)
            ),
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Catalog options / outcomes
// ---------------------------------------------------------------------------

/// Catalog factory config (JS `createPromptCatalog` options).
#[derive(Debug, Clone)]
pub struct PromptCatalogConfig {
    /// Env var that overrides the prompts file path.
    pub env_var: String,
    /// Default subpath under the config root.
    pub default_subpath: PathBuf,
    /// Maximum codes in one combo render.
    pub max_combo_codes: usize,
    /// Default single-template character cap.
    pub default_max_single_chars: usize,
    /// Default combo-template character cap.
    pub default_max_combo_chars: usize,
}

impl Default for PromptCatalogConfig {
    fn default() -> Self {
        Self {
            env_var: SYSTEM_PROMPTS_ENV_VAR.to_string(),
            default_subpath: PathBuf::from(SYSTEM_PROMPTS_DEFAULT_SUBPATH),
            max_combo_codes: MAX_COMBO_CODES,
            default_max_single_chars: DEFAULT_MAX_SINGLE_CHARS,
            default_max_combo_chars: DEFAULT_MAX_COMBO_CHARS,
        }
    }
}

/// File-loading options (JS `opts.env` / `opts.filePath`).
#[derive(Debug, Clone, Default)]
pub struct PromptLoadOptions {
    /// Injected env map; `None` reads the process environment.
    pub env: Option<HashMap<String, String>>,
    /// Explicit prompts file path; `None` resolves from env/config.
    pub file_path: Option<PathBuf>,
}

/// Single-render options (JS `render(code, vars, opts)`).
#[derive(Debug, Clone, Default)]
pub struct RenderOptions {
    /// Load options.
    pub load: PromptLoadOptions,
    /// Per-call single-template cap override.
    pub max_single_chars: Option<usize>,
    /// Return metadata instead of bare text (JS `opts.withMeta`).
    pub with_meta: bool,
}

/// Combo-render options (JS `renderCombo(codes, vars, opts)`).
#[derive(Debug, Clone, Default)]
pub struct ComboRenderOptions {
    /// Load options.
    pub load: PromptLoadOptions,
    /// Per-call single-template cap override.
    pub max_single_chars: Option<usize>,
    /// Per-call combo code-count cap (floored, at least 1).
    pub max_combo_codes: Option<usize>,
    /// Per-call combo-template character cap.
    pub max_combo_chars: Option<usize>,
    /// Throw instead of truncating when the combo exceeds the cap.
    pub strict_combo_count: bool,
    /// Joiner between pieces (default `"\n"`).
    pub joiner: Option<String>,
    /// Return metadata instead of bare text (JS `opts.withMeta`).
    pub with_meta: bool,
}

/// Inspect options (JS `inspect(opts)`).
#[derive(Debug, Clone, Default)]
pub struct InspectOptions {
    /// Load options.
    pub load: PromptLoadOptions,
    /// Merge persisted runtime issues (JS `includeRuntimeIssues`).
    pub include_runtime_issues: bool,
}

/// `render` with metadata (JS `opts.withMeta === true` shape).
#[derive(Debug, Clone)]
pub struct RenderMeta {
    /// Rendered text.
    pub text: String,
    /// Prompt code rendered.
    pub code: String,
    /// Whether a custom (file) template was used.
    pub used_custom: bool,
    /// Fallback issue, when the custom template was rejected at render.
    pub issue: Option<PromptIssue>,
}

/// `renderCombo` with metadata (JS `opts.withMeta === true` shape).
#[derive(Debug, Clone)]
pub struct ComboRenderMeta {
    /// Joined rendered text.
    pub text: String,
    /// Active (deduped / truncated) codes.
    pub codes: Vec<String>,
    /// Whether codes were truncated to the combo cap.
    pub truncated: bool,
    /// Runtime issues collected during the render.
    pub issues: Vec<PromptIssue>,
}

/// `inspect` outcome (JS `inspect(opts)` shape).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectOutcome {
    /// `true` when no issues are present.
    pub ok: bool,
    /// Resolved prompts file path.
    pub path: PathBuf,
    /// Whether the file exists.
    pub exists: bool,
    /// All registered codes, in registry order.
    pub codes: Vec<String>,
    /// Codes with a valid custom override currently loaded.
    pub custom_codes: Vec<String>,
    /// Combined issues (load-time plus optional runtime issues).
    pub issues: Vec<PromptIssue>,
    /// File mtime in epoch millis (0 when missing).
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
struct LoadState {
    path: PathBuf,
    exists: bool,
    file_sig: String,
    overrides: Vec<(String, String)>,
    issues: Vec<PromptIssue>,
    updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeIssuesPayload {
    file_sig: String,
    issues: Vec<PromptIssue>,
    updated_at_ms: i64,
}

struct InternalRender {
    tpl: String,
    text: String,
    used_custom: bool,
    issue: Option<PromptIssue>,
}

/// Hot-loading prompt catalog (JS `createPromptCatalog` result object).
pub struct PromptCatalog {
    specs: Vec<PromptSpec>,
    config: PromptCatalogConfig,
    cache: Mutex<HashMap<PathBuf, (String, LoadState)>>,
    last_runtime_issues: Mutex<HashMap<PathBuf, RuntimeIssuesPayload>>,
}

impl PromptCatalog {
    /// Build a catalog over `specs` (JS `createPromptCatalog({specs, ...})`).
    pub fn new(specs: Vec<PromptSpec>, config: PromptCatalogConfig) -> Self {
        Self {
            specs,
            config,
            cache: Mutex::new(HashMap::new()),
            last_runtime_issues: Mutex::new(HashMap::new()),
        }
    }

    /// Registered specs (JS frozen `specs` property).
    pub fn specs(&self) -> &[PromptSpec] {
        &self.specs
    }

    /// Factory config (JS frozen option properties).
    pub fn config(&self) -> &PromptCatalogConfig {
        &self.config
    }

    fn spec_for(&self, code: &str) -> Option<&PromptSpec> {
        self.specs.iter().find(|s| s.code == code)
    }

    fn effective_env(&self, load: &PromptLoadOptions) -> HashMap<String, String> {
        match &load.env {
            Some(map) => map.clone(),
            None => crate::test_guard::process_env(),
        }
    }

    /// JS catalog `resolvePath(env)`.
    pub fn resolve_path(&self, env: Option<&HashMap<String, String>>) -> PathBuf {
        let load = PromptLoadOptions {
            env: env.cloned(),
            file_path: None,
        };
        self.resolve_path_from(&load)
    }

    fn resolve_path_from(&self, load: &PromptLoadOptions) -> PathBuf {
        let env = self.effective_env(load);
        let override_raw = env
            .get(&self.config.env_var)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !override_raw.is_empty() {
            return PathBuf::from(override_raw);
        }
        let xdg = env
            .get("XDG_CONFIG_HOME")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let home = env.get("HOME").map(|s| s.trim().to_string()).unwrap_or_default();
        let home_path = if !home.is_empty() {
            PathBuf::from(home)
        } else {
            crate::test_guard::home_dir_path(Some(&env))
        };
        let cfg_root = if !xdg.is_empty() {
            PathBuf::from(xdg)
        } else {
            home_path.join(".config")
        };
        cfg_root.join(&self.config.default_subpath)
    }

    fn runtime_issues_path(file_path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.runtime-issues.json", file_path.display()))
    }

    fn read_runtime_issues(&self, file_path: &Path, current_sig: &str) -> Vec<PromptIssue> {
        let rt_path = Self::runtime_issues_path(file_path);
        if rt_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&rt_path)
            && let Ok(data) = serde_json::from_str::<RuntimeIssuesPayload>(&raw)
        {
            if data.file_sig == current_sig {
                return data.issues;
            }
            // File changed since: stale runtime issues are void + cleaned.
            self.last_runtime_issues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(file_path);
            let _ = std::fs::remove_file(&rt_path);
            return Vec::new();
        }
        let mut mem = self
            .last_runtime_issues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match mem.get(file_path) {
            Some(payload) if payload.file_sig == current_sig => payload.issues.clone(),
            Some(_) => {
                mem.remove(file_path);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    fn write_runtime_issues(&self, file_path: &Path, current_sig: &str, issues: &[PromptIssue]) {
        let rt_path = Self::runtime_issues_path(file_path);
        if issues.is_empty() {
            self.last_runtime_issues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(file_path);
            if rt_path.exists() {
                let _ = std::fs::remove_file(&rt_path);
            }
            return;
        }
        let payload = RuntimeIssuesPayload {
            file_sig: current_sig.to_string(),
            issues: issues.to_vec(),
            updated_at_ms: now_ms(),
        };
        self.last_runtime_issues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(file_path.to_path_buf(), payload.clone());
        // Fail-soft: persistence failure never breaks rendering (JS).
        let parent_exists = file_path
            .parent()
            .map(|p| p.is_dir())
            .unwrap_or(false);
        if parent_exists
            && let Ok(json) = serde_json::to_string(&payload)
        {
            let _ = std::fs::write(&rt_path, format!("{json}\n"));
        }
    }

    fn load_state(&self, load: &PromptLoadOptions) -> LoadState {
        let file_path = load
            .file_path
            .clone()
            .unwrap_or_else(|| self.resolve_path_from(load));
        let metadata = match std::fs::metadata(&file_path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.cache
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .remove(&file_path);
                return LoadState {
                    path: file_path,
                    exists: false,
                    file_sig: "missing".to_string(),
                    overrides: Vec::new(),
                    issues: Vec::new(),
                    updated_at_ms: 0,
                };
            }
            Err(e) => {
                return LoadState {
                    path: file_path,
                    exists: false,
                    file_sig: "read_error".to_string(),
                    overrides: Vec::new(),
                    issues: vec![PromptIssue {
                        code: "*".to_string(),
                        reason: "read_error".to_string(),
                        detail: e.to_string(),
                    }],
                    updated_at_ms: 0,
                };
            }
        };
        if !metadata.is_file() {
            return LoadState {
                path: file_path.clone(),
                exists: false,
                file_sig: "not_a_file".to_string(),
                overrides: Vec::new(),
                issues: vec![PromptIssue {
                    code: "*".to_string(),
                    reason: "not_a_file".to_string(),
                    detail: format!("{} 不是普通文件", file_path.display()),
                }],
                updated_at_ms: 0,
            };
        }
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            metadata.ino()
        };
        #[cfg(not(unix))]
        let ino = 0u64;
        let mtime_ms = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let sig = format!("{ino}:{}:{mtime_ms}", metadata.len());
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_sig, state)) = cache.get(&file_path)
                && *cached_sig == sig
            {
                return state.clone();
            }
        }
        let raw = match std::fs::read_to_string(&file_path) {
            Ok(raw) => raw,
            Err(e) => {
                return LoadState {
                    path: file_path,
                    exists: true,
                    file_sig: "read_error".to_string(),
                    overrides: Vec::new(),
                    issues: vec![PromptIssue {
                        code: "*".to_string(),
                        reason: "read_error".to_string(),
                        detail: e.to_string(),
                    }],
                    updated_at_ms: mtime_ms,
                };
            }
        };
        let digest = Sha256::digest(raw.as_bytes());
        let file_sig: String = digest[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .chars()
            .take(16)
            .collect();
        let parsed = parse_prompt_markdown(&raw);
        let mut overrides: Vec<(String, String)> = Vec::new();
        let mut issues: Vec<PromptIssue> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for issue in &parsed.issues {
            if self.spec_for(&issue.code).is_some() {
                issues.push(issue.clone());
                seen.insert(issue.code.clone());
            }
        }
        for (code, body) in &parsed.entries {
            let Some(spec) = self.spec_for(code) else {
                continue;
            };
            seen.insert(code.clone());
            // C1507 transparent upgrade: a body byte-identical to the
            // legacy default means the user never edited this entry;
            // drop the override so the new built-in default renders
            // (`usedCustom == false`). The prompts file itself is
            // never written back.
            if is_legacy_default(spec, body) {
                continue;
            }
            if let Some(err) = validate_custom_template(
                code,
                body,
                spec,
                self.config.default_max_single_chars,
            ) {
                issues.push(err);
            } else if let Some(existing) = overrides.iter_mut().find(|(c, _)| c == code) {
                existing.1 = body.clone();
            } else {
                overrides.push((code.clone(), body.clone()));
            }
        }
        for spec in &self.specs {
            if !seen.contains(spec.code) {
                issues.push(PromptIssue {
                    code: spec.code.to_string(),
                    reason: "missing_entry".to_string(),
                    detail: format!(
                        "配置文件缺少章节 ## [{}]，已回退内置默认",
                        spec.code
                    ),
                });
            }
        }
        let state = LoadState {
            path: file_path.clone(),
            exists: true,
            file_sig,
            overrides,
            issues,
            updated_at_ms: mtime_ms,
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(file_path, (sig, state.clone()));
        state
    }

    fn override_for<'a>(state: &'a LoadState, code: &str) -> Option<&'a str> {
        state
            .overrides
            .iter()
            .find(|(c, _)| c == code)
            .map(|(_, b)| b.as_str())
    }

    fn render_one_internal(
        &self,
        code: &str,
        vars: &BTreeMap<String, String>,
        max_single_opt: Option<usize>,
        state: &LoadState,
    ) -> Result<InternalRender, CoreRpcError> {
        let Some(spec) = self.spec_for(code) else {
            return Err(CoreRpcError::new(
                "UNKNOWN_PROMPT_CODE",
                format!("Unknown prompt code: {code}"),
                2,
            ));
        };
        let max_single_chars = max_single_opt
            .unwrap_or_else(|| spec.max_chars.unwrap_or(self.config.default_max_single_chars));
        let custom = Self::override_for(state, code);
        let (tpl, has_custom) = match custom {
            Some(body) => (body.to_string(), true),
            None => (spec.default_text.to_string(), false),
        };
        // Leader ruling: the single cap measures the template body
        // (pre-interpolation), never substituted variable values.
        if has_custom && js_len(&tpl) > max_single_chars {
            let fallback = interpolate_with_spec(spec.default_text, vars, spec);
            return Ok(InternalRender {
                tpl: spec.default_text.to_string(),
                text: fallback,
                used_custom: false,
                issue: Some(PromptIssue {
                    code: code.to_string(),
                    reason: "length_cap_exceeded".to_string(),
                    detail: format!(
                        "代号 {code} 模板正文长度 {} 超过单条上限 {max_single_chars}，已回退内置默认",
                        js_len(&tpl)
                    ),
                }),
            });
        }
        let rendered = interpolate_with_spec(&tpl, vars, spec);
        Ok(InternalRender {
            tpl,
            text: rendered,
            used_custom: has_custom,
            issue: None,
        })
    }

    /// JS catalog `render(code, vars, opts)` -> text.
    pub fn render(
        &self,
        code: &str,
        vars: &BTreeMap<String, String>,
        opts: &RenderOptions,
    ) -> Result<String, CoreRpcError> {
        Ok(self.render_with_meta(code, vars, opts)?.text)
    }

    /// JS catalog `render` with `opts.withMeta === true`.
    pub fn render_with_meta(
        &self,
        code: &str,
        vars: &BTreeMap<String, String>,
        opts: &RenderOptions,
    ) -> Result<RenderMeta, CoreRpcError> {
        let state = self.load_state(&opts.load);
        let res = self.render_one_internal(code, vars, opts.max_single_chars, &state)?;
        match &res.issue {
            Some(issue) => self.write_runtime_issues(&state.path, &state.file_sig, std::slice::from_ref(issue)),
            None => self.write_runtime_issues(&state.path, &state.file_sig, &[]),
        }
        Ok(RenderMeta {
            text: res.text,
            code: code.to_string(),
            used_custom: res.used_custom,
            issue: res.issue,
        })
    }

    /// JS catalog `renderCombo(codes, vars, opts)` -> text.
    pub fn render_combo(
        &self,
        codes: &[String],
        vars: &BTreeMap<String, String>,
        opts: &ComboRenderOptions,
    ) -> Result<String, CoreRpcError> {
        Ok(self.render_combo_with_meta(codes, vars, opts)?.text)
    }

    /// JS catalog `renderCombo` with `opts.withMeta === true`.
    pub fn render_combo_with_meta(
        &self,
        codes: &[String],
        vars: &BTreeMap<String, String>,
        opts: &ComboRenderOptions,
    ) -> Result<ComboRenderMeta, CoreRpcError> {
        let mut deduped: Vec<String> = Vec::new();
        for item in codes {
            let c = item.trim();
            if !c.is_empty() && !deduped.iter().any(|existing| existing == c) {
                deduped.push(c.to_string());
            }
        }
        let combo_limit = opts
            .max_combo_codes
            .map(|n| n.max(1))
            .unwrap_or(self.config.max_combo_codes);
        let mut runtime_issues: Vec<PromptIssue> = Vec::new();
        let mut truncated = false;
        let mut active_codes = deduped.clone();
        if deduped.len() > combo_limit {
            if opts.strict_combo_count {
                return Err(CoreRpcError::new(
                    "COMBO_LIMIT_EXCEEDED",
                    format!(
                        "Prompt combo exceeds max count ({} > {combo_limit})",
                        deduped.len()
                    ),
                    2,
                ));
            }
            truncated = true;
            active_codes = deduped[..combo_limit].to_vec();
            runtime_issues.push(PromptIssue {
                code: active_codes.join("+"),
                reason: "combo_limit_exceeded".to_string(),
                detail: format!(
                    "组合代号数 {} 超过上限 {combo_limit}，已截断为前 {combo_limit} 项",
                    deduped.len()
                ),
            });
        }

        let state = self.load_state(&opts.load);
        let joiner = opts.joiner.clone().unwrap_or_else(|| "\n".to_string());
        let max_combo = opts
            .max_combo_chars
            .unwrap_or(self.config.default_max_combo_chars);

        struct Piece {
            code: String,
            tpl: String,
            text: String,
            used_custom: bool,
        }
        let mut pieces: Vec<Piece> = Vec::new();
        let mut any_custom = false;
        for c in &active_codes {
            let r = self.render_one_internal(c, vars, opts.max_single_chars, &state)?;
            if let Some(issue) = &r.issue {
                runtime_issues.push(issue.clone());
            }
            if r.used_custom {
                any_custom = true;
            }
            pieces.push(Piece {
                code: c.clone(),
                tpl: r.tpl,
                text: r.text,
                used_custom: r.used_custom,
            });
        }

        let joined_tpl = pieces
            .iter()
            .map(|p| p.tpl.as_str())
            .collect::<Vec<_>>()
            .join(&joiner);
        let mut joined = pieces
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join(&joiner);
        // Leader ruling: the combo cap measures template bodies
        // (pre-interpolation), joined with the same joiner.
        if active_codes.len() >= 2 && js_len(&joined_tpl) > max_combo && any_custom {
            let joined_tpl_len = js_len(&joined_tpl);
            let fallback_pieces: Vec<String> = pieces
                .iter()
                .map(|p| {
                    if !p.used_custom {
                        return p.text.clone();
                    }
                    runtime_issues.push(PromptIssue {
                        code: p.code.clone(),
                        reason: "length_cap_exceeded".to_string(),
                        detail: format!(
                            "组合模板正文总长 {joined_tpl_len} 超过上限 {max_combo}，自定义代号 {} 已回退内置默认",
                            p.code
                        ),
                    });
                    let spec = self.spec_for(&p.code).expect("piece code is registered");
                    interpolate_with_spec(spec.default_text, vars, spec)
                })
                .collect();
            joined = fallback_pieces.join(&joiner);
        }

        self.write_runtime_issues(&state.path, &state.file_sig, &runtime_issues);

        Ok(ComboRenderMeta {
            text: joined,
            codes: active_codes,
            truncated,
            issues: runtime_issues,
        })
    }

    /// JS catalog `inspect(opts)`.
    pub fn inspect(&self, opts: &InspectOptions) -> InspectOutcome {
        let state = self.load_state(&opts.load);
        let mut combined = state.issues.clone();
        if opts.include_runtime_issues {
            let rt_issues = self.read_runtime_issues(&state.path, &state.file_sig);
            if !rt_issues.is_empty() {
                combined.extend(rt_issues);
            }
        }
        InspectOutcome {
            ok: combined.is_empty(),
            path: state.path.clone(),
            exists: state.exists,
            codes: self.specs.iter().map(|s| s.code.to_string()).collect(),
            custom_codes: state.overrides.iter().map(|(c, _)| c.clone()).collect(),
            issues: combined,
            updated_at_ms: state.updated_at_ms,
        }
    }

    /// JS catalog `clearCache()`.
    pub fn clear_cache(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.last_runtime_issues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

// ---------------------------------------------------------------------------
// Default catalog + free-function wrappers (JS bottom-of-file exports)
// ---------------------------------------------------------------------------

static DEFAULT_CATALOG: OnceLock<PromptCatalog> = OnceLock::new();

/// JS `defaultSystemPromptCatalog`.
pub fn default_system_prompt_catalog() -> &'static PromptCatalog {
    DEFAULT_CATALOG.get_or_init(|| {
        PromptCatalog::new(system_prompt_specs(), PromptCatalogConfig::default())
    })
}

/// JS `resolveSystemPromptsPath(env)`.
pub fn resolve_system_prompts_path(env: Option<&HashMap<String, String>>) -> PathBuf {
    default_system_prompt_catalog().resolve_path(env)
}

/// JS `renderSystemPrompt(code, vars, opts)`.
pub fn render_system_prompt(
    code: &str,
    vars: &BTreeMap<String, String>,
    opts: &RenderOptions,
) -> Result<String, CoreRpcError> {
    default_system_prompt_catalog().render(code, vars, opts)
}

/// JS `renderSystemPrompt` with `opts.withMeta === true`.
pub fn render_system_prompt_with_meta(
    code: &str,
    vars: &BTreeMap<String, String>,
    opts: &RenderOptions,
) -> Result<RenderMeta, CoreRpcError> {
    default_system_prompt_catalog().render_with_meta(code, vars, opts)
}

/// JS `renderSystemPromptCombo(codes, vars, opts)`.
pub fn render_system_prompt_combo(
    codes: &[String],
    vars: &BTreeMap<String, String>,
    opts: &ComboRenderOptions,
) -> Result<String, CoreRpcError> {
    default_system_prompt_catalog().render_combo(codes, vars, opts)
}

/// JS `renderSystemPromptCombo` with `opts.withMeta === true`.
pub fn render_system_prompt_combo_with_meta(
    codes: &[String],
    vars: &BTreeMap<String, String>,
    opts: &ComboRenderOptions,
) -> Result<ComboRenderMeta, CoreRpcError> {
    default_system_prompt_catalog().render_combo_with_meta(codes, vars, opts)
}

/// JS `inspectSystemPrompts(opts)`.
pub fn inspect_system_prompts(opts: &InspectOptions) -> InspectOutcome {
    default_system_prompt_catalog().inspect(opts)
}

/// JS `clearSystemPromptsCache()`.
pub fn clear_system_prompts_cache() {
    default_system_prompt_catalog().clear_cache();
}

/// Explicit-env core: [`resolve_system_prompts_path`] against the given map only.
pub fn resolve_system_prompts_path_with_env(env: &HashMap<String, String>) -> PathBuf {
    resolve_system_prompts_path(Some(env))
}

/// Explicit-env core: [`render_system_prompt`] with `env`/`file_path` carried
/// by a `PromptLoadOptions` built from the given map (never process env).
pub fn render_system_prompt_with_env(
    code: &str,
    vars: &BTreeMap<String, String>,
    env: &HashMap<String, String>,
    file_path: Option<&Path>,
) -> Result<String, CoreRpcError> {
    let opts = RenderOptions {
        load: PromptLoadOptions {
            env: Some(env.clone()),
            file_path: file_path.map(Path::to_path_buf),
        },
        ..Default::default()
    };
    render_system_prompt(code, vars, &opts)
}

/// Explicit-env core: [`render_system_prompt_combo`] with `env`/`file_path`
/// carried by a `PromptLoadOptions` built from the given map (never process env).
pub fn render_system_prompt_combo_with_env(
    codes: &[String],
    vars: &BTreeMap<String, String>,
    env: &HashMap<String, String>,
    file_path: Option<&Path>,
) -> Result<String, CoreRpcError> {
    let opts = ComboRenderOptions {
        load: PromptLoadOptions {
            env: Some(env.clone()),
            file_path: file_path.map(Path::to_path_buf),
        },
        ..Default::default()
    };
    render_system_prompt_combo(codes, vars, &opts)
}

/// Explicit-env core: [`inspect_system_prompts`] with `env`/`file_path`
/// carried by a `PromptLoadOptions` built from the given map (never process env).
pub fn inspect_system_prompts_with_env(
    env: &HashMap<String, String>,
    file_path: Option<&Path>,
    include_runtime_issues: bool,
) -> InspectOutcome {
    let opts = InspectOptions {
        load: PromptLoadOptions {
            env: Some(env.clone()),
            file_path: file_path.map(Path::to_path_buf),
        },
        include_runtime_issues,
    };
    inspect_system_prompts(&opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn write_prompts(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("system-prompts.md");
        std::fs::write(&path, body).expect("write prompts");
        path
    }

    fn catalog_at(path: PathBuf) -> (PromptCatalog, RenderOptions) {
        let load = PromptLoadOptions {
            env: None,
            file_path: Some(path),
        };
        (
            PromptCatalog::new(system_prompt_specs(), PromptCatalogConfig::default()),
            RenderOptions {
                load,
                ..Default::default()
            },
        )
    }

    #[test]
    fn specs_registry_shape_and_verbatim_anchors() {
        let specs = system_prompt_specs();
        assert_eq!(specs.len(), 32);
        assert_eq!(specs[0].code, "rotate_advise");
        assert_eq!(specs[31].code, "agy_watch_restart");
        let by_code: HashMap<&str, &PromptSpec> = specs.iter().map(|s| (s.code, s)).collect();
        assert_eq!(by_code["rotate_require"].required_vars, &["seat", "metric"]);
        assert!(by_code.contains_key("mail_leader_rule_anchor"));
        assert_eq!(by_code["rotate_retry"].max_chars, Some(320));
        assert_eq!(by_code["rotate_first_sentence"].max_chars, Some(500));
        assert_eq!(
            by_code["rotate_first_sentence"].required_vars,
            &["rotate_cmd"]
        );
        assert_eq!(by_code["mail_notify"].required_vars, &["read_cmd", "marker"]);
        assert_eq!(by_code["agy_watch_restart"].max_chars, Some(360));
        assert!(by_code["mail_notify"]
            .default_text
            .starts_with("[邮局] 你有新信："));
        // validate guards wired
        let mail_guard = by_code["mail_notify"].validate.expect("guard");
        assert!(mail_guard("no prefix").is_some());
        assert!(mail_guard("[邮局] {{marker}}").is_none());
        assert!(mail_guard("[邮局] two\nlines").is_some());
    }

    #[test]
    fn parse_markdown_sections_fences_and_issues() {
        let raw = "# title\r\n## [mail_notify]\r\n```prompt\r\n[邮局] A {{marker}}\r\n```\r\n## [watchdog_down] text after heading\r\n````prompt\r\nline1\r\n``` not a close (shorter fence)\r\nline2\r\n````\r\n## [seat_error]\r\nno fence here\r\n## [watchdog_stuck]\r\n```prompt\r\nunclosed body\r\n";
        let parsed = parse_prompt_markdown(raw);
        assert_eq!(parsed.get("mail_notify"), Some("[邮局] A {{marker}}"));
        assert_eq!(
            parsed.get("watchdog_down"),
            Some("line1\n``` not a close (shorter fence)\nline2")
        );
        let reasons: Vec<&str> = parsed.issues.iter().map(|i| i.reason.as_str()).collect();
        assert_eq!(reasons, vec!["missing_fence", "unclosed_fence"]);
        assert_eq!(parsed.issues[0].code, "seat_error");
        // empty body
        let parsed2 = parse_prompt_markdown("## [seat_error]\n```prompt\n   \n```\n");
        assert_eq!(parsed2.issues.len(), 1);
        assert_eq!(parsed2.issues[0].reason, "empty_body");
        assert!(parsed2.entries.is_empty());
        // heading shape strictness: uppercase code is not a section
        let parsed3 = parse_prompt_markdown("## [Seat_Error]\n```prompt\nx\n```\n");
        assert!(parsed3.entries.is_empty() && parsed3.issues.is_empty());
    }

    #[test]
    fn interpolate_single_pass_rules() {
        let v = vars(&[("seat", "leader"), ("empty", "")]);
        let defaults = vars(&[("metric", "阈值"), ("empty", "默认")]);
        // empty var WITH default -> default wins (JS order)
        assert_eq!(
            interpolate_prompt("{{seat}}/{{metric}}/{{empty}}/{{missing}}", &v, &defaults),
            "leader/阈值/默认/"
        );
        // empty var WITHOUT default -> stays empty
        let v2 = vars(&[("x", "")]);
        assert_eq!(interpolate_prompt("[{{x}}]", &v2, &vars(&[])), "[]");
        // single pass: replacement text is never re-expanded
        let v3 = vars(&[("a", "{{b}}"), ("b", "B")]);
        assert_eq!(interpolate_prompt("{{a}}", &v3, &vars(&[])), "{{b}}");
        // invalid placeholder shapes pass through untouched
        assert_eq!(
            interpolate_prompt("{{Seat}} {{a-b}} {{ ok }}", &v3, &vars(&[])),
            "{{Seat}} {{a-b}} {{ ok }}"
        );
        // unclosed placeholder passes through
        assert_eq!(interpolate_prompt("{{a", &v3, &vars(&[])), "{{a");
    }

    #[test]
    fn render_missing_file_uses_defaults_and_inspect_missing_entries_only_when_file_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (catalog, opts) = catalog_at(dir.path().join("absent.md"));
        let text = catalog
            .render("watchdog_down", &vars(&[("seat", "leader")]), &opts)
            .expect("render default");
        assert_eq!(text, "[WATCHDOG] leader 死且自愈失败，详见 work/status/watchdog.md");
        let inspect = catalog.inspect(&InspectOptions {
            load: opts.load.clone(),
            include_runtime_issues: false,
        });
        assert!(inspect.ok, "{:?}", inspect.issues);
        assert!(!inspect.exists);
        assert_eq!(inspect.codes.len(), 32);
        assert!(inspect.custom_codes.is_empty());
    }

    #[test]
    fn render_custom_valid_and_invalid_fallbacks() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Valid custom for watchdog_down; undeclared var for seat_error;
        // missing required var for mail_notify; guard failure for agy.
        let path = write_prompts(
            dir.path(),
            "## [watchdog_down]\n```prompt\nDOWN {{seat}}!!\n```\n## [seat_error]\n```prompt\nERR {{seat}} {{bogus}}\n```\n## [mail_notify]\n```prompt\n[邮局] {{marker}} only\n```\n## [agy_watch_restart]\n```prompt\nno anchor here\n```\n",
        );
        let (catalog, opts) = catalog_at(path);
        let meta = catalog
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &opts)
            .expect("render");
        assert_eq!(meta.text, "DOWN leader!!");
        assert!(meta.used_custom);
        assert!(meta.issue.is_none());

        // Load-time rejections (JS parity): the override never enters
        // the catalog, render falls back to the built-in default with
        // no render-level issue; the rejection reason surfaces via
        // inspect() load issues (asserted below).
        let meta2 = catalog
            .render_with_meta("seat_error", &vars(&[("seat", "leader")]), &opts)
            .expect("render");
        assert!(!meta2.used_custom, "undeclared var must fall back");
        assert!(meta2.issue.is_none(), "load-time rejection has no render issue (JS)");
        assert!(meta2.text.contains("leader"));

        let meta3 = catalog
            .render_with_meta("mail_notify", &vars(&[("read_cmd", "hc read"), ("marker", "M1")]), &opts)
            .expect("render");
        assert!(!meta3.used_custom);
        assert!(meta3.issue.is_none());
        assert!(meta3.text.starts_with("[邮局]"));

        let meta4 = catalog
            .render_with_meta("agy_watch_restart", &vars(&[]), &opts)
            .expect("render");
        assert!(!meta4.used_custom);
        assert!(meta4.issue.is_none());
        assert!(meta4.text.contains("$CODINGHUB_WATCH_SCRIPT"));

        // unknown code errors with the JS code
        let err = catalog.render("nope_code", &vars(&[]), &opts).expect_err("unknown");
        assert_eq!(err.code, "UNKNOWN_PROMPT_CODE", "{err}");

        // inspect: custom codes + issues incl. missing_entry for the rest
        let inspect = catalog.inspect(&InspectOptions {
            load: opts.load.clone(),
            include_runtime_issues: false,
        });
        assert!(!inspect.ok);
        assert_eq!(inspect.custom_codes, vec!["watchdog_down".to_string()]);
        let reasons: Vec<&str> = inspect.issues.iter().map(|i| i.reason.as_str()).collect();
        assert!(reasons.contains(&"undeclared_var"));
        assert!(reasons.contains(&"missing_required_var"));
        assert!(reasons.contains(&"guard_failed"));
        assert!(reasons.contains(&"missing_entry"));
        assert_eq!(reasons.iter().filter(|r| **r == "missing_entry").count(), 32 - 4);
    }

    #[test]
    fn render_length_caps_single_and_combo() {
        let dir = tempfile::tempdir().expect("tempdir");
        // watchdog_down default cap 240; custom of 241 chars must fall back.
        let long_body = "x".repeat(241);
        let path = write_prompts(
            dir.path(),
            &format!("## [watchdog_down]\n```prompt\n{long_body}\n```\n## [watchdog_stuck]\n```prompt\nSTUCK {{{{seat}}}}\n```\n"),
        );
        let (catalog, opts) = catalog_at(path);
        // 241 chars exceeds the load-time default cap (240): rejected at
        // load (JS), render silently uses the built-in default.
        let meta = catalog
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &opts)
            .expect("render");
        assert!(!meta.used_custom);
        assert!(meta.issue.is_none());
        assert!(meta.text.contains("死且自愈失败"));
        let inspect_len = catalog.inspect(&InspectOptions {
            load: opts.load.clone(),
            include_runtime_issues: false,
        });
        assert!(inspect_len.issues.iter().any(|i| {
            i.code == "watchdog_down" && i.reason == "length_cap_exceeded"
        }));
        // A per-call smaller single cap triggers the render-time
        // fallback issue (valid-at-load custom, too long for this call).
        let small_path = dir.path().join("small.md");
        std::fs::write(
            &small_path,
            "## [watchdog_down]\n```prompt\n0123456789ABCDEF0123456789\n```\n",
        )
        .expect("write small");
        let (catalog_small, opts_small) = catalog_at(small_path);
        let capped_opts = RenderOptions {
            max_single_chars: Some(10),
            ..opts_small.clone()
        };
        let meta_capped = catalog_small
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &capped_opts)
            .expect("render capped");
        assert!(!meta_capped.used_custom);
        assert_eq!(
            meta_capped.issue.as_ref().expect("render issue").reason,
            "length_cap_exceeded"
        );
        assert!(meta_capped.issue.expect("issue").detail.contains("单条上限 10"));

        // Combo: two customs whose template bodies exceed 500 joined.
        let path2 = write_prompts(
            dir.path(),
            &format!(
                "## [watchdog_down]\n```prompt\n{}\n```\n## [watchdog_broken]\n```prompt\n{}\n```\n",
                "y".repeat(240),
                "z".repeat(240)
            ),
        );
        let (catalog2, opts2) = catalog_at(path2);
        let combo_opts = ComboRenderOptions {
            load: opts2.load.clone(),
            ..Default::default()
        };
        let meta2 = catalog2
            .render_combo_with_meta(
                &["watchdog_down".to_string(), "watchdog_broken".to_string()],
                &vars(&[("seat", "leader")]),
                &combo_opts,
            )
            .expect("combo");
        assert!(!meta2.truncated);
        // 240 + "\n" + 240 = 481 <= 500 -> customs kept. Push a per-call
        // smaller combo cap to force fallback.
        assert!(meta2.text.starts_with("yyyy"), "customs kept under cap");
        let strict_opts = ComboRenderOptions {
            max_combo_chars: Some(100),
            ..combo_opts.clone()
        };
        let meta3 = catalog2
            .render_combo_with_meta(
                &["watchdog_down".to_string(), "watchdog_broken".to_string()],
                &vars(&[("seat", "leader")]),
                &strict_opts,
            )
            .expect("combo");
        assert!(meta3.text.contains("死且自愈失败"), "fallback default used: {}", meta3.text);
        assert!(meta3
            .issues
            .iter()
            .any(|i| i.reason == "length_cap_exceeded"));
    }

    #[test]
    fn combo_truncation_strict_and_dedup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (catalog, opts) = catalog_at(dir.path().join("absent.md"));
        let codes = vec![
            "watchdog_down".to_string(),
            "watchdog_down".to_string(),
            " watchdog_broken ".to_string(),
            "".to_string(),
            "watchdog_stuck".to_string(),
            "watchdog_survivor".to_string(),
        ];
        let combo_opts = ComboRenderOptions {
            load: opts.load.clone(),
            joiner: Some(" | ".to_string()),
            ..Default::default()
        };
        let meta = catalog
            .render_combo_with_meta(&codes, &vars(&[("seat", "leader")]), &combo_opts)
            .expect("combo");
        assert!(meta.truncated);
        assert_eq!(
            meta.codes,
            vec![
                "watchdog_down".to_string(),
                "watchdog_broken".to_string(),
                "watchdog_stuck".to_string()
            ]
        );
        assert!(meta
            .issues
            .iter()
            .any(|i| i.reason == "combo_limit_exceeded"));
        assert_eq!(meta.text.split(" | ").count(), 3);

        let strict_opts = ComboRenderOptions {
            strict_combo_count: true,
            ..combo_opts.clone()
        };
        let err = catalog
            .render_combo(&codes, &vars(&[("seat", "leader")]), &strict_opts)
            .expect_err("strict must throw");
        assert_eq!(err.code, "COMBO_LIMIT_EXCEEDED", "{err}");
        assert!(err.message.contains("(4 > 3)"), "{err}");
    }

    #[test]
    fn runtime_issues_roundtrip_and_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Valid-at-load custom (13 chars); a per-call cap of 3 forces the
        // render-time fallback, which is what runtime-issues persist.
        let path = write_prompts(
            dir.path(),
            "## [watchdog_down]\n```prompt\nDOWN {{seat}}\n```\n",
        );
        let (catalog, opts) = catalog_at(path.clone());
        let capped = RenderOptions {
            max_single_chars: Some(3),
            ..opts.clone()
        };
        let meta = catalog
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &capped)
            .expect("render capped");
        assert!(!meta.used_custom);
        assert!(meta.issue.is_some(), "render-time fallback carries an issue");
        assert_eq!(meta.issue.expect("issue").reason, "length_cap_exceeded");
        let rt_path = dir.path().join("system-prompts.md.runtime-issues.json");
        assert!(rt_path.is_file(), "runtime issues persisted beside the prompts file");
        let inspect = catalog.inspect(&InspectOptions {
            load: opts.load.clone(),
            include_runtime_issues: true,
        });
        assert!(inspect.issues.iter().any(|i| {
            i.reason == "length_cap_exceeded" && i.code == "watchdog_down"
        }), "{:?}", inspect.issues);
        // A clean render (no cap) clears the persisted runtime issues.
        let meta2 = catalog
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &opts)
            .expect("render clean");
        assert!(meta2.used_custom && meta2.issue.is_none());
        assert!(!rt_path.exists(), "runtime issues cleared after clean render");
    }

    #[test]
    fn resolve_path_priority() {
        let catalog = PromptCatalog::new(system_prompt_specs(), PromptCatalogConfig::default());
        let mut env = HashMap::new();
        env.insert("CODINGHUB_SYSTEM_PROMPTS_FILE".to_string(), "/tmp/x/prompts.md".to_string());
        assert_eq!(
            catalog.resolve_path(Some(&env)),
            PathBuf::from("/tmp/x/prompts.md")
        );
        env.remove("CODINGHUB_SYSTEM_PROMPTS_FILE");
        env.insert("XDG_CONFIG_HOME".to_string(), "/tmp/xdg".to_string());
        assert_eq!(
            catalog.resolve_path(Some(&env)),
            PathBuf::from("/tmp/xdg/codinghub/system-prompts.md")
        );
        env.remove("XDG_CONFIG_HOME");
        env.insert("HOME".to_string(), "/home/tester".to_string());
        assert_eq!(
            catalog.resolve_path(Some(&env)),
            PathBuf::from("/home/tester/.config/codinghub/system-prompts.md")
        );
    }

    #[test]
    fn legacy_default_transparently_upgrades_and_user_file_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = legacy_default_text("rotate_warn").expect("legacy rotate_warn");
        // Every changed code must have a legacy entry distinct from the
        // current default, and no other code may claim one.
        for code in [
            "rotate_warn",
            "rotate_retry",
            "rotate_instruct_auto",
            "watchdog_rss_high",
            "mail_stuck",
        ] {
            let spec = system_prompt_specs()
                .into_iter()
                .find(|s| s.code == code)
                .expect("spec");
            assert_ne!(legacy_default_text(code), None, "{code}");
            assert_ne!(legacy_default_text(code), Some(spec.default_text), "{code}");
        }
        assert_eq!(legacy_default_text("watchdog_down"), None);
        let body = format!(
            "## [rotate_warn]\n```prompt\n{legacy}\n```\n## [watchdog_down]\n```prompt\nDOWN {{{{seat}}}}!!\n```\n"
        );
        let path = write_prompts(dir.path(), &body);
        let bytes_before = std::fs::read(&path).expect("read before");
        let (catalog, opts) = catalog_at(path.clone());
        // ① Byte-identical to the legacy default -> new default renders,
        // usedCustom == false, and the user file bytes are unchanged.
        let meta = catalog
            .render_with_meta(
                "rotate_warn",
                &vars(&[("seat", "leader"), ("metric", "16 MB")]),
                &opts,
            )
            .expect("render legacy");
        assert!(!meta.used_custom, "legacy-identical entry is not custom");
        assert!(meta.text.contains("codinghub rotate leader --prepare"), "{}", meta.text);
        assert!(meta.text.contains("codinghub rotate leader --exec"), "{}", meta.text);
        assert!(!meta.text.contains("rotate.mjs"), "{}", meta.text);
        let bytes_after = std::fs::read(&path).expect("read after");
        assert_eq!(bytes_before, bytes_after, "user file must never be written");
        // ② A genuinely edited entry keeps the user's text verbatim.
        let meta2 = catalog
            .render_with_meta("watchdog_down", &vars(&[("seat", "leader")]), &opts)
            .expect("render custom");
        assert!(meta2.used_custom);
        assert_eq!(meta2.text, "DOWN leader!!");
        let inspect = catalog.inspect(&InspectOptions {
            load: opts.load.clone(),
            include_runtime_issues: false,
        });
        assert_eq!(inspect.custom_codes, vec!["watchdog_down".to_string()]);
        assert_eq!(std::fs::read(&path).expect("read final"), bytes_before);

        // A legacy body the user actually edited (one extra byte) is a
        // real customisation and must render as written.
        let edited = format!("{legacy} [用户自定义]");
        let path2 = write_prompts(
            dir.path(),
            &format!("## [rotate_warn]\n```prompt\n{edited}\n```\n"),
        );
        // write_prompts writes the same filename; use a fresh catalog.
        let (catalog2, opts2) = catalog_at(path2);
        let meta3 = catalog2
            .render_with_meta(
                "rotate_warn",
                &vars(&[("seat", "leader"), ("metric", "16 MB")]),
                &opts2,
            )
            .expect("render edited");
        assert!(meta3.used_custom, "edited legacy body stays custom");
        assert!(meta3.text.ends_with("[用户自定义]"), "{}", meta3.text);
    }

    #[test]
    fn default_texts_render_with_defaults() {
        // rotate_advise default metric=阈值 when var absent.
        let text = interpolate_with_spec(
            system_prompt_specs()
                .iter()
                .find(|s| s.code == "rotate_advise")
                .expect("spec")
                .default_text,
            &vars(&[("seat", "leader")]),
            system_prompt_specs()
                .iter()
                .find(|s| s.code == "rotate_advise")
                .expect("spec"),
        );
        assert!(text.contains("leader 当前会话存储达 阈值；"), "{text}");
        // mail_dead defaults orig_to/reason; required id absent -> empty.
        let specs = system_prompt_specs();
        let dead = specs.iter().find(|s| s.code == "mail_dead").expect("spec");
        let rendered = interpolate_with_spec(dead.default_text, &vars(&[]), dead);
        assert!(rendered.contains("原收件人 unknown"), "{rendered}");
        assert!(rendered.contains("原因 expired"), "{rendered}");
        // Built-in default prompts must never instruct seats to run retired `.mjs` scripts.
        for spec in &specs { assert!(!spec.default_text.contains(".mjs"), "built-in default for {} still contains .mjs: {}", spec.code, spec.default_text); }
    }

    #[test]
    fn c1691_889bdebb_user_file_upgrades_all_keeps_custom_and_resolves_new_anchor() {
        let specs = system_prompt_specs();
        let all_vars = vars(&[
            ("seat", "leader"), ("metric", "16 MB"), ("metric_note", ""), ("old_id8", "abcd1234"),
            ("fallback_line", ""), ("rotate_cmd", "codinghub rotate leader --complete"), ("transcript_file", "t.md"),
            ("read_cmd", "codinghub mail read"), ("marker", "M1"), ("id", "M1"), ("orig_to", "leader"),
            ("reason", "expired"), ("when", "60m"), ("ids", "M1"), ("term", "t1"),
            ("seat_note", ""), ("failures", "3"), ("limit_min", "3"), ("pending_file", ".pending-handoff.md"),
        ]);
        let mut md_889 = String::new();
        for s in specs.iter().filter(|s| s.code != "mail_leader_rule_anchor") {
            let body = if matches!(s.code, "rotate_require" | "rotate_first_sentence" | "watchdog_revived") { legacy_default_text(s.code).unwrap() } else { s.default_text };
            md_889.push_str(&format!("## [{}]\n```prompt\n{body}\n```\n\n", s.code));
        }
        let dir = tempfile::tempdir().unwrap(); let path = write_prompts(dir.path(), &md_889); let before = std::fs::read(&path).unwrap();
        let (cat, opts) = catalog_at(path.clone());
        for s in &specs {
            let meta = cat.render_with_meta(s.code, &all_vars, &opts).unwrap();
            assert_eq!(meta.text, interpolate_with_spec(s.default_text, &all_vars, s), "{}", s.code);
            if matches!(s.code, "rotate_require" | "rotate_first_sentence" | "watchdog_revived" | "mail_leader_rule_anchor") { assert!(!meta.used_custom, "{}", s.code); }
        }
        assert!(cat.render("mail_leader_rule_anchor", &all_vars, &opts).unwrap().contains("[leader 红线锚点]") && std::fs::read(&path).unwrap() == before);
        let path2 = dir.path().join("custom.md");
        std::fs::write(&path2, md_889.replace(legacy_default_text("watchdog_revived").unwrap(), "[CUSTOM] {{seat}}")).unwrap();
        let before2 = std::fs::read(&path2).unwrap();
        let (cat2, opts2) = catalog_at(path2.clone());
        let (mc, mu) = (cat2.render_with_meta("watchdog_revived", &all_vars, &opts2).unwrap(), cat2.render_with_meta("rotate_require", &all_vars, &opts2).unwrap());
        assert!(mc.used_custom && mc.text == "[CUSTOM] leader" && !mu.used_custom && mu.text.contains("超限硬性指令") && std::fs::read(&path2).unwrap() == before2);
    }

    #[test]
    fn t890_i606_leader_anchor_text_and_missing_vs_malformed_issues() {
        let exp = "非独奏只许派 `role: read` 的 subcli，禁起原生子代理";
        let spec = system_prompt_specs().into_iter().find(|s| s.code == "mail_leader_rule_anchor").unwrap();
        let md = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/defaults/system-prompts.md")).unwrap();
        assert!(spec.default_text.contains(exp) && !spec.default_text.contains("非独奏禁调 subcli") && md.contains(exp) && md.contains(spec.default_text));
        let dir = tempfile::tempdir().unwrap();
        let (cat, opts) = catalog_at(write_prompts(dir.path(), "## [watchdog_down]\n```prompt\n\n```\n## [watchdog_stuck]\n```prompt\nSTUCK {{bad_var}}\n```\n"));
        let ins = cat.inspect(&InspectOptions { load: opts.load, include_runtime_issues: false });
        let non_m: Vec<_> = ins.issues.iter().filter(|i| i.reason != "missing_entry").map(|i| (i.code.as_str(), i.reason.as_str())).collect();
        assert_eq!(ins.issues.iter().filter(|i| i.reason == "missing_entry").count(), system_prompt_specs().len() - 2);
        assert!(non_m.iter().any(|(c, _)| *c == "watchdog_down") && non_m.contains(&("watchdog_stuck", "undeclared_var")));
    }
}
