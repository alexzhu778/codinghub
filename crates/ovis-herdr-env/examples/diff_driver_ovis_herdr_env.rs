//! NDJSON stdin/stdout differential test driver for `ovis-herdr-env`.
//!
//! Covers all three submodules: `discovery`, `machine-files`, and `worktrees`.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use ovis_herdr_env::discovery::{
    CoreSocketOptions, core_socket, harmless_groups, linux_acl_grants_write, mac_acl_grants_write,
    plain_session, private_group, usual_hc_dirs,
};
use ovis_herdr_env::env_traits::{
    CommandOutput, CommandRequest, CommandRunner, EnvMap, FixedClock, Platform,
};
use ovis_herdr_env::error::{CommandError, HcError, HcErrorKind};
use ovis_herdr_env::machine_files::{
    HcHello, MachineExecParams, MachineExecResult, MachineHc, MachineHttpRequest,
    TerminalPutParams, TerminalPutResult, handle_machine_file_request,
};
use ovis_herdr_env::worktrees::{
    Checkout, checkout_holding, facts_of, parse_checkouts, repository_of, worktree_folder,
    worktree_of_labels,
};

#[derive(Debug, Deserialize)]
struct MockGitReply {
    ok: bool,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Deserialize)]
struct MockHcError {
    kind: String,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DriverOp {
    PrivateGroup {
        user: String,
        gid: u32,
        groups: String,
        passwd: String,
        nsswitch: String,
    },
    HarmlessGroups {
        platform: String,
        own_gid: Option<u32>,
        group: u32,
        path: String,
    },
    LinuxAclGrantsWrite {
        acl: String,
        uid: u32,
        trusted_gids: Vec<u32>,
        owning_group: u32,
    },
    MacAclGrantsWrite {
        listing: String,
        user: String,
    },
    UsualHcDirs {
        home: String,
        platform: String,
        env: EnvMap,
    },
    PlainSession {
        session: String,
    },
    CoreSocket {
        env: EnvMap,
        home: String,
        platform: String,
        user_runtime_dir: Option<String>,
    },
    WorktreeFolder {
        branch: String,
    },
    WorktreeOfLabels {
        labels: Option<BTreeMap<String, String>>,
    },
    ParseCheckouts {
        porcelain: String,
        end: String,
    },
    CheckoutHolding {
        paths: Vec<String>,
        folder: String,
    },
    RepositoryOf {
        folder: String,
        rev_parse: MockGitReply,
        worktree_list_z: MockGitReply,
        worktree_list_nl: MockGitReply,
        holding_folder: String,
    },
    HandleMachineFile {
        method: String,
        pathname: String,
        query: BTreeMap<String, String>,
        headers: BTreeMap<String, String>,
        body_base64: String,
        hello_methods: Vec<String>,
        exec_result: Option<MachineExecResult>,
        exec_error: Option<MockHcError>,
        put_result: Option<TerminalPutResult>,
        put_error: Option<MockHcError>,
        pane_cwd: Option<String>,
    },
}

struct StubGitRunner {
    rev_parse: MockGitReply,
    worktree_list_z: MockGitReply,
    worktree_list_nl: MockGitReply,
}

impl CommandRunner for StubGitRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        let reply = if req.args.iter().any(|a| a == "rev-parse") {
            &self.rev_parse
        } else if req.args.iter().any(|a| a == "-z") {
            &self.worktree_list_z
        } else {
            &self.worktree_list_nl
        };
        Ok(CommandOutput {
            code: Some(if reply.ok { 0 } else { 1 }),
            stdout: reply.stdout.as_bytes().to_vec(),
            stderr: reply.stderr.as_bytes().to_vec(),
            timed_out: false,
            truncated: false,
        })
    }
}

struct StubMachineHc {
    methods: Vec<String>,
    exec_result: Option<MachineExecResult>,
    exec_error: Option<MockHcError>,
    put_result: Option<TerminalPutResult>,
    put_error: Option<MockHcError>,
}

impl MachineHc for StubMachineHc {
    fn hello(&self) -> Result<HcHello, HcError> {
        Ok(HcHello {
            version: "0.1.18".to_owned(),
            methods: self.methods.clone(),
        })
    }

    fn machine_exec(
        &self,
        _params: &MachineExecParams,
        _call_timeout_ms: u64,
    ) -> Result<MachineExecResult, HcError> {
        if let Some(err) = &self.exec_error {
            return Err(HcError::new(
                HcErrorKind::parse(&err.kind),
                err.message.clone(),
            ));
        }
        self.exec_result
            .clone()
            .ok_or_else(|| HcError::new(HcErrorKind::Unavailable, "no stub exec result"))
    }

    fn terminal_put(
        &self,
        _params: &TerminalPutParams,
        _call_timeout_ms: u64,
    ) -> Result<TerminalPutResult, HcError> {
        if let Some(err) = &self.put_error {
            return Err(HcError::new(
                HcErrorKind::parse(&err.kind),
                err.message.clone(),
            ));
        }
        self.put_result
            .clone()
            .ok_or_else(|| HcError::new(HcErrorKind::Unavailable, "no stub put result"))
    }
}

fn handle_op(op: DriverOp) -> Value {
    match op {
        DriverOp::PrivateGroup {
            user,
            gid,
            groups,
            passwd,
            nsswitch,
        } => json!(private_group(&user, gid, &groups, &passwd, &nsswitch)),

        DriverOp::HarmlessGroups {
            platform,
            own_gid,
            group,
            path,
        } => {
            let check = harmless_groups(Platform::parse(&platform), Box::new(move || own_gid));
            json!(check(group, &path))
        }

        DriverOp::LinuxAclGrantsWrite {
            acl,
            uid,
            trusted_gids,
            owning_group,
        } => {
            let set: HashSet<u32> = trusted_gids.into_iter().collect();
            json!(linux_acl_grants_write(
                &acl,
                uid,
                &|g| set.contains(&g),
                owning_group
            ))
        }

        DriverOp::MacAclGrantsWrite { listing, user } => {
            json!(mac_acl_grants_write(&listing, &user))
        }

        DriverOp::UsualHcDirs {
            home,
            platform,
            env,
        } => json!(usual_hc_dirs(&home, Platform::parse(&platform), &env)),

        DriverOp::PlainSession { session } => json!(plain_session(&session)),

        DriverOp::CoreSocket {
            env,
            home,
            platform,
            user_runtime_dir,
        } => {
            let res = core_socket(&CoreSocketOptions {
                env,
                home: Some(home),
                os_home: None,
                platform: Some(Platform::parse(&platform)),
                user_runtime_dir: Some(user_runtime_dir),
                uid: Some(None),
            });
            json!(res)
        }

        DriverOp::WorktreeFolder { branch } => json!(worktree_folder(&branch)),

        DriverOp::WorktreeOfLabels { labels } => json!(worktree_of_labels(labels.as_ref())),

        DriverOp::ParseCheckouts { porcelain, end } => {
            let sep = if end == "\0" { '\0' } else { '\n' };
            json!(parse_checkouts(&porcelain, sep))
        }

        DriverOp::CheckoutHolding { paths, folder } => {
            let checkouts: Vec<Checkout> = paths
                .into_iter()
                .map(|path| Checkout {
                    path,
                    branch: None,
                    is_bare: false,
                    is_detached: false,
                    is_prunable: false,
                })
                .collect();
            json!(checkout_holding(&checkouts, &folder))
        }

        DriverOp::RepositoryOf {
            folder,
            rev_parse,
            worktree_list_z,
            worktree_list_nl,
            holding_folder,
        } => {
            let runner = StubGitRunner {
                rev_parse,
                worktree_list_z,
                worktree_list_nl,
            };
            match repository_of(&folder, &runner, &EnvMap::new(), &|p| p.to_owned()) {
                Ok(repo) => {
                    let facts = facts_of(&repo, &repo.checkout);
                    let holding = checkout_holding(&repo.checkouts, &holding_folder);
                    json!({
                        "ok": true,
                        "repo": repo,
                        "facts": facts,
                        "holding": holding,
                    })
                }
                Err(err) => json!({
                    "ok": false,
                    "code": err.code(),
                }),
            }
        }

        DriverOp::HandleMachineFile {
            method,
            pathname,
            query,
            headers,
            body_base64,
            hello_methods,
            exec_result,
            exec_error,
            put_result,
            put_error,
            pane_cwd,
        } => {
            let body = BASE64_STANDARD.decode(&body_base64).unwrap_or_default();
            let req = MachineHttpRequest {
                method,
                pathname,
                query,
                headers,
                body,
            };
            let hc = StubMachineHc {
                methods: hello_methods,
                exec_result,
                exec_error,
                put_result,
                put_error,
            };
            let clock = FixedClock::new(1_700_000_000_000);
            let rand_hex = || "abcdef12".to_owned();
            let resp =
                handle_machine_file_request(&req, &hc, &|_| pane_cwd.clone(), &clock, &rand_hex);
            match resp {
                None => json!({ "handled": false }),
                Some(r) => {
                    let is_json = r
                        .headers
                        .get("content-type")
                        .is_some_and(|ct| ct.starts_with("application/json"));
                    let json_body = if is_json {
                        serde_json::from_slice::<Value>(&r.body).ok()
                    } else {
                        None
                    };
                    let body_b64 = if is_json {
                        None
                    } else {
                        Some(BASE64_STANDARD.encode(&r.body))
                    };
                    json!({
                        "handled": true,
                        "status": r.status,
                        "content_type": r.headers.get("content-type"),
                        "content_range": r.headers.get("content-range"),
                        "content_length": r.headers.get("content-length"),
                        "content_disposition": r.headers.get("content-disposition"),
                        "json": json_body,
                        "body_base64": body_b64,
                    })
                }
            }
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<DriverOp>(&line) {
            Ok(op) => handle_op(op),
            Err(err) => json!({ "driver_error": err.to_string() }),
        };
        if serde_json::to_writer(&mut out, &response).is_err() {
            break;
        }
        if writeln!(out).is_err() {
            break;
        }
        if out.flush().is_err() {
            break;
        }
    }
}
