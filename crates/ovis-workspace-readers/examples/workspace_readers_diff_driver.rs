use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_git_pr_watch::command::SystemCommandRunner;
use ovis_workspace_readers::files::{
    clear_file_cache, files_named, pane_documents, pane_files, walk_files,
};
use ovis_workspace_readers::repo_log::{
    RepoLogOptions, RepoLogParams, repo_branches, repo_commit, repo_log,
};
use ovis_workspace_readers::session_plan::plan_summary;
use ovis_workspace_readers::session_plan_reader::{
    PlanBudget, PlanSource, forget_plans, plan_state,
};
use ovis_workspace_readers::shell_agent::{
    PaneShell, PowerShellEdition, cmd_quote, descendant_argv, pane_shell, parse_login_aliases,
    parse_login_env, parse_login_path, parse_process_table, plain_posix_shell,
    powershell_native_args, shell_command_line, windows_argv,
};
use serde_json::{Value, json};

fn str_field<'a>(req: &'a Value, key: &str) -> &'a str {
    req.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_field(req: &Value, key: &str) -> Option<String> {
    req.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn str_vec(req: &Value, key: &str) -> Vec<String> {
    req.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn handle(req: &Value) -> Value {
    let op = str_field(req, "op");
    match op {
        "walk_files" => {
            let cwd = Path::new(str_field(req, "cwd"));
            json!({ "files": walk_files(cwd) })
        }
        "clear_file_cache" => {
            clear_file_cache();
            json!({ "ok": true })
        }
        "pane_files" => {
            let cwd = Path::new(str_field(req, "cwd"));
            let query = str_field(req, "query");
            let limit = req.get("limit").and_then(Value::as_i64).unwrap_or(100);
            let res = pane_files(cwd, query, limit);
            json!({ "files": res })
        }
        "pane_documents" => {
            let cwd = Path::new(str_field(req, "cwd"));
            let res = pane_documents(cwd);
            let docs: Vec<Value> = res
                .documents
                .into_iter()
                .map(|d| json!({ "path": d.path, "size": d.size }))
                .collect();
            json!({ "documents": docs, "truncated": res.truncated })
        }
        "files_named" => {
            let cwd = Path::new(str_field(req, "cwd"));
            let name = str_field(req, "name");
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let any_form = req
                .get("any_form")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res = files_named(cwd, name, limit, any_form);
            json!({ "files": res })
        }
        "repo_log" => {
            let cwd = Path::new(str_field(req, "cwd"));
            let params = RepoLogParams {
                r#ref: opt_str_field(req, "ref"),
                oid: opt_str_field(req, "oid"),
                rev: opt_str_field(req, "rev"),
                limit: opt_str_field(req, "limit"),
                skip: opt_str_field(req, "skip"),
            };
            match repo_log(
                cwd,
                &params,
                &RepoLogOptions::default(),
                &SystemCommandRunner,
            ) {
                Ok(page) => json!({ "ok": true, "value": page }),
                Err(err) => json!({ "ok": false, "code": err.code(), "message": err.to_string() }),
            }
        }
        "repo_branches" => {
            let cwd = Path::new(str_field(req, "cwd"));
            match repo_branches(cwd, &RepoLogOptions::default(), &SystemCommandRunner) {
                Ok(b) => json!({ "ok": true, "value": b }),
                Err(err) => json!({ "ok": false, "code": err.code(), "message": err.to_string() }),
            }
        }
        "repo_commit" => {
            let cwd = Path::new(str_field(req, "cwd"));
            let params = RepoLogParams {
                rev: opt_str_field(req, "rev"),
                ..RepoLogParams::default()
            };
            match repo_commit(
                cwd,
                &params,
                &RepoLogOptions::default(),
                &SystemCommandRunner,
            ) {
                Ok(c) => json!({ "ok": true, "value": c }),
                Err(err) => json!({ "ok": false, "code": err.code(), "message": err.to_string() }),
            }
        }
        "forget_plans" => {
            forget_plans();
            json!({ "ok": true })
        }
        "plan_state" => {
            let source = match str_field(req, "source") {
                "claude-transcript" => PlanSource::ClaudeTranscript,
                "codex-transcript" => PlanSource::CodexTranscript,
                other => return json!({ "error": format!("unknown source: {other}") }),
            };
            let path = Path::new(str_field(req, "path"));
            let mut budget = PlanBudget::default();
            let state = plan_state(source, path, &mut budget);
            let summary = plan_summary(state.steps.as_deref());
            json!({
                "steps": state.steps,
                "behind": state.behind,
                "metadata": state.metadata,
                "summary": summary,
            })
        }
        "pane_shell" => {
            let shell = pane_shell(str_field(req, "argv0"));
            json!({ "value": shell })
        }
        "shell_command_line" => {
            let shell = match str_field(req, "shell") {
                "powershell" => PaneShell::Powershell,
                "cmd" => PaneShell::Cmd,
                _ => PaneShell::Posix,
            };
            let exe = str_field(req, "executable");
            let args = str_vec(req, "args");
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match shell_command_line(shell, exe, &refs) {
                Ok(line) => json!({ "ok": true, "value": line }),
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        "cmd_quote" => match cmd_quote(str_field(req, "word")) {
            Ok(q) => json!({ "ok": true, "value": q }),
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        },
        "powershell_native_args" => {
            let edition = match str_field(req, "program") {
                "pwsh" => PowerShellEdition::Pwsh,
                _ => PowerShellEdition::Powershell,
            };
            let args = str_vec(req, "args");
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match powershell_native_args(edition, &refs) {
                Ok(out) => json!({ "ok": true, "value": out }),
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        "plain_posix_shell" => {
            let argv = str_vec(req, "argv");
            json!({ "value": plain_posix_shell(&argv) })
        }
        "parse_login_path" => {
            json!({ "value": parse_login_path(str_field(req, "output")) })
        }
        "parse_login_aliases" => {
            let aliases = parse_login_aliases(str_field(req, "output"), str_field(req, "home"));
            json!({ "value": aliases })
        }
        "parse_login_env" => {
            json!({ "value": parse_login_env(str_field(req, "output")) })
        }
        "parse_process_table" => {
            let rows = parse_process_table(str_field(req, "json"));
            let pid = req.get("pid").and_then(Value::as_u64);
            let desc = pid.map(|p| descendant_argv(&rows, p));
            json!({ "rows": rows, "descendant_argv": desc })
        }
        "windows_argv" => {
            json!({ "value": windows_argv(str_field(req, "command_line")) })
        }
        "process_matchers" => {
            json!({
                "gjc": false,
                "omo": false,
                "dsh": false,
            })
        }
        other => json!({ "error": format!("unknown op: {other}") }),
    }
}

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&raw) {
            Ok(req) => handle(&req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        if writeln!(stdout, "{resp}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}
