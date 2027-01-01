//! Top-level dispatch: plugin forwarding, language extraction, local
//! commands, RPC execution, and the `subcli attach` local flow.

use crate::format;
use crate::lang;
use crate::locales;
use crate::mcp;
use crate::parse::{Action, Ctx, RpcAction, parse_cli};
use crate::plugin::{self, PluginRoute};
use crate::rpc_client::{self, RpcCallError};
use crate::util;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Process exit code from a finished child (128+signal when signalled).
pub fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    match status.signal() {
        Some(sig) => 128 + sig,
        None => 1,
    }
}

fn print_stdout(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn print_stderr(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// Returns the CLI version embedded at compile time from
/// `initializer/package.json` (see `build.rs`; never falls back to `0.1.0`).
pub fn read_cli_version(_cwd: &Path) -> String {
    env!("CODINGHUB_CLI_VERSION").to_string()
}

/// Locates the `codinghub-core` binary: deploy-root `bin/` first, then PATH.
pub fn resolve_core_bin(env: &HashMap<String, String>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(dir.join("codinghub-core"));
            candidates.push(dir.join("../bin/codinghub-core"));
            candidates.push(dir.join("../../../bin/codinghub-core"));
            candidates.push(dir.join("../../../../bin/codinghub-core"));
        }
    if let Some(path_var) = env.get("PATH") {
        for entry in path_var.split(':') {
            if !entry.is_empty() {
                candidates.push(PathBuf::from(entry).join("codinghub-core"));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn run_claude_statusline(args: &[String], env: &HashMap<String, String>) -> i32 {
    let Some(bin) = resolve_core_bin(env) else {
        print_stderr("codinghub: codinghub-core binary not found (looked in deploy root bin/ and PATH); install codinghub-core or add it to PATH\n");
        return 127;
    };
    let mut command = Command::new(&bin);
    command.arg("claude-statusline").args(args);
    match command.status() {
        Ok(status) => exit_code_from_status(status),
        Err(e) => {
            print_stderr(&format!("codinghub: failed to run codinghub-core claude-statusline: {e}\n"));
            127
        }
    }
}

fn report_rpc_error(error: &RpcCallError) -> i32 {
    match error {
        RpcCallError::Rpc { code, message, exit_code, .. } => {
            // Dead-letter / timeout transcripts ride in `details.output`;
            // replay them before the error summary (legacy CLI behavior),
            // then preserve the server's exact exit code verbatim.
            if let Some(output) = error.details_output() {
                if output.ends_with('\n') {
                    print_stdout(output);
                } else {
                    print_stdout(&format!("{output}\n"));
                }
            }
            print_stderr(&format!("codinghub: [{code}] {message}\n"));
            *exit_code
        }
        RpcCallError::Transport { code, message } => {
            print_stderr(&format!("codinghub: [{code}] {message}\n"));
            3
        }
    }
}

fn connect_failed_message(ctx: &Ctx, socket: &Path, error: &RpcCallError) -> String {
    ctx.t("run.connectCoreFailed", &[
        ("socket", socket.display().to_string()),
        ("code", error.code().to_string()),
        ("message", error.message().to_string()),
    ])
}

fn execute_rpc(ctx: &Ctx, action: &RpcAction) -> i32 {
    let Some(socket) = rpc_client::resolve_socket(&ctx.env) else {
        print_stderr(&format!("codinghub: {}\n", ctx.msg("run.testIsolation")));
        return 3;
    };
    match rpc_client::call_rpc(
        &ctx.env,
        &socket,
        &action.method,
        action.params.clone(),
        action.timeout_ms,
        action.idempotency_key.clone(),
        &ctx.lang,
        &ctx.cwd,
    ) {
        Ok(result) => {
            if action.json {
                print_stdout(&format!("{}\n", serde_json::to_string_pretty(&result).unwrap_or_else(|_| "null".to_string())));
                return result
                    .get("exitCode")
                    .and_then(Value::as_i64)
                    .map(|c| c as i32)
                    .unwrap_or(0);
            }
            // If a core result carries legacy `{exitCode, stdout, stderr}` shape,
            // split stdout/stderr and propagate exitCode verbatim (`C1414` #13).
            if let Some(exit_code) = result.get("exitCode").and_then(Value::as_i64) {
                if let Some(out) = result.get("stdout").and_then(Value::as_str)
                    && !out.is_empty()
                {
                    print_stdout(out);
                }
                if let Some(err) = result.get("stderr").and_then(Value::as_str)
                    && !err.is_empty()
                {
                    print_stderr(err);
                }
                return exit_code as i32;
            }
            print_stdout(&format::format_result_text(&action.cmd_key, &result, &ctx.lang));
            0
        }
        Err(error @ RpcCallError::Transport { .. }) => {
            print_stderr(&format!("codinghub: {}\n", connect_failed_message(ctx, &socket, &error)));
            3
        }
        Err(error @ RpcCallError::Rpc { .. }) => report_rpc_error(&error),
    }
}

fn execute_attach(ctx: &Ctx, job: &str, project_root: Option<String>) -> i32 {
    if util::env_nonempty(&ctx.env, "CODINGHUB_SUBCLI_JOB").is_some() {
        print_stderr(&format!("codinghub: {}\n", ctx.msg("run.subcliAttachForbidden")));
        return 2;
    }
    let Some(socket) = rpc_client::resolve_socket(&ctx.env) else {
        print_stderr(&format!("codinghub: {}\n", ctx.msg("run.testIsolation")));
        return 3;
    };
    let params = serde_json::json!({
        "projectRoot": project_root,
        "job": job
    });
    let result = match rpc_client::call_rpc(&ctx.env, &socket, "subcli.attachInfo", params, Some(rpc_client::DEFAULT_LONG_TIMEOUT_MS), None, &ctx.lang, &ctx.cwd) {
        Ok(v) => v,
        Err(error @ RpcCallError::Transport { .. }) => {
            print_stderr(&format!("codinghub: {}\n", connect_failed_message(ctx, &socket, &error)));
            return 3;
        }
        Err(error @ RpcCallError::Rpc { .. }) => return report_rpc_error(&error),
    };
    let backend = result.get("backend").and_then(Value::as_str).unwrap_or("");
    let get_opt = |k: &str| {
        result
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    match backend {
        "worktree" => {
            let worktree = get_opt("worktree").unwrap_or("");
            if worktree.is_empty() || !Path::new(worktree).exists() {
                let shown = if worktree.is_empty() { "无" } else { worktree };
                print_stderr(&format!("codinghub: 副本 {job} 的 worktree 不存在（{shown}）\n"));
                return 4;
            }
            print_stdout(&format!("worktree {worktree}\n"));
            0
        }
        "herdr" => {
            let target = get_opt("herdrAddress")
                .or_else(|| get_opt("herdrName"))
                .or_else(|| get_opt("herdrTarget"))
                .unwrap_or(job);
            print_stdout(&format!("herdr: 只读观察 hc read {target}，或在面板 7320 只读查看（终端 {target}）\n"));
            0
        }
        _ => {
            // Attach to the tmux pane directly inside this process (inheriting
            // stdin/stdout/stderr so a real TTY is taken over).
            let Some(session) = get_opt("tmuxSession") else {
                if let Some(command) = get_opt("command") {
                    print_stdout(&format!("{command}\n"));
                    return 0;
                }
                print_stderr(&format!("codinghub: 任务 {job} 缺少 tmuxSession 接入信息\n"));
                return 4;
            };
            let mut cmd = Command::new("tmux");
            if let Some(sock) = get_opt("tmuxSocket") {
                cmd.arg("-L").arg(sock);
            }
            cmd.args(["attach", "-r", "-t", session]);
            if let Some(window) = get_opt("tmuxWindow") {
                cmd.args([";", "select-window", "-t", &format!("{session}:{window}")]);
            }
            if let Some(pane_id) = get_opt("tmuxPaneId") {
                cmd.args([";", "select-pane", "-t", pane_id]);
            }
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            match cmd.status() {
                Ok(status) => exit_code_from_status(status),
                Err(e) => {
                    print_stderr(&format!("codinghub: {}\n", ctx.t("run.subcliAttachStartFailed", &[("message", e.to_string())])));
                    1
                }
            }
        }
    }
}

/// Executes one argv (already lang-extracted) against a prepared context.
pub fn execute(ctx: &Ctx, action: Action) -> i32 {
    match action {
        Action::Help(text) => {
            print_stdout(&text);
            0
        }
        Action::Error { message, exit_code } => {
            print_stderr(&format!("codinghub: {message}\n"));
            exit_code
        }
        Action::Version { json } => {
            let version = read_cli_version(&ctx.cwd);
            if json {
                print_stdout(&format!("{}\n", serde_json::to_string_pretty(&serde_json::json!({"name": "codinghub", "version": version})).unwrap_or_default()));
            } else {
                print_stdout(&format!("codinghub v{version}\n"));
            }
            0
        }
        Action::LangShow { json } => {
            let flag_lang = util::env_nonempty(&ctx.env, "__CODINGHUB_FLAG_LANG__").map(str::to_string);
            let resolved = lang::resolve_lang(&ctx.env, flag_lang.as_deref());
            let config_path = lang::resolve_config_path(&ctx.env);
            render_lang(ctx, &resolved.lang, &resolved.source, &resolved.configured, &config_path, false, json)
        }
        Action::LangSet { pref, json } => {
            match lang::write_config_lang(&ctx.env, &pref) {
                Ok(_) => {
                    let flag_lang = util::env_nonempty(&ctx.env, "__CODINGHUB_FLAG_LANG__").map(str::to_string);
                    let resolved = lang::resolve_lang(&ctx.env, flag_lang.as_deref());
                    let config_path = lang::resolve_config_path(&ctx.env);
                    render_lang(ctx, &resolved.lang, &resolved.source, &resolved.configured, &config_path, true, json)
                }
                Err(e) => {
                    print_stderr(&format!("codinghub: {e}\n"));
                    2
                }
            }
        }
        Action::McpConfig { engine, command, role, json } => {
            match mcp::render_config_snippet(&engine, &command, role.as_deref()) {
                Ok(res) => {
                    if json {
                        print_stdout(&format!("{}\n", serde_json::to_string_pretty(&res).unwrap_or_default()));
                    } else {
                        let hint = res.get("configPathHint").and_then(Value::as_str).unwrap_or("");
                        let content = res.get("content").and_then(Value::as_str).unwrap_or("");
                        let body = if content.ends_with('\n') { content.to_string() } else { format!("{content}\n") };
                        print_stdout(&format!("{}\n{body}", ctx.t("run.mcpConfigPath", &[("path", hint.to_string())])));
                    }
                    0
                }
                Err(e) => {
                    print_stderr(&format!("codinghub: {e}\n"));
                    2
                }
            }
        }
        Action::McpServe { role } => mcp::run_mcp_stdio(ctx.clone(), role),
        Action::ClaudeStatusline(args) => run_claude_statusline(&args, &ctx.env),
        Action::ClaudeStatuslineRender(args) => crate::claude_hooks::run_claude_statusline_render(&args, &ctx.env),
        Action::ClaudeStopHook => crate::claude_hooks::run_claude_stop_hook(&ctx.env),
        Action::WatchOnce(args) => crate::watch_once::run_watch_once(&args, &ctx.env),
        Action::CodexFaFlags(args) => crate::codex_helpers::run_codex_fa_flags(&args),
        Action::CodexPreResume(args) => crate::codex_helpers::run_codex_pre_resume(&args),
        Action::GenEngines(args) => crate::gen_engines::run_gen_engines(&args, &ctx.cwd),
        Action::Auth(args) => crate::auth::run_auth_cli(&args, &ctx.env),
        Action::Scaffold(args) => crate::scaffold::run_scaffold_cli(&args, &ctx.env, &ctx.cwd),
        Action::HealthProbe => crate::health::run_health_probe_cli(&ctx.env),
        Action::SubcliAttach { job, project_root } => execute_attach(ctx, &job, project_root),
        Action::Rpc(action) => execute_rpc(ctx, &action),
    }
}

fn render_lang(ctx: &Ctx, lang_str: &str, source: &str, configured: &str, config_path: &Path, updated: bool, json: bool) -> i32 {
    if json {
        let value = if updated {
            serde_json::json!({
                "ok": true,
                "updated": true,
                "lang": lang_str,
                "source": source,
                "configured": configured,
                "configPath": config_path.display().to_string()
            })
        } else {
            serde_json::json!({
                "ok": true,
                "lang": lang_str,
                "source": source,
                "configured": configured,
                "configPath": config_path.display().to_string()
            })
        };
        print_stdout(&format!("{}\n", serde_json::to_string_pretty(&value).unwrap_or_default()));
        return 0;
    }
    let mut lines: Vec<String> = Vec::new();
    if updated {
        lines.push(ctx.t("lang.updated", &[("lang", lang_str.to_string())]));
    } else {
        lines.push(ctx.t("lang.current", &[
            ("lang", lang_str.to_string()),
            ("source", source.to_string()),
            ("configured", configured.to_string()),
        ]));
    }
    lines.push(format!("lang: {lang_str}"));
    lines.push(format!("source: {source}"));
    lines.push(format!("configured: {configured}"));
    lines.push(format!("configPath: {}", config_path.display()));
    if updated {
        lines.push("updated: true".to_string());
    }
    lines.push(String::new());
    print_stdout(&lines.join("\n"));
    0
}

/// Full CLI entry: argv0 dispatch, plugin forwarding, lang extraction,
/// then the parsed action. Returns the process exit code.
pub fn run(argv0: &str, args: &[String], env: &HashMap<String, String>, cwd: &Path) -> i32 {
    let prog = Path::new(argv0).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if prog.contains("codinghub-auth") {
        return crate::auth::run_auth_cli(args, env);
    }
    if prog.contains("codinghub-scaffold") {
        return crate::scaffold::run_scaffold_cli(args, env, cwd);
    }

    // D-091 plugin forwarding runs before everything else (fail-closed).
    match plugin::resolve_route(args, env, cwd) {
        PluginRoute::Error(message) => {
            print_stderr(&format!("codinghub: {message}\n"));
            return 2;
        }
        PluginRoute::Spawn(route) => {
            let core_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(argv0));
            return plugin::run_spawn(&route, env, &core_bin);
        }
        PluginRoute::Core(_) => {}
    }

    let extracted = lang::extract_lang_flag(args, env);
    if let Some(error) = &extracted.error {
        print_stderr(&format!("codinghub: {error}\n"));
        return 2;
    }
    let resolved = lang::resolve_lang(env, extracted.flag_lang.as_deref());
    let mut env_with_flag = env.clone();
    if let Some(flag) = &extracted.flag_lang {
        env_with_flag.insert("__CODINGHUB_FLAG_LANG__".to_string(), flag.clone());
    }
    let ctx = Ctx { env: env_with_flag, cwd: cwd.to_path_buf(), lang: resolved.lang };
    let action = parse_cli(&ctx, &extracted.argv);
    execute(&ctx, action)
}

/// Uncaught-exception wrapper mirroring the JS main catch (exit 1).
pub fn run_guarded(argv0: &str, args: &[String], env: &HashMap<String, String>, cwd: &Path) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(argv0, args, env, cwd))) {
        Ok(code) => code,
        Err(payload) => {
            let message = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            let lang_str = lang::resolve_lang(env, None).lang;
            print_stderr(&format!("codinghub: {}\n", locales::t(&lang_str, "run.uncaught", &[("message", message)])));
            1
        }
    }
}
