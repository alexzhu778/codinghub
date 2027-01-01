//! Rotate subcommands (rotate.mjs:5047-5823):
//! `cmdPrepare` / `cmdExec` / `cmdComplete` / `cmdForce` /
//! `cmdCancel` (+ internal `cmdAdopt`).
//!
//! JS `failCli(code,msg)` (process exit) becomes
//! `Err(RotateCliError{code, message})` here; every failure branch
//! keeps the JS side-effect order exactly — in particular:
//! - QC rejection (exit 6) happens before any surgery starts, so
//!   the old process, the lock and `.pending-handoff.md` all stay
//!   untouched for a retry;
//! - pre-surgery failures (exit 2/5 entry gates) delete the lock
//!   and clear the lifecycle label so a retry can run immediately;
//! - `--complete` computes the five cleanup gates from the
//!   pre-unlock snapshot before clearing label/lock.

use super::*;
use surgery::ResolvedProfile;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// CLI option carriers for the cmd* family (JS `opts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOpts {
    /// `--engine` target.
    pub engine: Option<String>,
    /// `--model` target.
    pub model: Option<String>,
    /// `--effort` target.
    pub effort: Option<String>,
    /// `--profile` target.
    pub profile: Option<String>,
    /// `--hard-fallback`.
    pub hard_fallback: bool,
    /// `--inline`.
    pub inline: bool,
    /// `--detached-worker`.
    pub detached_worker: bool,
    /// `--skip-wait`.
    pub skip_wait: bool,
}

/// Shared cmd* parameters.
#[derive(Clone)]
pub struct CmdParams {
    /// Project root.
    pub root: PathBuf,
    /// Parsed roster.
    pub roster: codinghub_project::roster::Roster,
    /// Target member.
    pub member: codinghub_project::roster::RosterMember,
    /// Caller identity.
    pub caller: RotateCaller,
    /// CLI options.
    pub opts: CmdOpts,
    /// Detached-worker nonce (C1480 §2): supplied via
    /// `--worker-nonce` to the independent worker process, which
    /// verifies it against `.rotate.lock` before acting under the
    /// lock-recorded caller. `None` outside the worker process.
    pub worker_nonce: Option<String>,
}

/// cmd* success outcome (JS return code + console lines as data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdActionOutcome {
    /// JS exit code (0 on success paths).
    pub exit_code: i32,
    /// Success stdout line(s) (JS `console.log` text).
    pub stdout: Option<String>,
    /// New native id when the surgery captured one.
    pub new_native_id: Option<String>,
    /// C1467 §2: `true` only after an independent surgery worker
    /// process was really spawned (cmdExec detached path).
    pub started: bool,
    /// Real detached child pid when `started` (C1467 §2).
    pub pid: Option<i64>,
}


/// C1448 §4.6: subcli workers and external callers are refused by
/// every rotate verb, before any lock/label/process state is touched.
fn reject_refused_caller(caller: &RotateCaller) -> Result<(), RotateCliError> {
    if caller.is_refused() {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（is_subcli={} is_external={}）禁止执行 rotate（仅目标席位自身或宿主机 human）",
                caller.role, caller.is_subcli, caller.is_external
            ),
        ));
    }
    Ok(())
}


/// C1448 §4.5: validate target engine/model/effort/profile BEFORE
/// any surgery (exit 2, lock+label cleared, old session untouched),
/// mirroring the old JS CLI deferred parse-error landing (I-400).
fn validate_cmd_opts(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<(), RotateCliError> {
    let opts = &params.opts;
    let mut failure: Option<String> = None;
    if let Some(engine) = opts.engine.as_deref().filter(|s| !s.is_empty()) {
        let choices = cli_engine_choices();
        if !choices.iter().any(|c| c == engine) {
            failure = Some(format!(
                "--engine 仅支持 {}（收到: {}）",
                choices.join("|"),
                engine
            ));
        }
    }
    if failure.is_none()
        && let Some(model) = opts.model.as_deref().filter(|s| !s.is_empty())
            && !rotate_target_model_matches(model) {
                failure = Some(format!(
                    "--model 值非法（须匹配 {ROTATE_TARGET_MODEL_RE}）"
                ));
            }
    if failure.is_none()
        && let Some(effort) = opts.effort.as_deref().filter(|s| !s.is_empty()) {
            let value_ok = regex::Regex::new(r"^[A-Za-z0-9._:/@-]{1,128}$")
                .map(|re| re.is_match(effort))
                .unwrap_or(false);
            if !value_ok {
                failure = Some("--effort 值非法（须匹配 ^[A-Za-z0-9._:/@-]{1,128}$）".to_string());
            } else {
                let eng = opts
                    .engine
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| member_engine(&params.member));
                if !eng.is_empty()
                    && codinghub_engines::validate_engine_effort(&eng, Some(effort)).is_none()
                {
                    failure = Some(format!(
                        "--effort {effort} 不被引擎 {eng} 支持"
                    ));
                }
            }
        }
    if failure.is_none()
        && let Some(profile) = opts.profile.as_deref().filter(|s| !s.is_empty())
            && profile != "native"
            && !rotate_target_profile_matches(profile) {
                failure = Some(format!(
                    "--profile 值非法（须匹配 {ROTATE_TARGET_PROFILE_RE}）"
                ));
            }
    match failure {
        Some(msg) => {
            let term = member_term(&params.member);
            clear_lock_and_label(&params.root, &params.member.role, &term, deps);
            on_log(
                "停旧前预检失败，已清锁并恢复生命周期标签",
                &msg,
            );
            Err(fail_cli(
                2,
                format!("✗ {msg}（停旧前失败，锁与生命周期标签已清，可直接重试）"),
            ))
        }
        None => Ok(()),
    }
}

/// C1467 §2: a missing account profile is rejected **before
/// anything is touched** (no dirs, no lock, no label, no stop) —
/// runs ahead of every other prepare/force step.
fn precheck_profile_exists(
    params: &CmdParams,
    deps: &RotateDeps,
) -> Result<(), RotateCliError> {
    let Some(profile_id) = params
        .opts
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let engine = params
        .opts
        .engine
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| member_engine(&params.member));
    let resolved = surgery::resolve_target_profile_env(
        &engine,
        profile_id,
        &surgery::build_profile_resolver_opts(deps),
    );
    if resolved.ok {
        return Ok(());
    }
    let code = resolved
        .code
        .clone()
        .unwrap_or_else(|| "profile_not_found".to_string());
    Err(fail_cli_code(
        2,
        code.clone(),
        format!(
            "✗ 目标副本解析失败（--profile {profile_id}，code={code}）：{}（停旧前失败，未动任何东西）",
            resolved.error.as_deref().unwrap_or("profile_not_found")
        ),
    ))
}

fn mode_of(roster: &codinghub_project::roster::Roster) -> String {
    roster.mode_or("M")
}

fn member_term(member: &codinghub_project::roster::RosterMember) -> String {
    member.hc_term.clone().unwrap_or_default()
}

fn member_engine(member: &codinghub_project::roster::RosterMember) -> String {
    member
        .engine
        .clone()
        .filter(|s| !s.is_empty() && s != "—")
        .unwrap_or_default()
}

fn read_term_labels(
    deps: &RotateDeps,
    term: &str,
) -> (RotateTermObs, BTreeMap<String, String>) {
    let g = deps.hc_get_obs(term);
    let labels = if g.error {
        BTreeMap::new()
    } else {
        g.labels.clone()
    };
    (g, labels)
}

fn rotating_state(
    root: &Path,
    role: &str,
    labels: &BTreeMap<String, String>,
    deps: &RotateDeps,
) -> Option<&'static str> {
    lock::is_role_rotating(
        root,
        role,
        labels,
        &lock::IsRoleRotatingOpts {
            now_ms: Some(deps.now_ms()),
            ..Default::default()
        },
        deps,
    )
}

fn extract_old_native_id(
    root: &Path,
    member: &codinghub_project::roster::RosterMember,
    g: &RotateTermObs,
    deps: &RotateDeps,
) -> Option<String> {
    let engine = member_engine(member);
    let from_argv = match &deps.extract_id_from_argv {
        Some(f) => f(&engine, &g.fg_argv),
        None => surgery::extract_id_from_argv_default(&engine, &g.fg_argv),
    };
    if let Some(id) = from_argv.filter(|s| !s.is_empty()) {
        return Some(id);
    }
    if let Some(id) = g.labels.get("agent_panel.session_id").filter(|s| !s.is_empty()) {
        return Some(id.clone());
    }
    if let Some(id) = member.native_id.as_deref().filter(|s| !s.is_empty() && *s != "—") {
        return Some(id.to_string());
    }
    if !g.error && !engine.is_empty() && (g.fg_pid.is_some() || g.pid.is_some())
        && let Some(f) = &deps.lookup_native_id {
            let look = f(
                &engine,
                &LookupNativeIdCtx {
                    pid: g.fg_pid,
                    fg_pid: g.fg_pid,
                    term_pid: g.pid,
                    cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(root.to_path_buf())),
                    fg_argv: g.fg_argv.clone(),
                    proc_root: Some(deps.proc_root_path()),
                    ..Default::default()
                },
            );
            if let Some(id) = look.native_id.filter(|s| !s.is_empty() && s != "?" && s != "—") {
                return Some(id);
            }
        }
    None
}

fn target_from_opts(opts: &CmdOpts) -> Value {
    let mut map = Map::new();
    if let Some(v) = opts.engine.as_deref().filter(|s| !s.is_empty()) {
        map.insert("engine".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = opts.model.as_deref().filter(|s| !s.is_empty()) {
        map.insert("model".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = opts.effort.as_deref().filter(|s| !s.is_empty()) {
        map.insert("effort".to_string(), Value::String(v.to_string()));
    }
    if let Some(v) = opts.profile.as_deref().filter(|s| !s.is_empty()) {
        map.insert("profile".to_string(), Value::String(v.to_string()));
    }
    Value::Object(map)
}

struct ImplicitPrecheckFailure {
    reason: String,
}

/// Shared implicit-profile precheck (prepare/force/exec-surgery
/// shape): returns the failure when the implicit seat account dir
/// is missing. `launch_engine`/`cross_engine` mirror JS call sites.
fn implicit_profile_precheck(
    root: &Path,
    member: &codinghub_project::roster::RosterMember,
    g: &RotateTermObs,
    launch_engine: &str,
    deps: &RotateDeps,
) -> Result<Option<ResolvedProfile>, ImplicitPrecheckFailure> {
    if surgery::terminal_uses_isolated_instance(g) {
        return Ok(None);
    }
    let eng = member_engine(member);
    let imp_eng = eng.trim().to_string();
    if !IMPLICIT_SEAT_PROFILE_ENGINES.contains(&imp_eng.as_str()) {
        return Ok(None);
    }
    let host_home = deps.host_home_path();
    let cfg_var = engine_config_dir_env_var(&imp_eng);
    let mut proc_config_dir: Option<String> = None;
    if let Some(var) = cfg_var
        && let Some(fg_pid) = g.fg_pid {
            proc_config_dir = deps.read_proc_env(fg_pid, var, &deps.proc_root_path());
        }
    let role = if member.role.is_empty() { member.name.as_str() } else { &member.role };
    let persisted = crate::seat_env::find_persisted_seat_env(
        &crate::seat_env::PersistedSeatEnvSource::Root(root.to_path_buf()),
        Some(role),
        Some(&imp_eng),
        None,
        &host_home,
        &deps.env,
    );
    let cross = launch_engine != imp_eng;
    let implicit = surgery::resolve_implicit_seat_profile(&surgery::ImplicitSeatProfileParams {
        engine: imp_eng.clone(),
        launch_engine: Some(launch_engine.to_string()),
        cross_engine: cross,
        explicit_profile: String::new(),
        labels: BTreeMap::new(),
        proc_config_dir,
        persisted_seat_env: persisted,
        host_home: Some(host_home),
        env: deps.env.clone(),
        ..Default::default()
    });
    if !implicit.ok {
        return Err(ImplicitPrecheckFailure {
            reason: format!(
                "席位独立账号不可用（{}，engine={imp_eng}）：{}",
                implicit.code.clone().unwrap_or_else(|| "account_home_missing".to_string()),
                implicit.reason.clone().unwrap_or_default()
            ),
        });
    }
    Ok(implicit.profile)
}

fn clear_lock_and_label(root: &Path, role: &str, term: &str, deps: &RotateDeps) {
    let _ = lock::delete_rotate_lock(root, role);
    let _ = lock::set_hc_lifecycle_deps(deps, term, Some(""));
}

/// JS `resolveContext` (internal, rotate.mjs:5029) for RPC callers:
/// roster must exist; member must exist with a locked terminal.
pub fn resolve_rotate_context(
    root: &Path,
    role: &str,
) -> Result<
    (
        codinghub_project::roster::Roster,
        codinghub_project::roster::RosterMember,
    ),
    RotateCliError,
> {
    if !root.join("ledger").join("roster.md").exists() {
        return Err(fail_cli(
            3,
            "未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）",
        ));
    }
    let roster = codinghub_project::roster::parse_roster(root).map_err(|e| {
        fail_cli(3, format!("roster 解析失败：{e}"))
    })?;
    let member = roster
        .members
        .iter()
        .find(|m| m.role == role)
        .cloned()
        .filter(|m| {
            m.hc_term
                .as_deref()
                .is_some_and(|t| !t.is_empty() && t != "—")
        });
    match member {
        Some(m) => Ok((roster, m)),
        None => {
            let list: Vec<String> = roster.members.iter().map(|m| m.role.clone()).collect();
            Err(fail_cli(
                3,
                format!(
                    "roster 无职位 \"{role}\" 或未锁定 hc 终端名；现有: {}",
                    if list.is_empty() { "（空）".to_string() } else { list.join(", ") }
                ),
            ))
        }
    }
}

/// Caller position resolution (JS cmdForce/cmdCancel inline logic).
pub fn caller_position(
    caller: &RotateCaller,
    roster: &codinghub_project::roster::Roster,
) -> String {
    if let Some(pos) = caller.position.as_deref().filter(|s| !s.is_empty()) {
        return pos.to_string();
    }
    if let Some(m) = roster
        .members
        .iter()
        .find(|m| m.role == caller.role || m.name == caller.role)
        && !m.position.is_empty() {
            return m.position.clone();
        }
    caller.role.clone()
}

// ---------------------------------------------------------------------------
// cmdPrepare (rotate.mjs:5047)
// ---------------------------------------------------------------------------

/// JS `cmdPrepare({...})` (rotate.mjs:5047).
pub fn cmd_prepare(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    // Authorization first: an unauthorized foreign caller must never
    // reach `validate_cmd_opts` (which clears the target's lock+label
    // on invalid opts) or `precheck_profile_exists`.
    if !can_intervene(
        &params.caller.role,
        params.caller.in_hc,
        &role,
        &mode_of(&params.roster),
        None,
        "prepare",
    ) {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（inHc={}）无权对 {role} 执行 --prepare（仅目标角色自身或宿主机 human）",
                params.caller.role, params.caller.in_hc
            ),
        ));
    }
    // C1467 §2: missing profile rejects before anything is touched.
    precheck_profile_exists(params, deps)?;
    validate_cmd_opts(params, deps, on_log)?;
    let (_g0, labels) = read_term_labels(deps, &term);
    let state = rotating_state(root, &role, &labels, deps);
    if let Some(state) = state {
        return Err(fail_cli_code(
            5,
            "rotate_in_progress",
            format!("✗ {role} 已处于 {state}，禁止重复 --prepare（如需强切/取消走 --force / --cancel）"),
        ));
    }
    if let Some(stale) = lock::read_rotate_lock(root, &role) {
        let stale_pid = stale.get("pid").and_then(Value::as_i64).unwrap_or(0);
        // C1475 §2.4: a recorded startTime that no longer matches
        // proves the pid was reused — the leftover lock is stale,
        // not a live concurrent surgery.
        let stale_alive = stale_pid > 0
            && deps.pid_alive(stale_pid, &deps.proc_root_path())
            && lock::lock_pid_start_matches(&stale, &deps.proc_root_path());
        if stale_pid != std::process::id() as i64 && stale_alive {
            let phase = stale.get("phase").and_then(Value::as_str).unwrap_or("");
            return Err(fail_cli_code(
                5,
                "rotate_in_progress",
                format!(
                    "✗ {role} 存在活跃新生锁（pid={stale_pid} phase={phase}），疑似并发手术，拒绝"
                ),
            ));
        }
    }
    let g = deps.hc_get_obs(&term);
    let old_native_id = extract_old_native_id(root, member, &g, deps);
    let target = target_from_opts(&params.opts);
    let target_engine_for_profile = target
        .get("engine")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| member_engine(member));
    let mut pre_resolved_profile: Option<ResolvedProfile> = None;
    if let Some(profile_id) = params.opts.profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let profile_res = surgery::resolve_target_profile_env(
            &target_engine_for_profile,
            profile_id,
            &surgery::build_profile_resolver_opts(deps),
        );
        if !profile_res.ok {
            // C1467 §2: nothing has been touched yet — no lock/label
            // clearing on this path.
            let code = profile_res.code.clone().unwrap_or_else(|| "profile_not_found".to_string());
            return Err(fail_cli_code(
                2,
                code.clone(),
                format!(
                    "✗ 目标副本解析失败（--profile {profile_id}，code={code}）：{}（停旧前失败，未动任何东西）",
                    profile_res.error.as_deref().unwrap_or("profile_not_found")
                ),
            ));
        }
        pre_resolved_profile = Some(profile_res);
    } else {
        let launch_engine = if target_engine_for_profile.is_empty() {
            member_engine(member)
        } else {
            target_engine_for_profile.clone()
        };
        if let Err(failure) =
            implicit_profile_precheck(root, member, &g, &launch_engine, deps)
        {
            clear_lock_and_label(root, &role, &term, deps);
            on_log(
                "停旧前预检失败，已清锁并恢复生命周期标签",
                &failure.reason,
            );
            return Err(fail_cli(
                2,
                format!(
                    "✗ {}（停旧前失败，锁与生命周期标签已清，可直接重试）",
                    failure.reason
                ),
            ));
        }
    }
    let now = deps.now_ms();
    // C1448 §3.1: handoff-dir creation failure aborts preparation
    // before "已挂起" is ever reported (old session untouched).
    if let Err(e) = handoff::ensure_handoff_dirs(root, &role) {
        return Err(fail_cli(
            7,
            format!(
                "✗ 交接目录创建失败：{}（停旧前失败，未挂起，可直接重试）",
                e.message
            ),
        ));
    }
    {
        let mut patch = Map::new();
        patch.insert("pid".to_string(), Value::from(std::process::id() as i64));
        if let Some(st) = lock::current_self_start_time(&deps.proc_root_path()) {
            patch.insert("startTime".to_string(), Value::String(st));
        }
        patch.insert("startedAt".to_string(), Value::from(now));
        patch.insert("phaseStartedAt".to_string(), Value::from(now));
        patch.insert("heartbeatAt".to_string(), Value::from(now));
        patch.insert("rotateId".to_string(), Value::String(generate_rotate_id(now)));
        patch.insert("mode".to_string(), Value::String("auto".to_string()));
        patch.insert("phase".to_string(), Value::String("preparing".to_string()));
        patch.insert("retryCount".to_string(), Value::from(0));
        patch.insert(
            "oldNativeId".to_string(),
            old_native_id.clone().map(Value::String).unwrap_or(Value::Null),
        );
        patch.insert("hcTerm".to_string(), Value::String(term.clone()));
        let eng = member_engine(member);
        patch.insert(
            "engine".to_string(),
            if eng.is_empty() { Value::Null } else { Value::String(eng) },
        );
        if target.as_object().is_some_and(|o| !o.is_empty()) {
            patch.insert("target".to_string(), target.clone());
        }
        // C1448 §3.1: lock-write failure aborts preparation; the
        // lifecycle label is never set and "已挂起" never reported.
        if let Err(e) = lock::write_rotate_lock(root, &role, &Value::Object(patch)) {
            return Err(fail_cli(
                7,
                format!(
                    "✗ rotate 锁写入失败：{}（停旧前失败，未挂起，可直接重试）",
                    e.message
                ),
            ));
        }
    }
    let r = lock::set_hc_lifecycle_deps(deps, &term, Some("rotating"));
    if r.status != 0 {
        super::blue_green::cleanup_orphan_rotate_terminals(root, &role, deps, lock::read_rotate_lock(root, &role).as_ref(), "force", on_log);
        let _ = lock::delete_rotate_lock(root, &role);
        let detail_src = if !r.err.is_empty() { r.err.clone() } else { r.out.clone() };
        let detail: String = detail_src.chars().take(120).collect();
        return Err(fail_cli(7, format!("✗ hc label 写入失败：{detail}")));
    }
    if lock::is_old_session_error_state(&g) {
        let st_text = match &g.status {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(map)) => {
                let state = map.get("state").and_then(Value::as_str).unwrap_or("");
                let msg = map.get("msg").and_then(Value::as_str).unwrap_or("");
                [state, msg].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/")
            }
            _ => "error".to_string(),
        };
        on_log(
            "旧会话 error 态跳过写作",
            &format!(
                "旧会话 error 态（status={}），跳过写作等待直接新生（hardFallback）",
                if st_text.is_empty() { "error" } else { &st_text }
            ),
        );
        let lock_value = lock::read_rotate_lock(root, &role).unwrap_or(Value::Object(Map::new()));
        let res = surgery::exec_surgery(
            &surgery::ExecSurgeryParams {
                root: root.clone(),
                member: member.clone(),
                lock: lock_value,
                hard_fallback: true,
                full_access: params.roster.full_access,
                target: if target.as_object().is_some_and(|o| !o.is_empty()) {
                    Some(target)
                } else {
                    None
                },
                mode: Some(mode_of(&params.roster)),
                roster: Some(params.roster.clone()),
                resolved_profile: pre_resolved_profile,
                detached_worker: params.opts.detached_worker,
            },
            deps,
            on_log,
        );
        if !res.ok {
            let reason = res.reason.clone().unwrap_or_default();
            let suffix = if res.pre_stop_fail == Some(true) {
                "（停旧前失败，锁与生命周期标签已清，可直接重试）"
            } else if res.blocked == Some(true) {
                "（锁已标 blocked:true / rotating_blocked，可用 --force/--cancel 人工介入）"
            } else {
                "（锁留 switching 交 watchdog 死锁检测）"
            };
            return Err(fail_cli(
                res.exit_code as i32,
                format!("✗ 会话新生手术失败：{reason}{suffix}"),
            ));
        }
        return Ok(CmdActionOutcome {
            started: false,
            pid: None,
            exit_code: res.exit_code as i32,
            stdout: None,
            new_native_id: res.new_native_id,
        });
    }
    let id8 = handoff::session_id8(old_native_id.as_deref());
    Ok(CmdActionOutcome {
        started: false,
        pid: None,
        exit_code: 0,
        stdout: Some(format!(
            "✓ {role} 已挂 rotating（auto · 旧会话 {id8}）——请尽快写 work/handoffs/{role}/{} 后执行 --exec",
            PENDING_HANDOFF_FILENAME
        )),
        new_native_id: None,
    })
}

// ---------------------------------------------------------------------------
// cmdExec (rotate.mjs:5186)
// ---------------------------------------------------------------------------

/// JS `cmdExec({...})` (rotate.mjs:5186). QC failure (exit 6)
/// returns before any surgery: old process, lock and pending file
/// are all untouched.
pub fn cmd_exec(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    let (_g, labels) = read_term_labels(deps, &term);
    let state = rotating_state(root, &role, &labels, deps);
    // Authorization first: an unauthorized foreign caller must never
    // reach `validate_cmd_opts` (which clears the target's lock+label
    // on invalid opts).
    if !can_intervene(
        &params.caller.role,
        params.caller.in_hc,
        &role,
        &mode_of(&params.roster),
        state,
        "exec",
    ) {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（inHc={}）无权对 {role} 执行 --exec（仅目标角色自身或宿主机 human）",
                params.caller.role, params.caller.in_hc
            ),
        ));
    }
    if params.opts.hard_fallback && params.caller.in_hc {
        return Err(fail_cli(
            4,
            "✗ 权限拒绝：--hard-fallback 仅供宿主机 watchdog/面板路径使用，hc 终端内调用方禁止绕过交接质检",
        ));
    }
    // C1490 §I.2: take the per-seat `flock` before any state check,
    // lock write or spawn — the detached worker inherits this very
    // fd at spawn (§I.3), so no second launcher (double-click,
    // watchdog hard cut, another process) can ever slip between
    // the check and the spawn. The worker process itself
    // (`detached_worker`) already adopted the fd in its entrypoint
    // and skips re-acquiring (a second OFD would self-conflict).
    let _flock_guard: Option<lock::RotateFlockGuard> = if params.opts.detached_worker {
        None
    } else {
        match lock::try_acquire_rotate_flock(root, &role) {
            Ok(guard) => guard,
            Err(e) => {
                return Err(fail_cli(
                    7,
                    format!("✗ rotate flock 获取失败：{e}"),
                ));
            }
        }
    };
    if _flock_guard.is_none() && !params.opts.detached_worker {
        return Err(fail_cli_code(
            5,
            "rotate_in_progress",
            format!("✗ {role} 已有手术在跑（flock 被占用），拒绝重复拉起"),
        ));
    }
    validate_cmd_opts(params, deps, on_log)?;
    // Pre-surgery entry failures clear lock+label (I-400/C939) —
    // except permission (above), QC rejection (below, exit 6) and
    // rotating_blocked (state check below), which keep evidence.
    let fail_pre_surgery = |code: i32, msg: String| -> RotateCliError {
        clear_lock_and_label(root, &role, &term, deps);
        on_log(
            "停旧前预检失败，已清锁并恢复生命周期标签",
            &msg,
        );
        fail_cli(
            code,
            format!("{msg}（停旧前失败，锁与生命周期标签已清，可直接重试）"),
        )
    };
    if state.is_none() {
        return Err(fail_pre_surgery(
            5,
            format!("✗ {role} 当前未处于 rotating（实际: 正常），--exec 仅在新生中可用"),
        ));
    }
    if state != Some("rotating") {
        return Err(fail_cli(
            5,
            format!(
                "✗ {role} 当前未处于 rotating（实际: {}），--exec 仅在新生中可用",
                state.unwrap_or("正常")
            ),
        ));
    }
    let lock_value = match lock::read_rotate_lock(root, &role) {
        Some(l) => l,
        None => {
            return Err(fail_pre_surgery(
                5,
                format!("✗ 缺少 {ROTATE_LOCK_FILENAME}（先 --prepare 再 --exec）"),
            ));
        }
    };
    // Effective target (lock.target + CLI overrides) profile gate.
    let mut effective_target = lock_value
        .get("target")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    if let Some(obj) = effective_target.as_object_mut() {
        for (key, opt) in [
            ("engine", params.opts.engine.as_deref()),
            ("model", params.opts.model.as_deref()),
            ("effort", params.opts.effort.as_deref()),
            ("profile", params.opts.profile.as_deref()),
        ] {
            if let Some(v) = opt.filter(|s| !s.is_empty()) {
                obj.insert(key.to_string(), Value::String(v.to_string()));
            }
        }
    }
    let mut pre_resolved_profile: Option<ResolvedProfile> = None;
    if let Some(profile_id) = effective_target
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let member_eng = member_engine(member);
        let engine_for_profile = effective_target
            .get("engine")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty() && *e != member_eng)
            .map(str::to_string)
            .unwrap_or_else(|| member_eng.clone());
        let profile_res = surgery::resolve_target_profile_env(
            &engine_for_profile,
            profile_id,
            &surgery::build_profile_resolver_opts(deps),
        );
        if !profile_res.ok {
            let code = profile_res.code.clone().unwrap_or_else(|| "profile_not_found".to_string());
            return Err(fail_pre_surgery(
                2,
                format!(
                    "✗ 目标副本解析失败（--profile {profile_id}，code={code}）：{}",
                    profile_res.error.as_deref().unwrap_or("profile_not_found")
                ),
            ));
        }
        pre_resolved_profile = Some(profile_res);
    }
    // Mechanical QC — rejection stops here: no process is touched,
    // the pending file and preparing lock stay for a retry.
    if !params.opts.hard_fallback {
        let pending_file = handoff::pending_handoff_path(root, &role)
            .map_err(|e| fail_cli(6, e.message.clone()))?;
        let pending_text = match std::fs::read_to_string(&pending_file) {
            Ok(t) => t,
            Err(_) => {
                return Err(fail_cli(
                    6,
                    format!(
                        "✗ 质检打回：找不到 work/handoffs/{role}/{PENDING_HANDOFF_FILENAME}（先由老会话写完再 --exec）"
                    ),
                ));
            }
        };
        let qc = handoff::validate_pending_handoff(&pending_text, None);
        if !qc.ok {
            return Err(fail_cli(
                6,
                format!(
                    "✗ 质检打回（未动任何进程/终端）：\n  - {}\n  请补写核心段落后重新 --exec；如需放弃走 --cancel。",
                    qc.reasons.join("\n  - ")
                ),
            ));
        }
    }
    // C1490 §I.1: the old exec-slot placeholder is gone — the
    // per-seat `flock` taken above is the single check-and-occupy
    // point. A verified-live surgery recorded in the lock that
    // predates flock discipline (legacy worker) is still refused
    // here under the held flock.
    if lock::surgery_in_progress(root, &role, &deps.proc_root_path()) {
        let held = lock::read_rotate_lock(root, &role).unwrap_or(Value::Null);
        let held_pid = held.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let held_phase = held
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(fail_cli_code(
            5,
            "rotate_in_progress",
            format!(
                "✗ {role} 已有手术在跑（pid={held_pid} phase={held_phase}），拒绝重复拉起"
            ),
        ));
    }
    // C1448 §1 (erratum 25): the default --exec path spawns the
    // surgery in a detached independent worker process (the JS
    // default, so stopping the old session cannot kill the
    // operator). `--inline` (tests) and `--detached-worker`
    // (inside the worker process itself) run in-process. A spawn
    // failure is fatal — clear lock+label and error; it NEVER
    // falls back to running the surgery in this process.
    let run_inline = params.opts.detached_worker || params.opts.inline;
    if !run_inline {
        // C1480 §2: persist the worker credential before deriving
        // the independent process — a fresh `workerNonce` plus the
        // real caller into `.rotate.lock`. A write failure is a
        // pre-surgery failure (lock+label cleared, never spawned).
        let worker_nonce =
            match write_worker_credential_to_lock(root, &role, &params.caller) {
                Ok(nonce) => nonce,
                Err(e) => {
                    return Err(fail_pre_surgery(
                        7,
                        format!(
                            "✗ rotate worker 凭证写入失败：{}（停旧前失败，未拉起后台进程）",
                            e.message
                        ),
                    ));
                }
            };
        let req = DetachedWorkerReq {
            root: root.clone(),
            role: role.clone(),
            engine: params.opts.engine.clone(),
            model: params.opts.model.clone(),
            effort: params.opts.effort.clone(),
            profile: params.opts.profile.clone(),
            hard_fallback: params.opts.hard_fallback,
            watchdog_internal: false,
            worker_nonce: Some(worker_nonce),
            lock_fd: _flock_guard.as_ref().map(|g| g.fd()),
        };
        let spawned: Result<i64, String> =
            if let Some(spawn) = &deps.spawn_detached_worker_fn {
                spawn(&req)
            } else if let Some(spawn) = &deps.spawn_detached_worker {
                if spawn() {
                    Ok(0)
                } else {
                    Err("detached worker spawner returned false".to_string())
                }
            } else {
                Err("detached worker spawner not configured".to_string())
            };
        return match spawned {
            Ok(child_pid) => {
                // C1501 §I.2: the launcher never writes the lock
                // pid/startTime back — the independent worker
                // stamps its own real pid/startTime (and this
                // launch's nonce) when it reports adoption, so no
                // launcher write can race the worker's report.
                // C1490 §I.5 + C1501 §I.1: only a worker that
                // reports adoption for *this* nonce within the
                // budget earns `started: true` — a child that
                // died or never took over is terminated to
                // confirmed exit (C1501 §I.3) and the lock cleared
                // only afterwards.
                if let Err(e) = lock::await_worker_adoption(
                    root,
                    &role,
                    child_pid,
                    deps.worker_adoption_timeout_ms_resolved(),
                    req.worker_nonce.as_deref(),
                    &|pid| deps.pid_alive(pid, &deps.proc_root_path()),
                ) {
                    if child_pid > 0 {
                        lock::terminate_unadopted_worker(child_pid, &|pid| {
                            deps.pid_alive(pid, &deps.proc_root_path())
                        });
                    }
                    return Err(fail_pre_surgery(
                        7,
                        format!(
                            "✗ 后台手术进程未接手：{e}（已终止后台进程，停旧前失败）"
                        ),
                    ));
                }
                Ok(CmdActionOutcome {
                    exit_code: 0,
                    stdout: Some(format!(
                        "✓ 质检通过，后台手术进程已脱离拉起（pid={child_pid}）；本进程退出，原壳即将换新"
                    )),
                    new_native_id: None,
                    // C1467 §2: started only now that the independent
                    // worker process really exists, with its real pid.
                    started: true,
                    pid: (child_pid > 0).then_some(child_pid),
                })
            }
            Err(e) => Err(fail_pre_surgery(
                7,
                format!("✗ 后台手术进程拉起失败：{e}（绝不回退进程内执行）"),
            )),
        };
    }
    let cli_target = target_from_opts(&params.opts);
    let res = surgery::exec_surgery(
        &surgery::ExecSurgeryParams {
            root: root.clone(),
            member: member.clone(),
            lock: lock_value.clone(),
            hard_fallback: params.opts.hard_fallback,
            full_access: params.roster.full_access,
            target: Some(cli_target),
            mode: Some(mode_of(&params.roster)),
            roster: Some(params.roster.clone()),
            resolved_profile: pre_resolved_profile,
            detached_worker: params.opts.detached_worker,
        },
        deps,
        on_log,
    );
    if res.rolled_back == Some(true) {
        let _ = handoff::restore_stashed_draft_if_any(root, &role, &term, deps, on_log, None);
    }
    if !res.ok {
        let reason = res.reason.clone().unwrap_or_default();
        let phase_disp = lock_value
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("switching");
        let suffix = if res.pre_stop_fail == Some(true) {
            "（停旧前失败，锁与生命周期标签已清，可直接重试）".to_string()
        } else if res.blocked == Some(true) {
            "（锁已标 blocked:true / rotating_blocked；可用 --force/--cancel 人工介入）".to_string()
        } else {
            format!("（锁留 {phase_disp} 交 watchdog 死锁检测；可用 --force/--cancel 人工介入）")
        };
        return Err(fail_cli(
            res.exit_code as i32,
            format!("✗ 手术失败：{reason}{suffix}"),
        ));
    }
    Ok(CmdActionOutcome {
        started: false,
        pid: None,
        exit_code: res.exit_code as i32,
        stdout: Some(format!(
            "✓ 新原生 ID：{}（新会话读 LATEST.md 喊话后执行 --complete 解标）",
            res.new_native_id.clone().unwrap_or_default()
        )),
        new_native_id: res.new_native_id,
    })
}

// ---------------------------------------------------------------------------
// cmdComplete (rotate.mjs:5285)
// ---------------------------------------------------------------------------

pub fn pi_cleanup_default(old_id: &str, ctx: &PiCleanupCtx, deps: &RotateDeps) -> PiCleanupOutcome {
    // C1448 §4.7 (JS `cleanupPiSessionArtifacts` / engines.mjs
    // I-146): collect EXACT session stems first (stem == sid,
    // stem ends `_<sid>`, or the .jsonl header session id == sid),
    // remove only the matching companion dirs, and remove
    // subagent-artifact groups only when a `*_meta.json` parses to
    // `parentSessionId === sid` exactly. Every level is lstat-
    // checked and symlinks are always skipped — never delete by
    // "name contains the id".
    let mut outcome = PiCleanupOutcome::default();
    let sid = old_id.trim();
    let sid_safe = !sid.is_empty()
        && sid != "?"
        && sid != "—"
        && sid != "."
        && sid != ".."
        && !sid.contains("..")
        && sid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !sid_safe {
        outcome
            .errors
            .push(format!("invalid pi session id: {old_id}"));
        return outcome;
    }
    // C1475 §4.3: default candidate dirs (JS
    // `resolvePiSessionsCandidateDirs`): an explicit sessions_dir
    // wins alone; otherwise proc/env session-dir overrides, then
    // the seat account home (`ctx.home`), the configured pi home,
    // and finally the host default `~/.pi/agent/sessions` —
    // never an empty spin when no override was wired.
    let candidate_dirs: Vec<PathBuf> = if let Some(d) = &ctx.sessions_dir {
        vec![d.clone()]
    } else {
        let proc_root = ctx
            .proc_root
            .clone()
            .unwrap_or_else(|| deps.proc_root_path());
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut push_dir = |p: PathBuf| {
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        };
        if let Some(pid) = ctx.pid.filter(|pid| *pid > 0) {
            if let Some(sd) = deps
                .read_proc_env(pid, "PI_CODING_AGENT_SESSION_DIR", &proc_root)
                .filter(|s| !s.trim().is_empty())
            {
                push_dir(PathBuf::from(sd.trim()));
            }
            if let Some(pd) = deps
                .read_proc_env(pid, "PI_CODING_AGENT_DIR", &proc_root)
                .filter(|s| !s.trim().is_empty())
            {
                push_dir(PathBuf::from(pd.trim()).join("sessions"));
            }
        }
        if let Some(sd) = deps
            .env
            .get("PI_CODING_AGENT_SESSION_DIR")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            push_dir(PathBuf::from(sd));
        }
        if let Some(pd) = deps
            .env
            .get("PI_CODING_AGENT_DIR")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            push_dir(PathBuf::from(pd).join("sessions"));
        }
        for home in [
            ctx.home.clone(),
            deps.pi_home.clone(),
            Some(deps.home_dir_path()),
        ]
        .into_iter()
        .flatten()
        {
            push_dir(home.join(".pi").join("agent").join("sessions"));
        }
        dirs
    };
    fn lstat_ok(path: &Path) -> Option<std::fs::Metadata> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        Some(meta)
    }
    fn safe_entry_name(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains("..")
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains('\0')
    }
    fn pi_header_session_id(path: &Path) -> Option<String> {
        let raw = std::fs::read(path).ok()?;
        let take = raw.len().min(4096);
        let head = String::from_utf8_lossy(&raw[..take]);
        let first = head.lines().next()?;
        if first.trim().is_empty() {
            return None;
        }
        let value: Value = serde_json::from_str(first).ok()?;
        let obj = value.as_object()?;
        let type_ok = match obj.get("type") {
            None => true,
            Some(Value::String(s)) => s == "session",
            Some(_) => false,
        };
        if !type_ok {
            return None;
        }
        let id = obj.get("id")?.as_str()?.trim();
        (!id.is_empty()).then(|| id.to_string())
    }
    let known: std::collections::HashSet<&str> =
        ctx.known_stems.iter().map(|s| s.as_str()).collect();
    let suffix = format!("_{sid}");
    for sessions_dir in &candidate_dirs {
    let Some(root_meta) = lstat_ok(sessions_dir) else {
        continue;
    };
    if !root_meta.is_dir() {
        continue;
    }
    let Ok(proj_entries) = std::fs::read_dir(sessions_dir) else {
        continue;
    };
    const ARTIFACT_SIBLINGS: &[&str] = &[
        "_meta.json",
        "_input.md",
        "_output.md",
        ".jsonl",
        "_transcript.jsonl",
    ];
    for proj_entry in proj_entries.flatten() {
        let proj_name = proj_entry.file_name().to_string_lossy().to_string();
        if !safe_entry_name(&proj_name) {
            continue;
        }
        let proj_dir = proj_entry.path();
        let Some(proj_meta) = lstat_ok(&proj_dir) else {
            continue;
        };
        if !proj_meta.is_dir() {
            continue;
        }
        // Collect exact matching stems in this project dir.
        let mut stems: std::collections::HashSet<String> = std::collections::HashSet::new();
        let Ok(entries) = std::fs::read_dir(&proj_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !safe_entry_name(&name) {
                continue;
            }
            let path = entry.path();
            let Some(meta) = lstat_ok(&path) else {
                continue;
            };
            if meta.is_file() && name.ends_with(".jsonl") {
                let stem = &name[..name.len() - ".jsonl".len()];
                if !safe_entry_name(stem) || stem == "subagent-artifacts" {
                    continue;
                }
                if stem == sid
                    || stem.ends_with(&suffix)
                    || known.contains(stem)
                    || pi_header_session_id(&path).as_deref() == Some(sid)
                {
                    stems.insert(stem.to_string());
                }
            } else if meta.is_dir()
                && name != "subagent-artifacts"
                && (name == sid || name.ends_with(&suffix) || known.contains(name.as_str()))
            {
                stems.insert(name.clone());
            }
        }
        for stem in &stems {
            if !safe_entry_name(stem) || stem == "subagent-artifacts" {
                continue;
            }
            let comp_dir = proj_dir.join(stem);
            let Some(meta) = lstat_ok(&comp_dir) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            match std::fs::remove_dir_all(&comp_dir) {
                Ok(()) => outcome
                    .removed_dirs
                    .push(comp_dir.to_string_lossy().to_string()),
                Err(e) => outcome
                    .errors
                    .push(format!("{}: {e}", comp_dir.display())),
            }
        }
        // Subagent artifacts: exact parentSessionId match only.
        let artifacts_dir = proj_dir.join("subagent-artifacts");
        let Some(art_meta) = lstat_ok(&artifacts_dir) else {
            continue;
        };
        if !art_meta.is_dir() {
            continue;
        }
        let Ok(art_entries) = std::fs::read_dir(&artifacts_dir) else {
            continue;
        };
        for entry in art_entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with("_meta.json") || !safe_entry_name(&name) {
                continue;
            }
            let meta_path = entry.path();
            let Some(meta) = lstat_ok(&meta_path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.as_object().is_none()
                || value.get("parentSessionId").and_then(Value::as_str) != Some(sid)
            {
                continue;
            }
            let base = &name[..name.len() - "_meta.json".len()];
            if !safe_entry_name(base) {
                continue;
            }
            for suffix_name in ARTIFACT_SIBLINGS {
                let sib = artifacts_dir.join(format!("{base}{suffix_name}"));
                let Some(sib_meta) = lstat_ok(&sib) else {
                    continue;
                };
                if !sib_meta.is_file() {
                    continue;
                }
                match std::fs::remove_file(&sib) {
                    Ok(()) => outcome
                        .removed_files
                        .push(sib.to_string_lossy().to_string()),
                    Err(e) => outcome.errors.push(format!("{}: {e}", sib.display())),
                }
            }
        }
    }
    }
    outcome
}

/// JS `cmdComplete({...})` (rotate.mjs:5285).
pub fn cmd_complete(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    if params.caller.is_subcli { reject_refused_caller(&params.caller)?; }
    let (root, member, role) = (&params.root, &params.member, params.member.role.clone());
    let staging_promoted = super::blue_green::resolve_staging_caller_complete(root, &role, deps)?;
    if staging_promoted.is_none() { reject_refused_caller(&params.caller)?; }
    let (mut term, mut lock_value, mut effective_caller_role) = (
        member_term(member), lock::read_rotate_lock(root, &role), params.caller.role.clone(),
    );
    if let Some((pt, pl)) = staging_promoted { term = pt; lock_value = Some(pl); effective_caller_role = role.clone(); }
    if lock_value.as_ref().is_some_and(|l| super::blue_green::finish_committed_cutover_if_needed(root, &role, l, deps, on_log)) {
        lock_value = lock::read_rotate_lock(root, &role);
        if let Some(ht) = lock_value.as_ref().and_then(|l| l.get("hcTerm")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) { term = ht.to_string(); }
    }
    let (g, labels) = read_term_labels(deps, &term);
    let state = rotating_state(root, &role, &labels, deps);
    // Permission: human (any state must exist) or the new session
    // itself once ready (awaiting_new, or switching with a started
    // new process). Preparing-phase self-complete is rejected.
    if effective_caller_role == "human" {
        if state.is_none() {
            return Err(fail_cli(
                5,
                format!("✗ {role} 当前无进行中的新生（无标签亦无锁）"),
            ));
        }
    } else if effective_caller_role == role {
        let lock_ref = lock_value.as_ref();
        let switching_new_started = lock_ref.is_some_and(|l| {
            let phase_ok = l.get("phase").and_then(Value::as_str) == Some("switching");
            let blocked = l.get("blocked") == Some(&Value::Bool(true));
            if !phase_ok || blocked {
                return false;
            }
            let has_new_id = l.get("newNativeId").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            let new_pid = l.get("newPid").and_then(Value::as_i64);
            let old_fg = l.get("oldFgPid").and_then(Value::as_i64);
            let pid_changed = matches!((new_pid, old_fg), (Some(n), Some(o)) if n != o);
            let fg_changed = matches!((g.fg_pid, old_fg), (Some(f), Some(o)) if f != o);
            let live_no_old = old_fg.is_none() && !g.error && g.state.as_deref() == Some("live");
            has_new_id || pid_changed || fg_changed || live_no_old
        });
        // C1680 #2 (Erratum #4 / I-563): self-complete on blocked=true requires unforgeable
        // OS proc / session-store proof matching lock.newNativeId; NEVER trust writable labels.
        let blocked_self_matching_session = lock_ref.is_some_and(|l| {
            if l.get("blocked") != Some(&Value::Bool(true))
                || !matches!(state, Some("rotating") | Some("rotating_blocked"))
                || g.error || g.state.as_deref() != Some("live")
            {
                return false;
            }
            fn clean(s: Option<&str>) -> Option<&str> { s.map(str::trim).filter(|v| !v.is_empty() && *v != "?" && *v != "—") }
            let Some(lock_new_id) = clean(l.get("newNativeId").and_then(Value::as_str)) else { return false };
            if clean(l.get("oldNativeId").and_then(Value::as_str)) == Some(lock_new_id) { return false; }
            let eng = l.get("engine").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
                .map(str::to_string).unwrap_or_else(|| member_engine(member));
            let proc_live_id = if !eng.is_empty() && (g.fg_pid.is_some() || g.pid.is_some()) {
                let proc_root = deps.proc_root_path();
                let raw = if let Some(f) = &deps.lookup_native_id {
                    f(&eng, &LookupNativeIdCtx {
                        pid: g.fg_pid.or(g.pid), fg_pid: g.fg_pid, term_pid: g.pid,
                        cwd: g.cwd.clone().map(PathBuf::from).or_else(|| Some(root.to_path_buf())),
                        fg_argv: g.fg_argv.clone(), proc_root: Some(proc_root), ..Default::default()
                    }).native_id
                } else {
                    crate::watchdog::lookup_native_id_for_expected(
                        &crate::watchdog::LookupNativeIdRequest {
                            engine: Some(eng.clone()), pid: g.fg_pid.or(g.pid).unwrap_or(0),
                            term_pid: g.pid, fg_pid: g.fg_pid,
                            fg_argv: g.fg_argv.split_whitespace().map(str::to_string).collect(), proc_root,
                        },
                        lock_new_id,
                    ).ok().and_then(|o| o.native_id)
                };
                raw.and_then(|v| clean(Some(&v)).map(str::to_string))
            } else { None };
            if let Some(pid_sid) = proc_live_id { return pid_sid == lock_new_id; }
            let argv_id = match &deps.extract_id_from_argv {
                Some(f) => f(&eng, &g.fg_argv),
                None => surgery::extract_id_from_argv_default(&eng, &g.fg_argv),
            };
            argv_id.as_deref().and_then(|v| clean(Some(v))) == Some(lock_new_id)
        });
        let ready = blocked_self_matching_session
            || (state == Some("rotating")
                && lock_ref.is_some()
                && lock_value
                    .as_ref()
                    .and_then(|l| l.get("blocked"))
                    != Some(&Value::Bool(true))
                && (lock_value
                    .as_ref()
                    .and_then(|l| l.get("phase"))
                    .and_then(Value::as_str)
                    == Some("awaiting_new")
                    || switching_new_started));
        if !ready {
            let lock_disp = match &lock_value {
                Some(l) => format!(
                    "、phase={}{}",
                    l.get("phase").and_then(Value::as_str).unwrap_or(""),
                    if l.get("blocked") == Some(&Value::Bool(true)) {
                        "、blocked=true"
                    } else {
                        ""
                    }
                ),
                None => "、无锁".to_string(),
            };
            return Err(fail_cli(
                4,
                format!(
                    "✗ 权限拒绝：仅新会话接棒后或宿主机 human 可解标（当前 lifecycle={}{}）",
                    state.unwrap_or("null"),
                    lock_disp
                ),
            ));
        }
    } else {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（inHc={}）无权对 {role} 执行 --complete（--complete 不在介入手段内：仅新会话自身或宿主机 human；leader 请用 revive / --force / --cancel）",
                params.caller.role, params.caller.in_hc
            ),
        ));
    }
    // Cleanup gates from the pre-unlock snapshot (pure, zero side
    // effects) — computed BEFORE label/lock are cleared.
    let handoff_dir = handoff::get_handoff_dir(root, &role)
        .map_err(|e| fail_cli(3, e.message.clone()))?;
    let latest_meta = handoff::parse_latest_yaml_head(&handoff_dir);
    let lock_engine = lock_value
        .as_ref()
        .and_then(|l| l.get("engine"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let member_eng = member_engine(member);
    let old_engine = latest_meta
        .get("previous_engine")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| lock_engine.clone())
        .or_else(|| Some(member_eng.clone()))
        .filter(|s| !s.is_empty());
    let new_engine = latest_meta
        .get("engine")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| lock_engine.clone())
        .or_else(|| Some(member_eng.clone()))
        .filter(|s| !s.is_empty());
    let old_id = latest_meta
        .get("old_session_id")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            lock_value
                .as_ref()
                .and_then(|l| l.get("oldNativeId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let new_id = latest_meta
        .get("new_session_id")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            lock_value
                .as_ref()
                .and_then(|l| l.get("newNativeId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let gates = surgery::evaluate_old_session_cleanup_gates(
        &surgery::CleanupGatesParams {
            state: state.map(str::to_string),
            lock: lock_value.clone(),
            latest_meta: latest_meta.clone(),
            g: g.clone(),
            old_engine: old_engine.clone(),
            old_id: old_id.clone(),
            new_engine: new_engine.clone(),
            new_id: new_id.clone(),
            handoff_dir: handoff_dir.clone(),
        },
        deps,
    );
    let r = lock::set_hc_lifecycle_deps(deps, &term, Some(""));
    if r.status != 0 {
        let detail_src = if !r.err.is_empty() { r.err.clone() } else { r.out.clone() };
        let detail: String = detail_src.chars().take(120).collect();
        return Err(fail_cli(7, format!("✗ 清除 lifecycle 标签失败：{detail}")));
    }
    super::blue_green::cleanup_orphan_rotate_terminals(root, &role, deps, lock_value.as_ref(), "complete", on_log);
    let _ = lock::delete_rotate_lock(root, &role);
    if let Some(nid) = new_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "?" && *s != "—")
        && member.native_id.as_deref().map(str::trim) != Some(nid)
    {
        let _ = surgery::update_roster_native_id(root, &role, nid, on_log);
    }
    let flush = lock::flush_inbox_queue(root, &role, &term, Some(on_log));
    let _ = lock::release_rotate_overlimit_hold(root, &role);
    let expired = lock::expire_pending_rotate_mail(root, &role, "rotate_completed");
    if !expired.expired.is_empty() {
        on_log(
            "作废未读新生通知",
            &format!("{} 封（rotate_completed）", expired.expired.len()),
        );
    }
    let mut stdout = format!(
        "✓ {role} 新生解标完成（旧信箱迁移 {} 封入邮局并已唤醒投递员{}{}）",
        flush.flushed,
        if flush.corrupt > 0 {
            format!("，坏信留置 {}", flush.corrupt)
        } else {
            String::new()
        },
        if expired.expired.is_empty() {
            String::new()
        } else {
            format!("；作废未读新生通知 {} 封", expired.expired.len())
        }
    );
    if !gates.ok {
        on_log("老原生会话删除跳过", &gates.reason);
    } else {
        let old_engine_str = old_engine.clone().unwrap_or_default();
        let old_id_str = old_id.clone().unwrap_or_default();
        let pi_ctx = PiCleanupCtx {
            pid: g.pid.or(g.fg_pid),
            // Seat account home (pane label) first; the configured
            // pi home and the host default follow inside
            // `pi_cleanup_default`'s candidate resolution.
            home: g.labels
                .get("agent_panel.account_home")
                .map(PathBuf::from)
                .or_else(|| deps.pi_home.clone()),
            sessions_dir: deps.pi_sessions_dir.clone(),
            proc_root: if deps.proc_root.is_some() {
                Some(deps.proc_root_path())
            } else {
                None
            },
            known_stems: Vec::new(),
        };
        let del = if super::blue_green_ops::verify_iso_script_updated_before_delete_old(root, &role, &old_engine_str, &old_id_str, new_id.as_deref(), &labels, lock_value.as_ref(), deps, on_log) {
            surgery::delete_old_native_session_via_panel(&old_engine_str, &old_id_str, deps, &deps.env)
        } else { super::PanelDeleteOutcome { ok: false, reason: Some("iso_script_still_points_to_old_id".into()), ..Default::default() } };
        if del.ok {
            let short12: String = old_id_str.chars().take(12).collect();
            on_log(
                "老原生会话已彻底删除",
                &format!("{old_engine_str} {short12}…（五门禁全过）"),
            );
            let short8: String = old_id_str.chars().take(8).collect();
            stdout.push_str(&format!("\n✓ 老原生会话已彻底删除（{old_engine_str} {short8}…）"));
            if old_engine_str == "pi" {
                let cleaned = match &deps.cleanup_pi_artifacts {
                    Some(f) => f(&old_id_str, &pi_ctx),
                    None => pi_cleanup_default(&old_id_str, &pi_ctx, deps),
                };
                if !cleaned.removed_dirs.is_empty() || !cleaned.removed_files.is_empty() {
                    let preview: Vec<String> = cleaned
                        .removed_dirs
                        .iter()
                        .chain(cleaned.removed_files.iter())
                        .take(6)
                        .cloned()
                        .collect();
                    on_log(
                        "pi 老会话残留清理",
                        &format!(
                            "dirs={} files={}（{}）",
                            cleaned.removed_dirs.len(),
                            cleaned.removed_files.len(),
                            preview.join(", ")
                        ),
                    );
                } else if !cleaned.errors.is_empty() {
                    on_log(
                        "pi 老会话残留清理异常",
                        &cleaned.errors.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
                    );
                } else {
                    on_log("pi 老会话残留清理", "dirs=0 files=0（无残留）");
                }
            }
        } else {
            on_log(
                "老原生会话删除跳过",
                del.reason.as_deref().unwrap_or("unknown"),
            );
        }
    }
    let (restore_eng, prev_eng) = (new_engine.as_deref().unwrap_or(&member_eng), lock_value.as_ref().and_then(|l| l.get("engine")).and_then(Value::as_str).unwrap_or(&member_eng));
    let _ = super::blue_green::restore_stashed_draft_after_complete(root, &role, &term, restore_eng, !prev_eng.is_empty() && !restore_eng.is_empty() && prev_eng != restore_eng, deps, on_log);
    Ok(CmdActionOutcome { started: false, pid: None, exit_code: 0, stdout: Some(stdout), new_native_id: new_id })
}

// ---------------------------------------------------------------------------
// cmdForce (rotate.mjs:5546)
// ---------------------------------------------------------------------------


/// C1448 §3.5: writing-instruction render must succeed and be
/// non-empty before anything is delivered to the old session.
pub fn require_writing_instruction(
    rendered: Result<String, String>,
) -> Result<String, String> {
    match rendered {
        Ok(s) if !s.trim().is_empty() => Ok(s),
        Ok(_) => Err("写作指令渲染为空，已停旧前中止".to_string()),
        Err(e) => Err(format!("写作指令渲染失败: {e}，已停旧前中止")),
    }
}

/// C1448 §3.4: write a reused subjective archive into the pending
/// handoff file; errors propagate so the caller can fall back to
/// the hard-fallback path instead of pretending success.
pub fn write_reused_pending_handoff(
    pending_file: &Path,
    body: &str,
) -> Result<(), String> {
    lock::atomic_write_text(pending_file, body).map_err(|e| e.message)
}

fn resolve_force_skip_wait(opts: &CmdOpts, deps: &RotateDeps) -> bool {
    if opts.skip_wait {
        return true;
    }
    for key in ["ROTATE_SKIP_WAIT", "CODINGHUB_ROTATE_SKIP_WAIT", "ROTATE_FORCE_SKIP_WAIT"] {
        if deps.env.get(key).map(|s| s.as_str()) == Some("1") {
            return true;
        }
    }
    false
}

fn resolve_force_input_wait_ms(deps: &RotateDeps) -> i64 {
    if let Some(raw) = deps.env.get("ROTATE_FORCE_INPUT_WAIT_MS") {
        return raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v as i64)
            .unwrap_or(2500);
    }
    let poll = deps.poll_ms();
    if poll <= 50 {
        (poll * 3).clamp(40, 150)
    } else {
        2500
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForceInputOutcome {
    /// Whether the input box was judged ready by real screen
    /// recognition (`codinghub-mail` input_row).
    pub settled: bool,
    /// Machine reason when not settled.
    pub reason: String,
}

/// Force input-box wait (rotate.mjs:5500): poll the terminal
/// observation + screen until the input box is really ready,
/// judged by the `codinghub-mail` input-row recognizer over the
/// actual screen (`ready`/`draft` states settle; hold/error and
/// `gone`/`covered`/`unknown` do not), with the same
/// bounded-wait + reason-code shape. C1448 §4.4.
pub fn wait_force_input_box_ready(deps: &RotateDeps, term: &str, engine: &str) -> ForceInputOutcome {
    let wait_ms = resolve_force_input_wait_ms(deps);
    let poll_interval = deps.poll_ms().max(1);
    let start = deps.now_ms();
    let deadline = start + wait_ms;
    let max_polls = if wait_ms == 0 {
        1
    } else {
        ((wait_ms as f64) / (poll_interval as f64)).ceil().max(1.0) as i64 + 2
    };
    let mut polls: i64 = 0;
    let mut last_reason: String;
    loop {
        polls += 1;
        let g = deps.hc_get_obs(term);
        if g.error {
            last_reason = "hc_get_failed".to_string();
        } else {
            let status = g.status_state().unwrap_or_default().to_lowercase();
            if status == "hold" || status == "blocked" {
                last_reason = "status_hold".to_string();
            } else {
                // I-630: judge input-box readiness strictly via `read_screen_pair`
                // (no secondary plain-text `recognize_input_row` fallback).
                let (_, pair) = super::blue_green::read_screen_and_pair(deps, term, engine);
                if pair.error.is_none()
                    && matches!(pair.rec.state.as_str(), "ready" | "placeholder" | "draft")
                {
                    return ForceInputOutcome {
                        settled: true,
                        reason: String::new(),
                    };
                }
                last_reason = pair
                    .error
                    .map(|e| format!("screen_error_{e}"))
                    .unwrap_or_else(|| format!("input_row_{}", pair.rec.state));
            }
        }
        if polls >= max_polls || deps.now_ms() >= deadline {
            return ForceInputOutcome {
                settled: false,
                reason: last_reason,
            };
        }
        if !deps.sleep_interruptible_ms(deps.poll_ms()) {
            return ForceInputOutcome {
                settled: false,
                reason: "worker_signal_abort".to_string(),
            };
        }
    }
}

/// Force continuation shared by inline `cmdForce` and the detached
/// worker (`cmd_force_continue`): writing-instruction wait, bounded
/// pending wait (+ archive reuse), then the surgery itself. Split
/// out unchanged from `cmdForce`'s tail (C1475 §2.2) so the
/// default force path can spawn a worker instead of running this
/// synchronously in the launching process.
#[allow(clippy::too_many_arguments)]
fn force_continue_surgery(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
    old_native_id: Option<String>,
    target: Value,
    resolved_profile: Option<ResolvedProfile>,
    skip_writing: bool,
    old_session_error: bool,
) -> Result<CmdActionOutcome, RotateCliError> {
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    let handoff_dir_f = handoff::ensure_handoff_dirs(root, &role)
        .map_err(|e| fail_cli(7, e.message.clone()))?;
    if skip_writing {
        on_log(
            &format!("{role} 强制重生跳过写作等待"),
            if old_session_error {
                "旧会话 error 态（视同 skipWait）：跳过 interrupt/waitForceInputBoxReady/deliverInstruct 直接手术"
            } else {
                "skipWait=true：跳过 interrupt/waitForceInputBoxReady/deliverInstruct 直接手术"
            },
        );
    } else {
        let force_engine = member_engine(member);
        if !super::blue_green::can_skip_force_interrupt(deps, &term, &force_engine) {
            let _ = deps.hc_call(&["interrupt".to_string(), term.clone()], 15_000);
        }
        let input_ready = wait_force_input_box_ready(deps, &term, &force_engine);
        if !input_ready.settled {
            on_log(
                "跳过等待输入框就绪",
                &format!("input_wait_timeout:{}", input_ready.reason),
            );
        }
        let limit_minutes = (deps.force_wait_ms() as f64 / 60_000.0).round();
        // C1448 §3.5: failed/empty writing-instruction render
        // aborts BEFORE the old session is stopped or instructed
        // with an empty string (lock+label cleared for retry).
        let instruct = match require_writing_instruction(
            handoff::build_rotate_write_instruction_with(
                &role,
                "force",
                Some(limit_minutes),
                Some((deps.force_wait_ms() / 60_000).max(1)),
            )
            .map_err(|e| e.message.clone()),
        ) {
            Ok(s) => s,
            Err(reason) => {
                clear_lock_and_label(root, &role, &term, deps);
                return Err(fail_cli(7, format!("✗ {reason}（停旧前失败，锁与生命周期标签已清，可直接重试）")));
            }
        };
        let opts = DeliverCallOpts {
            await_ms: surgery::mail_await_ms(deps),
            from: "rotate".to_string(),
            mail_type: Some("rotate_instruct".to_string()),
            engine: {
                let e = member_engine(member);
                if e.is_empty() { None } else { Some(e) }
            },
            term: Some(term.clone()),
            session_scoped: true,
            bound_native_id: lock::normalize_native_id(member.native_id.as_deref()),
            urgent: true,
            env: deps.env.clone(),
            detached_worker: params.opts.detached_worker,
            ..Default::default()
        };
        let sent = match &deps.deliver_system_now {
            Some(f) => f(root, &role, &instruct, &opts, deps),
            None => lock::deliver_system_now_prefer_server(root, &role, &instruct, &opts, deps),
        };
        if !sent.ok {
            on_log(
                "写作指令未即时投递",
                &format!(
                    "信件 {} 留局（{}），投递员将补投",
                    sent.id.as_deref().unwrap_or("?"),
                    sent.dead
                        .as_ref()
                        .and_then(Value::as_str)
                        .unwrap_or("courier_hold")
                ),
            );
        }
    }
    // Bounded wait for a qualified pending handoff.
    let mut produced = false;
    let pending_file = handoff::pending_handoff_path(root, &role)
        .map_err(|e| fail_cli(6, e.message.clone()))?;
    if skip_writing {
        if let Ok(text) = std::fs::read_to_string(&pending_file)
            && handoff::validate_pending_handoff(&text, None).ok {
                produced = true;
            }
    } else {
        let deadline = deps.now_ms() + deps.force_wait_ms();
        loop {
            if let Ok(text) = std::fs::read_to_string(&pending_file)
                && handoff::validate_pending_handoff(&text, None).ok {
                    produced = true;
                    break;
                }
            if deps.now_ms() >= deadline {
                break;
            }
            if !deps.sleep_interruptible_ms(deps.poll_ms()) {
                on_log(
                    WORKER_SIGNAL_ABORT_CODE,
                    WORKER_SIGNAL_ABORT_REASON,
                );
                break;
            }
        }
    }
    if !produced {
        on_log(
            &format!(
                "{role} 强制重生{}",
                if skip_writing { "跳过写作等待" } else { "超时" }
            ),
            if skip_writing {
                "未发现合格 .pending-handoff.md → 立即硬兜底硬切（不进 rotating_blocked）"
            } else {
                "限时内未产出合格 .pending-handoff.md → 先查可复用主观归档，再硬兜底清洗归档并硬切（不进 rotating_blocked）"
            },
        );
        let old_id8 = handoff::session_id8(old_native_id.as_deref());
        if let Some(snap) = handoff::find_recent_subjective_archive(
            &handoff_dir_f,
            &old_id8,
            deps.now_ms(),
            15 * 60_000,
        ) {
            let body = handoff::extract_subjective_from_snapshot(&snap.text);
            if !body.is_empty() && handoff::validate_pending_handoff(&body, None).ok {
                let written = if body.ends_with('\n') {
                    body.clone()
                } else {
                    format!("{body}\n")
                };
                // C1448 §3.4: a failed reuse write must NOT be
                // treated as produced — fall through to the hard
                // fallback path below (never old/empty draft as-is).
                match write_reused_pending_handoff(&pending_file, &written) {
                    Ok(()) => {
                        produced = true;
                        on_log("复用近期完整主观归档", &snap.name);
                    }
                    Err(detail) => {
                        on_log(
                            "复用归档写盘失败，走硬兜底硬切",
                            &format!("{}: {}", snap.name, detail),
                        );
                    }
                }
            }
        }
    }
    let lock_value = lock::read_rotate_lock(root, &role).unwrap_or(Value::Object(Map::new()));
    let res = surgery::exec_surgery(
        &surgery::ExecSurgeryParams {
            root: root.clone(),
            member: member.clone(),
            lock: lock_value,
            hard_fallback: !produced,
            full_access: params.roster.full_access,
            target: Some(target),
            mode: Some(mode_of(&params.roster)),
            roster: Some(params.roster.clone()),
            resolved_profile,
            detached_worker: params.opts.detached_worker,
        },
        deps,
        on_log,
    );
    if res.rolled_back == Some(true) {
        let _ = handoff::restore_stashed_draft_if_any(root, &role, &term, deps, on_log, None);
    }
    if !res.ok {
        let reason = res.reason.clone().unwrap_or_default();
        let suffix = if res.pre_stop_fail == Some(true) {
            "（停旧前失败，锁与生命周期标签已清，可直接重试）"
        } else if res.blocked == Some(true) {
            "（锁已标 blocked:true / rotating_blocked，可用 --force/--cancel 人工介入）"
        } else {
            "（锁留 switching 交 watchdog 死锁检测）"
        };
        return Err(fail_cli(
            res.exit_code as i32,
            format!("✗ 强制重生手术失败：{reason}{suffix}"),
        ));
    }
    Ok(CmdActionOutcome {
        started: false,
        pid: None,
        exit_code: 0,
        stdout: Some(format!(
            "✓ 强制重生完成：新原生 ID {}{}",
            res.new_native_id.clone().unwrap_or_default(),
            if produced {
                "（主观交接已吸收）"
            } else {
                "（硬兜底，新会话补写 LATEST.md 后 --complete）"
            }
        )),
        new_native_id: res.new_native_id,
    })
}

/// C1475 §2.2: detached-worker continuation for a force launch.
/// The launching `cmd_force` already ran authorization, profile
/// precheck, takeover and the force lock/label writes, then spawned
/// this worker; the worker resumes at the writing-wait tail without
/// re-taking-over its own lock. Dispatched from
/// `run_detached_rotate_worker` when the lock mode is `force`.
pub fn cmd_force_continue(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    let lock_value = lock::read_rotate_lock(root, &role).ok_or_else(|| {
        fail_cli(
            5,
            format!(
                "✗ 缺少 {ROTATE_LOCK_FILENAME}（force worker 继续需要既有 force 锁）"
            ),
        )
    })?;
    if lock_value.get("mode").and_then(Value::as_str) != Some("force") {
        return Err(fail_cli(
            5,
            format!("✗ {role} 当前锁不是 force 模式，拒绝 force 继续"),
        ));
    }
    let old_native_id = lock_value
        .get("oldNativeId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut target = lock_value
        .get("target")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    if let Some(obj) = target.as_object_mut() {
        for (k, v) in target_from_opts(&params.opts)
            .as_object()
            .cloned()
            .unwrap_or_default()
        {
            obj.insert(k, v);
        }
    }
    let mut resolved_profile: Option<ResolvedProfile> = None;
    if let Some(profile_id) = target
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let target_eng = target
            .get("engine")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| member_engine(member));
        let profile_res = surgery::resolve_target_profile_env(
            &target_eng,
            profile_id,
            &surgery::build_profile_resolver_opts(deps),
        );
        if !profile_res.ok {
            let code = profile_res
                .code
                .clone()
                .unwrap_or_else(|| "profile_not_found".to_string());
            return Err(fail_cli_code(
                2,
                code.clone(),
                format!(
                    "✗ 强制重生目标副本解析失败（--profile {profile_id}，code={code}）：{}（worker 继续，停旧前失败）",
                    profile_res.error.as_deref().unwrap_or("profile_not_found")
                ),
            ));
        }
        resolved_profile = Some(profile_res);
    }
    let g = deps.hc_get_obs(&term);
    let old_session_error = lock::is_old_session_error_state(&g) || super::blue_green_ops::is_term_explicitly_missing(deps, &term, &g) || super::blue_green_ops::is_term_exited(&g);
    let skip_writing = resolve_force_skip_wait(&params.opts, deps) || old_session_error;
    force_continue_surgery(
        params,
        deps,
        on_log,
        old_native_id,
        target,
        resolved_profile,
        skip_writing,
        old_session_error,
    )
}

/// JS `cmdForce({...})` (rotate.mjs:5546).
pub fn cmd_force(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    let (_g_labels, labels) = read_term_labels(deps, &term);
    let mut state = rotating_state(root, &role, &labels, deps);
    if state != Some("rotating_blocked") && let Some(l) = lock::read_rotate_lock(root, &role) && (l.get("blocked") == Some(&Value::Bool(true)) || l.get("phase").and_then(Value::as_str) == Some("rotate_failed")) { state = Some("rotating_blocked"); }
    let caller_pos = caller_position(&params.caller, &params.roster);
    let target_pos = if member.position.is_empty() {
        role.clone()
    } else {
        member.position.clone()
    };
    // Authorization first: an unauthorized foreign caller must never
    // reach `validate_cmd_opts` (which clears the target's lock+label
    // on invalid opts) or `precheck_profile_exists`.
    if !can_intervene_with_position(
        &params.caller.role,
        params.caller.in_hc,
        &role,
        &mode_of(&params.roster),
        state,
        "force",
        Some(&caller_pos),
        Some(&target_pos),
    ) {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（inHc={}）无权对 {role} 执行 --force（lifecycle={}；D-014 分级介入铁律）",
                params.caller.role,
                params.caller.in_hc,
                state.unwrap_or("null")
            ),
        ));
    }
    // C1467 §2: missing profile rejects before anything is touched
    // (the read-only precheck runs before even the flock file is
    // created this round).
    precheck_profile_exists(params, deps)?;
    if !params.opts.detached_worker && state != Some("rotating_blocked") { let g0 = deps.hc_get_obs(&term); let err0 = g0.error || lock::is_old_session_error_state(&g0) || super::blue_green_ops::is_term_exited(&g0); surgery::check_force_folded_draft_precheck(deps, &role, &term, &member_engine(member), &g0, err0)?; }
    // C1490 §I.2/§I.4: force then takes the per-seat `flock` with
    // takeover — a busy lock's recorded owner gets SIGTERM, up to
    // 7s of non-blocking polling, then SIGKILL; only a really-held
    // flock may proceed to write the new lock or spawn a worker.
    // A holder that never releases reports `rotate_in_progress`.
    // The detached worker continuation already adopted the fd
    // and skips re-acquiring.
    let _flock_guard: Option<lock::RotateFlockGuard> = if params.opts.detached_worker {
        None
    } else {
        match lock::acquire_rotate_flock_with_force(root, &role, &deps.flock_force_opts()) {
            Ok(guard) => guard,
            Err(e) => {
                return Err(fail_cli(
                    7,
                    format!("✗ rotate flock 获取失败：{e}"),
                ));
            }
        }
    };
    if _flock_guard.is_none() && !params.opts.detached_worker {
        return Err(fail_cli_code(
            5,
            "rotate_in_progress",
            format!("✗ {role} 已有手术在跑（flock 被占用），拒绝重复拉起"),
        ));
    }
    validate_cmd_opts(params, deps, on_log)?;
    let skip_wait = resolve_force_skip_wait(&params.opts, deps);
    let g = deps.hc_get_obs(&term);
    if g.error && !super::blue_green_ops::is_term_explicitly_missing(deps, &term, &g) { return Err(fail_cli(7, format!("✗ 终端 {term} 查询失败（{}），未改动锁与花名册，拒绝强制重生", g.error_display()))); }
    let old_native_id = extract_old_native_id(root, member, &g, deps);
    let target = target_from_opts(&params.opts);
    let target_eng = target.get("engine").and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty()).unwrap_or_else(|| member_engine(member));
    let mut force_resolved_profile: Option<ResolvedProfile> = None;
    if let Some(profile_id) = params
        .opts
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let profile_res = surgery::resolve_target_profile_env(
            &target_eng,
            profile_id,
            &surgery::build_profile_resolver_opts(deps),
        );
        if !profile_res.ok {
            let code = profile_res.code.clone().unwrap_or_else(|| "profile_not_found".to_string());
            let detail = profile_res.error.clone().unwrap_or_else(|| {
                format!("未命中/无磁盘实体（profile={profile_id}，engine={}）", if target_eng.is_empty() { "unknown" } else { &target_eng })
            });
            return Err(fail_cli_code(
                2,
                code.clone(),
                format!(
                    "✗ 强制重生目标副本解析失败（--profile {profile_id}，engine={}，code={code}）：{detail}（停旧前失败，未改动旧会话）",
                    if target_eng.is_empty() { "unknown" } else { &target_eng }
                ),
            ));
        }
        force_resolved_profile = Some(profile_res);
    } else if let Err(failure) =
        implicit_profile_precheck(root, member, &g, &target_eng, deps)
    {
        return Err(fail_cli(
            2,
            format!("✗ {}（停旧前失败，未改动旧会话）", failure.reason),
        ));
    }
    let old_session_error = lock::is_old_session_error_state(&g) || super::blue_green_ops::is_term_explicitly_missing(deps, &term, &g) || super::blue_green_ops::is_term_exited(&g);
    let skip_writing = skip_wait || old_session_error;
    if old_session_error {
        let st_text = match &g.status {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(map)) => {
                let state = map.get("state").and_then(Value::as_str).unwrap_or("");
                let msg = map.get("msg").and_then(Value::as_str).unwrap_or("");
                [state, msg].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/")
            }
            _ => "error".to_string(),
        };
        on_log(
            &format!("{role} 旧会话 error 态，跳过写作等待"),
            &format!(
                "status={}：旧会话报错/不可用，跳过 interrupt/输入框等待/写作指令/限时等待，直接手术",
                if st_text.is_empty() { "error" } else { &st_text }
            ),
        );
    }
    // C1490 §I.4: a live surgery holding the flock was already
    // taken over above (SIGTERM → SIGKILL → really-held flock);
    // a stale/blocked legacy lock is taken over by the terminate
    // + rewrite below, now under the held flock.
    if let Some(prev_lock) = lock::read_rotate_lock(root, &role) {
        let term_res = lock::terminate_rotate_lock_owner(
            &prev_lock,
            &lock::TerminateOpts {
                proc_root: Some(deps.proc_root_path()),
                signal_pid: deps.signal_pid.clone(),
                sleep_fn: deps.sleep_fn.clone(),
                is_alive: deps.is_pid_alive.clone(),
                ..Default::default()
            },
        );
        let prev_pid = prev_lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let prev_phase = prev_lock.get("phase").and_then(Value::as_str).unwrap_or("");
        let prev_blocked = prev_lock.get("blocked") == Some(&Value::Bool(true));
        on_log(
            &format!("{role} 强制重生接管既有锁"),
            &format!(
                "oldPid={prev_pid} phase={prev_phase} blocked={prev_blocked} action={}",
                term_res.reason
            ),
        );
        if let Some(resumed) = super::blue_green_ops::try_resume_committed_outcome(root, &role, &prev_lock, "force", deps, on_log)? { return Ok(resumed); }
        super::blue_green::cleanup_orphan_rotate_terminals(root, &role, deps, Some(&prev_lock), "force", on_log);
        let _ = lock::delete_rotate_lock(root, &role);
    }
    let now = deps.now_ms();
    let _handoff_dir_f = handoff::ensure_handoff_dirs(root, &role)
        .map_err(|e| fail_cli(7, e.message.clone()))?;
    {
        let mut patch = Map::new();
        patch.insert("pid".to_string(), Value::from(std::process::id() as i64));
        if let Some(st) = lock::current_self_start_time(&deps.proc_root_path()) {
            patch.insert("startTime".to_string(), Value::String(st));
        }
        patch.insert("startedAt".to_string(), Value::from(now));
        patch.insert("phaseStartedAt".to_string(), Value::from(now));
        patch.insert("heartbeatAt".to_string(), Value::from(now));
        patch.insert("rotateId".to_string(), Value::String(generate_rotate_id(now)));
        patch.insert("mode".to_string(), Value::String("force".to_string()));
        patch.insert("phase".to_string(), Value::String("preparing".to_string()));
        patch.insert("retryCount".to_string(), Value::from(0));
        patch.insert(
            "oldNativeId".to_string(),
            old_native_id.clone().map(Value::String).unwrap_or(Value::Null),
        );
        patch.insert("hcTerm".to_string(), Value::String(term.clone()));
        let eng = member_engine(member);
        patch.insert(
            "engine".to_string(),
            if eng.is_empty() { Value::Null } else { Value::String(eng) },
        );
        if target.as_object().is_some_and(|o| !o.is_empty()) {
            patch.insert("target".to_string(), target.clone());
        }
        // C1448 §3.1: same preparation-stage discipline as
        // cmdPrepare — lock/label write failures abort before any
        // interrupt or surgery.
        if let Err(e) = lock::write_rotate_lock(root, &role, &Value::Object(patch)) {
            return Err(fail_cli(
                7,
                format!("✗ rotate 锁写入失败：{}（停旧前失败，未启动强制重生）", e.message),
            ));
        }
    }
    if !super::blue_green_ops::is_term_explicitly_missing(deps, &term, &g) {
        let r = lock::set_hc_lifecycle_deps(deps, &term, Some("rotating"));
        if r.status != 0 {
            let _ = lock::delete_rotate_lock(root, &role);
            let detail_src = if !r.err.is_empty() { r.err.clone() } else { r.out.clone() };
            let detail: String = detail_src.chars().take(120).collect();
            return Err(fail_cli(
                7,
                format!("✗ hc label 写入失败：{detail}（停旧前失败，未启动强制重生）"),
            ));
        }
    }
    on_log(
        &format!("{role} 强制重生启动"),
        &format!("lifecycle {} → rotating（mode=force）", state.unwrap_or("null")),
    );
    // C1475 §2.2: the default force path spawns the independent
    // rotate-worker and returns immediately with its real pid; the
    // worker continues via `cmd_force_continue` (dispatched by lock
    // mode in `run_detached_rotate_worker`). `--inline` (tests) and
    // `--detached-worker` run the continuation in-process. A spawn
    // failure is pre-stop: lock+label cleared, old session untouched.
    if !params.opts.detached_worker && !params.opts.inline {
        // C1480 §2: same worker credential discipline as cmdExec —
        // nonce + real caller into the lock before the spawn.
        let worker_nonce =
            match write_worker_credential_to_lock(root, &role, &params.caller) {
                Ok(nonce) => nonce,
                Err(e) => {
                    clear_lock_and_label(root, &role, &term, deps);
                    return Err(fail_cli(
                        7,
                        format!(
                            "✗ rotate worker 凭证写入失败：{}（停旧前失败，未启动强制重生）",
                            e.message
                        ),
                    ));
                }
            };
        let req = DetachedWorkerReq {
            root: root.clone(),
            role: role.clone(),
            engine: params.opts.engine.clone(),
            model: params.opts.model.clone(),
            effort: params.opts.effort.clone(),
            profile: params.opts.profile.clone(),
            hard_fallback: false,
            watchdog_internal: false,
            worker_nonce: Some(worker_nonce),
            lock_fd: _flock_guard.as_ref().map(|g| g.fd()),
        };
        let spawned: Result<i64, String> =
            if let Some(spawn) = &deps.spawn_detached_worker_fn {
                spawn(&req)
            } else if let Some(spawn) = &deps.spawn_detached_worker {
                if spawn() {
                    Ok(0)
                } else {
                    Err("detached worker spawner returned false".to_string())
                }
            } else {
                Err("detached worker spawner not configured".to_string())
            };
        return match spawned {
            Ok(child_pid) => {
                // C1501 §I.2: no launcher pid/startTime writeback
                // (the worker stamps its own identity at adoption,
                // C1501 §I.1). C1490 §I.5: adoption handshake
                // before reporting `started` — on failure confirm
                // the child exited (C1501 §I.3), then clear
                // lock+label under the held flock.
                if let Err(e) = lock::await_worker_adoption(
                    root,
                    &role,
                    child_pid,
                    deps.worker_adoption_timeout_ms_resolved(),
                    req.worker_nonce.as_deref(),
                    &|pid| deps.pid_alive(pid, &deps.proc_root_path()),
                ) {
                    if child_pid > 0 {
                        lock::terminate_unadopted_worker(child_pid, &|pid| {
                            deps.pid_alive(pid, &deps.proc_root_path())
                        });
                    }
                    clear_lock_and_label(root, &role, &term, deps);
                    return Err(fail_cli(
                        7,
                        format!(
                            "✗ 强制重生后台进程未接手：{e}（已终止后台进程，停旧前失败）"
                        ),
                    ));
                }
                Ok(CmdActionOutcome {
                    started: true,
                    pid: (child_pid > 0).then_some(child_pid),
                    exit_code: 0,
                    stdout: Some(format!(
                        "✓ 强制重生已脱离拉起（pid={child_pid}）；独立进程继续写作等待与手术，本进程退出"
                    )),
                    new_native_id: None,
                })
            }
            Err(e) => {
                clear_lock_and_label(root, &role, &term, deps);
                Err(fail_cli(
                    7,
                    format!("✗ 强制重生后台手术进程拉起失败：{e}（停旧前失败，未改动旧会话）"),
                ))
            }
        };
    }
    force_continue_surgery(
        params,
        deps,
        on_log,
        old_native_id,
        target,
        force_resolved_profile,
        skip_writing,
        old_session_error,
    )
}

// ---------------------------------------------------------------------------
// cmdCancel (rotate.mjs:5755)
// ---------------------------------------------------------------------------

/// JS `cmdCancel({...})` (rotate.mjs:5755).
pub fn cmd_cancel(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    let (_g, labels) = read_term_labels(deps, &term);
    let prev_lock = lock::read_rotate_lock(root, &role);
    let norm_d = |s: &str| s.trim().trim_end_matches('/').to_string();
    let root_norm = norm_d(&root.to_string_lossy());
    let cwd_in_root = _g.cwd.as_deref().map(norm_d).is_some_and(|c| !c.is_empty() && (c == root_norm || c.starts_with(&format!("{root_norm}/"))));
    let has_role_proof = labels.get("codinghub.role").or_else(|| labels.get("codinghub.seat")).is_some_and(|v| v.trim() == role);
    let has_life_label = labels.get(LIFECYCLE_LABEL).is_some_and(|v| matches!(v.as_str(), "rotating" | "rotating_blocked"));
    let term_alive = !_g.error && matches!(_g.state.as_deref(), Some("live" | "idle" | "working" | "done" | "error" | "running"));
    let foreign_term = labels.get("codinghub.role").or_else(|| labels.get("codinghub.seat")).is_some_and(|v| !v.trim().is_empty() && v.trim() != role) || labels.get("codinghub.dir").is_some_and(|v| !v.trim().is_empty() && norm_d(v) != root_norm);
    let term_drifted = term.is_empty() || !term_alive
        || (!has_life_label && _g.cwd.is_some() && !cwd_in_root) || (!has_role_proof && !has_life_label)
        || foreign_term;
    // C1712: fallback to seat's own `.rotate.lock` WITHOUT altering `is_role_rotating`.
    let state = if term_drifted { None } else { rotating_state(root, &role, &labels, deps) }.or_else(|| {
        let l = prev_lock.as_ref()?;
        if l.get("blocked") == Some(&Value::Bool(true)) || l.get("phase").and_then(Value::as_str) == Some("rotate_failed") {
            return Some("rotating_blocked");
        }
        let phase = l.get("phase").and_then(Value::as_str).unwrap_or("");
        if lock::is_switch_deadlock_phase(phase) {
            let (pr, pid) = (deps.proc_root_path(), l.get("pid").and_then(Value::as_i64).unwrap_or(0));
            let alive = deps.pid_alive(pid, &pr) && lock::lock_pid_start_matches(l, &pr);
            let started = l.get("phaseStartedAt").or_else(|| l.get("startedAt")).and_then(Value::as_i64).unwrap_or(0);
            let cfg = crate::rotate_config::read_rotate_settings(&crate::rotate_config::get_rotate_settings_path_with_env(Some(&deps.env)));
            if started != 0 && deps.now_ms() - started >= cfg.switch_deadlock_min * 60_000 && !alive {
                return Some("rotating_blocked");
            }
        }
        Some("rotating")
    });
    let caller_pos = caller_position(&params.caller, &params.roster);
    let target_pos = if member.position.is_empty() {
        role.clone()
    } else {
        member.position.clone()
    };
    if !can_intervene_with_position(
        &params.caller.role,
        params.caller.in_hc,
        &role,
        &mode_of(&params.roster),
        state,
        "cancel",
        Some(&caller_pos),
        Some(&target_pos),
    ) {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：{}（inHc={}）无权对 {role} 执行 --cancel（lifecycle={}；D-014 分级介入铁律）",
                params.caller.role,
                params.caller.in_hc,
                state.unwrap_or("null")
            ),
        ));
    }
    if state.is_none() {
        return Err(fail_cli(
            5,
            format!("✗ {role} 当前无进行中的新生（无标签亦无锁）"),
        ));
    }
    let mut term_res: Option<lock::TerminateOutcome> = None;
    if let Some(prev) = &prev_lock {
        let proc_root = deps
            .proc_root
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                deps.env
                    .get("WATCHDOG_PROC_ROOT")
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| PathBuf::from("/proc"));
        let kill_timeout_ms: i64 = match deps.env.get("ROTATE_KILL_TIMEOUT_MS") {
            Some(raw) => raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as i64)
                .unwrap_or(1500),
            None => {
                if deps.hc_bin_present()
                    || codinghub_project::test_guard::is_test_mode(Some(&deps.env))
                {
                    20
                } else {
                    1500
                }
            }
        };
        term_res = Some(lock::terminate_rotate_lock_owner(
            prev,
            &lock::TerminateOpts {
                proc_root: Some(proc_root),
                signal_pid: deps.signal_pid.clone(),
                sleep_fn: deps.sleep_fn.clone(),
                is_alive: deps.is_pid_alive.clone(),
                kill_timeout_ms,
                kill_poll_ms: 20,
            },
        ));
    }
    // C1712: on drifted term, never touch old term; only clear a uniquely matched live pane.
    let target_live_term = if term_drifted {
        let proj = root.file_name().map(|n| n.to_string_lossy().to_string());
        let hits: Vec<String> = deps.terminal_io.list_terminals(root).unwrap_or_default().into_iter().filter(|s| {
            let live = s.live;
            let role_ok = s.labels.get("codinghub.role").or_else(|| s.labels.get("codinghub.seat")).is_some_and(|v| v.trim() == role);
            let dir_ok = match s.labels.get("codinghub.dir").map(|v| norm_d(v)).filter(|v| !v.is_empty()) {
                Some(d) => d == root_norm,
                None => s.cwd.as_deref().map(|p| norm_d(&p.to_string_lossy())).is_some_and(|c| !c.is_empty() && (c == root_norm || c.starts_with(&format!("{root_norm}/"))))
                    && s.labels.get("codinghub.project").map(|v| v.trim()).filter(|v| !v.is_empty()).is_none_or(|p| proj.as_deref() == Some(p)),
            };
            live && role_ok && dir_ok
        }).filter_map(|s| s.address.filter(|a| !a.trim().is_empty()).or_else(|| (!s.hc_term.trim().is_empty()).then_some(s.hc_term))).collect();
        (hits.len() == 1).then(|| hits[0].clone())
    } else { Some(term.clone()) };
    let committed_cancel = prev_lock.as_ref().is_some_and(|p| super::blue_green_ops::is_roster_cutover_committed(root, &role, p, deps));
    if let Some(ref prev) = prev_lock && let Some(resumed) = super::blue_green_ops::try_resume_committed_outcome(root, &role, prev, "cancel", deps, on_log)? { return Ok(resumed); }
    if let Some(ref lt) = target_live_term { let _ = lock::set_hc_lifecycle_deps(deps, lt, Some("")); } else if !term.is_empty() && !_g.error && super::blue_green_ops::is_term_exited(&_g) && (has_role_proof || has_life_label) && !foreign_term { let _ = lock::set_hc_lifecycle_deps(deps, &term, Some("")); }
    super::blue_green::cleanup_orphan_rotate_terminals(root, &role, deps, prev_lock.as_ref(), "cancel", on_log);
    let _ = lock::delete_rotate_lock(root, &role); let _ = lock::kick_mail_file(root, &role);
    let keep_off_ok = !term_drifted && !committed_cancel && deps.hc_call(&["keep".to_string(), term.clone(), "--off".to_string()], 5_000).status == 0;
    let audit_lock = prev_lock.as_ref().map(|l| {
        serde_json::json!({
            "pid": l.get("pid").cloned().unwrap_or(Value::Null),
            "phase": l.get("phase").cloned().unwrap_or(Value::Null),
            "blocked": l.get("blocked") == Some(&Value::Bool(true)),
            "mode": l.get("mode").cloned().unwrap_or(Value::Null),
        })
    });
    let audit = serde_json::json!({
        "action": "human_unblock_via_ui",
        "role": role,
        "hcTerm": term,
        "termDrifted": term_drifted,
        "clearedTerm": target_live_term,
        "caller": params.caller.role,
        "callerInHc": params.caller.in_hc,
        "lifecycleBefore": state,
        "lock": audit_lock,
        "terminate": term_res.as_ref().map(|t| serde_json::json!({
            "killed": t.killed,
            "reason": t.reason,
            "escalated": t.escalated,
        })),
        "keepOff": keep_off_ok,
        "at": deps.now_ms(),
    });
    let audit_text = audit.to_string();
    let _ = lock::append_rotate_log(root, &role, "human_unblock_via_ui", &audit_text);
    on_log("human_unblock_via_ui", &audit_text);
    if let Ok(pending) = handoff::pending_handoff_path(root, &role) {
        let _ = std::fs::remove_file(pending);
    }
    let flush = match &target_live_term {
        Some(lt) if !term_drifted => lock::flush_inbox_queue(root, &role, lt, Some(on_log)),
        Some(lt) => lock::flush_inbox_queue(root, &role, lt, Some(on_log)),
        None => lock::FlushOutcome::default(),
    };
    let expired = lock::expire_pending_rotate_mail(root, &role, "rotate_cancelled");
    if !expired.expired.is_empty() {
        on_log(
            "作废未读新生通知",
            &format!("{} 封（rotate_cancelled）", expired.expired.len()),
        );
    }
    let drift_note = match (term_drifted, &target_live_term) {
        (true, Some(lt)) => format!("；名册终端对不上，未操作旧终端 {term}，已清唯一活终端 {lt} 标签"),
        (true, None) => format!("；名册终端对不上且未唯一匹配活终端，仅清锁未操作任何终端（旧 {term}）"),
        _ => String::new(),
    };
    let stdout = format!(
        "✓ {role} 新生已取消（标签清除、锁与草稿删除、旧信箱迁移 {} 封入邮局并已唤醒投递员{}{}{}）",
        flush.flushed,
        if flush.corrupt > 0 {
            format!("，坏信留置 {}", flush.corrupt)
        } else {
            String::new()
        },
        if expired.expired.is_empty() {
            String::new()
        } else {
            format!("；作废未读新生通知 {} 封", expired.expired.len())
        },
        drift_note,
    );
    if !term_drifted {
        let _ = handoff::restore_stashed_draft_if_any(root, &role, &term, deps, on_log, None);
    }
    Ok(CmdActionOutcome { started: false, pid: None, exit_code: 0, stdout: Some(stdout), new_native_id: None })
}

// ---------------------------------------------------------------------------
// cmdAdopt (internal, rotate.mjs:5396) — human-only manual finish
// ---------------------------------------------------------------------------

/// JS `cmdAdopt({...})` (internal, rotate.mjs:5396): host-human-only
/// capture-failure manual finish, reusing the captured-session
/// finalization semantics.
pub fn cmd_adopt(
    params: &CmdParams,
    deps: &RotateDeps,
    on_log: &LogFn,
) -> Result<CmdActionOutcome, RotateCliError> {
    reject_refused_caller(&params.caller)?;
    let root = &params.root;
    let member = &params.member;
    let role = member.role.clone();
    let term = member_term(member);
    if params.caller.role != "human" {
        return Err(fail_cli(
            4,
            format!(
                "✗ 权限拒绝：--adopt 仅宿主机 human 可用（当前身份 {}，inHc={}）；hc 终端内代理（含 leader）绝不允许代为收尾",
                params.caller.role, params.caller.in_hc
            ),
        ));
    }
    let lock_value = match lock::read_rotate_lock(root, &role) {
        Some(l) => l,
        None => {
            return Err(fail_cli(
                5,
                format!("✗ 缺少 {ROTATE_LOCK_FILENAME}（--adopt 仅用于新生捕获失败后的人工收尾）"),
            ));
        }
    };
    let engine = lock_value
        .get("target")
        .and_then(|t| t.get("engine"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| engine_of_lock(&lock_value))
        .or_else(|| {
            let e = member_engine(member);
            if e.is_empty() { None } else { Some(e) }
        })
        .unwrap_or_default();
    let g = deps.hc_get_obs(&term);
    if g.error || super::blue_green_ops::is_term_exited(&g) {
        return Err(fail_cli(
            5,
            format!(
                "✗ 终端 {term} 不可读或已退出（{}）——{role} 的 hcTerm 不在场；请改用 --force 重开新终端",
                g.error_display()
            ),
        ));
    }
    if !surgery::is_target_engine_running(&g, surgery::get_engine_spec(&engine)) {
        return Err(fail_cli(
            5,
            format!(
                "✗ 前台未运行目标引擎 {}，拒绝 --adopt（先确认新会话确实已在该终端前台拉起）；请改用 --force 重开新终端",
                if engine.is_empty() { "?" } else { &engine }
            ),
        ));
    }
    let wait_ms = deps
        .env
        .get("ROTATE_ADOPT_WAIT_MS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v != 0.0)
        .map(|v| v as i64)
        .unwrap_or(10_000);
    let deadline = deps.now_ms() + wait_ms;
    let old_native_id = lock_value
        .get("oldNativeId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut captured: Option<String> = None;
    let mut last_how = String::new();
    loop {
        let gg = deps.hc_get_obs(&term);
        if !gg.error {
            let mut id = match &deps.extract_id_from_argv {
                Some(f) => f(&engine, &gg.fg_argv),
                None => surgery::extract_id_from_argv_default(&engine, &gg.fg_argv),
            };
            if id.is_none() && (gg.fg_pid.is_some() || gg.pid.is_some())
                && let Some(f) = &deps.lookup_native_id {
                    let look = f(
                        &engine,
                        &LookupNativeIdCtx {
                            pid: gg.fg_pid,
                            fg_pid: gg.fg_pid,
                            term_pid: gg.pid,
                            cwd: gg.cwd.clone().map(PathBuf::from).or_else(|| Some(root.clone())),
                            fg_argv: gg.fg_argv.clone(),
                            proc_root: Some(deps.proc_root_path()),
                            ..Default::default()
                        },
                    );
                    last_how = look.how.clone().unwrap_or_default();
                    id = look.native_id;
                }
            if let Some(id_val) = id.filter(|s| !s.is_empty() && s != "?" && s != "—")
                && Some(id_val.as_str()) != old_native_id.as_deref() {
                    captured = Some(id_val);
                    break;
                }
        }
        if deps.now_ms() >= deadline {
            break;
        }
        deps.sleep_ms(deps.poll_ms());
    }
    let Some(captured_id) = captured else {
        return Err(fail_cli(
            7,
            format!(
                "✗ --adopt 反查未命中目标引擎 {} 新原生 ID（最后反查：{}）——请人工核对新会话后重试",
                if engine.is_empty() { "?" } else { &engine },
                if last_how.is_empty() { "未执行反查" } else { &last_how }
            ),
        ));
    };
    let lock_now = lock::read_rotate_lock(root, &role);
    let roster_now = codinghub_project::roster::parse_roster(root)
        .unwrap_or_else(|_| params.roster.clone());
    let me_now = roster_now.members.iter().find(|m| m.role == role).cloned();
    if lock_now
        .as_ref()
        .and_then(|l| l.get("phase"))
        .and_then(Value::as_str)
        == Some("awaiting_new")
        && me_now
            .as_ref()
            .and_then(|m| m.native_id.as_deref())
            == Some(captured_id.as_str())
    {
        let stuck = lock_now.as_ref().is_some_and(|l| l.get("blocked") == Some(&Value::Bool(true))) || g.labels.get(LIFECYCLE_LABEL).map(String::as_str) == Some("rotating_blocked");
        if stuck {
            if let Some(mut lv) = lock_now.clone() && let Some(obj) = lv.as_object_mut() { obj.remove("blocked"); obj.remove("blockedReason"); obj.remove("blockedAt"); obj.insert("phaseStartedAt".to_string(), Value::from(deps.now_ms())); if let Err(e) = lock::write_rotate_lock_value(root, &role, &lv) { return Err(fail_cli(7, format!("✗ adopt 清 blocked 失败：{}", e.message))); } }
            let lr = lock::set_hc_lifecycle_deps(deps, &term, Some("rotating"));
            if lr.status != 0 { return Err(fail_cli(7, "✗ adopt 清 blocked 后写入 lifecycle=rotating 失败".to_string())); }
        }
        let short: String = captured_id.chars().take(8).collect();
        return Ok(CmdActionOutcome {
            started: false,
            pid: None,
            exit_code: 0,
            stdout: Some(format!(
                "✓ {role} 的 adopt 收尾早已完成（roster 第 4 列与锁均已是 {short}…）——幂等跳过；下一步：新会话执行 codinghub rotate {role} --complete"
            )),
            new_native_id: Some(captured_id),
        });
    }
    let me_engine = me_now
        .as_ref()
        .and_then(|m| m.engine.clone())
        .unwrap_or_default();
    let cross_engine = !me_engine.is_empty() && engine != me_engine;
    let explicit_agent_choice = lock_value
        .get("target")
        .and_then(|t| t.get("engine"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let iso1 = surgery::resolve_instance_script(&g.labels, &g.fg_argv, &g.argv);
    let handoff_dir = handoff::ensure_handoff_dirs(root, &role)
        .map_err(|e| fail_cli(7, e.message.clone()))?;
    let finalized = surgery::finalize_captured_session(
        &surgery::FinalizeCapturedParams {
            root: root.clone(),
            role: role.clone(),
            term: term.clone(),
            engine: if me_engine.is_empty() { engine.clone() } else { me_engine.clone() },
            launch_engine: engine.clone(),
            cross_engine,
            explicit_agent_choice,
            iso1,
            extra_args: Vec::new(),
            handoff_dir,
            old_id8: handoff::session_id8(old_native_id.as_deref()),
            new_id: captured_id.clone(),
            ..Default::default()
        },
        deps,
        on_log,
    );
    if !finalized.ok {
        // C1448 §3.3: adopt must not overwrite the blocked lock or
        // report success when finalize writebacks failed.
        return Err(fail_cli(
            7,
            format!(
                "✗ adopt 收尾失败：{}（已标 rotating_blocked，交接稿保留，可用 --force/--cancel 人工介入）",
                finalized.reason.as_deref().unwrap_or("finalize_failed")
            ),
        ));
    }
    // C1475 §3.1: label + lock writebacks are success-critical —
    // a failed write is reported as adopt failure, never success.
    let label_res = lock::set_hc_lifecycle_deps(deps, &term, Some("rotating"));
    if label_res.status != 0 {
        let detail_src = if !label_res.err.is_empty() {
            label_res.err.clone()
        } else {
            label_res.out.clone()
        };
        let detail: String = detail_src.chars().take(120).collect();
        return Err(fail_cli(
            7,
            format!(
                "✗ adopt 收尾失败：hc label 写入失败（{detail}）——名册已回写但生命周期标签未置 rotating，交接稿保留，可用 --force/--cancel 人工介入"
            ),
        ));
    }
    {
        let mut patch = Map::new();
        patch.insert("phase".to_string(), Value::String("awaiting_new".to_string()));
        patch.insert("blocked".to_string(), Value::Bool(false));
        patch.insert("phaseStartedAt".to_string(), Value::from(deps.now_ms()));
        patch.insert("newNativeId".to_string(), Value::String(captured_id.clone()));
        if let Err(e) = lock::write_rotate_lock(root, &role, &Value::Object(patch)) {
            return Err(fail_cli(
                7,
                format!(
                    "✗ adopt 收尾失败：rotate 锁写入失败（{}）——生命周期标签已置 rotating 但锁未落 awaiting_new，交接稿保留，可重试 --adopt",
                    e.message
                ),
            ));
        }
    }
    let short: String = captured_id.chars().take(8).collect();
    on_log(
        "human adopt 收尾",
        &format!(
            "{role} 原生会话id → {short}…{}",
            if cross_engine {
                format!("（roster 第 2 列 → {engine}）")
            } else {
                String::new()
            }
        ),
    );
    Ok(CmdActionOutcome {
        started: false,
        pid: None,
        exit_code: 0,
        stdout: Some(format!(
            "✓ human adopt 收尾完成：{role} 新原生 ID {captured_id}（生命周期标签已置 rotating、锁 awaiting_new）；下一步：新会话执行 codinghub rotate {role} --complete"
        )),
        new_native_id: Some(captured_id),
    })
}

fn engine_of_lock(lock: &Value) -> Option<String> {
    lock.get("engine")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
