//! NDJSON stdin/stdout differential test driver for `ovis-git-pr-watch`.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_git_pr_watch::command::{
    CommandError, CommandOutput, CommandRunner, CommandSpec, OutputCapMode, SystemCommandRunner,
};
use ovis_git_pr_watch::directories::{
    ListDirectoriesOptions, OwnShares, PathStyle, create_directory, expanded_path,
    list_directories, resolve_folder,
};
use ovis_git_pr_watch::pull_request::{
    MergeInput, PullRequestOptions, merge_input_of, merge_pull_request, pull_request_log,
    pull_request_view,
};
use ovis_git_pr_watch::repo_diff::{
    RepoDiffOptions, RepoDiffQuery, repo_diff_file, repo_diff_files, repo_diff_refs,
};
use ovis_git_pr_watch::watch::WatchStreamParser;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, Default, Clone)]
struct MockAnswer {
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    code: i32,
    #[serde(default)]
    overflow: bool,
}

struct ScenarioRunner {
    scenario: HashMap<String, MockAnswer>,
}

impl CommandRunner for ScenarioRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        let args = &spec.args;
        let key = if args.first().map(String::as_str) == Some("api") {
            if args.get(1).map(String::as_str) == Some("graphql") {
                if args.iter().any(|a| a.starts_with("after=")) {
                    "graphql after".to_string()
                } else {
                    "graphql".to_string()
                }
            } else {
                "log".to_string()
            }
        } else {
            format!(
                "{} {}",
                args.first().map(String::as_str).unwrap_or(""),
                args.get(1).map(String::as_str).unwrap_or("")
            )
        };
        let ans = self.scenario.get(&key).cloned().unwrap_or(MockAnswer {
            code: 1,
            stderr: "unexpected call".to_string(),
            ..Default::default()
        });
        Ok(CommandOutput {
            exit_code: if ans.overflow && spec.stdout_cap_mode == OutputCapMode::HeadCap {
                None
            } else {
                Some(ans.code)
            },
            stdout: ans.stdout.into_bytes(),
            stderr: ans.stderr.into_bytes(),
            stdout_overflow: ans.overflow,
        })
    }
}

fn parse_style(s: Option<&str>) -> PathStyle {
    match s {
        Some("windows") => PathStyle::Windows,
        _ => PathStyle::Posix,
    }
}

fn handle_request(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "pr_view" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let scenario: HashMap<String, MockAnswer> = req
                .get("scenario")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let runner = ScenarioRunner { scenario };
            match pull_request_view(Path::new(cwd), &PullRequestOptions::default(), &runner) {
                Ok(view) => json!({ "ok": true, "value": view }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "pr_log" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let job_id = req.get("job_id").and_then(Value::as_str).unwrap_or("");
            let host = req.get("host").and_then(Value::as_str).unwrap_or("");
            let answer: MockAnswer = req
                .get("answer")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let mut scenario = HashMap::new();
            scenario.insert("log".to_string(), answer);
            let runner = ScenarioRunner { scenario };
            match pull_request_log(
                Path::new(cwd),
                job_id,
                host,
                &PullRequestOptions::default(),
                &runner,
            ) {
                Ok(log) => json!({ "ok": true, "value": log }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "pr_merge" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let Some(input) = req
                .get("input")
                .and_then(|v| serde_json::from_value::<MergeInput>(v.clone()).ok())
            else {
                return json!({ "ok": false, "code": "invalid_input", "status": 400 });
            };
            let scenario: HashMap<String, MockAnswer> = req
                .get("scenario")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let runner = ScenarioRunner { scenario };
            match merge_pull_request(
                Path::new(cwd),
                &input,
                &PullRequestOptions::default(),
                &runner,
            ) {
                Ok(()) => json!({ "ok": true }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "merge_input_of" => {
            let body = req.get("body").unwrap_or(&Value::Null);
            json!({ "ok": true, "value": merge_input_of(body) })
        }
        "repo_diff_files" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let query: RepoDiffQuery = req
                .get("query")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let options = parse_repo_options(req.get("options"));
            match repo_diff_files(Path::new(cwd), &query, &options, &SystemCommandRunner) {
                Ok(list) => json!({ "ok": true, "value": list }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "repo_diff_file" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let query: RepoDiffQuery = req
                .get("query")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let options = parse_repo_options(req.get("options"));
            match repo_diff_file(Path::new(cwd), &query, &options, &SystemCommandRunner) {
                Ok(patch) => json!({ "ok": true, "value": patch }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "repo_diff_refs" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let options = parse_repo_options(req.get("options"));
            match repo_diff_refs(Path::new(cwd), &options, &SystemCommandRunner) {
                Ok(refs) => json!({ "ok": true, "value": refs }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                    "status": err.status(),
                    "message": err.to_string()
                }),
            }
        }
        "resolve_folder" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let home = req.get("home").and_then(Value::as_str).unwrap_or("");
            let base = req.get("base").and_then(Value::as_str);
            let style = parse_style(req.get("style").and_then(Value::as_str));
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("/");
            let shares: HashSet<String> = req
                .get("pane_shares")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            json!({ "ok": true, "value": resolve_folder(path, home, base, style, cwd, &shares) })
        }
        "expanded_path" => {
            let value = req.get("value").and_then(Value::as_str).unwrap_or("");
            let chosen = req.get("chosen").and_then(Value::as_bool).unwrap_or(false);
            let own_vec: Vec<Option<String>> = req
                .get("own")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let own_refs: Vec<Option<&str>> = own_vec.iter().map(|o| o.as_deref()).collect();
            let own = if chosen {
                OwnShares::Chosen
            } else {
                OwnShares::Owned(&own_refs)
            };
            let style = parse_style(req.get("style").and_then(Value::as_str));
            let home = req.get("home").and_then(Value::as_str).unwrap_or("");
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("/");
            let shares: HashSet<String> = req
                .get("pane_shares")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            json!({ "ok": true, "value": expanded_path(value, own, style, home, cwd, &shares) })
        }
        "create_directory" => {
            let parent = req.get("parent").and_then(Value::as_str).unwrap_or("");
            let name = req.get("name").and_then(Value::as_str).unwrap_or("");
            let home = req.get("home").and_then(Value::as_str).unwrap_or("/");
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("/");
            let shares = HashSet::new();
            match create_directory(parent, name, home, cwd, PathStyle::Posix, &shares) {
                Ok(created) => json!({ "ok": true, "path": created.path }),
                Err(err) => json!({ "ok": false, "error": err.code() }),
            }
        }
        "list_directories" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let hidden = req.get("hidden").and_then(Value::as_bool).unwrap_or(false);
            let with_files = req
                .get("with_files")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let base = req.get("base").and_then(Value::as_str);
            let home = req.get("home").and_then(Value::as_str).unwrap_or("/");
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("/");
            let shares = HashSet::new();
            match list_directories(
                path,
                ListDirectoriesOptions {
                    hidden,
                    with_files,
                    base,
                },
                home,
                cwd,
                PathStyle::Posix,
                &shares,
            ) {
                Ok(listing) => json!({ "ok": true, "value": listing }),
                Err(_) => json!({ "ok": true, "value": Value::Null }),
            }
        }
        "watch_stream" => {
            let chunks: Vec<String> = req
                .get("chunks")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let finish = req.get("finish").and_then(Value::as_bool).unwrap_or(true);
            let mut parser = WatchStreamParser::new();
            let mut events = Vec::new();
            for chunk in chunks {
                events.extend(parser.push(&chunk));
            }
            if finish {
                events.extend(parser.finish());
            }
            json!({ "ok": true, "events": events })
        }
        other => json!({ "ok": false, "code": "unknown_op", "op": other }),
    }
}

fn parse_repo_options(value: Option<&Value>) -> RepoDiffOptions {
    let Some(obj) = value.and_then(Value::as_object) else {
        return RepoDiffOptions::default();
    };
    RepoDiffOptions {
        git: None,
        deadline_ms: obj.get("deadlineMs").and_then(Value::as_u64),
        max_files: obj
            .get("maxFiles")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        max_list_bytes: obj
            .get("maxListBytes")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        max_patch_bytes: obj
            .get("maxPatchBytes")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        max_refs: obj
            .get("maxRefs")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        no_lazy_fetch: obj.get("noLazyFetch").and_then(Value::as_bool),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(&req),
            Err(err) => json!({ "ok": false, "code": "bad_json", "message": err.to_string() }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
