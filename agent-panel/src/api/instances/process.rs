use super::*;


/// 复用壳分支停旧后的目录残留清理：只处理非 shell 的活进程（不得误杀要复用
/// 的终端壳进程本身及其外层 wrapper shell）。
pub(super) async fn terminate_non_shell_dir_processes_excluding(dir: &FsPath, exclude_pid: Option<u32>) {
    #[cfg(target_os = "linux")]
    {
        let mut pids: Vec<u32> = find_live_pids_using_dir(dir)
            .into_iter()
            .filter(|pid| Some(*pid) != exclude_pid)
            .filter(|pid| {
                let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let words: Vec<String> = raw
                    .split(|&byte| byte == 0)
                    .filter(|word| !word.is_empty())
                    .map(|word| String::from_utf8_lossy(word).into_owned())
                    .collect();
                !is_shell_binary(&words)
            })
            .collect();
        if pids.is_empty() {
            return;
        }
        for pid in &pids {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            pids.retain(|pid| PathBuf::from(format!("/proc/{pid}")).exists());
            if pids.is_empty() {
                return;
            }
        }
        for pid in &pids {
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .output()
                .await;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dir, exclude_pid);
    }
}

/// `POST /api/v1/instances/{target}/kill` query: `?force=true` bypasses the
/// terminal lock gate (B5-05) for emergency termination of a rotating or
/// PTY-locked terminal. Defaults to `false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KillQuery {
    #[serde(default)]
    pub force: Option<bool>,
}

pub async fn kill(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<KillQuery>,
) -> Result<Json<Value>, ApiError> {
    let term_before = state.herdr.get_terminal(&target).await.ok();
    // B5-05 lock gate: without `?force=true`, a rotating/rotating_blocked or
    // PTY-locked terminal refuses termination with 409/423 +
    // `code: "terminal_locked"`. `force=true` is the admin escape hatch.
    if let Some(term) = term_before.as_ref() {
        guard_kill_terminal(term, query.force == Some(true))?;
    }
    let db_rec = match term_before.as_ref() {
        Some(t) => lookup_instance_for_terminal(&state.db, t).ok().flatten(),
        None => state.db.get_instance(&target).ok().flatten(),
    };

    state.herdr.kill(&target).await?;

    // Some agents (e.g. `agy`) ignore SIGHUP/SIGTERM and get reparented to systemd/init after
    // `herdr.kill` closes the PTY. Reap any escaped child processes bound to this instance's
    // isolated profile_dir (only if no other DB record shares the same dir).
    let instances_root = state.config.instances_dir();
    let candidate_dir = db_rec
        .as_ref()
        .map(|rec| rec.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            term_before
                .as_ref()
                .and_then(|t| t.labels.get("agent_panel.instance_dir"))
                .map(PathBuf::from)
        });
    if let Some(dir) = candidate_dir {
        if dir.starts_with(&instances_root)
            && dir != instances_root
            && dir.exists()
            && !dir.is_symlink()
        {
            let other_ref = state
                .db
                .list_instances()
                .unwrap_or_default()
                .iter()
                .any(|rec| {
                    let same_target = rec.name == target
                        || rec.herdr_address.as_deref() == Some(target.as_str())
                        || term_before.as_ref().is_some_and(|t| {
                            rec.herdr_address.as_deref() == Some(t.address.as_str())
                                || t.name.as_deref() == Some(rec.name.as_str())
                        });
                    !same_target && PathBuf::from(&rec.profile_dir) == dir
                });
            if !other_ref {
                terminate_orphaned_dir_processes(&dir).await;
            }
        }
    }

    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_instance(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<DeleteInstanceQuery>,
) -> Result<Json<Value>, ApiError> {
    match state.herdr.rm(&target).await {
        Ok(_) => {}
        Err(err) => {
            if let Some(HerdrError::Rpc { kind, message }) = err.downcast_ref::<HerdrError>() {
                if kind == "live" || message.to_ascii_lowercase().contains("still running") {
                    return Err(ApiError::conflict(format!(
                        "实例「{target}」仍在运行中，无法直接清理移除；请先点击「终止」停止进程后再清理移除"
                    )));
                }
                if kind != "not_found" {
                    return Err(ApiError::from(err));
                }
            } else {
                return Err(ApiError::from(err));
            }
        }
    }

    let removed_rec = state.db.delete_instance(&target)?;
    let mut cleaned_dir = false;
    if query.cleanup_dir.unwrap_or(true) {
        let instances_root = state.config.instances_dir();
        let candidate = match removed_rec.as_ref() {
            Some(rec) => {
                let trimmed = rec.profile_dir.trim();
                (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
            }
            None => sanitize_instance_name(&target)
                .ok()
                .map(|safe| instances_root.join(safe)),
        };
        if let Some(dir) = candidate {
            if dir.starts_with(&instances_root)
                && dir != instances_root
                && dir.exists()
                && !dir.is_symlink()
            {
                let referenced_by_other_db = state
                    .db
                    .list_instances()
                    .unwrap_or_default()
                    .iter()
                    .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
                if !referenced_by_other_db && is_dir_in_use_by_live_process(&dir) {
                    // The herdr terminal is already dead/removed and no other DB record references
                    // this isolated dir; reap any escaped orphan processes (e.g. reparented `agy`).
                    terminate_orphaned_dir_processes(&dir).await;
                }
                let in_use_by_live_proc = is_dir_in_use_by_live_process(&dir);
                if referenced_by_other_db || in_use_by_live_proc {
                    tracing::warn!(
                        "skip removing isolated instance dir {} because it is still referenced (other_db={}, live_proc={})",
                        dir.display(),
                        referenced_by_other_db,
                        in_use_by_live_proc
                    );
                } else {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(_) => cleaned_dir = true,
                        Err(err) => {
                            tracing::warn!(
                                "failed to remove isolated instance dir {}: {err}",
                                dir.display()
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(Json(json!({
        "deleted": true,
        "target": target,
        "cleanedDir": cleaned_dir
    })))
}

pub(crate) fn is_codex_pane_launcher_token(tok: &str) -> bool {
    let base = FsPath::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok);
    base.starts_with("codex-pane-launch") || base.starts_with("codex-pane-laun")
}

pub(crate) fn is_codex_pane_launcher_argv(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|a| is_codex_pane_launcher_token(a))
        || (is_shell_binary(argv)
            && argv
                .get(1)
                .is_some_and(|a| is_codex_pane_launcher_token(a)))
}

pub(crate) fn is_shell_command_wrapper(argv: &[String]) -> bool {
    is_shell_binary(argv)
        && argv.iter().skip(1).any(|a| {
            a == "-c" || a.contains("run-session.sh") || is_codex_pane_launcher_token(a)
        })
}

/// C672：shell 二进制名判定（`bash`/`zsh`/`sh`/`fish`/`dash`/`ash`/`ksh`/`tcsh`/`csh`，
/// 比较前去前导 `-` 并小写）。供读取 `/proc/<pid>/cmdline|comm` 首项使用。
pub(super) fn is_shell_binary_name(name: &str) -> bool {
    let base = FsPath::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let normalized = base.trim_start_matches('-').to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "bash" | "zsh" | "sh" | "fish" | "dash" | "ash" | "ksh" | "tcsh" | "csh"
    )
}

/// C672：读取 `proc_root/<pid>` 现在的进程名是否为 shell。
/// 先按 `\0` 切分 `cmdline` 取首项（为空或读取失败则回落读 `comm` 去掉换行）；
/// 两者都读不到返回 `None`（判不准）。
pub(super) fn proc_root_process_is_shell(proc_root: &FsPath, pid: u32) -> Option<bool> {
    let pid_dir = proc_root.join(pid.to_string());
    if let Ok(raw) = std::fs::read(pid_dir.join("cmdline")) {
        if let Some(first) = raw.split(|b| *b == 0).next() {
            let first = String::from_utf8_lossy(first).trim().to_string();
            if !first.is_empty() {
                return Some(is_shell_binary_name(&first));
            }
        }
    }
    if let Ok(comm) = std::fs::read_to_string(pid_dir.join("comm")) {
        let name = comm.trim();
        if !name.is_empty() {
            return Some(is_shell_binary_name(name));
        }
    }
    None
}

/// C672 热修：判断终端根进程「现在」是不是 shell（可复用原壳），不看启动时的
/// `term.argv`（原生启动 `bash -lc "... && exec env ... pi"` 的 bash 已被 pi 替换，
/// `term.argv` 仍是 bash，按它判断会误判可复用、停掉 pi 后终端直接 finished）。
/// 生产入口使用 `resolve_liveness_proc_root()`；可测试版本注入 `proc_root`。
pub(super) fn can_reuse_terminal_shell(term: &HerdrTerminal) -> bool {
    can_reuse_terminal_shell_with_proc_root(term, &resolve_liveness_proc_root())
}

/// C672 兼容回落判定：启动 `argv` 是「纯 shell」调用（`bash`/`-bash` 后仅
/// `-i`/`-l`/`--login` 等登录选项，不带 `-c`/`-lc` 命令串）。原生启动的
/// `bash -lc "... && exec ..."` 不是纯 shell，不会走此回落。
pub(super) fn is_plain_shell_argv(argv: &[String]) -> bool {
    is_shell_binary(argv)
        && argv
            .iter()
            .skip(1)
            .all(|a| matches!(a.as_str(), "-i" | "-l" | "+i" | "+l" | "--login"))
}

pub(super) fn can_reuse_terminal_shell_with_proc_root(term: &HerdrTerminal, proc_root: &FsPath) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return false;
    }
    // 缺前台对象 / 缺前台 pid → 判不准，走重建。
    if term.foreground.is_none() {
        return false;
    }
    let Some(fg_pid) = term.foreground_pid() else {
        return false;
    };
    let Some(root_pid) = term.pid else {
        // 根 pid 缺失 → 判不准。但既有 mock herdr（api/mod.rs 单测）以纯 shell
        // argv + 前台子进程形态模拟「普通 bash 里跑 agent」且不报根 pid：
        // 纯 shell argv 时该形态必是 shell 父进程带子进程 agent（根若已 exec
        // 成 agent，前台 pid 即根 pid 本身、不会是异 pid 子进程），故窄回落
        // 为可复用；wrapper argv（隔离/原生形态）不回落，仍走重建。
        return is_plain_shell_argv(&term.argv);
    };
    if fg_pid == root_pid {
        // 前台即根进程本身：仅当它现在是纯 shell 才可复用；是 agent（pi/omp/
        // opencode/node 等非 shell）则停掉它终端就没了，必须重建。
        let fg_argv = term.foreground_argv();
        if !fg_argv.is_empty() {
            return is_shell_binary(&fg_argv) && !is_shell_command_wrapper(&fg_argv);
        }
        // fg argv 为空则看 fg.name 是否为 shell 二进制名。
        let fg_name = term
            .foreground
            .as_ref()
            .and_then(|fg| fg.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return !fg_name.trim().is_empty() && is_shell_binary_name(fg_name);
    }
    // 前台是子进程（隔离 wrapper 的子 agent、普通 bash 里手动启动的 agent 等）：
    // 必须确认根进程现在仍是 shell；明确读到非 shell → 重建；读不到时仅当
    // 启动 argv 为纯 shell 才窄回落可复用（同根 pid 缺失理由：假 pid mock 与
    // pid 命名空间外进程均无 /proc 条目，真终端根 pid 在 /proc 中恒可读）。
    match proc_root_process_is_shell(proc_root, root_pid) {
        Some(is_shell) => is_shell,
        None => is_plain_shell_argv(&term.argv),
    }
}

pub(crate) fn is_idle_shell_terminal(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") || !is_shell_binary(&term.argv) {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) {
        return false;
    }
    let fg_pid = term.foreground_pid();
    if let (Some(fp), Some(tp)) = (fg_pid, term.pid) {
        if fp == tp {
            return !is_shell_command_wrapper(&term.argv);
        }
    }
    if term.foreground.is_some() {
        return is_shell_binary(&fg_argv) || fg_argv.is_empty();
    }
    if is_shell_command_wrapper(&term.argv) {
        return false;
    }
    term.status_app().is_none() && term.agent.is_none()
}

/// I-087：重启会话后的短探活——~2.5s 窗、每 350ms 采样 `get_terminal`。
/// 前台非空闲 shell 持续存活到窗末（或 `status` 出现 idle/working/done）⇒
/// `None`（启动成功）；出现过启动（或超过 1.2s 宽限）后仍连续回到空闲 shell
/// ⇒ 读终端尾部 25 行提取报错摘要返回 `Some`，绝不静默放行秒退。
pub(super) async fn probe_restarted_shell_for_immediate_exit(
    herdr: &HerdrClient,
    target: &str,
) -> Option<String> {
    let started = std::time::Instant::now();
    let window = std::time::Duration::from_millis(2500);
    let interval = std::time::Duration::from_millis(350);
    let idle_grace = std::time::Duration::from_millis(1200);
    let mut saw_agent_foreground = false;
    let mut consecutive_idle = 0usize;
    while started.elapsed() < window {
        match herdr.get_terminal(target).await {
            Ok(probe) => {
                let status_word = probe
                    .status_word()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let back_at_idle_shell = probe.state.eq_ignore_ascii_case("exited")
                    || (is_idle_shell_terminal(&probe) && probe.status.is_none());
                if back_at_idle_shell {
                    consecutive_idle += 1;
                    if (saw_agent_foreground || started.elapsed() >= idle_grace)
                        && consecutive_idle >= 2
                    {
                        let screen = herdr
                            .read_screen(target, 25)
                            .await
                            .map(|res| res.text)
                            .unwrap_or_default();
                        return Some(extract_shell_failure_snippet(&screen));
                    }
                } else {
                    consecutive_idle = 0;
                    saw_agent_foreground = true;
                    if matches!(status_word.as_str(), "idle" | "working" | "done") {
                        return None;
                    }
                }
            }
            Err(_) => {
                // 采样失败不判定成败：保持窗口语义（全窗失败 ⇒ 与现状一致放行）
                consecutive_idle = 0;
            }
        }
        tokio::time::sleep(interval).await;
    }
    None
}

/// I-087：从终端屏幕文本提取进程秒退的简明报错摘要——剥 ANSI 控制符后，
/// 取最后 5 行非空且非纯 bash 提示符的行，`|` 拼为单行。
pub(super) fn extract_shell_failure_snippet(screen_text: &str) -> String {
    let plain = strip_ansi_escape_sequences(screen_text);
    let mut kept: Vec<&str> = Vec::new();
    for line in plain.lines().rev() {
        if kept.len() >= 5 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || is_bare_shell_prompt(trimmed) {
            continue;
        }
        kept.push(trimmed);
    }
    kept.reverse();
    kept.join(" | ")
}

/// 剥除 ANSI 转义序列：CSI（`ESC [ ... 终字节 @-~`）、OSC（`ESC ] ... BEL/ST`）
/// 及两字符短转义（如 `ESC ( B`）。
pub(super) fn strip_ansi_escape_sequences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// 纯 bash 提示符判定：`user@host:~/path$`、`root@srv:/#`、`$`、`#`、
/// `(venv) user@host$` 等只有提示符没有输入内容的行。
pub(super) fn is_bare_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(last) = trimmed.chars().last() else {
        return true;
    };
    if last != '$' && last != '#' {
        return false;
    }
    let stem = trimmed[..trimmed.len() - 1].trim_end();
    if stem.is_empty() {
        return true;
    }
    stem.chars()
        .all(|c| c.is_alphanumeric() || " @.:/~_-=[]()".contains(c))
        && stem.chars().filter(|c| !c.is_whitespace()).count() <= 64
}

pub(super) async fn terminate_orphaned_dir_processes(dir: &FsPath) {
    #[cfg(target_os = "linux")]
    {
        let pids = find_live_pids_using_dir(dir);
        if pids.is_empty() {
            return;
        }
        tracing::info!(
            "reaping {} orphaned process(es) bound to isolated dir {}: {:?}",
            pids.len(),
            dir.display(),
            pids
        );
        for &pid in &pids {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
        for pid in find_live_pids_using_dir(dir) {
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
    }
}

#[cfg(target_os = "linux")]
pub(super) fn find_descendant_pids_in_proc(proc_root: &FsPath, root_pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let self_pid = std::process::id();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Format: "<pid> (<comm>) <state> <ppid> ..."
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rparen + 1..].trim_start();
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        if let Some(ppid_str) = fields.next() {
            if let Ok(ppid) = ppid_str.parse::<u32>() {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }
        }
    }

    let mut result = Vec::new();
    let mut stack = vec![root_pid];
    while let Some(curr) = stack.pop() {
        if let Some(kids) = children_by_ppid.get(&curr) {
            for &kid in kids {
                if !result.contains(&kid) {
                    result.push(kid);
                    stack.push(kid);
                }
            }
        }
    }
    // Deepest descendants first so leaf agent processes get signaled before wrappers
    result.reverse();
    result
}

#[cfg(target_os = "linux")]
pub(super) fn collect_agent_pids_to_stop_in_proc(proc_root: &FsPath, term: &HerdrTerminal) -> Vec<u32> {
    let self_pid = std::process::id();
    let mut pids = Vec::new();
    let fg_argv = term.foreground_argv();

    if let Some(fg_pid) = term.foreground_pid() {
        if fg_pid > 1 && fg_pid != self_pid {
            if is_codex_pane_launcher_argv(&fg_argv) {
                for kid in find_descendant_pids_in_proc(proc_root, fg_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
                if pids.is_empty() && term.pid != Some(fg_pid) {
                    pids.push(fg_pid);
                }
            } else if !is_shell_binary(&fg_argv) {
                pids.push(fg_pid);
            } else if is_shell_command_wrapper(&fg_argv) || term.pid == Some(fg_pid) {
                // Non-interactive `bash -c "bash '.../run-session.sh'; exec /bin/bash"` keeps
                // the child agent (e.g. `agy`) in the same pgrp as the wrapper bash, so
                // herdr reports foreground.pid == wrapper bash pid. Signal the descendant
                // child processes (NOT the wrapper shell itself) so `bash -c` advances to
                // `exec /bin/bash` cleanly without killing the terminal shell!
                for kid in find_descendant_pids_in_proc(proc_root, fg_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    if pids.is_empty() {
        if let Some(shell_pid) = term.pid {
            if shell_pid > 1 && shell_pid != self_pid {
                for kid in find_descendant_pids_in_proc(proc_root, shell_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    pids
}

#[cfg(target_os = "linux")]
pub(super) fn collect_agent_pids_to_stop(term: &HerdrTerminal) -> Vec<u32> {
    collect_agent_pids_to_stop_in_proc(FsPath::new("/proc"), term)
}

// I-059 / 阶段 045 S2：宿主 shell PTY 彻底复位序列（与 scripts/rotate.mjs 对齐）——
// 关闭 SGR/X10/Any-Event 鼠标上报、焦点上报、bracketed paste、Kitty keyboard
// protocol（清零 + 弹栈）、modifyOtherKeys、备屏并恢复光标，消灭 TUI 被强停
// 回壳后残留在 bash 命令行的脏终端模式。
#[cfg(target_os = "linux")]
pub(super) const SHELL_PTY_RESET_SEQ: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h";
// 同一序列的纯 ASCII printf 参数形态：`\\033` 字面量交由 bash 内 printf 解释成 ESC，
// 经 terminal.send 通道传输时零裸 0x1B 字节。
pub(super) const SHELL_RESET_PRINTF_ARG: &str = "\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h";

/// 给待发送的 shell 命令包一层 PTY 复位前缀：前导空格防进 `~/.bash_history`，
/// `;`（而非 `&&`）串联，复位失败也不阻断正文；正文 `trim_start` 后前导空格
/// 由 printf 前缀统一提供。
pub(crate) fn wrap_shell_reset_command(cmd: &str) -> String {
    format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; {}", cmd.trim_start())
}

// I-077：新建空壳 bash 的就绪/投递等待参数——轮询间隔、就绪上限超时，以及带
// initial_prompt 时等 Agent 进程启动的最小缓冲与放弃上限。
pub(super) const FRESH_BASH_READY_TIMEOUT_MS: u64 = 2000;
pub(super) const FRESH_BASH_READY_POLL_MS: u64 = 50;
pub(super) const INITIAL_PROMPT_MIN_WAIT_MS: u64 = 1500;
pub(super) const INITIAL_PROMPT_MAX_WAIT_MS: u64 = 5000;
pub(super) const INITIAL_PROMPT_POLL_MS: u64 = 100;

/// I-077：新建 bash 空壳是否已就绪可安全注入启动命令——PTY 子进程已 spawn
/// （pid 就绪）、state 为 live，且前台仍是空闲 shell（或尚无前台）；前台已是
/// Agent/启动包装器进程则空壳已被占用，不再视为可注入态。
pub(super) fn fresh_bash_shell_ready(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return false;
    }
    if term.pid.is_none() {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) || (!fg_argv.is_empty() && !is_shell_binary(&fg_argv)) {
        return false;
    }
    true
}

/// I-077：initial_prompt 投递安全判据——前台已出现 Agent（或其启动包装器）
/// 进程；纯空闲 bash（含登录前缀）不算。
pub(super) fn fresh_shell_has_agent_in_foreground(term: &HerdrTerminal) -> bool {
    let fg_argv = term.foreground_argv();
    if fg_argv.is_empty() {
        return false;
    }
    is_shell_command_wrapper(&fg_argv) || !is_shell_binary(&fg_argv)
}

/// I-077：取代裸 `sleep(150ms)` 的空壳就绪等待——轮询 herdr 终端直到新 bash
/// 可安全注入命令（带上限超时；超时后照常尝试注入，由发送失败清理兜底）。
pub(super) async fn wait_for_fresh_bash_ready(herdr: &HerdrClient, address: &str) {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(FRESH_BASH_READY_TIMEOUT_MS);
    while tokio::time::Instant::now() < deadline {
        if let Ok(term) = herdr.get_terminal(address).await {
            if fresh_bash_shell_ready(&term) {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(FRESH_BASH_READY_POLL_MS)).await;
    }
}

/// I-077：带 initial_prompt 时等 Agent 前台进程启动后再投递；无论如何至少
/// 缓冲 1500ms，绝不 0ms 写进 bash；到上限仍未检测到 Agent 则照常投递（发送
/// 失败由调用方兜底）。
pub(super) async fn wait_for_agent_before_initial_prompt(herdr: &HerdrClient, address: &str) {
    let start = tokio::time::Instant::now();
    let min_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MIN_WAIT_MS);
    let max_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MAX_WAIT_MS);
    loop {
        let elapsed = start.elapsed();
        if elapsed >= max_wait {
            return;
        }
        let agent_started = herdr
            .get_terminal(address)
            .await
            .map(|t| fresh_shell_has_agent_in_foreground(&t))
            .unwrap_or(false);
        if agent_started && elapsed >= min_wait {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(INITIAL_PROMPT_POLL_MS)).await;
    }
}

/// 停掉前台 Agent 回壳后对终端 PTY 做彻底复位：向 PTY slave `/proc/{pid}/fd/1`
/// 直写 `SHELL_PTY_RESET_SEQ`，写成功再对 shell 发 `SIGINT`（令 bash readline
/// 丢弃缓冲脏字），全程绝不用 -TERM/-KILL。pid 缺失 / 为 1 / 等于自身 /
/// `/proc` 路径打不开（如 pid 已不存在）一律瞬间零副作用跳过；非 Linux 整体 no-op。
#[cfg(target_os = "linux")]
pub(super) async fn reset_shell_pty_after_stop(shell_pid: Option<u32>) {
    let pid = match shell_pid {
        Some(pid) if pid > 1 && pid != std::process::id() => pid,
        _ => return,
    };
    // cargo test 夹具 pid 可能与真实进程撞号：测试构建下零真实副作用（生产构建不受影响）
    if cfg!(test) {
        return;
    }
    let mut pty = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/{pid}/fd/1"))
        .await
    {
        Ok(pty) => pty,
        Err(_) => return,
    };
    if pty.write_all(SHELL_PTY_RESET_SEQ.as_bytes()).await.is_err() {
        return;
    }
    if std::process::Command::new("/bin/kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .is_err()
    {
        let _ = std::process::Command::new("/usr/bin/kill")
            .args(["-INT", &pid.to_string()])
            .status();
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn reset_shell_pty_after_stop(_shell_pid: Option<u32>) {}

pub(super) async fn stop_foreground_agent_in_shell(
    herdr: &HerdrClient,
    target: &str,
    term: &HerdrTerminal,
) -> Result<(), ApiError> {
    let _ = herdr.interrupt(target).await;

    #[cfg(target_os = "linux")]
    let initial_pids = collect_agent_pids_to_stop(term);
    #[cfg(target_os = "linux")]
    for &pid in &initial_pids {
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        if proc_path.exists() {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
    }

    for attempt in 1..=15 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Ok(g) = herdr.get_terminal(target).await {
            let fg_argv = g.foreground_argv();
            let fg_pid = g.foreground_pid();
            let running_launcher =
                is_shell_command_wrapper(&fg_argv) || is_codex_pane_launcher_argv(&fg_argv);
            let returned_to_shell = if running_launcher {
                false
            } else if let (Some(fp), Some(tp)) = (fg_pid, g.pid) {
                fp == tp && (is_shell_binary(&fg_argv) || fg_argv.is_empty())
            } else {
                is_shell_binary(&fg_argv) || fg_argv.is_empty()
            };
            if returned_to_shell {
                return Ok(());
            }
        }
        if attempt == 5 {
            let _ = herdr.send_keys(target, vec!["ctrl+c".to_string()]).await;
        }
        if attempt == 10 {
            #[cfg(target_os = "linux")]
            {
                let mut kill_pids = initial_pids.clone();
                for p in collect_agent_pids_to_stop(term) {
                    if !kill_pids.contains(&p) {
                        kill_pids.push(p);
                    }
                }
                for pid in kill_pids {
                    let proc_path = PathBuf::from(format!("/proc/{pid}"));
                    if proc_path.exists() {
                        let _ = tokio::process::Command::new("kill")
                            .args(["-KILL", &pid.to_string()])
                            .output()
                            .await;
                    }
                }
            }
        }
    }

    Err(ApiError::conflict(format!(
        "未能及时停止终端「{target}」内的前台 Agent 进程，已中止操作以避免把启动命令误输入对话框，请稍后重试或手动停止原进程"
    )))
}

/// D-107：主进程为直起 agent 的终端停旧回 shell——开 keep 后以 SIGKILL 终结主进程，
/// herdr 在同一 t 编号原地补出 shell（新 pid），返回补出后的终端快照。
/// 必须 SIGKILL 而非 SIGTERM：claude/codex 等会把 SIGTERM 优雅转成带 exit code 的退出，
/// 而 herdr keep 只对「无 exit code 的信号死」补壳（带 code 退出视为终结，2026-12-19 实测）。
/// 调用方负责在启动成功后 `keep_terminal(target, false)`；本函数失败时已关 keep。
pub(super) async fn stop_agent_via_keep(
    herdr: &HerdrClient,
    target: &str,
    term: &HerdrTerminal,
) -> Result<HerdrTerminal, ApiError> {
    herdr
        .keep_terminal(target, true)
        .await
        .map_err(|e| ApiError::internal(format!("开启 keep 失败：{e}")))?;
    // 后裔先行 SIGKILL、主进程最后 SIGKILL（信号死必触发补壳）；主进程在 collect 列表中必为其一。
    #[cfg(target_os = "linux")]
    {
        let mut kill_pids = collect_agent_pids_to_stop(term);
        for p in [term.foreground_pid(), term.pid].into_iter().flatten() {
            if !kill_pids.contains(&p) {
                kill_pids.push(p);
            }
        }
        for pid in &kill_pids {
            let proc_path = PathBuf::from(format!("/proc/{pid}"));
            if pid > &1 && proc_path.exists() {
                let _ = tokio::process::Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .output()
                    .await;
            }
        }
    }
    // 补壳有宽限延迟：有界轮询直到新主进程确证为可复用 shell（~18s）。
    for _ in 0..45 {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        if let Ok(fresh) = herdr.get_terminal(target).await {
            if can_reuse_terminal_shell(&fresh) {
                return Ok(fresh);
            }
        }
    }
    let _ = herdr.keep_terminal(target, false).await;
    Err(ApiError::conflict(format!(
        "终端「{target}」keep 停旧后未补出可复用 shell，已中止以避免误输启动命令"
    )))
}
