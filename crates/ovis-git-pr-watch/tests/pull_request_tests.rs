//! 1:1 Rust port of Ovis `server/pull-request.test.ts`.
//!
//! All tests are 100% self-contained and offline using an injectable `CommandRunner`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use ovis_git_pr_watch::command::{
    CommandError, CommandOutput, CommandRunner, CommandSpec, OutputCapMode,
};
use ovis_git_pr_watch::pull_request::{
    MergeInput, PULL_REQUEST_LOG_LINES, PullRequestCheckState, PullRequestError,
    PullRequestMergeMethod, PullRequestOptions, PullRequestState, merge_input_of,
    merge_pull_request, pull_request_log, pull_request_view,
};
use serde_json::{Value, json};

const HEAD: &str = "f91f1ecc94f500a3be476b918d6f1fd6c1d8b276";

#[derive(Clone, Default)]
struct FakeAnswer {
    stdout: String,
    stderr: String,
    code: i32,
    timeout: bool,
    spawn_fail: bool,
    overflow: bool,
}

struct FakeGhRunner {
    scenario: HashMap<String, FakeAnswer>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeGhRunner {
    fn new(entries: Vec<(&str, FakeAnswer)>) -> Self {
        let mut scenario = HashMap::new();
        for (k, v) in entries {
            scenario.insert(k.to_string(), v);
        }
        Self {
            scenario,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn recorded_calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for FakeGhRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        self.calls.lock().unwrap().push(spec.args.clone());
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

        let answer = self.scenario.get(&key).cloned().unwrap_or(FakeAnswer {
            code: 1,
            stderr: "unexpected call".to_string(),
            ..Default::default()
        });

        if answer.spawn_fail {
            return Err(CommandError::SpawnFailed {
                program: spec.program.clone(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "not found"),
            });
        }
        if answer.timeout {
            return Err(CommandError::TimedOut {
                deadline_ms: spec.deadline_ms,
            });
        }
        Ok(CommandOutput {
            exit_code: if answer.overflow && spec.stdout_cap_mode == OutputCapMode::HeadCap {
                None
            } else {
                Some(answer.code)
            },
            stdout: answer.stdout.into_bytes(),
            stderr: answer.stderr.into_bytes(),
            stdout_overflow: answer.overflow,
        })
    }
}

fn pr_json(overrides: Value) -> String {
    let mut base = json!({
        "number": 12,
        "title": "Fix the thing",
        "url": "https://github.com/acme/widgets/pull/12",
        "state": "OPEN",
        "isDraft": false,
        "headRefName": "fix/thing",
        "baseRefName": "main",
        "headRefOid": HEAD,
        "mergeStateStatus": "BLOCKED",
        "statusCheckRollup": [
            { "__typename": "CheckRun", "name": "lint", "workflowName": "CI", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "https://github.com/acme/widgets/actions/runs/1/job/101" },
            { "__typename": "CheckRun", "name": "build", "workflowName": "CI", "status": "IN_PROGRESS", "conclusion": "", "detailsUrl": "https://github.com/acme/widgets/actions/runs/1/job/102" },
            { "__typename": "CheckRun", "name": "test", "workflowName": "CI", "status": "COMPLETED", "conclusion": "TIMED_OUT", "detailsUrl": "https://github.com/acme/widgets/actions/runs/1/job/103" },
            { "__typename": "StatusContext", "context": "ci/external", "state": "FAILURE", "targetUrl": "https://ci.example/run/9" }
        ]
    });
    if let (Some(dst), Some(src)) = (base.as_object_mut(), overrides.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    base.to_string()
}

fn graphql_json(method: &str, merge_queue: Option<&str>) -> String {
    let mq = match merge_queue {
        Some(id) => json!({ "id": id }),
        None => Value::Null,
    };
    json!({
        "data": {
            "repository": {
                "viewerDefaultMergeMethod": method,
                "mergeQueue": mq,
                "pullRequest": {
                    "reviewThreads": {
                        "pageInfo": { "hasNextPage": false, "endCursor": "c1" },
                        "nodes": [
                            {
                                "isResolved": false,
                                "isOutdated": false,
                                "path": "src/a.ts",
                                "line": 7,
                                "comments": {
                                    "totalCount": 2,
                                    "nodes": [{
                                        "author": { "login": "rev" },
                                        "body": "Rename this.",
                                        "url": "https://github.com/acme/widgets/pull/12#discussion_r1"
                                    }]
                                }
                            },
                            {
                                "isResolved": true,
                                "isOutdated": false,
                                "path": "src/b.ts",
                                "line": 3,
                                "comments": {
                                    "totalCount": 1,
                                    "nodes": [{
                                        "author": { "login": "rev" },
                                        "body": "Done already.",
                                        "url": null
                                    }]
                                }
                            }
                        ]
                    }
                }
            }
        }
    })
    .to_string()
}

// Original test: "lists failing checks first with their Actions job, the open threads, and the default merge method"
#[test]
fn lists_failing_checks_first_with_actions_job_open_threads_and_default_merge_method() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: pr_json(json!({})),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("SQUASH", None),
                ..Default::default()
            },
        ),
    ]);
    let view = pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner)
        .expect("pull_request_view");
    assert_eq!(view.number, 12);
    assert_eq!(view.state, PullRequestState::Open);
    assert!(!view.draft);
    assert_eq!(view.head_ref, "fix/thing");
    assert_eq!(view.base_ref, "main");
    assert_eq!(view.head_oid, HEAD);
    assert_eq!(view.merge_state, "blocked");
    assert!(!view.mergeable);
    assert_eq!(view.merge_method, PullRequestMergeMethod::Squash);
    assert!(!view.threads_truncated);

    let summary: Vec<(&str, PullRequestCheckState, Option<&str>)> = view
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c.state, c.job_id.as_deref()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("test", PullRequestCheckState::Fail, Some("103")),
            ("ci/external", PullRequestCheckState::Fail, None),
            ("build", PullRequestCheckState::Pending, Some("102")),
            ("lint", PullRequestCheckState::Pass, Some("101")),
        ]
    );
    assert_eq!(view.threads.len(), 1);
    assert_eq!(view.threads[0].path, "src/a.ts");
    assert_eq!(view.threads[0].line, Some(7));
    assert_eq!(view.threads[0].comments, 2);
    assert_eq!(view.threads[0].author.as_deref(), Some("rev"));
    assert_eq!(view.threads[0].body, "Rename this.");
    assert_eq!(
        view.threads[0].url.as_deref(),
        Some("https://github.com/acme/widgets/pull/12#discussion_r1")
    );

    let calls = runner.recorded_calls();
    let gql = calls
        .iter()
        .find(|args| args.get(1).map(String::as_str) == Some("graphql"))
        .expect("graphql call");
    assert!(gql.iter().any(|a| a == "number=12"));
    assert!(gql.iter().any(|a| a == "base=main"));
}

// Original test: "names the repository as text, so a repository called 2048 is still found"
#[test]
fn names_repository_as_text_so_repository_called_2048_is_still_found() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: pr_json(json!({ "url": "https://github.com/123/2048/pull/12" })),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("SQUASH", None),
                ..Default::default()
            },
        ),
    ]);
    pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner)
        .expect("pull_request_view");
    let calls = runner.recorded_calls();
    let gql = calls
        .iter()
        .find(|args| args.get(1).map(String::as_str) == Some("graphql"))
        .expect("graphql call");
    for expected in ["owner=123", "name=2048"] {
        let pos = gql
            .iter()
            .position(|a| a == expected)
            .expect("variable present");
        assert_eq!(gql[pos - 1], "-f");
    }
}

// Original test: "offers a merge only for an open, ready pull request GitHub would merge now"
#[test]
fn offers_merge_only_for_open_ready_pull_request_github_would_merge_now() {
    let cases = [
        (json!({ "mergeStateStatus": "CLEAN" }), None, true),
        (json!({ "mergeStateStatus": "UNSTABLE" }), None, true),
        (json!({ "mergeStateStatus": "UNKNOWN" }), None, false),
        (
            json!({ "mergeStateStatus": "CLEAN", "isDraft": true }),
            None,
            false,
        ),
        (
            json!({ "mergeStateStatus": "CLEAN", "state": "MERGED" }),
            None,
            false,
        ),
        (json!({ "mergeStateStatus": "CLEAN" }), Some("queue"), false),
    ];
    for (overrides, queue, expected_mergeable) in cases {
        let runner = FakeGhRunner::new(vec![
            (
                "pr view",
                FakeAnswer {
                    stdout: pr_json(overrides.clone()),
                    ..Default::default()
                },
            ),
            (
                "graphql",
                FakeAnswer {
                    stdout: graphql_json("MERGE", queue),
                    ..Default::default()
                },
            ),
        ]);
        let view =
            pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner).unwrap();
        assert_eq!(view.mergeable, expected_mergeable, "case {overrides}");
    }
}

// Original test: "reads past pages of resolved threads to the open ones"
#[test]
fn reads_past_pages_of_resolved_threads_to_open_ones() {
    let resolved: Vec<Value> = (0..100)
        .map(|i| {
            json!({
                "isResolved": true,
                "isOutdated": false,
                "path": format!("src/{i}.ts"),
                "line": 1,
                "comments": { "totalCount": 1, "nodes": [] }
            })
        })
        .collect();
    let page1 = json!({
        "data": {
            "repository": {
                "viewerDefaultMergeMethod": "MERGE",
                "pullRequest": {
                    "reviewThreads": {
                        "pageInfo": { "hasNextPage": true, "endCursor": "page-1" },
                        "nodes": resolved
                    }
                }
            }
        }
    })
    .to_string();
    let page2 = json!({
        "data": {
            "repository": {
                "viewerDefaultMergeMethod": "MERGE",
                "pullRequest": {
                    "reviewThreads": {
                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                        "nodes": [{
                            "isResolved": false,
                            "isOutdated": true,
                            "path": "src/late.ts",
                            "line": null,
                            "comments": {
                                "totalCount": 1,
                                "nodes": [{ "author": null, "body": "Still open.", "url": null }]
                            }
                        }]
                    }
                }
            }
        }
    })
    .to_string();

    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: pr_json(json!({})),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: page1,
                ..Default::default()
            },
        ),
        (
            "graphql after",
            FakeAnswer {
                stdout: page2,
                ..Default::default()
            },
        ),
    ]);

    let view = pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner)
        .expect("view");
    assert_eq!(view.threads.len(), 1);
    assert_eq!(view.threads[0].path, "src/late.ts");
    assert_eq!(view.threads[0].body, "Still open.");
    assert!(view.threads[0].outdated);
    assert!(!view.threads_truncated);
    assert!(
        runner
            .recorded_calls()
            .iter()
            .any(|args| args.iter().any(|a| a == "after=page-1"))
    );
}

// Original test: "answers within its deadline even while a child of gh holds its output open"
#[test]
fn answers_within_deadline_when_gh_times_out() {
    let runner = FakeGhRunner::new(vec![(
        "pr view",
        FakeAnswer {
            timeout: true,
            ..Default::default()
        },
    )]);
    let err = pull_request_view(
        Path::new("/tmp"),
        &PullRequestOptions {
            gh: None,
            deadline_ms: Some(300),
        },
        &runner,
    )
    .unwrap_err();
    assert_eq!(err.code(), "gh_timeout");
    assert_eq!(err.status(), 504);
}

// Original test: "says why there is nothing to show: no gh, signed out, no pull request"
#[test]
fn says_why_there_is_nothing_to_show_no_gh_signed_out_no_pr_no_github_remote() {
    let cases = [
        (
            FakeAnswer {
                spawn_fail: true,
                ..Default::default()
            },
            "gh_missing",
            409,
        ),
        (
            FakeAnswer {
                code: 4,
                stderr: "To get started with GitHub CLI, please run:  gh auth login\n".to_string(),
                ..Default::default()
            },
            "gh_signed_out",
            409,
        ),
        (
            FakeAnswer {
                code: 1,
                stderr: "no pull requests found for branch \"fix/thing\"\n".to_string(),
                ..Default::default()
            },
            "no_pull_request",
            404,
        ),
        (
            FakeAnswer {
                code: 1,
                stderr: "none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`\n".to_string(),
                ..Default::default()
            },
            "no_github_remote",
            409,
        ),
    ];
    for (ans, expected_code, expected_status) in cases {
        let runner = FakeGhRunner::new(vec![("pr view", ans)]);
        let err = pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner)
            .unwrap_err();
        assert_eq!((err.code(), err.status()), (expected_code, expected_status));
    }
}

// Original test: "keeps the last lines without GitHub's timestamps or colour codes"
#[test]
fn log_keeps_last_lines_without_timestamps_or_colour_codes() {
    let lines: Vec<String> = (0..200)
        .map(|i| {
            format!(
                "2026-11-05T08:52:40.{i:07}Z \u{001b}[31mline \u{001b}]8;;https://e.example\u{0007}{i}\u{001b}]8;;\u{0007}\u{001b}(B\u{001b}[0m"
            )
        })
        .collect();
    let runner = FakeGhRunner::new(vec![(
        "log",
        FakeAnswer {
            stdout: format!("\u{FEFF}{}\n", lines.join("\n")),
            ..Default::default()
        },
    )]);
    let log = pull_request_log(
        Path::new("/tmp"),
        "103",
        "github.com",
        &PullRequestOptions::default(),
        &runner,
    )
    .expect("pull_request_log");
    assert_eq!(log.job_id, "103");
    assert!(log.truncated);
    let shown: Vec<&str> = log.text.split('\n').collect();
    assert_eq!(shown.len(), PULL_REQUEST_LOG_LINES);
    assert_eq!(shown.last().copied(), Some("line 199"));
    assert_eq!(
        shown.first().copied(),
        Some(format!("line {}", 200 - PULL_REQUEST_LOG_LINES).as_str())
    );
    assert_eq!(
        runner.recorded_calls()[0],
        vec!["api", "repos/{owner}/{repo}/actions/jobs/103/logs"]
    );
}

// Original test: "asks an Enterprise pull request's own host, never github.com"
#[test]
fn log_asks_enterprise_host_never_github_com() {
    let runner = FakeGhRunner::new(vec![(
        "log",
        FakeAnswer {
            stdout: "first\n".to_string(),
            ..Default::default()
        },
    )]);
    pull_request_log(
        Path::new("/tmp"),
        "7",
        "ghe.example.test",
        &PullRequestOptions::default(),
        &runner,
    )
    .expect("enterprise log");
    assert_eq!(
        runner.recorded_calls()[0],
        vec![
            "api",
            "--hostname",
            "ghe.example.test",
            "repos/{owner}/{repo}/actions/jobs/7/logs"
        ]
    );
    let refused = pull_request_log(
        Path::new("/tmp"),
        "7",
        "-x",
        &PullRequestOptions::default(),
        &runner,
    )
    .unwrap_err();
    assert_eq!(refused.code(), "invalid_host");
    assert_eq!(refused.status(), 400);
}

// Original test: "refuses a job id that is not a number before running gh"
#[test]
fn log_refuses_non_numeric_job_id_before_running_gh() {
    let runner = FakeGhRunner::new(vec![]);
    let err = pull_request_log(
        Path::new("/tmp"),
        "1/../../user",
        "github.com",
        &PullRequestOptions::default(),
        &runner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_job", 400));
    assert!(runner.recorded_calls().is_empty());
}

// Original test: "merges the head that was shown, with the method shown, and keeps the branch"
#[test]
fn merges_head_that_was_shown_with_method_shown_and_keeps_branch() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: json!({
                    "baseRefName": "main",
                    "headRefOid": HEAD,
                    "url": "https://github.com/acme/widgets/pull/12"
                })
                .to_string(),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("SQUASH", None),
                ..Default::default()
            },
        ),
        (
            "pr merge",
            FakeAnswer {
                stdout: String::new(),
                ..Default::default()
            },
        ),
    ]);
    let input = MergeInput {
        number: 12,
        head_oid: HEAD.to_string(),
        base_ref: "main".to_string(),
        method: PullRequestMergeMethod::Rebase,
    };
    merge_pull_request(
        Path::new("/tmp"),
        &input,
        &PullRequestOptions::default(),
        &runner,
    )
    .expect("merge");
    assert_eq!(
        runner.recorded_calls().last().unwrap(),
        &vec!["pr", "merge", "12", "--rebase", "--match-head-commit", HEAD]
    );
}

// Original test: "merges nothing through a merge queue, which would merge whatever the head is by then"
#[test]
fn merges_nothing_through_a_merge_queue() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: json!({
                    "baseRefName": "main",
                    "headRefOid": HEAD,
                    "url": "https://github.com/acme/widgets/pull/12"
                })
                .to_string(),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("SQUASH", Some("queue")),
                ..Default::default()
            },
        ),
        ("pr merge", FakeAnswer::default()),
    ]);
    let input = MergeInput {
        number: 12,
        head_oid: HEAD.to_string(),
        base_ref: "main".to_string(),
        method: PullRequestMergeMethod::Squash,
    };
    let err = merge_pull_request(
        Path::new("/tmp"),
        &input,
        &PullRequestOptions::default(),
        &runner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("merge_queue", 409));
    assert!(
        !runner
            .recorded_calls()
            .iter()
            .any(|args| args.get(1).map(String::as_str) == Some("merge"))
    );
}

// Original test: "merges nothing once the pull request was moved to another base"
#[test]
fn merges_nothing_once_pull_request_moved_to_another_base() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: json!({ "baseRefName": "release", "headRefOid": HEAD }).to_string(),
                ..Default::default()
            },
        ),
        ("pr merge", FakeAnswer::default()),
    ]);
    let input = MergeInput {
        number: 12,
        head_oid: HEAD.to_string(),
        base_ref: "main".to_string(),
        method: PullRequestMergeMethod::Squash,
    };
    let err = merge_pull_request(
        Path::new("/tmp"),
        &input,
        &PullRequestOptions::default(),
        &runner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("pull_request_changed", 409));
    assert!(
        !runner
            .recorded_calls()
            .iter()
            .any(|args| args.get(1).map(String::as_str) == Some("merge"))
    );
}

// Original test: "passes GitHub's refusal on"
#[test]
fn passes_github_refusal_on() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: json!({
                    "baseRefName": "main",
                    "headRefOid": HEAD,
                    "url": "https://github.com/acme/widgets/pull/12"
                })
                .to_string(),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("SQUASH", None),
                ..Default::default()
            },
        ),
        (
            "pr merge",
            FakeAnswer {
                code: 1,
                stderr: "X Pull request acme/widgets#12 is not mergeable: the base branch policy prohibits the merge.\n".to_string(),
                ..Default::default()
            },
        ),
    ]);
    let input = MergeInput {
        number: 12,
        head_oid: HEAD.to_string(),
        base_ref: "main".to_string(),
        method: PullRequestMergeMethod::Squash,
    };
    let err = merge_pull_request(
        Path::new("/tmp"),
        &input,
        &PullRequestOptions::default(),
        &runner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("merge_refused", 409));
    assert!(
        err.to_string()
            .contains("the base branch policy prohibits the merge")
    );
}

// Original test: "refuses a request without a folder, and a merge without what was shown" (mergeInputOf)
#[test]
fn merge_input_of_refuses_invalid_bodies_and_accepts_valid() {
    let invalid_bodies = [
        json!({}),
        json!({ "number": 12, "head_oid": "nope", "base_ref": "main", "method": "squash" }),
        json!({ "number": 12, "head_oid": HEAD, "base_ref": "main", "method": "fast-forward" }),
        json!({ "number": 12, "head_oid": HEAD, "method": "squash" }),
        json!({ "number": 0, "head_oid": HEAD, "base_ref": "main", "method": "merge" }),
        json!({ "number": -1, "head_oid": HEAD, "base_ref": "main", "method": "merge" }),
        json!({ "number": 12, "head_oid": HEAD, "base_ref": "", "method": "merge" }),
        json!({ "number": 12, "head_oid": HEAD, "base_ref": "x".repeat(256), "method": "merge" }),
    ];
    for body in invalid_bodies {
        assert!(merge_input_of(&body).is_none(), "expected None for {body}");
    }
    let valid = merge_input_of(&json!({
        "number": 12,
        "head_oid": HEAD,
        "base_ref": "main",
        "method": "squash"
    }))
    .expect("valid merge input");
    assert_eq!(valid.number, 12);
    assert_eq!(valid.method, PullRequestMergeMethod::Squash);
}

#[test]
fn rejects_overflow_on_json_output_and_malformed_json() {
    let overflow_runner = FakeGhRunner::new(vec![(
        "pr view",
        FakeAnswer {
            overflow: true,
            ..Default::default()
        },
    )]);
    let err = pull_request_view(
        Path::new("/tmp"),
        &PullRequestOptions::default(),
        &overflow_runner,
    )
    .unwrap_err();
    assert_eq!(err, PullRequestError::OutputOverflow);
    assert_eq!((err.code(), err.status()), ("gh_failed", 502));

    let bad_json_runner = FakeGhRunner::new(vec![(
        "pr view",
        FakeAnswer {
            stdout: "{not json".to_string(),
            ..Default::default()
        },
    )]);
    let err = pull_request_view(
        Path::new("/tmp"),
        &PullRequestOptions::default(),
        &bad_json_runner,
    )
    .unwrap_err();
    assert_eq!(err, PullRequestError::JsonParse);
    assert_eq!((err.code(), err.status()), ("gh_failed", 502));
}

#[test]
fn detects_not_a_repository_error_from_stderr() {
    let runner = FakeGhRunner::new(vec![(
        "pr view",
        FakeAnswer {
            code: 1,
            stderr: "fatal: not a git repository (or any of the parent directories)\n".to_string(),
            ..Default::default()
        },
    )]);
    let err =
        pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner).unwrap_err();
    assert_eq!(err, PullRequestError::NotARepository);
    assert_eq!((err.code(), err.status()), ("not_a_repository", 409));
}

#[test]
fn handles_enterprise_pr_view_hostname_and_non_github_checks() {
    let runner = FakeGhRunner::new(vec![
        (
            "pr view",
            FakeAnswer {
                stdout: pr_json(json!({
                    "url": "https://ghe.corp.example/team/repo/pull/99",
                    "number": 99,
                    "statusCheckRollup": [
                        { "__typename": "CheckRun", "name": "skip-me", "status": "COMPLETED", "conclusion": "SKIPPED" },
                        { "__typename": "CheckRun", "name": "neutral-me", "status": "COMPLETED", "conclusion": "STALE" }
                    ]
                })),
                ..Default::default()
            },
        ),
        (
            "graphql",
            FakeAnswer {
                stdout: graphql_json("REBASE", None),
                ..Default::default()
            },
        ),
    ]);
    let view = pull_request_view(Path::new("/tmp"), &PullRequestOptions::default(), &runner)
        .expect("enterprise view");
    assert_eq!(view.merge_method, PullRequestMergeMethod::Rebase);
    assert_eq!(view.checks[0].state, PullRequestCheckState::Skipped);
    assert_eq!(view.checks[1].state, PullRequestCheckState::Neutral);
    let calls = runner.recorded_calls();
    let gql = calls
        .iter()
        .find(|args| args.get(1).map(String::as_str) == Some("graphql"))
        .unwrap();
    assert!(
        gql.windows(2)
            .any(|w| w == ["--hostname", "ghe.corp.example"])
    );
}

#[test]
fn log_handles_overflow_drops_first_partial_line_and_trims_trailing_blank_lines() {
    let runner = FakeGhRunner::new(vec![(
        "log",
        FakeAnswer {
            stdout: "partial-first-line\nline-a\nline-b\n   \n\t\n".to_string(),
            overflow: true,
            ..Default::default()
        },
    )]);
    let log = pull_request_log(
        Path::new("/tmp"),
        "42",
        "github.com",
        &PullRequestOptions::default(),
        &runner,
    )
    .expect("overflow log");
    assert!(log.truncated);
    assert_eq!(log.text, "line-a\nline-b");
}
