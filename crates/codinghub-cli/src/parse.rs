#![allow(clippy::result_large_err)]

//! Argument parsing into a unified [`Action`] (help / local / RPC).
//! Local validation mirrors `cli/chub.mjs` parsers; RPC params are built
//! from the frozen `codinghub-rpc-types` DTOs and serialized to JSON values.

use crate::help;
use crate::locales;
use crate::util;
use codinghub_rpc_types::{
    CoordNextIdParams, DecisionAmendParams, DecisionAppendParams, DecisionNextIdParams, HcGetParams, HcListParams,
    LedgerCategory, LedgerReadParams, MailAdminActionParams, MailAdminListParams, MailReadParams, MailSendParams,
    MailType, ProjectResolveParams, ReviveParams, RotateActionParams, RotateSearchParams, ScheduleTask, ScheduleTrigger,
    ScheduleUpsertParams, SeatEnvParams, SubcliAdoptParams, SubcliCancelParams, SubcliDiscardParams, SubcliGcParams,
    SubcliKickoffParams, SubcliMergeParams, SubcliReapParams, SubcliResumeParams, SubcliRole, SubcliRollbackParams,
    SubcliStatusParams, SubcliTaskParams, SubcliWorktreeCreateParams, SubcliWorktreeParams, WatchdogStartParams,
    WatchdogStopParams, WatchdogTickParams, WhoListParams,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Execution context for parsing: environment, cwd, effective language.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub env: HashMap<String, String>,
    pub cwd: PathBuf,
    pub lang: String,
}

impl Ctx {
    /// Localized template rendering.
    pub fn t(&self, key: &str, vars: &[(&str, String)]) -> String {
        locales::t(&self.lang, key, vars)
    }
    /// Shorthand for a localized message with no variables.
    pub fn msg(&self, key: &str) -> String {
        self.t(key, &[])
    }
    /// Absolutizes a path argument against the cwd (lexical).
    pub fn absolutize(&self, raw: &str) -> String {
        util::absolutize(&self.cwd, Path::new(raw.trim())).to_string_lossy().into_owned()
    }
}

/// A single RPC invocation to perform.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcAction {
    pub cmd_key: String,
    pub method: String,
    pub params: Value,
    pub json: bool,
    pub timeout_ms: Option<u64>,
    pub idempotency_key: Option<String>,
}

/// What the CLI should do next.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Help(String),
    Error { message: String, exit_code: i32 },
    Version { json: bool },
    LangShow { json: bool },
    LangSet { pref: String, json: bool },
    McpServe { role: Option<String> },
    McpConfig { engine: String, command: String, role: Option<String>, json: bool },
    ClaudeStatusline(Vec<String>),
    ClaudeStatuslineRender(Vec<String>),
    ClaudeStopHook,
    WatchOnce(Vec<String>),
    CodexFaFlags(Vec<String>),
    CodexPreResume(Vec<String>),
    GenEngines(Vec<String>),
    Auth(Vec<String>),
    Scaffold(Vec<String>),
    HealthProbe,
    SubcliAttach { job: String, project_root: Option<String> },
    Rpc(RpcAction),
}

fn err2(message: String) -> Action {
    Action::Error { message, exit_code: 2 }
}

fn help_action(text: String) -> Action {
    Action::Help(text)
}

/// Splits `--flag=value` into (`--flag`, Some(value)).
fn split_flag(token: &str) -> (&str, Option<String>) {
    match token.find('=') {
        Some(eq) => (&token[..eq], Some(token[eq + 1..].to_string())),
        None => (token, None),
    }
}

/// Takes a flag value from the inline `=value` or the next token.
fn take_value(rest: &[String], idx: &mut usize, inline: Option<String>, missing: String) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    if *idx + 1 >= rest.len() {
        return Err(missing);
    }
    *idx += 1;
    Ok(rest[*idx].clone())
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn dbl<T>(opt: Option<T>) -> Option<Option<T>> {
    opt.map(Some)
}

fn project_root_value(ctx: &Ctx, rest: &[String], idx: &mut usize, inline: Option<String>) -> Result<String, Action> {
    match take_value(rest, idx, inline, ctx.msg("error.projectRootMissing")) {
        Ok(v) if !v.trim().is_empty() => Ok(ctx.absolutize(&v)),
        Ok(_) => Err(err2(ctx.msg("error.projectRootMissing"))),
        Err(m) => Err(err2(m)),
    }
}

fn positive_value(ctx: &Ctx, raw: &str, err_key: &str) -> Result<u64, Action> {
    match util::parse_positive_strict(raw) {
        Some(v) => Ok(v),
        None => Err(err2(ctx.t(err_key, &[("value", raw.to_string())]))),
    }
}

struct TopFlags {
    json: bool,
    project_root: Option<String>,
    idempotency_key: Option<String>,
    timeout_ms: Option<u64>,
}

/// Extracts `--json`, `--project-root`, `--idempotency-key`, `--timeout-ms`
/// from a token list; remaining tokens are returned untouched.
fn extract_top_flags(ctx: &Ctx, rest: &[String], command: &str) -> Result<(TopFlags, Vec<String>), Action> {
    let mut flags = TopFlags { json: false, project_root: None, idempotency_key: None, timeout_ms: None };
    let mut remaining = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        let (name, inline) = split_flag(token);
        match name {
            "--json" if inline.is_none() => flags.json = true,
            "--project-root" => {
                flags.project_root = Some(project_root_value(ctx, rest, &mut i, inline)?);
            }
            "--idempotency-key" => match take_value(rest, &mut i, inline, ctx.msg("error.idempotencyKeyMissing")) {
                Ok(v) if !v.trim().is_empty() => flags.idempotency_key = Some(v.trim().to_string()),
                Ok(_) => return Err(err2(ctx.msg("error.idempotencyKeyMissing"))),
                Err(m) => return Err(err2(m)),
            },
            "--timeout-ms" => match take_value(rest, &mut i, inline, ctx.msg("error.timeoutMsMissing")) {
                Ok(v) if !v.trim().is_empty() => {
                    flags.timeout_ms = Some(positive_value(ctx, &v, "error.timeoutMsPositive")?);
                }
                Ok(_) => return Err(err2(ctx.msg("error.timeoutMsMissing"))),
                Err(m) => return Err(err2(m)),
            },
            _ => {
                let _ = command;
                remaining.push(token.clone());
            }
        }
        i += 1;
    }
    Ok((flags, remaining))
}

fn rpc(cmd_key: &str, method: &str, params: Value, json: bool, timeout_ms: Option<u64>, idem: Option<String>) -> Action {
    Action::Rpc(RpcAction {
        cmd_key: cmd_key.to_string(),
        method: method.to_string(),
        params,
        json,
        timeout_ms,
        idempotency_key: idem,
    })
}

/// Entry point: parses the (lang-flag-stripped) argument vector.
pub fn parse_cli(ctx: &Ctx, args: &[String]) -> Action {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        return help_action(help::format_top_help(&ctx.lang));
    }
    if args[0] == "help" {
        if args.len() > 1 {
            let second = args.get(2).map(String::as_str).unwrap_or("");
            let k2 = format!("{} {}", args[1], second);
            let k2 = k2.trim();
            if help::spec(k2).is_some() {
                return help_action(help::format_command_help(k2, &ctx.lang));
            }
            if help::spec(&args[1]).is_some() {
                return help_action(help::format_command_help(&args[1], &ctx.lang));
            }
            if args[1] == "hc" || args[1] == "mail" {
                return help_action(help::format_group_help(&args[1], &ctx.lang));
            }
        }
        return help_action(help::format_top_help(&ctx.lang));
    }
    let head = args[0].as_str();
    let rest = &args[1..];
    match head {
        "lang" => parse_lang(ctx, rest),
        "-v" | "--version" | "version" => parse_version(ctx, rest),
        "mcp" => parse_mcp(ctx, rest),
        "auth" => {
            if rest.iter().any(|a| a == "-h" || a == "--help") {
                // --help only counts as the auth subcommand's first token in JS;
                // honour it at the head position, otherwise defer to auth-cli.
                if matches!(rest.first().map(String::as_str), Some("-h" | "--help" | "help")) {
                    return Action::Auth(rest.to_vec());
                }
            }
            Action::Auth(rest.to_vec())
        }
        "health-probe" => {
            if rest.first().is_some_and(|a| a == "-h" || a == "--help") {
                help_action(help::format_command_help("health-probe", &ctx.lang))
            } else {
                Action::HealthProbe
            }
        }
        "claude-statusline" => Action::ClaudeStatusline(rest.to_vec()),
        "scaffold" => Action::Scaffold(rest.to_vec()),
        "claude-statusline-render" => Action::ClaudeStatuslineRender(rest.to_vec()),
        "claude-stop-hook" => Action::ClaudeStopHook,
        "leader-pretool-hook" => {
            let mut v = vec!["__codinghub_hook__:leader-pretool-hook".to_string()];
            v.extend(rest.iter().cloned());
            Action::ClaudeStatuslineRender(v)
        }
        "agy-pretool-hook" => {
            let mut v = vec!["__codinghub_hook__:agy-pretool-hook".to_string()];
            v.extend(rest.iter().cloned());
            Action::ClaudeStatuslineRender(v)
        }
        "agy-hook-selftest" => {
            let mut v = vec!["__codinghub_hook__:agy-hook-selftest".to_string()];
            v.extend(rest.iter().cloned());
            Action::ClaudeStatuslineRender(v)
        }
        "watch-once" => Action::WatchOnce(rest.to_vec()),
        "codex-fa-flags" => Action::CodexFaFlags(rest.to_vec()),
        "codex-pre-resume" => Action::CodexPreResume(rest.to_vec()),
        "gen-engines" => Action::GenEngines(rest.to_vec()),
        "send" => parse_send(ctx, rest),
        "read" => parse_read(ctx, rest),
        "schedule" => parse_schedule(ctx, rest),
        "subcli" => parse_subcli(ctx, rest),
        "rotate" => parse_rotate(ctx, rest),
        "revive" => parse_revive(ctx, rest),
        "seat-env" => parse_seat_env(ctx, rest),
        "decision" => parse_decision(ctx, rest),
        "watchdog" => parse_watchdog(ctx, rest),
        "mail" => parse_mail(ctx, args),
        "hc" => {
            if args.len() == 1 || args[1] == "-h" || args[1] == "--help" {
                return help_action(help::format_group_help("hc", &ctx.lang));
            }
            let candidate = format!("hc {}", args[1]);
            if help::spec(&candidate).is_none() {
                return err2(ctx.t("error.groupUnknownSub", &[("group", "hc".to_string()), ("sub", args[1].clone())]));
            }
            parse_native(ctx, &candidate, &args[2..])
        }
        "status" | "resolve" | "who" => parse_native(ctx, head, rest),
        other => err2(ctx.t("error.unknownCommandTop", &[("command", other.to_string())])),
    }
}

// ---------------------------------------------------------------------------
// Native spec commands: status / resolve / who / hc ls / hc get / mail read
// ---------------------------------------------------------------------------

fn parse_native(ctx: &Ctx, cmd_key: &str, rest: &[String]) -> Action {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help(cmd_key, &ctx.lang));
    }
    let allow_all = cmd_key == "hc ls";
    let allow_project_root = cmd_key != "status";
    let allow_role = cmd_key == "mail read";
    let mut json = false;
    let mut all = false;
    let mut project_root: Option<String> = None;
    let mut role: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        let (name, inline) = split_flag(token);
        match name {
            "--json" if inline.is_none() => json = true,
            "--all" if inline.is_none() => {
                if !allow_all {
                    return err2(ctx.t("error.commandUnsupportedAll", &[("command", cmd_key.to_string())]));
                }
                all = true;
            }
            "--project-root" => {
                if !allow_project_root {
                    return err2(ctx.t("error.commandUnsupportedProjectRoot", &[("command", cmd_key.to_string())]));
                }
                match project_root_value(ctx, rest, &mut i, inline) {
                    Ok(v) => project_root = Some(v),
                    Err(e) => return e,
                }
            }
            "--role" => {
                if !allow_role {
                    return err2(ctx.t("error.commandUnsupportedRole", &[("command", cmd_key.to_string())]));
                }
                match take_value(rest, &mut i, inline, ctx.msg("error.roleMissingValue")) {
                    Ok(v) if !v.trim().is_empty() => role = Some(v.trim().to_string()),
                    Ok(_) => return err2(ctx.msg("error.roleMissingValue")),
                    Err(m) => return err2(m),
                }
            }
            "--" => {
                positionals.extend_from_slice(&rest[i + 1..]);
                break;
            }
            _ => {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", cmd_key.to_string())]));
                }
                positionals.push(token.clone());
            }
        }
        i += 1;
    }
    let usage = help::spec(cmd_key).map(|s| s.usage).unwrap_or("");
    if cmd_key == "hc get" {
        if positionals.is_empty() {
            return err2(ctx.t("error.missingPositional", &[("name", "terminal".to_string()), ("usage", usage.to_string())]));
        }
        if positionals.len() > 1 {
            return err2(ctx.t("error.extraArgsWithUsage", &[("args", positionals[1..].join(" ")), ("usage", usage.to_string())]));
        }
        let params = HcGetParams {
            terminal: Some(positionals[0].clone()),
            id: None,
            address: None,
            fresh: None,
            project_root,
            include_core_seat_state: None,
            include_foreground: None,
            extra: Default::default(),
        };
        return rpc(cmd_key, "hc.get", to_value(&params), json, None, None);
    }
    if !positionals.is_empty() {
        return err2(ctx.t("error.extraArgsWithUsage", &[("args", positionals.join(" ")), ("usage", usage.to_string())]));
    }
    match cmd_key {
        "status" => rpc(cmd_key, "core.health", Value::Object(Map::new()), json, None, None),
        "resolve" => rpc(cmd_key, "project.resolve", to_value(&ProjectResolveParams { project_root, extra: Default::default() }), json, None, None),
        "who" => rpc(cmd_key, "who.list", to_value(&WhoListParams { project_root, extra: Default::default() }), json, None, None),
        "hc ls" => rpc(
            cmd_key,
            "hc.list",
            to_value(&HcListParams {
                all: if all { Some(true) } else { None },
                fresh: None,
                project_root,
                include_core_seat_state: None,
                include_foreground: None,
                extra: Default::default(),
            }),
            json,
            None,
            None,
        ),
        "mail read" => rpc(
            cmd_key,
            "mail.read",
            to_value(&MailReadParams { project_root, role, rearm_instruction: None, extra: Default::default() }),
            json,
            None,
            None,
        ),
        _ => err2(ctx.t("error.unknownCommandTop", &[("command", cmd_key.to_string())])),
    }
}

// ---------------------------------------------------------------------------
// mail group
// ---------------------------------------------------------------------------

fn parse_mail(ctx: &Ctx, args: &[String]) -> Action {
    if args.len() == 1 || args[1] == "-h" || args[1] == "--help" {
        return help_action(help::format_group_help("mail", &ctx.lang));
    }
    let sub = args[1].as_str();
    let rest = &args[2..];
    match sub {
        "read" => parse_native(ctx, "mail read", rest),
        "list" => {
            if rest.first().is_some_and(|a| a == "-h" || a == "--help") {
                return help_action(help::format_command_help("mail list", &ctx.lang));
            }
            match extract_top_flags(ctx, rest, "mail list") {
                Ok((flags, remaining)) => {
                    if let Some(extra) = remaining.first() {
                        if extra.starts_with('-') {
                            return err2(ctx.t("error.unknownOption", &[("token", extra.clone()), ("command", "mail list".to_string())]));
                        }
                        return err2(ctx.t("error.extraArgsWithUsage", &[("args", remaining.join(" ")), ("usage", "codinghub mail list [--json] [--project-root <dir>]".to_string())]));
                    }
                    rpc(
                        "mail list",
                        "mail.admin.list",
                        to_value(&MailAdminListParams { project_root: flags.project_root, extra: Default::default() }),
                        flags.json,
                        flags.timeout_ms,
                        flags.idempotency_key,
                    )
                }
                Err(a) => a,
            }
        }
        "recall" | "retry" | "requeue" | "dead" | "copied" => {
            let cmd_key = format!("mail {sub}");
            if rest.first().is_some_and(|a| a == "-h" || a == "--help") {
                return help_action(help::format_command_help(&cmd_key, &ctx.lang));
            }
            let (flags, remaining) = match extract_top_flags(ctx, rest, &cmd_key) {
                Ok(v) => v,
                Err(a) => return a,
            };
            // `--role` is not part of TopFlags; pull it out of the remainder.
            let mut role: Option<String> = None;
            let mut positionals: Vec<String> = Vec::new();
            let mut j = 0;
            while j < remaining.len() {
                let token = &remaining[j];
                let (name, inline) = split_flag(token);
                if name == "--role" {
                    match take_value(&remaining, &mut j, inline.clone(), ctx.msg("error.roleMissingValue")) {
                        Ok(v) if !v.trim().is_empty() => role = Some(v.trim().to_string()),
                        Ok(_) => return err2(ctx.msg("error.roleMissingValue")),
                        Err(m) => return err2(m),
                    }
                } else if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", cmd_key.clone())]));
                } else {
                    positionals.push(token.clone());
                }
                j += 1;
            }
            let usage = help::spec(&cmd_key).map(|s| s.usage.to_string()).unwrap_or_default();
            if positionals.is_empty() {
                return err2(ctx.t("error.missingPositional", &[("name", "id".to_string()), ("usage", usage)]));
            }
            if positionals.len() > 1 {
                return err2(ctx.t("error.extraArgsWithUsage", &[("args", positionals[1..].join(" ")), ("usage", usage)]));
            }
            let id = positionals[0].clone();
            let params = MailAdminActionParams {
                project_root: flags.project_root,
                action: Some(sub.to_string()),
                id: Some(id.clone()),
                mail_id: Some(id),
                role,
                stash_id: None,
                extra: Default::default(),
            };
            rpc(&cmd_key, &format!("mail.admin.{sub}"), to_value(&params), flags.json, flags.timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)), flags.idempotency_key)
        }
        _ => err2(ctx.t("error.mailUnknownSub", &[("sub", sub.to_string())])),
    }
}

// ---------------------------------------------------------------------------
// send (+ --file I-508 validation)
// ---------------------------------------------------------------------------

const SEND_VALUE_FLAGS: &[&str] = &[
    "--from", "--type", "--stage", "--id", "--round", "--verdict", "--pass", "--fail", "--block",
    "--code", "--metric", "--role", "--project-root", "--bound-native-id", "--system-code",
    "--idempotency-key", "--wait-timeout-ms", "--external-from", "--summary", "--file",
];
const SEND_BOOL_FLAGS: &[&str] = &[
    "--wait", "--clear-draft", "--force", "--bypass-rotate-queue", "--next-id", "--session-scoped", "--urgent", "--json",
];

#[derive(Default)]
struct SendOpts {
    project_root: Option<String>,
    from: Option<String>,
    type_: Option<String>,
    stage: Option<String>,
    id: Option<String>,
    round: Option<String>,
    verdict: Option<String>,
    pass: Option<String>,
    fail: Option<String>,
    block: Option<String>,
    code: Option<String>,
    metric: Option<String>,
    role: Option<String>,
    bound_native_id: Option<String>,
    system_code: Option<String>,
    idempotency_key: Option<String>,
    wait_timeout_ms: Option<i64>,
    external_from: Option<String>,
    summary: Option<String>,
    file: Option<String>,
    wait: bool,
    clear_draft: bool,
    force: bool,
    bypass_rotate_queue: bool,
    session_scoped: bool,
    urgent: bool,
    next_id: bool,
    json: bool,
}

fn parse_send(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("send", &ctx.lang));
    }
    let mut opts = SendOpts::default();
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "--" {
            pos.extend_from_slice(&rest[i + 1..]);
            break;
        }
        if SEND_BOOL_FLAGS.contains(&token.as_str()) {
            match token.as_str() {
                "--wait" => opts.wait = true,
                "--clear-draft" => opts.clear_draft = true,
                "--force" => opts.force = true,
                "--bypass-rotate-queue" => opts.bypass_rotate_queue = true,
                "--session-scoped" => opts.session_scoped = true,
                "--urgent" => opts.urgent = true,
                "--next-id" => opts.next_id = true,
                "--json" => opts.json = true,
                _ => {}
            }
            i += 1;
            continue;
        }
        let (name, inline) = split_flag(token);
        if SEND_VALUE_FLAGS.contains(&name) {
            let value = match take_value(rest, &mut i, inline, ctx.t("error.flagMissingValue", &[("flag", name.to_string())])) {
                Ok(v) => v,
                Err(m) => return err2(m),
            };
            if value.trim().is_empty() {
                return err2(ctx.t("error.flagEmptyValue", &[("flag", name.to_string())]));
            }
            if name != "--project-root" && value.starts_with('-') {
                return err2(ctx.t("error.flagStartsWithDash", &[("flag", name.to_string()), ("value", value.clone())]));
            }
            let trimmed = value.trim().to_string();
            match name {
                "--project-root" => opts.project_root = Some(ctx.absolutize(&trimmed)),
                "--wait-timeout-ms" => match util::parse_positive_strict(&trimmed) {
                    Some(v) => opts.wait_timeout_ms = Some(v as i64),
                    None => return err2(ctx.t("error.waitTimeoutPositive", &[("value", trimmed)])),
                },
                "--from" => opts.from = Some(trimmed),
                "--type" => opts.type_ = Some(trimmed),
                "--stage" => opts.stage = Some(trimmed),
                "--id" => opts.id = Some(trimmed),
                "--round" => opts.round = Some(trimmed),
                "--verdict" => opts.verdict = Some(trimmed),
                "--pass" => opts.pass = Some(trimmed),
                "--fail" => opts.fail = Some(trimmed),
                "--block" => opts.block = Some(trimmed),
                "--code" => opts.code = Some(trimmed),
                "--metric" => opts.metric = Some(trimmed),
                "--role" => opts.role = Some(trimmed),
                "--bound-native-id" => opts.bound_native_id = Some(trimmed),
                "--system-code" => opts.system_code = Some(trimmed),
                "--idempotency-key" => opts.idempotency_key = Some(trimmed),
                "--external-from" => opts.external_from = Some(trimmed),
                "--summary" => opts.summary = Some(trimmed),
                "--file" => opts.file = Some(trimmed),
                _ => {}
            }
            i += 1;
            continue;
        }
        if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "send".to_string())]));
        }
        pos.push(token.clone());
        i += 1;
    }

    if opts.next_id {
        if !pos.is_empty() {
            return err2(ctx.t("error.nextIdExtra", &[("args", pos.join(" "))]));
        }
        if opts.file.is_some() {
            return err2(invalid_file_message(ctx, "", " --file cannot be used with --next-id"));
        }
        let params = CoordNextIdParams {
            project_root: opts.project_root,
            idempotency_key: opts.idempotency_key,
            extra: Default::default(),
        };
        return rpc("send --next-id", "coord.nextId", to_value(&params), opts.json, None, None);
    }

    let Some(to) = pos.first().cloned() else {
        return err2(ctx.msg("error.sendMissingTo"));
    };
    let free_text: Vec<String> = pos[1..].to_vec();

    if let Some(file) = &opts.file
        && let Err(message) = validate_send_file(ctx, file, opts.project_root.as_deref()) {
            return err2(message);
        }

    let scalar = |v: &Option<String>| dbl(v.clone().map(codinghub_rpc_types::ScalarValue::String));
    let params = MailSendParams {
        project_root: opts.project_root,
        to: Some(to),
        // type_field: Some(Some(type)) when present, Some(None) when null.
        type_field: match &opts.type_ {
            Some(t) => Some(Some(MailType::from(t.clone()))),
            None => Some(None),
        },
        stage: scalar(&opts.stage),
        id: scalar(&opts.id),
        round: scalar(&opts.round),
        verdict: scalar(&opts.verdict),
        pass: scalar(&opts.pass),
        fail: scalar(&opts.fail),
        block: scalar(&opts.block),
        code: scalar(&opts.code),
        metric: scalar(&opts.metric),
        role: scalar(&opts.role),
        from: opts.from,
        external_from: opts.external_from,
        summary: opts.summary,
        free_text: Some(Some(free_text)),
        wait: Some(opts.wait),
        wait_timeout_ms: Some(opts.wait_timeout_ms),
        bypass_rotate_queue: Some(opts.bypass_rotate_queue),
        session_scoped: Some(opts.session_scoped),
        bound_native_id: opts.bound_native_id,
        system_code: opts.system_code,
        urgent: Some(opts.urgent),
        clear_draft: Some(opts.clear_draft),
        force: Some(opts.force),
        idempotency_key: opts.idempotency_key.clone(),
        file: opts.file,
        ..Default::default()
    };
    let timeout_ms = if opts.wait {
        let base = opts.wait_timeout_ms.unwrap_or(600_000);
        Some(std::cmp::max(660_000u64, (base + 60_000) as u64))
    } else {
        None
    };
    rpc("send", "mail.send", to_value(&params), opts.json, timeout_ms, opts.idempotency_key)
}

fn invalid_file_message(ctx: &Ctx, raw: &str, reason: &str) -> String {
    if ctx.lang == "zh" {
        format!("[INVALID_PARAMS] --file 路径无效：{raw}（{reason}）")
    } else {
        format!("[INVALID_PARAMS] invalid --file path: {raw} ({reason})")
    }
}

fn canon_or_abs(cwd: &Path, path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| util::absolutize(cwd, path))
}

fn active_stage_name(root: &Path) -> Option<String> {
    let stages = root.join("work/stages");
    let entries = std::fs::read_dir(&stages).ok()?;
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
            Some((best_num, best_name)) => num > *best_num || (num == *best_num && name > *best_name),
        };
        if replace {
            best = Some((num, name));
        }
    }
    best.map(|(_, name)| name)
}

fn inferred_project_root(canonical_file: &Path) -> Option<PathBuf> {
    let comps: Vec<std::ffi::OsString> = canonical_file.components().map(|c| c.as_os_str().to_os_string()).collect();
    for idx in 0..comps.len().saturating_sub(1) {
        if comps[idx] == "work" && (comps[idx + 1] == "coordination" || comps[idx + 1] == "stages") {
            let mut root = PathBuf::from("/");
            for comp in &comps[..idx] {
                root.push(comp);
            }
            return Some(root);
        }
    }
    None
}

fn validate_send_file(ctx: &Ctx, raw: &str, explicit_root: Option<&str>) -> Result<(), String> {
    let raw_path = Path::new(raw);
    let mut root_candidates: Vec<PathBuf> = Vec::new();
    if let Some(root) = explicit_root {
        root_candidates.push(canon_or_abs(&ctx.cwd, Path::new(root)));
    } else if let Some(root) = util::env_nonempty(&ctx.env, "CODINGHUB_PROJECT_ROOT") {
        root_candidates.push(canon_or_abs(&ctx.cwd, Path::new(root)));
    }
    // Candidate file paths: cwd-relative first, then project-root-relative.
    let mut file_candidates: Vec<PathBuf> = vec![util::absolutize(&ctx.cwd, raw_path)];
    for root in &root_candidates {
        if !raw_path.is_absolute() {
            file_candidates.push(util::absolutize(root, raw_path));
        }
    }
    let selected = file_candidates.iter().find(|p| p.is_file()).cloned();
    let Some(selected) = selected else {
        return Err(invalid_file_message(ctx, raw, "file not found"));
    };
    let meta = std::fs::metadata(&selected).map_err(|_| invalid_file_message(ctx, raw, "file not found"))?;
    if meta.len() == 0 {
        return Err(invalid_file_message(ctx, raw, "file is empty"));
    }
    let canonical_file = canon_or_abs(&ctx.cwd, &selected);

    if root_candidates.is_empty() {
        // Walk cwd ancestors looking for a plausible project root.
        let mut cur: Option<&Path> = Some(ctx.cwd.as_path());
        while let Some(dir) = cur {
            if dir.join("ledger/roster.md").exists() || dir.join("work/coordination").is_dir() {
                root_candidates.push(canon_or_abs(&ctx.cwd, dir));
                break;
            }
            cur = dir.parent();
        }
        if let Some(inferred) = inferred_project_root(&canonical_file) {
            root_candidates.push(inferred);
        }
    }

    for root in &root_candidates {
        let coord_dir = canon_or_abs(&ctx.cwd, &root.join("work/coordination"));
        if canonical_file.starts_with(&coord_dir) {
            return Ok(());
        }
        if let Some(active) = active_stage_name(root) {
            let stage_dir = canon_or_abs(&ctx.cwd, &root.join("work/stages").join(&active));
            if canonical_file.starts_with(&stage_dir) {
                return Ok(());
            }
        }
    }
    Err(invalid_file_message(ctx, raw, "outside work/coordination and the active work/stages directory"))
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

fn parse_read(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("read", &ctx.lang));
    }
    let mut project_root: Option<String> = None;
    let mut latest: Option<u64> = None;
    let mut json = false;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        let (name, inline) = split_flag(token);
        match name {
            "--json" if inline.is_none() => json = true,
            "--project-root" => match project_root_value(ctx, rest, &mut i, inline) {
                Ok(v) => project_root = Some(v),
                Err(e) => return e,
            },
            "--latest" => match take_value(rest, &mut i, inline, ctx.msg("error.latestMissing")) {
                Ok(v) if !v.trim().is_empty() => match positive_value(ctx, &v, "error.latestPositive") {
                    Ok(n) => latest = Some(n),
                    Err(e) => return e,
                },
                Ok(_) => return err2(ctx.msg("error.latestMissing")),
                Err(m) => return err2(m),
            },
            _ => {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "read".to_string())]));
                }
                pos.push(token.clone());
            }
        }
        i += 1;
    }
    if pos.is_empty() {
        return err2(ctx.msg("error.readMissingCategory"));
    }
    if pos.len() > 2 {
        return err2(ctx.t("error.extraArgs", &[("args", pos[2..].join(" "))]));
    }
    let selector = if pos.len() > 1 { Some(pos[1].clone()) } else { None };
    if selector.is_some() && latest.is_some() {
        return err2(ctx.msg("error.selectorLatestMutex"));
    }
    let params = LedgerReadParams {
        project_root,
        category: Some(LedgerCategory::from(pos[0].clone())),
        selector: selector.map(codinghub_rpc_types::ScalarValue::String),
        latest,
        extra: Default::default(),
    };
    rpc("read", "ledger.read", to_value(&params), json, None, None)
}

// ---------------------------------------------------------------------------
// schedule
// ---------------------------------------------------------------------------

fn parse_hm(raw: &str) -> Option<(i64, i64)> {
    let mut parts = raw.trim().split(':');
    let hour_raw = parts.next()?;
    let minute_raw = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if hour_raw.is_empty() || hour_raw.len() > 2 || !hour_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if minute_raw.len() != 2 || !minute_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: i64 = hour_raw.parse().ok()?;
    let minute: i64 = minute_raw.parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    Some((hour, minute))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

fn parse_schedule_trigger(ctx: &Ctx, flag: &str, raw_value: &str) -> Result<Value, String> {
    let trimmed = raw_value.trim();
    let err = |key: &str| ctx.t(key, &[("value", trimmed.to_string())]);
    if trimmed.is_empty() {
        return Err(ctx.t("error.flagEmptyValue", &[("flag", flag.to_string())]));
    }
    match flag {
        "--at" => {
            // YYYY-MM-DD[ T]HH:MM[:SS[.fff]][Z|±HH:MM]
            let bytes = trimmed.as_bytes();
            let digit = |idx: usize, count: usize| -> Option<i64> {
                let slice = bytes.get(idx..idx + count)?;
                if !slice.iter().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                std::str::from_utf8(slice).ok()?.parse().ok()
            };
            let shape_ok = bytes.len() >= 16
                && digit(0, 4).is_some()
                && bytes[4] == b'-'
                && digit(5, 2).is_some()
                && bytes[7] == b'-'
                && digit(8, 2).is_some()
                && (bytes[10] == b' ' || bytes[10] == b'T')
                && digit(11, 2).is_some()
                && bytes[13] == b':'
                && digit(14, 2).is_some();
            if !shape_ok {
                return Err(err("error.atInvalidFormat"));
            }
            let year = digit(0, 4).unwrap_or(0);
            let month = digit(5, 2).unwrap_or(0);
            let day = digit(8, 2).unwrap_or(0);
            let hour = digit(11, 2).unwrap_or(0);
            let minute = digit(14, 2).unwrap_or(0);
            let mut idx = 16;
            let mut second = 0i64;
            if bytes.get(idx) == Some(&b':') {
                match digit(idx + 1, 2) {
                    Some(s) => {
                        second = s;
                        idx += 3;
                    }
                    None => return Err(err("error.atInvalidFormat")),
                }
                if bytes.get(idx) == Some(&b'.') {
                    let start = idx + 1;
                    let mut count = 0;
                    while bytes.get(start + count).is_some_and(|b| b.is_ascii_digit()) {
                        count += 1;
                    }
                    if !(1..=3).contains(&count) {
                        return Err(err("error.atInvalidFormat"));
                    }
                    idx = start + count;
                }
            }
            // optional timezone
            if let Some(z) = bytes.get(idx) {
                if *z == b'Z' {
                    idx += 1;
                } else if *z == b'+' || *z == b'-' {
                    let tz_hour = digit(idx + 1, 2);
                    let tz_minute = if bytes.get(idx + 3) == Some(&b':') {
                        digit(idx + 4, 2)
                    } else {
                        None
                    };
                    match (tz_hour, tz_minute) {
                        (Some(th), Some(tm)) if th <= 23 && tm <= 59 => idx += 6,
                        _ => return Err(err("error.atInvalidTzOffset")),
                    }
                } else {
                    return Err(err("error.atInvalidFormat"));
                }
            }
            if idx != bytes.len() {
                return Err(err("error.atInvalidFormat"));
            }
            if year < 100 || !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 59 {
                return Err(err("error.atInvalidDateTime"));
            }
            if day > days_in_month(year, month) {
                return Err(err("error.atInvalidCalendarDate"));
            }
            Ok(serde_json::json!({"kind": "once_at", "runAt": trimmed}))
        }
        "--after" => {
            let lower = trimmed.to_lowercase();
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            let delay = if lower.ends_with('m') && !lower.ends_with("hm") && digits(&lower[..lower.len() - 1]) {
                lower[..lower.len() - 1].parse::<i64>().ok()
            } else if lower.ends_with('h') && digits(&lower[..lower.len() - 1]) {
                lower[..lower.len() - 1].parse::<i64>().ok().map(|h| h * 60)
            } else if let Some(pos) = lower.find('h') {
                let (h_raw, m_raw) = (&lower[..pos], &lower[pos + 1..]);
                if digits(h_raw) && m_raw.ends_with('m') && digits(&m_raw[..m_raw.len() - 1]) {
                    let mins: i64 = m_raw[..m_raw.len() - 1].parse().unwrap_or(0);
                    if !(0..=59).contains(&mins) {
                        return Err(err("error.afterInvalidMinutesJoin"));
                    }
                    let hours: i64 = h_raw.parse().unwrap_or(0);
                    Some(hours * 60 + mins)
                } else {
                    None
                }
            } else {
                None
            };
            match delay {
                Some(minutes) if (1..=525_600).contains(&minutes) => Ok(serde_json::json!({"kind": "once_delay", "delayMinutes": minutes})),
                Some(_) => Err(err("error.afterOutOfRange")),
                None => Err(err("error.afterInvalidFormat")),
            }
        }
        "--daily" => match parse_hm(trimmed) {
            Some((hour, minute)) => Ok(serde_json::json!({"kind": "daily", "hour": hour, "minute": minute})),
            None => Err(err("error.dailyInvalidFormat")),
        },
        "--weekly" => {
            let parts: Vec<&str> = trimmed.split('@').collect();
            if parts.len() != 2 {
                return Err(err("error.weeklyInvalidFormat"));
            }
            let Some((hour, minute)) = parse_hm(parts[1]) else {
                return Err(err("error.weeklyInvalidTime"));
            };
            if parts[0].trim().is_empty() {
                return Err(err("error.weeklyEmptyDays"));
            }
            let mut days: Vec<i64> = Vec::new();
            for part in parts[0].split(',') {
                let tok = part.trim().to_lowercase();
                let value = match tok.as_str() {
                    "sun" | "0" => Some(0),
                    "mon" | "1" => Some(1),
                    "tue" | "2" => Some(2),
                    "wed" | "3" => Some(3),
                    "thu" | "4" => Some(4),
                    "fri" | "5" => Some(5),
                    "sat" | "6" => Some(6),
                    _ => None,
                };
                match value {
                    Some(v) => {
                        if !days.contains(&v) {
                            days.push(v);
                        }
                    }
                    None => {
                        let shown = if tok.is_empty() { ctx.msg("error.scheduleEmptyValueParen") } else { tok };
                        return Err(ctx.t("error.weeklyInvalidWeekday", &[("value", shown)]));
                    }
                }
            }
            days.sort_unstable();
            Ok(serde_json::json!({"kind": "weekly", "weekdays": days, "hour": hour, "minute": minute}))
        }
        "--monthly" => {
            let parts: Vec<&str> = trimmed.split('@').collect();
            if parts.len() != 2 {
                return Err(err("error.monthlyInvalidFormat"));
            }
            let Some((hour, minute)) = parse_hm(parts[1]) else {
                return Err(err("error.monthlyInvalidTime"));
            };
            let day_raw = parts[0].trim();
            if day_raw.is_empty() || day_raw.len() > 2 || !day_raw.bytes().all(|b| b.is_ascii_digit()) {
                let shown = if day_raw.is_empty() { ctx.msg("error.scheduleEmptyValueParen") } else { day_raw.to_string() };
                return Err(ctx.t("error.monthlyInvalidDay", &[("value", shown)]));
            }
            let day: i64 = day_raw.parse().map_err(|_| err("error.monthlyInvalidDay"))?;
            if !(1..=31).contains(&day) {
                return Err(err("error.monthlyInvalidDay"));
            }
            Ok(serde_json::json!({"kind": "monthly", "dayOfMonth": day, "hour": hour, "minute": minute}))
        }
        _ => Err(ctx.t("error.unknownTriggerFlag", &[("flag", flag.to_string())])),
    }
}

fn trigger_from_value(value: &Value) -> ScheduleTrigger {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn parse_schedule(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        return help_action(help::format_command_help("schedule", &ctx.lang));
    }
    let sub = rest[0].as_str();
    let sub_rest = &rest[1..];
    match sub {
        "add" => parse_schedule_add(ctx, sub_rest),
        "list" => {
            if sub_rest.iter().any(|a| a == "-h" || a == "--help") {
                return help_action(help::format_command_help("schedule", &ctx.lang));
            }
            match extract_top_flags(ctx, sub_rest, "schedule") {
                Ok((flags, remaining)) => {
                    if let Some(token) = remaining.first() {
                        if token.starts_with('-') {
                            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "schedule".to_string())]));
                        }
                        return err2(ctx.t("error.scheduleListExtra", &[("token", token.clone())]));
                    }
                    rpc(
                        "schedule list",
                        "schedule.list",
                        to_value(&codinghub_rpc_types::ScheduleListParams { project_root: flags.project_root, extra: Default::default() }),
                        flags.json,
                        flags.timeout_ms,
                        flags.idempotency_key,
                    )
                }
                Err(a) => a,
            }
        }
        "enable" | "disable" | "run" | "delete" => {
            if sub_rest.iter().any(|a| a == "-h" || a == "--help") {
                return help_action(help::format_command_help("schedule", &ctx.lang));
            }
            let (flags, remaining) = match extract_top_flags(ctx, sub_rest, "schedule") {
                Ok(v) => v,
                Err(a) => return a,
            };
            let mut positionals: Vec<String> = Vec::new();
            for token in &remaining {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "schedule".to_string())]));
                }
                positionals.push(token.clone());
            }
            if positionals.is_empty() {
                return err2(ctx.t("error.scheduleMissingId", &[("sub", sub.to_string())]));
            }
            if positionals.len() > 1 {
                return err2(ctx.t("error.scheduleExtraArgs", &[("args", positionals[1..].join(" ")), ("sub", sub.to_string())]));
            }
            let id = positionals[0].trim().to_string();
            if id.is_empty() {
                return err2(ctx.msg("error.scheduleIdEmpty"));
            }
            let (method, params) = match sub {
                "enable" | "disable" => (
                    "schedule.toggle",
                    to_value(&codinghub_rpc_types::ScheduleToggleParams {
                        project_root: flags.project_root.clone(),
                        id: Some(id.clone()),
                        enabled: Some(sub == "enable"),
                        extra: Default::default(),
                    }),
                ),
                "run" => (
                    "schedule.runNow",
                    to_value(&codinghub_rpc_types::ScheduleRunNowParams {
                        project_root: flags.project_root.clone(),
                        id: Some(id.clone()),
                        extra: Default::default(),
                    }),
                ),
                _ => (
                    "schedule.delete",
                    to_value(&codinghub_rpc_types::ScheduleDeleteParams {
                        project_root: flags.project_root.clone(),
                        id: Some(id.clone()),
                        extra: Default::default(),
                    }),
                ),
            };
            rpc(&format!("schedule {sub}"), method, params, flags.json, flags.timeout_ms, flags.idempotency_key)
        }
        _ => err2(ctx.t("error.scheduleUnknownSub", &[("sub", sub.to_string())])),
    }
}

fn parse_schedule_add(ctx: &Ctx, rest: &[String]) -> Action {
    let mut project_root: Option<String> = None;
    let mut json = false;
    let mut disabled = false;
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut to: Option<String> = None;
    let mut message: Option<String> = None;
    let mut triggers: Vec<(String, String)> = Vec::new();
    let trigger_flags = ["--at", "--after", "--daily", "--weekly", "--monthly"];
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "-h" || token == "--help" {
            return help_action(help::format_command_help("schedule", &ctx.lang));
        }
        if token == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if token == "--disabled" {
            disabled = true;
            i += 1;
            continue;
        }
        let (name_flag, inline) = split_flag(token);
        let flag_result: Result<(), Action> = (|| {
            match name_flag {
                "--project-root" => {
                    project_root = Some(project_root_value(ctx, rest, &mut i, inline.clone())?);
                }
                "--id" => {
                    let v = take_value(rest, &mut i, inline.clone(), ctx.msg("error.scheduleIdMissing")).map_err(err2)?;
                    if v.starts_with('-') {
                        return Err(err2(ctx.t("error.flagStartsWithDash", &[("flag", "--id".to_string()), ("value", v.clone())])));
                    }
                    if v.trim().is_empty() {
                        return Err(err2(ctx.msg("error.scheduleIdMissing")));
                    }
                    id = Some(v.trim().to_string());
                }
                "--name" => {
                    let v = take_value(rest, &mut i, inline.clone(), ctx.msg("error.scheduleNameMissingValue")).map_err(err2)?;
                    let trimmed = v.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(err2(ctx.msg("error.scheduleNameMissingValue")));
                    }
                    // JS `.length` counts UTF-16 code units (C1414 #11).
                    let name_utf16_len = trimmed.encode_utf16().count();
                    if name_utf16_len > 80 {
                        return Err(err2(ctx.t("error.scheduleNameTooLong", &[("length", name_utf16_len.to_string())])));
                    }
                    name = Some(trimmed);
                }
                "--to" => {
                    let v = take_value(rest, &mut i, inline.clone(), ctx.msg("error.scheduleToMissingValue")).map_err(err2)?;
                    if v.trim().starts_with('-') {
                        return Err(err2(ctx.t("error.flagStartsWithDash", &[("flag", "--to".to_string()), ("value", v.clone())])));
                    }
                    let trimmed = v.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(err2(ctx.msg("error.scheduleToMissingValue")));
                    }
                    if trimmed.eq_ignore_ascii_case("human") {
                        return Err(err2(ctx.msg("error.scheduleToHuman")));
                    }
                    to = Some(trimmed);
                }
                "--message" => {
                    let v = take_value(rest, &mut i, inline.clone(), ctx.msg("error.scheduleMessageMissingValue")).map_err(err2)?;
                    let trimmed = v.trim().to_string();
                    if trimmed.is_empty() {
                        return Err(err2(ctx.msg("error.scheduleMessageMissingValue")));
                    }
                    // JS `.length` counts UTF-16 code units (same parity
                    // fix as `--name` above; C1414 #11).
                    let message_utf16_len = trimmed.encode_utf16().count();
                    if message_utf16_len > 4000 {
                        return Err(err2(ctx.t("error.scheduleMessageTooLong", &[("length", message_utf16_len.to_string())])));
                    }
                    message = Some(trimmed);
                }
                f if trigger_flags.contains(&f) => {
                    let v = take_value(rest, &mut i, inline.clone(), ctx.t("error.scheduleTriggerMissingValue", &[("flag", f.to_string())])).map_err(err2)?;
                    if v.trim().is_empty() {
                        return Err(err2(ctx.t("error.scheduleTriggerMissingValue", &[("flag", f.to_string())])));
                    }
                    triggers.push((f.to_string(), v));
                }
                _ => {
                    if token.starts_with('-') {
                        return Err(err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "schedule".to_string())])));
                    }
                    return Err(err2(ctx.t("error.extraTokenWithHelp", &[("token", token.clone()), ("command", "schedule".to_string())])));
                }
            }
            Ok(())
        })();
        if let Err(a) = flag_result {
            return a;
        }
        i += 1;
    }
    if name.is_none() {
        return err2(ctx.msg("error.scheduleMissingNameOption"));
    }
    if to.is_none() {
        return err2(ctx.msg("error.scheduleMissingToOption"));
    }
    if message.is_none() {
        return err2(ctx.msg("error.scheduleMissingMessageOption"));
    }
    if triggers.is_empty() {
        return err2(ctx.msg("error.scheduleTriggerRequired"));
    }
    if triggers.len() > 1 {
        let flags = triggers.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>().join(", ");
        return err2(ctx.t("error.scheduleTriggerMutex", &[("flags", flags)]));
    }
    let trigger_value = match parse_schedule_trigger(ctx, &triggers[0].0, &triggers[0].1) {
        Ok(v) => v,
        Err(m) => return err2(m),
    };
    let task = ScheduleTask {
        id: id.unwrap_or_default(),
        name: name.unwrap_or_default(),
        to: to.unwrap_or_default(),
        message: message.unwrap_or_default(),
        trigger: trigger_from_value(&trigger_value),
        enabled: !disabled,
        ..Default::default()
    };
    let mut params_value = to_value(&ScheduleUpsertParams {
        project_root,
        task: Some(task),
        extra: Default::default(),
    });
    // Omit empty/default carrier fields entirely, mirroring the JS task
    // construction (only id?, name, to, message, trigger, enabled).
    if let Some(task_obj) = params_value.get_mut("task").and_then(Value::as_object_mut) {
        for key in ["id", "createdAt", "updatedAt"] {
            if task_obj.get(key).and_then(Value::as_str).is_some_and(|s| s.is_empty()) {
                task_obj.remove(key);
            }
        }
        if task_obj.get("runCount").and_then(Value::as_i64) == Some(0) {
            task_obj.remove("runCount");
        }
    }
    rpc("schedule add", "schedule.upsert", params_value, json, None, None)
}

// ---------------------------------------------------------------------------
// version / lang / mcp config + serve parsing
// ---------------------------------------------------------------------------

fn parse_version(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("version", &ctx.lang));
    }
    let mut json = false;
    for token in rest {
        if token == "--json" {
            json = true;
            continue;
        }
        if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "version".to_string())]));
        }
        return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub version [--json]".to_string())]));
    }
    Action::Version { json }
}

fn parse_lang(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("lang", &ctx.lang));
    }
    let mut json = false;
    let mut positionals: Vec<String> = Vec::new();
    for token in rest {
        if token == "--json" {
            json = true;
            continue;
        }
        if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "lang".to_string())]));
        }
        positionals.push(token.clone());
    }
    if positionals.len() > 1 {
        return err2(ctx.t("error.extraArgs", &[("args", positionals[1..].join(" "))]));
    }
    if let Some(pref_raw) = positionals.first() {
        match crate::lang::normalize_preference(pref_raw) {
            Some(pref) => Action::LangSet { pref, json },
            None => err2(ctx.t("error.invalidLangPreference", &[("value", pref_raw.clone())])),
        }
    } else {
        Action::LangShow { json }
    }
}

const MCP_ROLES: &[&str] = &["leader", "supervisor", "verifier"];

fn parse_mcp(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("mcp", &ctx.lang));
    }
    if rest.first().map(String::as_str) == Some("config") {
        let sub_rest = &rest[1..];
        let mut engine = "agy".to_string();
        let mut command = "codinghub".to_string();
        let mut role: Option<String> = None;
        let mut json = false;
        let mut i = 0;
        while i < sub_rest.len() {
            let token = &sub_rest[i];
            let (name, inline) = split_flag(token);
            match name {
                "--json" if inline.is_none() => json = true,
                "--engine" => {
                    match take_value(sub_rest, &mut i, inline, ctx.msg("error.mcpEngineMissing")) {
                        Ok(v) if !v.trim().is_empty() => {
                            if v.starts_with('-') {
                                return err2(ctx.t("error.flagStartsWithDash", &[("flag", "--engine".to_string()), ("value", v)]));
                            }
                            engine = v.trim().to_string();
                        }
                        Ok(_) => return err2(ctx.msg("error.mcpEngineMissing")),
                        Err(m) => return err2(m),
                    }
                }
                "--command" => {
                    match take_value(sub_rest, &mut i, inline, ctx.msg("error.mcpCommandMissing")) {
                        Ok(v) if !v.trim().is_empty() => {
                            if v.starts_with('-') {
                                return err2(ctx.t("error.flagStartsWithDash", &[("flag", "--command".to_string()), ("value", v)]));
                            }
                            command = v.trim().to_string();
                        }
                        Ok(_) => return err2(ctx.msg("error.mcpCommandMissing")),
                        Err(m) => return err2(m),
                    }
                }
                "--role" => {
                    match take_value(sub_rest, &mut i, inline, ctx.msg("error.mcpRoleMissing")) {
                        Ok(v) if !v.trim().is_empty() => {
                            let trimmed = v.trim().to_string();
                            if !MCP_ROLES.contains(&trimmed.as_str()) {
                                return err2(ctx.t("error.mcpRoleInvalid", &[("value", trimmed)]));
                            }
                            role = Some(trimmed);
                        }
                        Ok(_) => return err2(ctx.msg("error.mcpRoleMissing")),
                        Err(m) => return err2(m),
                    }
                }
                _ => {
                    if token.starts_with('-') {
                        return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "mcp".to_string())]));
                    }
                    return err2(ctx.t("error.extraTokenWithHelp", &[("token", token.clone()), ("command", "mcp".to_string())]));
                }
            }
            i += 1;
        }
        return Action::McpConfig { engine, command, role, json };
    }
    let mut role: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        let (name, inline) = split_flag(token);
        if name == "--role" {
            match take_value(rest, &mut i, inline, ctx.msg("error.mcpRoleMissing")) {
                Ok(v) if !v.trim().is_empty() => {
                    let trimmed = v.trim().to_string();
                    if !MCP_ROLES.contains(&trimmed.as_str()) {
                        return err2(ctx.t("error.mcpRoleInvalid", &[("value", trimmed)]));
                    }
                    role = Some(trimmed);
                }
                Ok(_) => return err2(ctx.msg("error.mcpRoleMissing")),
                Err(m) => return err2(m),
            }
        } else if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "mcp".to_string())]));
        } else {
            return err2(ctx.t("error.mcpUnknownSubOrExtra", &[("token", token.clone())]));
        }
        i += 1;
    }
    Action::McpServe { role }
}

// ---------------------------------------------------------------------------
// subcli
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SubOpts {
    pos: Vec<String>,
    values: HashMap<String, String>,
    bools: Vec<String>,
    json: bool,
    project_root: Option<String>,
    idempotency_key: Option<String>,
    timeout_ms: Option<u64>,
}

impl SubOpts {
    fn get(&self, flag: &str) -> Option<String> {
        self.values.get(flag).cloned()
    }
    fn has(&self, flag: &str) -> bool {
        self.bools.iter().any(|b| b == flag)
    }
}

fn parse_sub_flags(
    ctx: &Ctx,
    rest: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<SubOpts, Action> {
    let mut opts = SubOpts::default();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "--" {
            opts.pos.extend_from_slice(&rest[i + 1..]);
            break;
        }
        if token == "--json" {
            opts.json = true;
            i += 1;
            continue;
        }
        let (name, inline) = split_flag(token);
        if name == "--project-root" {
            opts.project_root = Some(project_root_value(ctx, rest, &mut i, inline)?);
        } else if name == "--idempotency-key" {
            match take_value(rest, &mut i, inline, ctx.msg("error.idempotencyKeyMissing")) {
                Ok(v) if !v.trim().is_empty() => opts.idempotency_key = Some(v.trim().to_string()),
                Ok(_) => return Err(err2(ctx.msg("error.idempotencyKeyMissing"))),
                Err(m) => return Err(err2(m)),
            }
        } else if name == "--timeout-ms" {
            match take_value(rest, &mut i, inline, ctx.msg("error.timeoutMsMissing")) {
                Ok(v) if !v.trim().is_empty() => opts.timeout_ms = Some(positive_value(ctx, &v, "error.timeoutMsPositive")?),
                Ok(_) => return Err(err2(ctx.msg("error.timeoutMsMissing"))),
                Err(m) => return Err(err2(m)),
            }
        } else if value_flags.contains(&name) {
            let missing = ctx.t("error.flagMissingValue", &[("flag", name.to_string())]);
            let v = take_value(rest, &mut i, inline, missing).map_err(err2)?;
            if name != "--message" && v.starts_with('-') {
                return Err(err2(ctx.t("error.flagStartsWithDash", &[("flag", name.to_string()), ("value", v.clone())])));
            }
            if v.trim().is_empty() && name != "--message" {
                return Err(err2(ctx.t("error.flagEmptyValue", &[("flag", name.to_string())])));
            }
            opts.values.insert(name.to_string(), v.trim().to_string());
        } else if bool_flags.contains(&name) && inline.is_none() {
            opts.bools.push(name.to_string());
        } else if token.starts_with('-') {
            return Err(err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "subcli".to_string())])));
        } else {
            opts.pos.push(token.clone());
        }
        i += 1;
    }
    if opts.project_root.is_none() && !opts.values.contains_key("--dir") { opts.project_root = util::infer_project_root(&ctx.env, &ctx.cwd); } Ok(opts)
}

fn subcli_missing(ctx: &Ctx, what: &str, usage: &str) -> Action {
    err2(ctx.t("error.missingPositional", &[("name", what.to_string()), ("usage", usage.to_string())]))
}

fn parse_subcli(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        return help_action(help::format_command_help("subcli", &ctx.lang));
    }
    let sub = rest[0].clone();
    let sub_rest = &rest[1..];
    if sub == "attach" {
        if sub_rest.first().is_some_and(|a| a == "-h" || a == "--help") {
            return help_action(help::format_command_help("subcli", &ctx.lang));
        }
        let (_flags, remaining) = match extract_top_flags(ctx, sub_rest, "subcli") {
            Ok(v) => v,
            Err(a) => return a,
        };
        let mut job: Option<String> = None;
        for token in &remaining {
            if job.is_none() && !token.starts_with('-') {
                job = Some(token.clone());
            } else if token == "-h" || token == "--help" {
                return help_action(help::format_command_help("subcli", &ctx.lang));
            } else if job.is_some() {
                return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub subcli attach <job>".to_string())]));
            }
            // Other flags after the job are ignored in attach-info mode.
        }
        return match job {
            Some(job) => Action::SubcliAttach { job, project_root: _flags.project_root.or_else(|| util::infer_project_root(&ctx.env, &ctx.cwd)) },
            None => subcli_missing(ctx, "job", "codinghub subcli attach <job>"),
        };
    }

    let long = crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS;
    match sub.as_str() {
        "spawn" | "run" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--task", "--file", "--task-file", "--subcli", "--role", "--parent", "--title", "--message", "--wait"], &["--allow-dirty-base"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            if !opts.pos.is_empty() {
                return err2(ctx.t("error.extraArgsWithUsage", &[("args", opts.pos.join(" ")), ("usage", format!("codinghub subcli {sub} --task <file>"))]));
            }
            let task_file = opts.get("--task").or_else(|| opts.get("--file")).or_else(|| opts.get("--task-file"));
            if task_file.is_none() && opts.get("--message").is_none() && opts.get("--title").is_none() {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--task".to_string())]));
            }
            let wait_value: Option<Value> = opts.get("--wait").map(|w| {
                w.parse::<i64>().map_or_else(|_| Value::String(w.clone()), Value::from)
            });
            let mut timeout = Some(long);
            if let Some(Value::Number(n)) = &wait_value
                && let Some(secs) = n.as_i64()
                    && secs > 0 {
                        timeout = Some(std::cmp::max(long, (secs as u64).saturating_mul(1000) + 60_000));
                    }
            let params = SubcliTaskParams {
                project_root: opts.project_root.clone(),
                task: dbl(opts.get("--message")),
                file: dbl(task_file.clone()),
                task_file: dbl(task_file),
                subcli: opts.get("--subcli"),
                role: opts.get("--role").map(SubcliRole::from),
                parent: opts.get("--parent"),
                title: dbl(opts.get("--title")),
                message: dbl(opts.get("--message")),
                allow_dirty_base: if opts.has("--allow-dirty-base") { Some(true) } else { None },
                wait: wait_value,
                extra: Default::default(),
            };
            rpc(&format!("subcli {sub}"), &format!("subcli.{sub}"), to_value(&params), opts.json, opts.timeout_ms.or(timeout), opts.idempotency_key)
        }
        "status" | "list" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &[], &["--all"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            if opts.pos.len() > 1 {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos[1..].join(" "))]));
            }
            let params = SubcliStatusParams {
                project_root: opts.project_root.clone(),
                job: if sub == "list" { None } else { opts.pos.first().cloned() },
                all: if sub == "list" || opts.has("--all") { Some(true) } else { None },
                extra: Default::default(),
            };
            rpc("subcli status", "subcli.status", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "resume" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--message", "--message-file"], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let Some(job) = opts.pos.first().cloned() else {
                return subcli_missing(ctx, "job", "codinghub subcli resume <job>");
            };
            let mut message = opts.get("--message");
            if message.is_none() && opts.pos.len() > 1 {
                message = Some(opts.pos[1..].join(" "));
            }
            let params = SubcliResumeParams {
                project_root: opts.project_root.clone(),
                job,
                message,
                message_file: opts.get("--message-file"),
                extra: Default::default(),
            };
            rpc("subcli resume", "subcli.resume", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "cancel" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &[], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let Some(job) = opts.pos.first().cloned() else {
                return subcli_missing(ctx, "job", "codinghub subcli cancel <job>");
            };
            if opts.pos.len() > 1 {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos[1..].join(" "))]));
            }
            rpc("subcli cancel", "subcli.cancel", to_value(&SubcliCancelParams { project_root: opts.project_root.clone(), job, extra: Default::default() }), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "discard" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &[], &["--force"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let Some(job) = opts.pos.first().cloned() else {
                return subcli_missing(ctx, "job", "codinghub subcli discard <job> [--force]");
            };
            if opts.pos.len() > 1 {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos[1..].join(" "))]));
            }
            let mut extra = codinghub_rpc_types::ExtraFields::new();
            if opts.has("--force") {
                extra.insert("force".to_string(), Value::Bool(true));
            }
            rpc("subcli discard", "subcli.discard", to_value(&SubcliDiscardParams { project_root: opts.project_root.clone(), job, extra }), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "merge" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--message"], &["--force"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let Some(job) = opts.pos.first().cloned() else {
                return subcli_missing(ctx, "job", "codinghub subcli merge <job>");
            };
            if opts.pos.len() > 1 {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos[1..].join(" "))]));
            }
            let params = SubcliMergeParams {
                project_root: opts.project_root.clone(),
                job,
                message: opts.get("--message"),
                force: if opts.has("--force") { Some(true) } else { None },
                extra: Default::default(),
            };
            rpc("subcli merge", "subcli.merge", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "rollback" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--message"], &["--dry-run"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let job = opts.pos.first().cloned();
            let params = SubcliRollbackParams {
                project_root: opts.project_root.clone(),
                job: dbl(job),
                dry_run: if opts.has("--dry-run") { Some(true) } else { None },
                message: dbl(opts.get("--message")),
                extra: Default::default(),
            };
            rpc("subcli rollback", "subcli.rollback", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "gc" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--days"], &["--force"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let days = match opts.get("--days") {
                Some(raw) => match raw.parse::<i64>() {
                    Ok(v) => Some(v),
                    Err(_) => return err2(ctx.t("error.latestPositive", &[("value", raw)])),
                },
                None => None,
            };
            let params = SubcliGcParams {
                project_root: opts.project_root.clone(),
                dir: None,
                days,
                force: if opts.has("--force") { Some(true) } else { None },
                extra: Default::default(),
            };
            rpc("subcli gc", "subcli.gc", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "reap" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &[], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            rpc(
                "subcli reap",
                "subcli.reap",
                to_value(&SubcliReapParams { project_root: opts.project_root.clone(), extra: Default::default() }),
                opts.json,
                opts.timeout_ms.or(Some(long)),
                opts.idempotency_key,
            )
        }
        "kickoff" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--stage", "--to", "--id"], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            if !opts.pos.is_empty() {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos.join(" "))]));
            }
            let (Some(stage), Some(to)) = (opts.get("--stage"), opts.get("--to")) else {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--stage/--to".to_string())]));
            };
            let params = SubcliKickoffParams {
                project_root: opts.project_root.clone(),
                stage,
                to,
                id: dbl(opts.get("--id")),
                extra: Default::default(),
            };
            rpc("subcli kickoff", "subcli.kickoff", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "adopt" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--to"], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let Some(job) = opts.pos.first().cloned() else {
                return subcli_missing(ctx, "job", "codinghub subcli adopt <job> --to <name>");
            };
            if opts.pos.len() > 1 {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos[1..].join(" "))]));
            }
            let Some(to) = opts.get("--to") else {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--to".to_string())]));
            };
            let params = SubcliAdoptParams { project_root: opts.project_root.clone(), job, to, extra: Default::default() };
            rpc("subcli adopt", "subcli.adopt", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "worktree" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--title", "--repo"], &["--allow-dirty-base"]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            if !opts.pos.is_empty() {
                return err2(ctx.t("error.extraArgs", &[("args", opts.pos.join(" "))]));
            }
            let Some(title) = opts.get("--title") else {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--title".to_string())]));
            };
            let params = SubcliWorktreeCreateParams {
                project_root: opts.project_root.clone(),
                title,
                repo: dbl(opts.get("--repo")),
                allow_dirty_base: if opts.has("--allow-dirty-base") { Some(true) } else { None },
                extra: Default::default(),
            };
            rpc("subcli worktree", "subcli.worktree", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        "worktrees" => {
            let opts = match parse_sub_flags(ctx, sub_rest, &["--dir"], &[]) {
                Ok(o) => o,
                Err(a) => return a,
            };
            let params = SubcliWorktreeParams {
                project_root: opts.project_root.clone(),
                dir: opts.get("--dir"),
                extra: Default::default(),
            };
            rpc("subcli worktrees", "subcli.worktrees", to_value(&params), opts.json, opts.timeout_ms.or(Some(long)), opts.idempotency_key)
        }
        _ => err2(ctx.t("error.groupUnknownSub", &[("group", "subcli".to_string()), ("sub", sub.clone())])),
    }
}

// ---------------------------------------------------------------------------
// rotate / revive / watchdog / seat-env / decision
// ---------------------------------------------------------------------------

fn parse_rotate(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        return help_action(help::format_command_help("rotate", &ctx.lang));
    }
    let mut role: Option<String> = None;
    let mut action: Option<String> = None;
    let mut search: Option<String> = None;
    let mut limit: Option<i64> = None;
    let mut json = false;
    let mut project_root: Option<String> = None;
    let mut idem: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut dir: Option<String> = None;
    let mut mode: Option<String> = None;
    let mut target_engine: Option<String> = None;
    let mut target_model: Option<String> = None;
    let mut target_effort: Option<String> = None;
    let mut target_profile: Option<String> = None;
    let mut extra_flags: Vec<(String, Value)> = Vec::new();
    let mut detached_worker = false;
    let actions = ["--prepare", "--exec", "--complete", "--force", "--cancel", "--adopt"];
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if actions.contains(&token.as_str()) {
            action = Some(token[2..].to_string());
            i += 1;
            continue;
        }
        // Boolean passthrough flags (JS rotate.mjs opts): `--inline` /
        // `--hard-fallback` / `--detached-worker` (implies `--exec` when
        // no action flag is given) / `--skip-wait`|`--skipWait`. Keys are
        // stored already-camelCased for the params `extra` merge below.
        if token == "--inline"
            || token == "--hard-fallback"
            || token == "--detached-worker"
            || token == "--skip-wait"
            || token == "--skipWait"
        {
            let key = match token.as_str() {
                "--inline" => "inline",
                "--hard-fallback" => "hardFallback",
                "--detached-worker" => "detachedWorker",
                "--skip-wait" | "--skipWait" => "skipWait",
                _ => "inline",
            };
            if token == "--detached-worker" {
                detached_worker = true;
            }
            extra_flags.push((key.to_string(), Value::Bool(true)));
            i += 1;
            continue;
        }
        let (name, inline) = split_flag(token);
        let value_flags: &[&str] = &[
            "--search", "--limit", "--project-root", "--idempotency-key", "--timeout-ms", "--dir",
            "--mode", "--engine", "--target-engine", "--model", "--target-model", "--effort",
            "--target-effort", "--profile", "--target-profile",
        ];
        if value_flags.contains(&name) {
            let missing = ctx.t("error.flagMissingValue", &[("flag", name.to_string())]);
            let v = match take_value(rest, &mut i, inline, missing) {
                Ok(v) => v,
                Err(m) => return err2(m),
            };
            match name {
                "--search" => search = Some(v),
                "--limit" => match v.trim().parse::<i64>() {
                    // JS rotate.mjs: `--limit 须为 1..200 整数` (exit 2).
                    Ok(n) if (1..=200).contains(&n) => limit = Some(n),
                    _ => {
                        return err2(if ctx.lang == "zh" {
                            "--limit 须为 1..200 整数".to_string()
                        } else {
                            "--limit must be an integer in 1..200".to_string()
                        });
                    }
                },
                "--project-root" => {
                    if v.trim().is_empty() {
                        return err2(ctx.msg("error.projectRootMissing"));
                    }
                    project_root = Some(ctx.absolutize(&v));
                }
                "--idempotency-key" => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        return err2(ctx.msg("error.idempotencyKeyEmpty"));
                    }
                    idem = Some(trimmed.to_string());
                }
                "--timeout-ms" => match positive_value(ctx, &v, "error.timeoutMsPositive") {
                    Ok(n) => timeout_ms = Some(n),
                    Err(a) => return a,
                },
                "--dir" => dir = Some(v),
                "--mode" => mode = Some(v),
                "--engine" | "--target-engine" => target_engine = Some(v),
                "--model" | "--target-model" => target_model = Some(v),
                "--effort" | "--target-effort" => target_effort = Some(v),
                "--profile" | "--target-profile" => target_profile = Some(v),
                _ => {}
            }
            i += 1;
            continue;
        }
        if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "rotate".to_string())]));
        }
        if role.is_some() {
            return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub rotate <role> [--prepare|--exec|--complete|--force|--cancel|--adopt|--search <kw>]".to_string())]));
        }
        role = Some(token.clone());
        i += 1;
    }
    if let Some(keyword) = search {
        if action.is_some() {
            return err2(if ctx.lang == "zh" {
                "--search 为只读检索，不能与 --prepare/--exec/--complete/--force/--cancel 组合".to_string()
            } else {
                "--search is read-only and cannot be combined with --prepare/--exec/--complete/--force/--cancel".to_string()
            });
        }
        let params = RotateSearchParams {
            project_root,
            role,
            query: Some(Some(keyword.clone())),
            keyword: Some(Some(keyword)),
            limit,
            extra: Default::default(),
        };
        return rpc(
            "rotate --search",
            "rotate.search",
            to_value(&params),
            json,
            timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)),
            idem,
        );
    }
    // JS rotate.mjs: `--detached-worker` without an action flag implies
    // `--exec` (the detached surgery worker re-entry).
    if detached_worker && action.is_none() {
        action = Some("exec".to_string());
    }
    let Some(verb) = action else {
        return err2(ctx.t("error.extraArgsWithUsage", &[("args", role.clone().unwrap_or_default()), ("usage", "codinghub rotate <role> [--prepare|--exec|--complete|--force|--cancel|--adopt]".to_string())]));
    };
    let params = RotateActionParams {
        project_root,
        dir,
        role: role.clone(),
        seat: role.clone(),
        name: role,
        action: Some(verb.clone()),
        mode,
        target: None,
        target_engine,
        target_model,
        target_effort,
        target_profile,
        dry_run: None,
        shout: None,
        extra: Default::default(),
    };
    let mut params_value = to_value(&params);
    if !extra_flags.is_empty()
        && let Some(map) = params_value.as_object_mut() {
            for (k, v) in extra_flags {
                let camel = match k.as_str() {
                    "hard-fallback" => "hardFallback".to_string(),
                    other => other.to_string(),
                };
                map.insert(camel, v);
            }
        }
    rpc(
        &format!("rotate {verb}"),
        &format!("rotate.{verb}"),
        params_value,
        json,
        timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)),
        idem,
    )
}

fn parse_revive(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() {
        return err2(ctx.t("error.missingPositional", &[("name", "seat".to_string()), ("usage", "codinghub revive <seat|all> [--recycle] [--force]".to_string())]));
    }
    if rest[0] == "-h" || rest[0] == "--help" {
        return help_action(help::format_command_help("revive", &ctx.lang));
    }
    let mut target: Option<String> = None;
    let mut workspace_id: Option<String> = None;
    let mut name_flag: Option<String> = None;
    let mut seat_flag: Option<String> = None;
    let mut role_flag: Option<String> = None;
    let mut project_root: Option<String> = None;
    let mut json = false;
    let mut idem: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut extras: Vec<(String, Value)> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if token == "--recycle" || token == "--force" {
            extras.push((token[2..].to_string(), Value::Bool(true)));
            i += 1;
            continue;
        }
        let (flag, inline) = split_flag(token);
        match flag {
            "--project-root" => match project_root_value(ctx, rest, &mut i, inline) {
                Ok(v) => project_root = Some(v),
                Err(a) => return a,
            },
            "--workspace-id" | "--name" | "--seat" | "--role" | "--idempotency-key" | "--timeout-ms" => {
                let missing = ctx.t("error.flagMissingValue", &[("flag", flag.to_string())]);
                let v = match take_value(rest, &mut i, inline, missing) {
                    Ok(v) => v,
                    Err(m) => return err2(m),
                };
                match flag {
                    "--workspace-id" => workspace_id = Some(v),
                    "--name" => name_flag = Some(v),
                    "--seat" => seat_flag = Some(v),
                    "--role" => role_flag = Some(v),
                    "--idempotency-key" => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        return err2(ctx.msg("error.idempotencyKeyEmpty"));
                    }
                    idem = Some(trimmed.to_string());
                }
                    "--timeout-ms" => match positive_value(ctx, &v, "error.timeoutMsPositive") {
                        Ok(n) => timeout_ms = Some(n),
                        Err(a) => return a,
                    },
                    _ => {}
                }
            }
            _ => {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "revive".to_string())]));
                }
                if target.is_some() {
                    return err2(ctx.t("error.extraArgs", &[("args", token.clone())]));
                }
                target = Some(token.clone());
            }
        }
        i += 1;
    }
    let Some(target) = target else {
        return err2(ctx.t("error.missingPositional", &[("name", "seat".to_string()), ("usage", "codinghub revive <seat|all> [--recycle] [--force]".to_string())]));
    };
    let params = ReviveParams {
        project_root,
        workspace_id,
        name: Some(name_flag.unwrap_or_else(|| target.clone())),
        seat: Some(seat_flag.unwrap_or_else(|| target.clone())),
        role: Some(role_flag.unwrap_or_else(|| target.clone())),
        extra: Default::default(),
    };
    let mut params_value = to_value(&params);
    if let Some(map) = params_value.as_object_mut() {
        for (k, v) in extras {
            map.insert(k, v);
        }
    }
    rpc("revive", "seat.revive", params_value, json, timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)), idem)
}

fn parse_watchdog(ctx: &Ctx, rest: &[String]) -> Action {
    let long = crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS;
    if rest.is_empty() || rest.first().is_some_and(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("watchdog", &ctx.lang));
    }
    let mut sub = "tick";
    let mut tokens: Vec<String> = rest.to_vec();
    if let Some(first) = tokens.first().map(String::as_str)
        && (first == "tick" || first == "start" || first == "stop") {
            sub = match first {
                "start" => "start",
                "stop" => "stop",
                _ => "tick",
            };
            tokens.drain(0..1);
        }
    // tolerate the legacy bare `--tick` flag anywhere
    tokens.retain(|t| t.as_str() != "--tick");
    let (flags, remaining) = match extract_top_flags(ctx, &tokens, "watchdog") {
        Ok(v) => v,
        Err(a) => return a,
    };
    let mut dir: Option<String> = None;
    let mut no_initial_tick = false;
    let mut j = 0;
    while j < remaining.len() {
        let token = &remaining[j];
        let (name, inline) = split_flag(token);
        match name {
            "--dir" => match take_value(&remaining, &mut j, inline, ctx.t("error.flagMissingValue", &[("flag", "--dir".to_string())])) {
                Ok(v) => dir = Some(v),
                Err(m) => return err2(m),
            },
            "--no-initial-tick" => no_initial_tick = true,
            _ => {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "watchdog".to_string())]));
                }
                return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub watchdog [tick|start|stop]".to_string())]));
            }
        }
        j += 1;
    }
    // `--no-initial-tick` only exists on `watchdog start`
    // (`WatchdogStartParams.noInitialTick`); silently dropping it on
    // tick/stop would lose the caller's intent, so reject it there.
    if no_initial_tick && sub != "start" {
        return err2(ctx.t("error.unknownOption", &[("token", "--no-initial-tick".to_string()), ("command", "watchdog".to_string())]));
    }
    let (method, params) = match sub {
        "start" => (
            "watchdog.start",
            to_value(&WatchdogStartParams {
                project_root: flags.project_root.clone(),
                dir,
                no_initial_tick: if no_initial_tick { Some(true) } else { None },
                extra: Default::default(),
            }),
        ),
        "stop" => (
            "watchdog.stop",
            to_value(&WatchdogStopParams { project_root: flags.project_root.clone(), dir, extra: Default::default() }),
        ),
        _ => (
            "watchdog.tick",
            to_value(&WatchdogTickParams { project_root: flags.project_root.clone(), dir, extra: Default::default() }),
        ),
    };
    rpc(&format!("watchdog {sub}"), method, params, flags.json, flags.timeout_ms.or(Some(long)), flags.idempotency_key)
}

fn parse_seat_env(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.first().is_some_and(|a| a == "-h" || a == "--help") {
        return help_action(help::format_command_help("seat-env", &ctx.lang));
    }
    let (mut flags, remaining) = match extract_top_flags(ctx, rest, "seat-env") {
        Ok(v) => v,
        Err(a) => return a,
    };
    let mut all = false;
    for token in &remaining {
        if token == "--all" {
            all = true;
        } else if token == "list" {
            // legacy passthrough spelling; accepted and ignored
        } else if token.starts_with('-') {
            return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "seat-env".to_string())]));
        } else {
            return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub seat-env [--project-root <dir> | --all]".to_string())]));
        }
    }
    if flags.timeout_ms.is_none() {
        flags.timeout_ms = Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS);
    }
    let params = SeatEnvParams {
        project_root: flags.project_root,
        all: if all { Some(true) } else { None },
        extra: Default::default(),
    };
    rpc("seat-env", "seat.env", to_value(&params), flags.json, flags.timeout_ms, flags.idempotency_key)
}

fn read_body_file(ctx: &Ctx, raw: &str) -> Result<String, Action> {
    let path = util::absolutize(&ctx.cwd, Path::new(raw.trim()));
    std::fs::read_to_string(&path).map_err(|e| {
        err2(if ctx.lang == "zh" {
            format!("[INVALID_PARAMS] --body-file 无法读取：{raw}（{e}）")
        } else {
            format!("[INVALID_PARAMS] cannot read --body-file: {raw} ({e})")
        })
    })
}

fn parse_decision(ctx: &Ctx, rest: &[String]) -> Action {
    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        return help_action(help::format_command_help("decision", &ctx.lang));
    }
    let mut mode: Option<String> = None;
    let mut title: Option<String> = None;
    let mut body_file: Option<String> = None;
    let mut body_inline: Option<String> = None;
    let mut id: Option<String> = None;
    let mut date: Option<String> = None;
    let mut from: Option<String> = None;
    let mut project_root: Option<String> = None;
    let mut json = false;
    let mut idem: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut i = 0;
    while i < rest.len() {
        let token = &rest[i];
        if token == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if token == "--next-id" || token == "--append" || token == "--amend" {
            let candidate = token[2..].to_string();
            if mode.is_some() {
                return err2(ctx.t("error.scheduleTriggerMutex", &[("flags", format!("{}, {candidate}", mode.clone().unwrap_or_default()))]));
            }
            mode = Some(candidate);
            i += 1;
            continue;
        }
        let (name, inline) = split_flag(token);
        match name {
            "--project-root" => match project_root_value(ctx, rest, &mut i, inline) {
                Ok(v) => project_root = Some(v),
                Err(a) => return a,
            },
            "--title" | "--body-file" | "--body" | "--id" | "--date" | "--from" | "--idempotency-key" | "--timeout-ms" => {
                let missing = ctx.t("error.flagMissingValue", &[("flag", name.to_string())]);
                let v = match take_value(rest, &mut i, inline, missing) {
                    Ok(v) => v,
                    Err(m) => return err2(m),
                };
                match name {
                    "--title" => title = Some(v),
                    "--body-file" => body_file = Some(v),
                    "--body" => body_inline = Some(v),
                    "--id" => id = Some(v),
                    "--date" => date = Some(v),
                    "--from" => from = Some(v),
                    "--idempotency-key" => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        return err2(ctx.msg("error.idempotencyKeyEmpty"));
                    }
                    idem = Some(trimmed.to_string());
                }
                    "--timeout-ms" => match positive_value(ctx, &v, "error.timeoutMsPositive") {
                        Ok(n) => timeout_ms = Some(n),
                        Err(a) => return a,
                    },
                    _ => {}
                }
            }
            _ => {
                if token.starts_with('-') {
                    return err2(ctx.t("error.unknownOption", &[("token", token.clone()), ("command", "decision".to_string())]));
                }
                return err2(ctx.t("error.extraArgsWithUsage", &[("args", token.clone()), ("usage", "codinghub decision <--next-id|--append|--amend> [options]".to_string())]));
            }
        }
        i += 1;
    }
    let Some(mode) = mode else {
        return err2(ctx.msg("error.scheduleTriggerRequired"));
    };
    let owner = from;
    match mode.as_str() {
        "next-id" => {
            let params = DecisionNextIdParams { project_root, owner, extra: Default::default() };
            rpc("decision --next-id", "decision.nextId", to_value(&params), json, timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)), idem)
        }
        "append" => {
            let Some(title_value) = title else {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--title".to_string())]));
            };
            let body = match (body_inline, body_file) {
                (Some(text), _) => Some(text),
                (None, Some(file)) => match read_body_file(ctx, &file) {
                    Ok(text) => Some(text),
                    Err(a) => return a,
                },
                (None, None) => None,
            };
            if body.is_none() {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--body-file".to_string())]));
            }
            let params = DecisionAppendParams {
                project_root,
                id: dbl(id),
                title: dbl(Some(title_value)),
                body: dbl(body),
                date: dbl(date),
                owner: dbl(owner),
                extra: Default::default(),
            };
            rpc("decision --append", "decision.append", to_value(&params), json, timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)), idem)
        }
        "amend" => {
            let Some(id_value) = id else {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--id".to_string())]));
            };
            let body = match (body_inline, body_file) {
                (Some(text), _) => Some(text),
                (None, Some(file)) => match read_body_file(ctx, &file) {
                    Ok(text) => Some(text),
                    Err(a) => return a,
                },
                (None, None) => None,
            };
            if body.is_none() {
                return err2(ctx.t("error.flagMissingValue", &[("flag", "--body-file".to_string())]));
            }
            let params = DecisionAmendParams {
                project_root,
                id: dbl(Some(id_value)),
                body: dbl(body),
                owner: dbl(owner),
                extra: Default::default(),
            };
            rpc("decision --amend", "decision.amend", to_value(&params), json, timeout_ms.or(Some(crate::rpc_client::DEFAULT_LONG_TIMEOUT_MS)), idem)
        }
        _ => err2(ctx.msg("error.scheduleTriggerRequired")),
    }
}
