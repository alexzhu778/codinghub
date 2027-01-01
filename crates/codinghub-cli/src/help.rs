//! Command specs and localized help rendering (mirrors `COMMAND_SPECS` in
//! `cli/chub.mjs:272-424`, updated to the Stage-185 native RPC methods).

use crate::locales;

/// One row of the frozen command table.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    pub key: &'static str,
    pub usage: &'static str,
    pub summary_key: &'static str,
    pub method: &'static str,
    pub op: Option<&'static str>,
}

/// The frozen command table (order matches the JS `COMMAND_SPECS`).
pub const SPECS: &[Spec] = &[
    Spec { key: "status", usage: "codinghub status [--json]", summary_key: "cmd.status.summary", method: "core.health", op: None },
    Spec { key: "resolve", usage: "codinghub resolve [--json] [--project-root <dir>]", summary_key: "cmd.resolve.summary", method: "project.resolve", op: None },
    Spec { key: "who", usage: "codinghub who [--json] [--project-root <dir>]", summary_key: "cmd.who.summary", method: "who.list", op: None },
    Spec { key: "hc ls", usage: "codinghub hc ls [--all] [--json] [--project-root <dir>]", summary_key: "cmd.hcLs.summary", method: "hc.list", op: None },
    Spec { key: "hc get", usage: "codinghub hc get <term> [--json] [--project-root <dir>]", summary_key: "cmd.hcGet.summary", method: "hc.get", op: None },
    Spec { key: "mail read", usage: "codinghub mail read [--role <role>] [--json] [--project-root <dir>]", summary_key: "cmd.mailRead.summary", method: "mail.read", op: None },
    Spec { key: "mail list", usage: "codinghub mail list [--json] [--project-root <dir>]", summary_key: "cmd.mailList.summary", method: "mail.admin.list", op: None },
    Spec { key: "mail recall", usage: "codinghub mail recall <id> [--project-root <dir>]", summary_key: "cmd.mailRecall.summary", method: "mail.admin.recall", op: None },
    Spec { key: "mail retry", usage: "codinghub mail retry <id> [--project-root <dir>]", summary_key: "cmd.mailRetry.summary", method: "mail.admin.retry", op: None },
    Spec { key: "mail requeue", usage: "codinghub mail requeue <id> [--project-root <dir>]", summary_key: "cmd.mailRequeue.summary", method: "mail.admin.requeue", op: None },
    Spec { key: "send", usage: "codinghub send <to> --type <t> [...] | --next-id", summary_key: "cmd.send.summary", method: "mail.send / coord.nextId", op: None },
    Spec { key: "read", usage: "codinghub read <category> [selector] [--latest N]", summary_key: "cmd.read.summary", method: "ledger.read", op: None },
    Spec { key: "subcli", usage: "codinghub subcli <subcmd> [args...]", summary_key: "cmd.subcli.summary", method: "subcli.*", op: None },
    Spec { key: "rotate", usage: "codinghub rotate <args...>", summary_key: "cmd.rotate.summary", method: "rotate.*", op: None },
    Spec { key: "revive", usage: "codinghub revive <args...>", summary_key: "cmd.revive.summary", method: "seat.revive", op: None },
    Spec { key: "watchdog", usage: "codinghub watchdog [tick|start|stop] [args...]", summary_key: "cmd.watchdog.summary", method: "watchdog.*", op: None },
    Spec { key: "seat-env", usage: "codinghub seat-env [--project-root <dir> | --all]", summary_key: "cmd.seatEnv.summary", method: "seat.env", op: None },
    Spec { key: "decision", usage: "codinghub decision <--next-id|--append|--amend> [options]", summary_key: "cmd.decision.summary", method: "decision.*", op: None },
    Spec { key: "mcp", usage: "codinghub mcp [config] [options]", summary_key: "cmd.mcp.summary", method: "mcp.stdio", op: None },
    Spec { key: "schedule", usage: "codinghub schedule <list|add|enable|disable|run|delete> [options]", summary_key: "cmd.schedule.summary", method: "schedule.*", op: None },
    Spec { key: "lang", usage: "codinghub lang [zh|en|auto] [--json]", summary_key: "cmd.lang.summary", method: "local.lang", op: None },
    Spec { key: "version", usage: "codinghub version [--json]", summary_key: "cmd.version.summary", method: "local.version", op: None },
    Spec { key: "auth", usage: "codinghub auth [--store web|default] [status|token|close-token|passwd [--password <p>]]", summary_key: "cmd.auth.summary", method: "local.auth", op: None },
    Spec { key: "health-probe", usage: "codinghub health-probe", summary_key: "cmd.healthProbe.summary", method: "local.health-probe", op: None },
];

/// Finds a spec by key.
pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

fn summary(spec: &Spec, lang: &str) -> String {
    // `auth` / `health-probe` are Rust-CLI additions without locale keys in
    // the frozen JS bundles; keep their summaries local to the table.
    match (spec.key, lang) {
        ("auth", "zh") => "管理独立鉴权库状态、配对 Token 与密码（离线可用）".to_string(),
        ("auth", _) => "Manage the standalone auth store, pairing token and password (works offline)".to_string(),
        ("health-probe", "zh") => "探测门户健康态并按阈值自动重启（离线可用）".to_string(),
        ("health-probe", _) => "Probe portal health and auto-restart past the failure threshold (works offline)".to_string(),
        _ => locales::t(lang, spec.summary_key, &[]),
    }
}

/// Renders the top-level help (no connection required).
pub fn format_top_help(lang: &str) -> String {
    let mut lines: Vec<String> = vec![
        locales::t(lang, "help.top.title", &[]),
        String::new(),
        locales::t(lang, "help.top.usage", &[]),
        String::new(),
        locales::t(lang, "help.top.commands", &[]),
    ];
    for s in SPECS {
        lines.push(format!("  {:<56} {}", s.usage, summary(s, lang)));
    }
    lines.push(String::new());
    lines.push(locales::t(lang, "help.top.globalOptions", &[]));
    for key in ["help.top.optHelp", "help.top.optVersion", "help.top.optLang", "help.top.optJson", "help.top.optProjectRoot", "help.top.optIdempotencyKey"] {
        lines.push(locales::t(lang, key, &[]));
    }
    lines.push(String::new());
    lines.push(locales::t(lang, "help.top.envVars", &[]));
    for key in ["help.top.envCoreSock", "help.top.envTest", "help.top.envRetries", "help.top.envLang"] {
        lines.push(locales::t(lang, key, &[]));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Renders help for one command key.
pub fn format_command_help(key: &str, lang: &str) -> String {
    let Some(spec) = spec(key) else {
        return format_top_help(lang);
    };
    let mut lines: Vec<String> = vec![
        locales::t(lang, "help.command.usage", &[("usage", spec.usage.to_string())]),
        locales::t(lang, "help.command.description", &[("summary", summary(spec, lang))]),
    ];
    match spec.op {
        Some(op) => lines.push(locales::t(lang, "help.command.rpcMethodOp", &[("method", spec.method.to_string()), ("op", op.to_string())])),
        None => lines.push(locales::t(lang, "help.command.rpcMethod", &[("method", spec.method.to_string())])),
    }
    let extra_key = match key {
        "send" => Some("help.send.extra"),
        "read" => Some("help.read.extra"),
        "subcli" => Some("help.subcli.extra"),
        "watchdog" => Some("help.watchdog.extra"),
        "mcp" => Some("help.mcp.extra"),
        "schedule" => Some("help.schedule.extra"),
        "lang" => Some("help.lang.extra"),
        "decision" => Some("help.decision.extra"),
        _ => None,
    };
    if let Some(extra) = extra_key {
        lines.push(locales::t(lang, extra, &[]));
    } else if spec.op.is_some() {
        lines.push(locales::t(lang, "help.ops.optionalOptions", &[]));
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Renders group help (`hc` / `mail`).
pub fn format_group_help(group: &str, lang: &str) -> String {
    let prefix = format!("{group} ");
    let mut lines: Vec<String> = vec![
        locales::t(lang, "help.group.usage", &[("group", group.to_string())]),
        String::new(),
        locales::t(lang, "help.group.subcommands", &[]),
    ];
    for s in SPECS.iter().filter(|s| s.key.starts_with(prefix.as_str())) {
        lines.push(format!("  {:<56} {}", s.usage, summary(s, lang)));
    }
    lines.push(String::new());
    lines.join("\n")
}
