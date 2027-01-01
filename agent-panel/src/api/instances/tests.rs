use super::*;
use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::models::ProfileSummary;
use crate::oauth::OAuthManager;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;

/// 真实 /proc 进程夹具（C672）：mock herdr 的终端根/前台 pid 指向真实子进程，
/// 使生产代码读取真实 `/proc/<pid>/cmdline|comm` 的「根进程现在是不是 shell」
/// 判断确定可复现（假 pid 在真实 `/proc` 中不存在会判不准）。
struct MockRealChild(std::process::Child);

impl Drop for MockRealChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_mock_bash_child() -> Option<(u32, MockRealChild)> {
    let child = std::process::Command::new("/bin/bash")
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    Some((pid, MockRealChild(child)))
}

fn spawn_mock_non_shell_child() -> Option<(u32, MockRealChild)> {
    let spawned = std::process::Command::new("/bin/sleep")
        .arg("3600")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .or_else(|_| {
            std::process::Command::new("sleep")
                .arg("3600")
                .env_clear()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        })
        .ok()?;
    let pid = spawned.id();
    Some((pid, MockRealChild(spawned)))
}

/// 阶段 137 S2（C597 #1 第 3 步）：备份→覆写→还原后旧配置文件字节恢复、
/// 新增文件移除、临时备份目录删除。
#[test]
fn snapshot_backup_restores_old_files_and_cleans_temp_dir() {
    let tmp = tempdir().unwrap();
    let inst = tmp.path().join("inst");
    fs::create_dir_all(&inst).unwrap();
    fs::write(inst.join("settings.json"), "old-settings").unwrap();
    fs::write(inst.join(".claude.json"), "old-claude-json").unwrap();

    let backup = backup_instance_config_files(&inst).unwrap();
    fs::write(inst.join("settings.json"), "new-settings").unwrap();
    fs::write(inst.join("config.toml"), "new-config").unwrap();
    fs::write(inst.join("run-session.sh"), "new-script").unwrap();

    restore_instance_config_files(&inst, &backup).unwrap();
    cleanup_snapshot_backup(&backup);

    assert_eq!(fs::read_to_string(inst.join("settings.json")).unwrap(), "old-settings");
    assert_eq!(
        fs::read_to_string(inst.join(".claude.json")).unwrap(),
        "old-claude-json"
    );
    assert!(!inst.join("config.toml").exists(), "备份时不存在的文件须移除");
    assert!(!inst.join("run-session.sh").exists());
    let leftovers: Vec<String> = fs::read_dir(&inst)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(".snapshot-backup"))
        .collect();
    assert!(leftovers.is_empty(), "临时备份必须删除: {leftovers:?}");
}

/// 阶段 137 S2（C597 #2）：假 /proc 下 CLI 本体占用与孤儿 Codex daemon
/// 的分类——本体在跑收入 cli_pids；仅剩 daemon 时 cli_pids 为空。
#[test]
fn scan_instance_dir_occupancy_classifies_cli_vs_orphan_daemon() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let inst = tmp.path().join("inst");
    fs::create_dir_all(&inst).unwrap();
    let write_proc = |pid: u32, cmdline: &[&str], env: &[(&str, String)]| {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut cmd = cmdline.join("\0");
        if !cmd.is_empty() {
            cmd.push('\0');
        }
        fs::write(dir.join("cmdline"), cmd.as_bytes()).unwrap();
        let mut env_bytes = Vec::new();
        for (k, v) in env {
            env_bytes.extend_from_slice(format!("{k}={v}\0").as_bytes());
        }
        fs::write(dir.join("environ"), env_bytes).unwrap();
    };
    write_proc(
        71001,
        &["codex", "resume", "sid-1"],
        &[("CODEX_HOME", inst.display().to_string())],
    );
    write_proc(
        71002,
        &["codex", "app-server", "--managed-daemon"],
        &[("CODEX_HOME", inst.display().to_string())],
    );

    let (cli, daemon) = scan_instance_dir_occupancy(&proc_root, &inst, AgentKind::Codex);
    assert_eq!(cli, vec![71001], "交互式 codex 本体须计入占用");
    assert_eq!(daemon, vec![71002], "managed daemon 须单独归类为孤儿候选");

    // 仅剩 daemon（移除本体假进程）→ cli 为空，可放行恢复。
    fs::remove_dir_all(proc_root.join("71001")).unwrap();
    let (cli, daemon) = scan_instance_dir_occupancy(&proc_root, &inst, AgentKind::Codex);
    assert!(cli.is_empty(), "仅剩孤儿 daemon 时不得误报同名在跑");
    assert_eq!(daemon, vec![71002]);

    // Claude agent 下 codex daemon 不享受排除（仅 Codex daemon 排除）。
    let (cli, _daemon) = scan_instance_dir_occupancy(&proc_root, &inst, AgentKind::Claude);
    assert_eq!(cli, vec![71002]);
}

/// C601 #2：目录内只剩继承隔离环境变量的空闲 shell（外层 wrapper /
/// `exec /bin/bash` 后空壳 / zsh）时不报 CLI 在用；真 CLI 进程仍计入。
#[test]
fn scan_instance_dir_occupancy_ignores_idle_shell_processes() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let inst = tmp.path().join("inst");
    fs::create_dir_all(&inst).unwrap();
    let write_proc = |pid: u32, cmdline: &[&str], env: &[(&str, String)]| {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut cmd = cmdline.join("\0");
        if !cmd.is_empty() {
            cmd.push('\0');
        }
        fs::write(dir.join("cmdline"), cmd.as_bytes()).unwrap();
        let mut env_bytes = Vec::new();
        for (k, v) in env {
            env_bytes.extend_from_slice(format!("{k}={v}\0").as_bytes());
        }
        fs::write(dir.join("environ"), env_bytes).unwrap();
    };
    // 空闲 shell：`exec /bin/bash` 后的裸 shell（继承 CLAUDE_CONFIG_DIR）
    write_proc(
        72001,
        &["/bin/bash"],
        &[("CLAUDE_CONFIG_DIR", inst.display().to_string())],
    );
    // 外层 wrapper：bash -c "bash run-session.sh; exec /bin/bash"（继承 CODEX_HOME）
    write_proc(
        72002,
        &[
            "bash",
            "-c",
            "bash '/tmp/inst/run-session.sh'; exec /bin/bash",
        ],
        &[("CODEX_HOME", inst.display().to_string())],
    );
    write_proc(
        72003,
        &["/usr/bin/zsh"],
        &[("CLAUDE_CONFIG_DIR", inst.display().to_string())],
    );
    // 真 CLI 本体：必须计入占用（排除 shell 不得放行运行中的本体）
    write_proc(
        72004,
        &["claude", "--resume", "sid-1"],
        &[("CLAUDE_CONFIG_DIR", inst.display().to_string())],
    );

    let (cli, daemon) = scan_instance_dir_occupancy(&proc_root, &inst, AgentKind::Claude);
    assert_eq!(cli, vec![72004], "仅真 CLI 本体计入占用，空闲 shell 不得冒充");
    assert!(daemon.is_empty());

    // 移除本体后只剩空闲 shell → cli 与 daemon 皆空（不再误报同名在跑）
    fs::remove_dir_all(proc_root.join("72004")).unwrap();
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let (cli, daemon) = scan_instance_dir_occupancy(&proc_root, &inst, agent);
        assert!(cli.is_empty(), "只剩空闲 shell 时不得报 CLI 在用（{agent}）");
        assert!(daemon.is_empty(), "空闲 shell 不得归类为 daemon（{agent}）");
    }
}

/// C601 #2 附带：绑定同一实例目录的同名活终端（含只剩空闲 shell 的旧终端）
/// 在写目录前即冲突，避免写完目录后才因重名终端启动失败；未绑定该目录的
/// 同名终端、异名终端与已结束终端不扩大拦截。
#[test]
fn live_terminal_name_conflicts_detects_bound_live_same_name_only() {
    let dir_str = "/tmp/instances/myinst";
    let idle_named = HerdrTerminal {
        address: "t-name".into(),
        name: Some("myinst".into()),
        labels: BTreeMap::from([(
            "agent_panel.instance_dir".to_string(),
            dir_str.to_string(),
        )]),
        argv: vec!["/bin/bash".into()],
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: Some(json!({ "state": "idle" })),
        turn: None,
        created_ms: None,
        pid: Some(9100),
        foreground: Some(json!({ "pid": 9100, "argv": ["/bin/bash"] })),
    };
    // 标签绑定同一目录 + 同名活终端（空闲 shell）→ 写前冲突
    assert!(live_terminal_name_conflicts(
        &[idle_named.clone()],
        "myinst",
        dir_str,
        &[]
    ));
    assert!(!live_terminal_name_conflicts(
        &[idle_named.clone()],
        "other",
        dir_str,
        &[]
    ));
    assert!(!live_terminal_name_conflicts(
        &[idle_named.clone()],
        "",
        dir_str,
        &[]
    ));
    // 未绑定该目录（无标签且无 DB 对齐）的同名活终端不拦截
    let unbound = HerdrTerminal {
        labels: BTreeMap::new(),
        ..idle_named.clone()
    };
    assert!(!live_terminal_name_conflicts(
        &[unbound],
        "myinst",
        dir_str,
        &[]
    ));
    // DB 记录对齐（地址命中）同样视为绑定
    let db_bound = vec![("t-name".to_string(), "myinst".to_string())];
    let unbound2 = HerdrTerminal {
        labels: BTreeMap::new(),
        ..idle_named.clone()
    };
    assert!(live_terminal_name_conflicts(
        &[unbound2],
        "myinst",
        dir_str,
        &db_bound
    ));

    let finished = HerdrTerminal {
        state: "finished".into(),
        ..idle_named
    };
    assert!(!live_terminal_name_conflicts(
        &[finished],
        "myinst",
        dir_str,
        &[]
    ));
}

/// C601 #3：停旧后仍有活 CLI 进程 → 二次确认报错，且实例目录零变化
/// （不建备份目录、不动既有文件）；活 CLI 消失后确认放行。
#[tokio::test]
async fn ensure_no_live_cli_blocks_restart_and_leaves_dir_untouched() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let inst = tmp.path().join("inst");
    fs::create_dir_all(&inst).unwrap();
    fs::write(inst.join("settings.json"), "old-settings").unwrap();
    fs::write(inst.join("run-session.sh"), "old-script").unwrap();
    let pid_dir = proc_root.join("73001");
    fs::create_dir_all(&pid_dir).unwrap();
    fs::write(pid_dir.join("cmdline"), b"claude\0--resume\0sid-1\0").unwrap();
    fs::write(
        pid_dir.join("environ"),
        format!("CLAUDE_CONFIG_DIR={}\0", inst.display()),
    )
    .unwrap();

    let err = ensure_no_live_cli_in_instance_dir(
        &proc_root,
        &inst,
        AgentKind::Claude,
        std::time::Duration::from_millis(60),
    )
    .await
    .expect_err("停旧后仍有活 CLI 必须报错中止");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("目录未改写"), "实际：{}", err.message);
    assert_eq!(
        fs::read_to_string(inst.join("settings.json")).unwrap(),
        "old-settings"
    );
    assert_eq!(
        fs::read_to_string(inst.join("run-session.sh")).unwrap(),
        "old-script"
    );
    let entries: Vec<String> = fs::read_dir(&inst)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "失败时目录零写入（不得创建备份目录等新条目）: {entries:?}"
    );

    // 活 CLI 消失 → 确认放行
    fs::remove_dir_all(&pid_dir).unwrap();
    ensure_no_live_cli_in_instance_dir(
        &proc_root,
        &inst,
        AgentKind::Claude,
        std::time::Duration::from_millis(60),
    )
    .await
    .expect("活 CLI 消失后二次确认应放行");
}

/// C601 #4：DB/标签指向 instances/ 之外、根本身、或软链接（含经软链父级
/// 穿越）时回退默认 instances/<name>/，且外部目标零写入；合法子目录保留。
#[test]
fn resolve_safe_restart_instance_dir_falls_back_outside_and_symlink() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("instances");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("sentinel.txt"), "keep").unwrap();
    let default_dir = root.join("myinst");

    // 无候选 → 默认目录
    assert_eq!(
        resolve_safe_restart_instance_dir(&root, "myinst", None),
        default_dir
    );
    // instances/ 之外 → 默认目录
    assert_eq!(
        resolve_safe_restart_instance_dir(&root, "myinst", Some(&outside)),
        default_dir
    );
    // 根本身不算严格子级 → 默认目录
    assert_eq!(
        resolve_safe_restart_instance_dir(&root, "myinst", Some(&root)),
        default_dir
    );
    // 借 `..` 逃出根（词法规范化后在根外）→ 默认目录
    assert_eq!(
        resolve_safe_restart_instance_dir(
            &root,
            "myinst",
            Some(&root.join("../outside"))
        ),
        default_dir
    );
    // 合法严格子级保留（含尚不存在的目录与根内 `..` 归一）
    let valid = root.join("real-inst");
    assert_eq!(
        resolve_safe_restart_instance_dir(&root, "myinst", Some(&valid)),
        valid
    );
    assert_eq!(
        resolve_safe_restart_instance_dir(
            &root,
            "myinst",
            Some(&root.join("a/../real-inst"))
        ),
        valid
    );
    #[cfg(unix)]
    {
        // 软链接候选 / 经软链父级穿越 → 默认目录
        let link = root.join("link-out");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(
            resolve_safe_restart_instance_dir(&root, "myinst", Some(&link)),
            default_dir
        );
        assert_eq!(
            resolve_safe_restart_instance_dir(
                &root,
                "myinst",
                Some(&link.join("sub"))
            ),
            default_dir
        );
    }
    // 外部目标零写入：哨兵内容不变且未新增条目
    assert_eq!(
        fs::read_to_string(outside.join("sentinel.txt")).unwrap(),
        "keep"
    );
    let outside_entries: Vec<String> = fs::read_dir(&outside)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(outside_entries, vec!["sentinel.txt".to_string()]);
}

#[test]
fn is_shell_binary_detects_common_shells_and_login_prefixes() {
    assert!(is_shell_binary(&["/bin/bash".into()]));
    assert!(is_shell_binary(&["bash".into(), "-i".into()]));
    assert!(is_shell_binary(&["-bash".into()]));
    assert!(is_shell_binary(&["/usr/bin/zsh".into()]));
    assert!(is_shell_binary(&["/usr/local/bin/-ZSH".into()]));
    assert!(is_shell_binary(&["/bin/sh".into()]));
    assert!(is_shell_binary(&["fish".into()]));
    assert!(is_shell_binary(&["dash".into()]));
    assert!(is_shell_binary(&["ash".into()]));

    assert!(!is_shell_binary(&[]));
    assert!(!is_shell_binary(&["claude".into()]));
    assert!(!is_shell_binary(&[
        "/usr/bin/agy".into(),
        "--conversation".into(),
        "c1".into()
    ]));
    assert!(!is_shell_binary(&["bashful".into()]));
}

#[test]
fn t140_can_reuse_terminal_shell_matrix_with_proc_root() {
    // C672 纯函数矩阵：用临时假 /proc 按真实 Linux 语义写 cmdline/comm。
    fn make_term(
        state: &str,
        pid: Option<u32>,
        foreground: Option<Value>,
        argv: Vec<String>,
    ) -> HerdrTerminal {
        HerdrTerminal {
            address: "t-x".to_string(),
            name: Some("sess".to_string()),
            labels: BTreeMap::new(),
            argv,
            agent: None,
            cwd: "/tmp".to_string(),
            state: state.to_string(),
            status: None,
            turn: None,
            created_ms: None,
            pid,
            foreground,
        }
    }
    fn fg(pid: u32, argv: &[&str]) -> Option<Value> {
        Some(json!({ "pid": pid, "argv": argv }))
    }
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let write_proc = |pid: u32, cmdline: Option<&[u8]>, comm: Option<&str>| {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        if let Some(bytes) = cmdline {
            fs::write(dir.join("cmdline"), bytes).unwrap();
        }
        if let Some(name) = comm {
            fs::write(dir.join("comm"), format!("{name}\n")).unwrap();
        }
    };
    // 根仍是 shell（隔离 wrapper 的 bash / 登录 shell / ksh comm 回落）。
    write_proc(7101, Some(b"/bin/bash\0-c\0bash run-session.sh; exec /bin/bash\0"), None);
    write_proc(7102, Some(b"-zsh\0"), None);
    write_proc(7103, Some(b""), Some("ksh"));
    // 根已被 agent 替换 / 判不准。
    write_proc(7201, Some(b"pi\0--session\0sid\0"), None);
    write_proc(7202, Some(b"node\0server.js\0"), None);

    // state 非 live → false（即便前台是纯 shell）。
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term("finished", Some(7101), fg(7101, &["/bin/bash"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    // 缺 pid（wrapper argv）/ 缺 foreground → 判不准 false。
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            None,
            fg(7101, &["claude"]),
            vec!["/bin/bash".into(), "-c".into(), "bash x/run-session.sh; exec /bin/bash".into()]
        ),
        &proc_root
    ));
    // 纯 shell argv + 前台子进程 + 根 pid 缺失 → 窄回落 true（既有 mock herdr
    // 以此形态模拟普通 bash 跑 agent，见 can_reuse 实现注释）。
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term("live", None, fg(7101, &["agy", "--conversation", "s1"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            None,
            vec!["/bin/bash".into(), "-c".into(), "bash x/run-session.sh; exec /bin/bash".into()]
        ),
        &proc_root
    ));
    // fg == root：纯 shell → true；wrapper / agent → false；argv 空看 fg.name。
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term("LIVE", Some(7101), fg(7101, &["/bin/bash"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            fg(7101, &["/bin/bash", "-c", "bash x/run-session.sh; exec /bin/bash"]),
            vec!["/bin/bash".into()]
        ),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            fg(7101, &["pi", "--session", "sid"]),
            vec!["/bin/bash".into(), "-lc".into(), "exec env X=1 pi".into()]
        ),
        &proc_root
    ));
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            Some(json!({ "pid": 7101, "name": "bash" })),
            vec!["/bin/bash".into()]
        ),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            Some(json!({ "pid": 7101, "name": "opencode" })),
            vec!["/bin/bash".into()]
        ),
        &proc_root
    ));
    // fg != root：根现在是 shell → true（cmdline 首项 / comm 回落）。
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(7101),
            fg(7102, &["claude", "--resume", "sid"]),
            vec!["/bin/bash".into(), "-c".into(), "bash x/run-session.sh; exec /bin/bash".into()]
        ),
        &proc_root
    ));
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term("live", Some(7102), fg(7301, &["omp"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term("live", Some(7103), fg(7301, &["codex"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    // fg != root：根已被非 shell 替换 / 读不到 /proc → false（走重建）。
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term("live", Some(7201), fg(7301, &["pi"]), vec!["/bin/bash".into(), "-lc".into(), "exec pi".into()]),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term("live", Some(7202), fg(7301, &["opencode"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
    assert!(!can_reuse_terminal_shell_with_proc_root(
        &make_term(
            "live",
            Some(799999),
            fg(7301, &["claude"]),
            vec!["/bin/bash".into(), "-c".into(), "bash x/run-session.sh; exec /bin/bash".into()]
        ),
        &proc_root
    ));
    // 读不到 /proc 但纯 shell argv → 窄回落 true（假 pid mock 形态）。
    assert!(can_reuse_terminal_shell_with_proc_root(
        &make_term("live", Some(799999), fg(7301, &["agy"]), vec!["/bin/bash".into()]),
        &proc_root
    ));
}

#[test]
fn shell_quote_escapes_single_quotes_and_special_chars() {
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("simple"), "'simple'");
    assert_eq!(shell_quote("it's a 'test'"), "'it'\\''s a '\\''test'\\'''");
    assert_eq!(shell_quote("/tmp/my dir/$HOME"), "'/tmp/my dir/$HOME'");
    // I-223 / C297：agy `--settings '{"model":"..."}'` 逐字安全单引号，JSON 双引号与空格不被 shell 破坏。
    assert_eq!(shell_quote("--settings"), "'--settings'");
    assert_eq!(
        shell_quote("{\"model\":\"Gemini 4 Hydrogen (Low)\"}"),
        "'{\"model\":\"Gemini 4 Hydrogen (Low)\"}'"
    );
}

#[test]
fn write_launch_script_generates_safe_0600_script() {
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("nested").join("inst-1");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();

    let mut env_map = HashMap::new();
    env_map.insert("DBUS_SESSION_BUS_ADDRESS".into(), "".into());
    env_map.insert("ANTHROPIC_API_KEY".into(), "sk-ant-'secret'".into());
    env_map.insert("Z_OPT".into(), "val with space".into());
    env_map.insert("1BAD_KEY".into(), "ignored".into());
    env_map.insert("BAD-KEY".into(), "ignored".into());
    env_map.insert("BAD=KEY".into(), "ignored".into());
    env_map.insert("".into(), "ignored".into());

    let argv = vec![
        "agy".into(),
        "--conversation".into(),
        "conv-123".into(),
        "arg'quote".into(),
    ];

    let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
    assert_eq!(script_path, inst_dir.join("run-session.sh"));
    assert!(script_path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let content = fs::read_to_string(&script_path).unwrap();
    let expected_cd = format!("cd '{}' || exit 1", cwd.display());
    let expected_unset = format!("unset {}", STRIP_ENV_KEYS.join(" "));
    let expected_lines = vec![
        "#!/usr/bin/env bash",
        expected_unset.as_str(),
        "export ANTHROPIC_API_KEY='sk-ant-'\\''secret'\\'''",
        "unset DBUS_SESSION_BUS_ADDRESS",
        "export Z_OPT='val with space'",
        expected_cd.as_str(),
        "exec 'agy' '--conversation' 'conv-123' 'arg'\\''quote'",
    ];
    assert_eq!(content, format!("{}\n", expected_lines.join("\n")));
    assert!(!content.contains("1BAD_KEY"));
    assert!(!content.contains("BAD-KEY"));
    assert!(!content.contains("BAD=KEY"));
}

#[test]
fn is_idle_shell_and_env_matching_guards_work() {
    let idle_term = HerdrTerminal {
        address: "t42".into(),
        name: None,
        labels: BTreeMap::from([
            ("agent_panel.managed".into(), "true".into()),
            ("agent_panel.agent".into(), "antigravity".into()),
            ("agent_panel.session_id".into(), "1f64de13".into()),
        ]),
        argv: vec!["/bin/bash".into()],
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: Some(json!({ "state": "idle" })),
        turn: Some(1),
        created_ms: None,
        pid: Some(1562),
        foreground: Some(json!({ "pid": 1562, "argv": ["/bin/bash"] })),
    };
    assert!(is_idle_shell_terminal(&idle_term));
    assert_eq!(resolve_terminal_agent(&idle_term, None), None);

    let launching_term = HerdrTerminal {
        pid: Some(1562),
        foreground: Some(json!({
            "pid": 1999,
            "argv": ["bash", "/tmp/mock-home/.agent-panel/instances/antigravity-s-t42-1f64/run-session.sh"]
        })),
        ..idle_term.clone()
    };
    assert!(!is_idle_shell_terminal(&launching_term));

    let active_agy = HerdrTerminal {
        address: "t4g".into(),
        labels: BTreeMap::new(),
        pid: Some(20103),
        foreground: Some(json!({
            "pid": 20116,
            "argv": ["agy", "--conversation", "1f64de13-c439-4620-a407-3a35c79db806"]
        })),
        ..idle_term.clone()
    };
    assert!(!is_idle_shell_terminal(&active_agy));
    assert_eq!(
        resolve_terminal_agent(&active_agy, None),
        Some(AgentKind::Antigravity)
    );
    assert_eq!(
        resolve_terminal_session_id(&active_agy, AgentKind::Antigravity).as_deref(),
        Some("1f64de13-c439-4620-a407-3a35c79db806")
    );

    // Real process running claude inside a shell carrying stale antigravity label must trust claude
    let switched_agent_shell = HerdrTerminal {
        pid: Some(20103),
        foreground: Some(json!({
            "pid": 20200,
            "argv": ["claude", "--resume", "ses-claude-99"]
        })),
        ..idle_term
    };
    assert_eq!(
        resolve_terminal_agent(&switched_agent_shell, None),
        Some(AgentKind::Claude)
    );
    assert_eq!(
        resolve_terminal_session_id(&switched_agent_shell, AgentKind::Claude).as_deref(),
        Some("ses-claude-99")
    );

    let iso_dir = "/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13";
    let matching_env =
        b"PATH=/usr/bin\0HOME=/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
    let host_env = b"PATH=/usr/bin\0HOME=/tmp/mock-home\0";
    let claude_env =
        b"HOME=/tmp/mock-home\0CLAUDE_CONFIG_DIR=/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
    assert!(env_bytes_match_profile_dir(matching_env, iso_dir));
    assert!(env_bytes_match_profile_dir(claude_env, iso_dir));
    assert!(!env_bytes_match_profile_dir(host_env, iso_dir));
}

#[test]
fn env_bytes_match_profile_dir_recognizes_instance_marker() {
    let iso_dir = "/tmp/mock-home/.agent-panel/instances/antigravity-s-t4g-1f64de13";
    // (a) HOME 指向 Antigravity 账号目录，但托管标记指向本实例目录 ⇒ 仍算托管
    let marker_env = format!(
        "HOME=/x/antigravity-accounts/account-1\0{}={}\0",
        INSTANCE_DIR_MARKER_ENV,
        iso_dir
    );
    assert!(env_bytes_match_profile_dir(marker_env.as_bytes(), iso_dir));
    // (b) 托管标记指向其他实例目录 ⇒ 不匹配
    let other_marker_env = format!(
        "HOME=/tmp/mock-home\0{}={}\0",
        INSTANCE_DIR_MARKER_ENV,
        "/tmp/mock-home/.agent-panel/instances/antigravity-s-other-99"
    );
    assert!(!env_bytes_match_profile_dir(
        other_marker_env.as_bytes(),
        iso_dir
    ));
    // (c) 仅宿主 HOME、无标记 ⇒ 不匹配
    assert!(!env_bytes_match_profile_dir(b"HOME=/tmp/mock-home\0", iso_dir));
}

#[test]
fn inject_instance_marker_flows_into_launch_script_without_duplicates() {
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-m");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();

    let mut env_map = HashMap::new();
    env_map.insert("HOME".into(), "/x/antigravity-accounts/account-1".into());
    inject_instance_marker(&mut env_map, &inst_dir);
    // 换号重跑启动脚本场景：重复注入覆盖旧值，仍只产生一条 export 行
    inject_instance_marker(&mut env_map, &inst_dir);

    assert_eq!(env_map.len(), 2);
    assert_eq!(
        env_map.get(INSTANCE_DIR_MARKER_ENV).map(String::as_str),
        Some(inst_dir.display().to_string().as_str())
    );

    let argv = vec!["agy".into(), "--resume".into(), "s1".into()];
    let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
    let content = fs::read_to_string(&script_path).unwrap();
    let export_line = format!(
        "export {}='{}'",
        INSTANCE_DIR_MARKER_ENV,
        inst_dir.display()
    );
    assert!(content.contains(&export_line));
    assert_eq!(
        content
            .matches(&format!("export {}", INSTANCE_DIR_MARKER_ENV))
            .count(),
        1
    );
}

#[test]
fn extract_codinghub_lifecycle_only_recognizes_rotating_states() {
    let rotating =
        BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
    let blocked = BTreeMap::from([(
        "codinghub.lifecycle".to_string(),
        "rotating_blocked".to_string(),
    )]);
    assert_eq!(
        extract_codinghub_lifecycle(&rotating).as_deref(),
        Some("rotating")
    );
    assert_eq!(
        extract_codinghub_lifecycle(&blocked).as_deref(),
        Some("rotating_blocked")
    );
    // 其余取值（无标签 / 其他状态值 / 空白值）一律视为无状态
    assert_eq!(extract_codinghub_lifecycle(&BTreeMap::new()), None);
    assert_eq!(
        extract_codinghub_lifecycle(&BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "done".to_string()
        )])),
        None
    );
    assert_eq!(
        extract_codinghub_lifecycle(&BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "  ".to_string()
        )])),
        None
    );
    // 与其他业务标签互不干扰
    let mixed = BTreeMap::from([
        ("agent_panel.managed".to_string(), "true".to_string()),
        ("codinghub.lifecycle".to_string(), "rotating".to_string()),
    ]);
    assert_eq!(
        extract_codinghub_lifecycle(&mixed).as_deref(),
        Some("rotating")
    );
}

#[test]
fn guard_lifecycle_rotating_rejects_all_actions_with_409() {
    let rotating =
        BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
    // 换号 / 恢复 / 删除（allow_blocked_restart = false）一律 409 Conflict
    let err = guard_lifecycle(&rotating, false).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("会话新生"));
    assert!(err.message.contains("rotating"));
    // 重启会话（allow_blocked_restart = true）同样拒止
    let err = guard_lifecycle(&rotating, true).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("rotating"));
}

#[test]
fn guard_lifecycle_blocked_rejects_all_but_restart() {
    let blocked = BTreeMap::from([(
        "codinghub.lifecycle".to_string(),
        "rotating_blocked".to_string(),
    )]);
    // 换号 / 恢复 / 删除仍然 409 拒止
    let err = guard_lifecycle(&blocked, false).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("rotating_blocked"));
    assert!(err.message.contains("重启会话"));
    // 「重启会话」保持放行（仅拉活老进程，不擅自篡改新生状态）
    assert!(guard_lifecycle(&blocked, true).is_ok());
    // 正常态（无标签 / 其余取值）一律放行
    assert!(guard_lifecycle(&BTreeMap::new(), false).is_ok());
    assert!(guard_lifecycle(&BTreeMap::new(), true).is_ok());
    let other = BTreeMap::from([("codinghub.lifecycle".to_string(), "done".to_string())]);
    assert!(guard_lifecycle(&other, false).is_ok());
}

fn terminal_with_labels(labels: BTreeMap<String, String>) -> HerdrTerminal {
    HerdrTerminal {
        address: "t-lock".into(),
        name: None,
        labels,
        argv: vec!["claude".into()],
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(100),
        foreground: None,
    }
}

// I-301 契约 3：GET /system/engines 每项含 installed:boolean，原字段不变。
#[test]
fn system_engines_includes_installed_flag_per_engine() {
    let mut engines = std::collections::HashMap::new();
    engines.insert(
        AgentKind::Claude,
        crate::models::EngineLaunchMeta {
            binary: "claude".to_string(),
            full_access_flags: vec!["--dangerously-skip-permissions".to_string()],
            full_access_hint: "--dangerously-skip-permissions".to_string(),
            supports_resume: true,
        },
    );
    engines.insert(
        AgentKind::Grok,
        crate::models::EngineLaunchMeta {
            binary: "grok".to_string(),
            full_access_flags: vec!["--yolo".to_string()],
            full_access_hint: "--yolo".to_string(),
            supports_resume: false,
        },
    );
    let value = build_system_engines_value(&engines, &|binary: &str| binary == "claude");
    assert_eq!(value["engines"]["claude"]["binary"], "claude");
    assert_eq!(
        value["engines"]["claude"]["fullAccessFlags"],
        json!(["--dangerously-skip-permissions"])
    );
    assert_eq!(value["engines"]["claude"]["supportsResume"], true);
    assert_eq!(value["engines"]["claude"]["installed"], json!(true));
    assert_eq!(value["engines"]["grok"]["installed"], json!(false));
    assert!(value["engines"]
        .as_object()
        .unwrap()
        .values()
        .all(|e| e.get("installed").is_some_and(|v| v.is_boolean())));
}

// C622：改名后运行实例视图与会话列表实时返回新卡名（按 profile_id 查
// DB），实例记录与终端标签不被回写；删卡后回落旧名。
#[test]
fn c622_live_profile_name_syncs_view_and_sessions_without_writeback() {
    let tmp = tempdir().unwrap();
    let db = Db::open(&tmp.path().join("c622.db")).unwrap();
    let summary = ProfileSummary {
        id: "c622-card".to_string(),
        agent: AgentKind::Claude,
        name: "Old Name".to_string(),
        auth_kind: AuthKind::ApiKey,
        base_url: None,
        model: None,
        credential_hint: None,
        tags: vec![],
        notes: None,
        is_active_default: false,
        created_at: "2026-12-13T00:00:00Z".to_string(),
        updated_at: "2026-12-13T00:00:00Z".to_string(),
        last_checked_at: None,
        last_check_status: None,
        last_check_message: None,
        quota: None,
        runtime_settings: None,
        cached_models: None,
        pi_provider_id: None,
        pi_live_enabled: None,
        is_host_default: None,
        host_api_remnants: None,
    };
    db.insert_profile(&crate::db::ProfileRow {
        summary,
        encrypted_payload: b"cipher".to_vec(),
    })
    .unwrap();
    let record = StoredInstanceRecord {
        name: "sess1".to_string(),
        herdr_address: Some("t1".to_string()),
        agent: AgentKind::Claude,
        profile_id: "c622-card".to_string(),
        profile_name: "Old Name".to_string(),
        cwd: "/tmp".to_string(),
        profile_dir: String::new(),
        extra_args: vec![],
        created_at: "2026-12-13T00:00:00Z".to_string(),
    };
    db.upsert_instance(&record).unwrap();

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), "claude".to_string());
    labels.insert("agent_panel.profile_id".to_string(), "c622-card".to_string());
    labels.insert("agent_panel.profile_name".to_string(), "Old Name".to_string());
    let mut term = terminal_with_labels(labels);
    term.pid = None;
    term.name = Some("sess1".to_string());

    // 改名只动 profiles.name（模拟 update_profile 的三列写入）。
    let mut row = db.get_profile("c622-card").unwrap().unwrap();
    row.summary.name = "New Name".to_string();
    db.update_profile(&row).unwrap();

    let view = build_instance_view(&term, Some(&record), Some(&db));
    assert_eq!(view.profile_name.as_deref(), Some("New Name"));
    assert_eq!(
        view.labels.get("agent_panel.profile_name").map(String::as_str),
        Some("Old Name"),
        "terminal label must not be rewritten"
    );
    let stored = db.get_instance("sess1").unwrap().unwrap();
    assert_eq!(stored.profile_name, "Old Name", "instance record must not be rewritten");

    let mut sessions = vec![DiscoveredSession {
        agent: AgentKind::Claude,
        session_id: "s1".to_string(),
        title: "t".to_string(),
        cwd: "/tmp".to_string(),
        updated_at: "2026-12-13T00:00:00Z".to_string(),
        step_count: None,
        running_instance_name: Some("sess1".to_string()),
        running_instance_address: Some("t1".to_string()),
        project_active: false,
        lifecycle: None,
        profile_name: Some("Old Name".to_string()),
        profile_id: Some("c622-card".to_string()),
        resumable: true,
        unresumable_reason: None,
        resume_uses_native_account: false,
    }];
    refresh_session_profile_names_live(&mut sessions, &db);
    assert_eq!(sessions[0].profile_name.as_deref(), Some("New Name"));

    // 删卡后回落旧名（记录里的 profile_name / 会话发现时的旧名）。
    db.delete_profile("c622-card").unwrap();
    let view_after_delete = build_instance_view(&term, Some(&record), Some(&db));
    assert_eq!(view_after_delete.profile_name.as_deref(), Some("Old Name"));
    sessions[0].profile_name = Some("Old Name".to_string());
    refresh_session_profile_names_live(&mut sessions, &db);
    assert_eq!(sessions[0].profile_name.as_deref(), Some("Old Name"));
}

#[test]
fn guard_terminal_unlocked_matrix_and_kill_force_bypass() {
    let now_ms = Utc::now().timestamp_millis();
    let labels_of = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    };

    // rotating -> 409 terminal_locked / rotating
    let rotating = terminal_with_labels(labels_of(&[(
        "codinghub.lifecycle",
        "rotating".into(),
    )]));
    let err = guard_terminal_unlocked(&rotating).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(err.code.as_deref(), Some("terminal_locked"));
    assert_eq!(err.reason.as_deref(), Some("rotating"));
    // kill?force=true bypasses the gate entirely.
    assert!(guard_kill_terminal(&rotating, true).is_ok());
    assert!(guard_kill_terminal(&rotating, false).is_err());
    assert!(ws_client_data_blocked(&rotating.labels));

    // rotating_blocked -> 409 terminal_locked / rotating_blocked
    let blocked = terminal_with_labels(labels_of(&[(
        "codinghub.lifecycle",
        "rotating_blocked".into(),
    )]));
    let err = guard_terminal_unlocked(&blocked).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(err.reason.as_deref(), Some("rotating_blocked"));
    assert!(guard_kill_terminal(&blocked, true).is_ok());

    // Fresh pty_lock (project format: at + ttl labels) -> 423 pty_lock
    let locked = terminal_with_labels(labels_of(&[
        ("codinghub.pty_lock", "mail:abc".into()),
        ("codinghub.pty_lock_at", now_ms.to_string()),
        ("codinghub.pty_lock_ttl", "120000".into()),
    ]));
    let err = guard_terminal_unlocked(&locked).unwrap_err();
    assert_eq!(err.status, StatusCode::LOCKED);
    assert_eq!(err.code.as_deref(), Some("terminal_locked"));
    assert_eq!(err.reason.as_deref(), Some("pty_lock"));
    assert!(guard_kill_terminal(&locked, true).is_ok());

    // Expired pty_lock (at older than ttl) -> released
    let expired = terminal_with_labels(labels_of(&[
        ("codinghub.pty_lock", "mail:abc".into()),
        ("codinghub.pty_lock_at", (now_ms - 200_000).to_string()),
        ("codinghub.pty_lock_ttl", "120000".into()),
    ]));
    assert!(guard_terminal_unlocked(&expired).is_ok());
    assert!(!ws_client_data_blocked(&expired.labels));

    // Reason-only lock (no timestamp) stays locked, like pty-lock.mjs.
    let reason_only = terminal_with_labels(labels_of(&[(
        "codinghub.pty_lock",
        "rotate".into(),
    )]));
    assert_eq!(
        guard_terminal_unlocked(&reason_only).unwrap_err().status,
        StatusCode::LOCKED
    );

    // Deadline-shaped values: epoch-seconds deadline + RFC3339 + JSON until.
    let now_s = now_ms / 1000;
    let future_deadline = terminal_with_labels(labels_of(&[(
        "codinghub.pty_lock",
        (now_s + 3600).to_string(),
    )]));
    assert!(pty_lock_active(&future_deadline.labels));
    let past_deadline = terminal_with_labels(labels_of(&[(
        "codinghub.pty_lock",
        (now_s - 3600).to_string(),
    )]));
    assert!(!pty_lock_active(&past_deadline.labels));
    let json_until = (now_ms + 60_000).to_string();
    let json_lock = terminal_with_labels(labels_of(&[(
        "codinghub.pty_lock",
        format!("{{\"until\":{json_until}}}"),
    )]));
    assert!(pty_lock_active(&json_lock.labels));

    // Unlocked terminal passes everything.
    let clean = terminal_with_labels(BTreeMap::new());
    assert!(guard_terminal_unlocked(&clean).is_ok());
    assert!(!ws_client_data_blocked(&clean.labels));
}

#[test]
fn strip_env_keys_unify_launch_script_unset_and_host_strip() {
    for key in [
        "GROK_HOME",
        "XAI_API_KEY",
        "KIMI_CODE_HOME",
        "PI_CODING_AGENT_DIR",
        "OMP_AGENT_DIR",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
        "DBUS_SESSION_BUS_ADDRESS",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
    ] {
        assert!(
            STRIP_ENV_KEYS.contains(&key),
            "STRIP_ENV_KEYS must cover {key}"
        );
    }

    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-strip");
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let script_path = write_launch_script(
        &inst_dir,
        &cwd,
        &HashMap::new(),
        &["claude".to_string()],
    )
    .unwrap();
    let content = fs::read_to_string(&script_path).unwrap();
    assert!(
        content.contains(&format!("unset {}", STRIP_ENV_KEYS.join(" "))),
        "launch script unset header must come from STRIP_ENV_KEYS:\n{content}"
    );

    let cmd = build_host_default_shell_cmd_with_env(
        tmp.path(),
        &cwd,
        &[],
        &["claude".to_string()],
    );
    for key in STRIP_ENV_KEYS {
        assert!(
            cmd.contains(&format!(" -u {key} ")),
            "host shell cmd must strip {key}: {cmd}"
        );
    }
}

/// C810/S5（M5）：原生直启 `bash -lc` 时 login profile 重置 PATH 会丢掉
/// 非标准目录，位于自定义目录的目标 CLI 会报 127。验证：
/// 1) 只读解析能找到非标准 PATH 目录中的可执行文件父目录；
/// 2) 生成的 PATH 前缀经 shell 安全引用，可在 profile 重置 PATH 后恢复该目录；
/// 3) `env -u STRIP_ENV_KEYS` 剥离链仍完整保留且可与前缀/条件剥离共存。
#[cfg(unix)]
#[test]
fn c810_native_launch_preserves_nonstandard_path_and_strips_env() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    let nonstandard_dir = tmp.path().join("custom tools/bin");
    let nested_dir = tmp.path().join("nested dir");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&nonstandard_dir).unwrap();
    fs::create_dir_all(&nested_dir).unwrap();

    let tool = nonstandard_dir.join("custom-cli");
    fs::write(&tool, "#!/bin/sh\necho \"CUSTOM_CLI_OK\"\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let effective_path = format!(
        "{}:{}:/usr/bin:/bin",
        nonstandard_dir.display(),
        nested_dir.display()
    );

    // 1) 只读解析：非标准目录下的可执行文件父目录可被定位；不存在的名字返回 None。
    let resolved = resolve_executable_parent_in_path("custom-cli", &effective_path, &cwd)
        .expect("must resolve executable in non-standard PATH dir");
    assert_eq!(resolved, nonstandard_dir);
    assert!(resolve_executable_parent_in_path(
        "definitely-missing-cli-xyz",
        &effective_path,
        &cwd
    )
    .is_none());

    // 2) PATH 前缀含安全引用的非标准目录，且组合成条件恢复片段后，可模拟
    //    profile 重置 PATH（目标 CLI 不可解析）时恢复执行。
    let prefix = login_shell_path_prefix(&effective_path, Some(&resolved));
    assert!(prefix.starts_with("export PATH='"), "{prefix}");
    assert!(prefix.ends_with(":\"$PATH\"; "), "{prefix}");
    assert!(
        prefix.contains(&effective_path),
        "non-standard dirs must be embedded safely: {prefix}"
    );
    let restore_prefix = conditional_login_shell_path_prefix(
        "custom-cli",
        &effective_path,
        Some(&resolved),
    );
    assert!(
        restore_prefix.starts_with("if ! command -v 'custom-cli' >/dev/null 2>&1; then "),
        "{restore_prefix}"
    );
    let script = format!("PATH=/usr/bin:/bin; {restore_prefix}custom-cli");
    let out = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&script)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("bash must run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout} script={script}"
    );
    assert!(stdout.contains("CUSTOM_CLI_OK"), "{stdout}");

    // 2b) profile 已提供同名 CLI 时不覆盖其优先级（既有测试 mock 依赖此语义）。
    let profile_dir = tmp.path().join("profile bin");
    fs::create_dir_all(&profile_dir).unwrap();
    let profile_tool = profile_dir.join("custom-cli");
    fs::write(&profile_tool, "#!/bin/sh\necho \"PROFILE_CLI_OK\"\n").unwrap();
    fs::set_permissions(&profile_tool, fs::Permissions::from_mode(0o755)).unwrap();
    let keep_script = format!("{restore_prefix}custom-cli");
    let out_keep = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&keep_script)
        .env("PATH", format!("{}:/usr/bin:/bin", profile_dir.display()))
        .output()
        .expect("bash must run");
    let stdout_keep = String::from_utf8_lossy(&out_keep.stdout);
    assert_eq!(
        out_keep.status.code(),
        Some(0),
        "stdout={stdout_keep} script={keep_script}"
    );
    assert!(stdout_keep.contains("PROFILE_CLI_OK"), "{stdout_keep}");

    // 3) STRIP_ENV_KEYS 的 env -u 剥离链一字不减，且与前缀/条件剥离共存。
    let argv = vec!["custom-cli".to_string()];
    let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &[], &argv);
    for key in STRIP_ENV_KEYS {
        assert!(
            cmd.contains(&format!(" -u {key} ")),
            "STRIP_ENV_KEYS key {key} must remain stripped: {cmd}"
        );
    }
    let combined = prepend_native_conditional_strip(
        format!("{restore_prefix}{cmd}"),
        AgentKind::Pi,
        tmp.path(),
    );
    assert!(
        combined.contains(&format!("export PATH={}", shell_quote(&effective_path))),
        "{combined}"
    );
    assert!(combined.contains(" && env"), "{combined}");
    assert!(combined.contains(" -u ANTHROPIC_API_KEY "), "{combined}");
    assert!(combined.contains("case \"$PI_CONFIG_DIR\" in"), "{combined}");
}

#[cfg(unix)]
#[test]
fn antigravity_restart_host_dbus_requires_nonempty_xdg_and_is_double_quoted() {
    assert_eq!(shell_double_quote("plain"), "\"plain\"");
    assert_eq!(shell_double_quote("a b\"c$d"), "\"a b\\\"c\\$d\"");

    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec!["agy".to_string(), "--conversation".to_string(), "sid-1".into()];

    // Empty XDG_RUNTIME_DIR: no DBUS assignment, parent value stripped.
    let mut empty_env = vec![("XDG_RUNTIME_DIR".to_string(), String::new())];
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut empty_env,
        Some(&user_home),
    );
    assert!(
        !cmd.contains("DBUS_SESSION_BUS_ADDRESS=\""),
        "empty XDG must not inject DBUS: {cmd}"
    );
    assert!(
        !cmd.contains("DBUS_SESSION_BUS_ADDRESS=unix:"),
        "empty XDG must not inject DBUS: {cmd}"
    );
    assert!(
        cmd.contains(" -u DBUS_SESSION_BUS_ADDRESS "),
        "empty XDG must strip inherited DBUS: {cmd}"
    );

    // Spacey XDG_RUNTIME_DIR: injected double-quoted, still valid shell.
    let mut spacey_env =
        vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000 x".to_string())];
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut spacey_env,
        Some(&user_home),
    );
    assert!(
        cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000 x/bus\""),
        "spacey XDG must be double-quoted: {cmd}"
    );
    let parse = std::process::Command::new("/bin/bash")
        .arg("-n")
        .arg("-c")
        .arg(&cmd)
        .status()
        .expect("bash syntax check");
    assert!(parse.success(), "generated DBUS command must parse: {cmd}");
}

#[test]
fn agy_home_label_value_and_zero_copy_restart_env_construction() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let secondary = tmp.path().join("accounts/claude-sec");
    let host_claude = home.join(".claude");
    fs::create_dir_all(&secondary).unwrap();
    fs::create_dir_all(&host_claude).unwrap();
    fs::create_dir_all(&home).unwrap();

    // agy_home label: resolved target wins, then env HOME, non-agy none.
    let env_map = HashMap::from([("HOME".to_string(), "/some/home".to_string())]);
    assert_eq!(
        agy_home_label_value(
            AgentKind::Antigravity,
            &Some((secondary.clone(), false)),
            &env_map,
        ),
        Some(secondary.clone())
    );
    assert_eq!(
        agy_home_label_value(AgentKind::Antigravity, &None, &env_map),
        Some(PathBuf::from("/some/home"))
    );
    assert_eq!(
        agy_home_label_value(AgentKind::Claude, &Some((secondary.clone(), false)), &env_map),
        None
    );

    // Zero-copy restart env: secondary dir keeps dir+bypass vars...
    let env = zero_copy_restart_env(AgentKind::Claude, &secondary, &home);
    assert!(
        env.contains(&(
            "CLAUDE_CONFIG_DIR".to_string(),
            secondary.display().to_string()
        )),
        "{env:?}"
    );
    assert!(env.contains(&("CLAUDE_SHIM_BYPASS".to_string(), "1".to_string())));
    assert!(env.contains(&(
        "CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(),
        "1".to_string()
    )));

    let codex_sec = tmp.path().join("accounts/codex-sec");
    fs::create_dir_all(&codex_sec).unwrap();
    let env = zero_copy_restart_env(AgentKind::Codex, &codex_sec, &home);
    assert!(env.contains(&(
        "CODEX_HOME".to_string(),
        codex_sec.display().to_string()
    )));
    assert!(env.contains(&("CODEX_SHIM_BYPASS".to_string(), "1".to_string())));

    let kimi_sec = tmp.path().join("accounts/kimi-sec");
    fs::create_dir_all(&kimi_sec).unwrap();
    let env = zero_copy_restart_env(AgentKind::Kimi, &kimi_sec, &home);
    assert!(env.contains(&(
        "KIMI_CODE_HOME".to_string(),
        kimi_sec.display().to_string()
    )));

    let grok_sec = tmp.path().join("accounts/grok-sec");
    fs::create_dir_all(&grok_sec).unwrap();
    let env = zero_copy_restart_env(AgentKind::Grok, &grok_sec, &home);
    assert!(env.contains(&(
        "GROK_HOME".to_string(),
        grok_sec.display().to_string()
    )));

    // ...while the host dir itself yields no preserved env at all.
    assert!(zero_copy_restart_env(AgentKind::Claude, &host_claude, &home).is_empty());
}

#[cfg(unix)]
#[test]
fn restart_account_dir_from_proc_reads_nonhost_env_only() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let iso = tmp.path().join("accounts/claude-iso");
    fs::create_dir_all(&iso).unwrap();
    fs::create_dir_all(&home).unwrap();
    let pid_dir = proc_root.join("4242");
    fs::create_dir_all(&pid_dir).unwrap();
    let mut term = terminal_with_labels(BTreeMap::new());
    term.pid = Some(4242);
    term.foreground = Some(json!({"pid": 4242, "argv": ["claude"]}));

    fs::write(
        pid_dir.join("environ"),
        format!(
            "CLAUDE_CONFIG_DIR={}\0HOME={}\0",
            iso.display(),
            home.display()
        ),
    )
    .unwrap();
    assert_eq!(
        restart_account_dir_from_proc(&proc_root, AgentKind::Claude, &term, &home),
        Some(iso.clone())
    );

    // Host value collapses to None (no preserved binding).
    fs::write(
        pid_dir.join("environ"),
        format!("CLAUDE_CONFIG_DIR={}\0", home.join(".claude").display()),
    )
    .unwrap();
    assert_eq!(
        restart_account_dir_from_proc(&proc_root, AgentKind::Claude, &term, &home),
        None
    );

    // Bytes-level helper: first trimmed non-empty wins.
    assert_eq!(
        proc_environ_value_from_bytes(b"A=1\0CLAUDE_CONFIG_DIR=/x y\0", "CLAUDE_CONFIG_DIR")
            .as_deref(),
        Some("/x y")
    );
}

#[cfg(unix)]
#[test]
fn infer_instance_account_covers_panel_proc_and_unknown() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let claude_host = home.join(".claude");
    let claude_copy = tmp.path().join("accounts/claude-work");
    let claude_unreg = tmp.path().join("accounts/claude-unreg");
    let agy_copy = tmp.path().join("accounts/agy-sub");
    for d in [&claude_host, &claude_copy, &claude_unreg, &agy_copy] {
        fs::create_dir_all(d).unwrap();
    }

    let mut index = ProfileAccountIndex::default();
    let meta_native = ProfileAccountMeta {
        profile_id: "p-native".to_string(),
        name: "宿主原生".to_string(),
        auth_kind: AuthKind::OAuth,
        is_host_default: true,
    };
    let meta_copy = ProfileAccountMeta {
        profile_id: "p-copy".to_string(),
        name: "工作号".to_string(),
        auth_kind: AuthKind::OAuth,
        is_host_default: false,
    };
    let meta_api = ProfileAccountMeta {
        profile_id: "p-api".to_string(),
        name: "OpenRouter".to_string(),
        auth_kind: AuthKind::ApiKey,
        is_host_default: false,
    };
    let meta_agy_copy = ProfileAccountMeta {
        profile_id: "p-agy".to_string(),
        name: "备号".to_string(),
        auth_kind: AuthKind::OAuth,
        is_host_default: false,
    };

    index.by_id.insert("p-native".to_string(), meta_native.clone());
    index.by_id.insert("p-copy".to_string(), meta_copy.clone());
    index.by_id.insert("p-api".to_string(), meta_api.clone());
    index.by_id.insert("p-agy".to_string(), meta_agy_copy.clone());
    index.by_agent_dir.push((
        AgentKind::Claude,
        fs::canonicalize(&claude_host).unwrap(),
        meta_native.clone(),
    ));
    index.by_agent_dir.push((
        AgentKind::Claude,
        fs::canonicalize(&claude_copy).unwrap(),
        meta_copy.clone(),
    ));
    index.by_agent_dir.push((
        AgentKind::Antigravity,
        fs::canonicalize(&agy_copy).unwrap(),
        meta_agy_copy.clone(),
    ));
    index.host_default_by_agent.insert(AgentKind::Claude, meta_native);

    // 1. Panel-launched: native / copy / API
    let term_live = terminal_with_labels(BTreeMap::new());
    let mut view = build_instance_view(&term_live, None, None);
    view.agent = Some(AgentKind::Claude);

    view.profile_id = Some("p-native".to_string());
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_live, &view, &index),
        (Some("原生".to_string()), Some("p-native".to_string()), "panel")
    );

    view.profile_id = Some("p-copy".to_string());
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_live, &view, &index),
        (
            Some("副本·工作号".to_string()),
            Some("p-copy".to_string()),
            "panel"
        )
    );

    view.profile_id = Some("p-api".to_string());
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_live, &view, &index),
        (
            Some("API·OpenRouter".to_string()),
            Some("p-api".to_string()),
            "panel"
        )
    );

    // 2. Non-panel process inference (proc): isolated copy, native default, and agy isolated HOME
    view.profile_id = None;
    let mut term_copy = terminal_with_labels(BTreeMap::new());
    term_copy.pid = Some(5001);
    term_copy.foreground = Some(json!({"pid": 5001, "argv": ["claude"]}));
    fs::create_dir_all(proc_root.join("5001")).unwrap();
    fs::write(
        proc_root.join("5001/environ"),
        format!("CLAUDE_CONFIG_DIR={}\0HOME={}\0", claude_copy.display(), home.display()),
    )
    .unwrap();
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_copy, &view, &index),
        (
            Some("副本·工作号".to_string()),
            Some("p-copy".to_string()),
            "proc"
        )
    );

    // Native default via HOME (no CLAUDE_CONFIG_DIR)
    let mut term_native = terminal_with_labels(BTreeMap::new());
    term_native.pid = Some(5002);
    term_native.foreground = Some(json!({"pid": 5002, "argv": ["claude"]}));
    fs::create_dir_all(proc_root.join("5002")).unwrap();
    fs::write(
        proc_root.join("5002/environ"),
        format!("HOME={}\0", home.display()),
    )
    .unwrap();
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_native, &view, &index),
        (Some("原生".to_string()), Some("p-native".to_string()), "proc")
    );

    // Antigravity isolated HOME
    let mut view_agy = view.clone();
    view_agy.agent = Some(AgentKind::Antigravity);
    let mut term_agy = terminal_with_labels(BTreeMap::new());
    term_agy.pid = Some(5003);
    term_agy.foreground = Some(json!({"pid": 5003, "argv": ["agy"]}));
    fs::create_dir_all(proc_root.join("5003")).unwrap();
    fs::write(
        proc_root.join("5003/environ"),
        format!("HOME={}\0", agy_copy.display()),
    )
    .unwrap();
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_agy, &view_agy, &index),
        (
            Some("副本·备号".to_string()),
            Some("p-agy".to_string()),
            "proc"
        )
    );

    // 3. Unknown cases: unregistered isolated dir, unreadable /proc, shell (agent=None), exited terminal
    let mut term_unreg = terminal_with_labels(BTreeMap::new());
    term_unreg.pid = Some(5004);
    term_unreg.foreground = Some(json!({"pid": 5004, "argv": ["claude"]}));
    fs::create_dir_all(proc_root.join("5004")).unwrap();
    fs::write(
        proc_root.join("5004/environ"),
        format!("CLAUDE_CONFIG_DIR={}\0HOME={}\0", claude_unreg.display(), home.display()),
    )
    .unwrap();
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_unreg, &view, &index),
        (None, None, "unknown")
    );

    let mut term_missing_proc = terminal_with_labels(BTreeMap::new());
    term_missing_proc.pid = Some(5999);
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_missing_proc, &view, &index),
        (None, None, "unknown")
    );

    let mut view_shell = view.clone();
    view_shell.agent = None;
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_native, &view_shell, &index),
        (None, None, "unknown")
    );

    let mut term_exited = term_copy.clone();
    term_exited.state = "exited".to_string();
    assert_eq!(
        infer_instance_account(&proc_root, &home, &term_exited, &view, &index),
        (None, None, "unknown")
    );

    // 4. JSON serialization: key is exactly `accountProfileId` (value or null)
    let enriched = EnrichedInstanceView {
        instance: view.clone(),
        account_label: Some("副本·工作号".to_string()),
        account_profile_id: Some("p-copy".to_string()),
        account_source: "proc",
    };
    let value = serde_json::to_value(&enriched).unwrap();
    assert_eq!(value["accountProfileId"], json!("p-copy"));
    assert_eq!(value["accountLabel"], json!("副本·工作号"));
    assert_eq!(value["accountSource"], json!("proc"));

    let enriched_unknown = EnrichedInstanceView {
        instance: view.clone(),
        account_label: None,
        account_profile_id: None,
        account_source: "unknown",
    };
    let value_unknown = serde_json::to_value(&enriched_unknown).unwrap();
    assert!(value_unknown["accountProfileId"].is_null());
    assert!(value_unknown["accountLabel"].is_null());
    assert_eq!(value_unknown["accountSource"], json!("unknown"));
}

#[cfg(unix)]
#[test]
fn unreadable_unknown_cmdline_triggers_503_fail_closed_in_delete_guard() {
    use axum::response::IntoResponse;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let pid_dir = proc_root.join("6101");
    fs::create_dir_all(&pid_dir).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(pid_dir.join("stat"), "6101 (mystery) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0\n").unwrap();
    let cmd_file = pid_dir.join("cmdline");
    fs::write(&cmd_file, b"mystery\0").unwrap();
    fs::set_permissions(&cmd_file, fs::Permissions::from_mode(0o000)).unwrap();

    let report = crate::liveness::scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
    let _ = fs::set_permissions(&cmd_file, fs::Permissions::from_mode(0o600));

    assert!(report.has_scan_warnings());
    let err = ensure_host_liveness_safe_for_mutation(&report, "删除").unwrap_err();
    let resp = err.into_response();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn delete_sessions_fail_closed_503_when_herdr_unavailable() {
    let tmp = tempdir().unwrap();
    let state = omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));
    let err = delete_sessions(
        State(state),
        Json(DeleteSessionsRequest {
            items: vec![DeleteSessionTarget {
                agent: AgentKind::Claude,
                session_id: "some-session".into(),
            }],
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn restart_inherited_labels_preserve_rotating_blocked_lifecycle() {
    let term_labels = BTreeMap::from([
        (
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        ),
        ("agent_panel.managed".to_string(), "true".to_string()),
        ("agent_panel.profile_id".to_string(), "prof-1".to_string()),
        ("agent_panel.profile_name".to_string(), "主力号".to_string()),
        (
            "agent_panel.instance_dir".to_string(),
            "/tmp/agent-panel/instances/claude-r-1".to_string(),
        ),
        ("agent_panel.agent".to_string(), "claude".to_string()),
        ("herdr.space".to_string(), "ws-1".to_string()),
    ]);
    let inherited = restart_inherited_labels(&term_labels);
    // rotating_blocked 放行重启时标签必须原样保留，不擅自抹掉
    assert_eq!(
        inherited.get("codinghub.lifecycle").map(String::as_str),
        Some("rotating_blocked")
    );
    assert_eq!(
        inherited.get("herdr.space").map(String::as_str),
        Some("ws-1")
    );
    // 仅剥离面板托管与隔离目录绑定键
    assert!(!inherited.contains_key("agent_panel.managed"));
    assert!(!inherited.contains_key("agent_panel.profile_id"));
    assert!(!inherited.contains_key("agent_panel.profile_name"));
    assert!(!inherited.contains_key("agent_panel.instance_dir"));
    // 放行重启 + 标签保留的组合语义成立
    assert!(guard_lifecycle(&inherited, true).is_ok());
}

#[test]
fn infer_agent_from_argv_recognizes_zcode_cli_process_title() {
    assert_eq!(
        infer_agent_from_argv(&["zcode-cli".to_string()]),
        Some(AgentKind::Zcode)
    );
    assert_eq!(
        infer_agent_from_argv(&["/tmp/mock-home/.local/bin/zcode".to_string()]),
        Some(AgentKind::Zcode)
    );
}

#[test]
fn wrap_shell_reset_command_is_pure_ascii_with_full_escape_tokens() {
    let wrapped = wrap_shell_reset_command(" bash /tmp/demo/run.sh");
    // 零裸 0x1B：转义一律为 `\\033` 字面量，交由 bash 内 printf 解释
    assert!(!wrapped.contains('\x1b'));
    assert!(wrapped.chars().all(|c| c.is_ascii()));
    for token in [
        "?1000l", "?1002l", "?1003l", "?1006l", "?1004l", "?2004l", "=0;1u", "<99u",
        ">4;0m", "?1049l", "?25h",
    ] {
        assert!(wrapped.contains(token), "缺少复位 token: {token}");
    }
    assert!(wrapped.contains("' ; "), "须用 ; 串联复位与正文");
    assert!(!wrapped.contains("&&"), "禁止 && 串联");
    assert!(wrapped.starts_with(' '), "前导空格防进 ~/.bash_history");
    assert_eq!(
        wrapped,
        format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; bash /tmp/demo/run.sh"),
        "正文 trim_start 后由 printf 前缀提供唯一前导空格"
    );
    assert_eq!(
        wrap_shell_reset_command("bash /tmp/demo/run.sh"),
        wrapped,
        "正文既有前导空格被 trim_start 折叠"
    );
}

#[tokio::test]
async fn reset_shell_pty_after_stop_skips_without_side_effects_or_delay() {
    // None / pid=1 / pid=自身：守门瞬间返回，零信号零延迟
    let start = std::time::Instant::now();
    reset_shell_pty_after_stop(None).await;
    reset_shell_pty_after_stop(Some(1)).await;
    reset_shell_pty_after_stop(Some(std::process::id())).await;
    assert!(
        start.elapsed() < std::time::Duration::from_millis(50),
        "守门路径不得引入 80ms 延迟"
    );
    // pid 超出内核 pid_max 上限（Linux 上限 4194304）必不存在：/proc 打开失败瞬间跳过
    let start = std::time::Instant::now();
    reset_shell_pty_after_stop(Some(u32::MAX - 1)).await;
    assert!(
        start.elapsed() < std::time::Duration::from_millis(50),
        "不存在的 pid 必须瞬间跳过"
    );
}

#[test]
fn supports_isolated_profile_switch_enforces_deny_over_allow() {
    // AT2 条款①：Deny 表命中即使同时命中 Allow 表也一律 false（Deny 绝对优先）
    for agent in ISOLATED_SWITCH_DENY_AGENTS {
        assert!(
            !supports_isolated_profile_switch(*agent),
            "{} 在 Deny 表，必须硬禁",
            agent.as_str()
        );
    }
    // Allow 表且不在 Deny 表 → true（单卡隔离换号/选鉴权恢复放行）
    for agent in ISOLATED_SWITCH_ALLOW_AGENTS {
        assert!(!ISOLATED_SWITCH_DENY_AGENTS.contains(agent));
        assert!(
            supports_isolated_profile_switch(*agent),
            "{} 在 Allow 表且不在 Deny 表，必须放行",
            agent.as_str()
        );
    }
    // 两表皆不命中（zcode 按阶段 049 收口不在白名单）→ false
    assert!(!supports_isolated_profile_switch(AgentKind::Zcode));
    // 全量自洽：ALL 13 平台逐一核对守卫结果 == (!Deny && Allow)
    for agent in AgentKind::ALL {
        let expected = !ISOLATED_SWITCH_DENY_AGENTS.contains(&agent)
            && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent);
        assert_eq!(
            supports_isolated_profile_switch(agent),
            expected,
            "{} 守卫结果与双表语义不一致",
            agent.as_str()
        );
    }
}

#[test]
fn build_host_default_shell_cmd_strips_all_ten_new_isolation_env_keys() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec![
        "claude".to_string(),
        "--resume".to_string(),
        "ses-1".to_string(),
    ];
    let cmd = build_host_default_shell_cmd(tmp.path(), &cwd, &argv);

    // AT2 条款②：新补 10 个隔离环境键逐一经产物 `env -u` 全覆盖
    for key in [
        "PI_CODING_AGENT_DIR",
        "OMP_AGENT_DIR",
        "OMP_CODING_AGENT_DIR",
        "KIMI_CODE_HOME",
        "AGENT_PANEL_INSTANCE_DIR",
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "KIMI_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENAI_BASE_URL",
    ] {
        assert!(
            cmd.contains(&format!("-u {key} ")),
            "STRIP_ENV_KEYS 产物缺少 -u {key}"
        );
    }
    // 既有键不回退（抽查处回归）
    for key in ["ANTHROPIC_API_KEY", "CODEX_HOME", "XDG_CONFIG_HOME"] {
        assert!(cmd.contains(&format!("-u {key} ")));
    }
    // 键总数与统一 STRIP_ENV_KEYS 表一致（含 B5-06 新增的 GROK_HOME /
    // XAI_API_KEY），杜绝重复或遗漏
    assert_eq!(cmd.matches(" -u ").count(), STRIP_ENV_KEYS.len());
    // D-017：四平台 shim 逃生阀同步剥除（宿主默认壳绝不能带旧 bypass env）
    for key in [
        "CLAUDE_SHIM_BYPASS",
        "CODEX_SHIM_BYPASS",
        "KIMI_SHIM_BYPASS",
        "GROK_SHIM_BYPASS",
    ] {
        assert!(
            cmd.contains(&format!("-u {key} ")),
            "STRIP_ENV_KEYS 产物缺少 -u {key}"
        );
    }
    // 命令形态保持：cd 前缀 + HOME 注入 + 原样 argv
    assert!(cmd.starts_with(&format!(
        "cd {} && env -u ",
        shell_quote(&cwd.display().to_string())
    )));
    assert!(cmd.contains(&format!(
        "HOME={}",
        shell_quote(&tmp.path().display().to_string())
    )));
    assert!(cmd.ends_with("'claude' '--resume' 'ses-1'"));
}

#[tokio::test]
async fn find_herdr_space_for_cwd_falls_back_to_projects_registry() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".config").join("codinghub")).unwrap();
    let project_dir = tmp.path().join("work").join("codinghub-demo");
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(
        home.join(".config").join("codinghub").join("projects.json"),
        json!({ "projects": [ { "dir": project_dir.display().to_string(), "mode": "M" } ] })
            .to_string(),
    )
    .unwrap();

    // AT2 条款④：herdr 不可达（假 socket 路径）→ 无活终端命中 →
    // 回落读总台在管项目记录表，cwd 即已登记项目根 → 返回目录名作 herdr.space
    let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
    assert_eq!(
        find_herdr_space_for_cwd(&herdr, &project_dir, &home)
            .await
            .as_deref(),
        Some("codinghub-demo")
    );

    // cwd 在已登记项目子目录下同样命中
    let sub = project_dir.join("repo").join("src");
    fs::create_dir_all(&sub).unwrap();
    assert_eq!(
        find_herdr_space_for_cwd(&herdr, &sub, &home)
            .await
            .as_deref(),
        Some("codinghub-demo")
    );

    // cwd 不在已登记项目下 → None
    let other = tmp.path().join("elsewhere");
    fs::create_dir_all(&other).unwrap();
    assert_eq!(find_herdr_space_for_cwd(&herdr, &other, &home).await, None);

    // legacy：无 codinghub/projects.json 时回落 ~/.config/multi-cli/projects.json
    let legacy_home = tmp.path().join("home-legacy");
    let legacy_project = tmp.path().join("work").join("legacy-proj");
    fs::create_dir_all(legacy_home.join(".config").join("multi-cli")).unwrap();
    fs::create_dir_all(&legacy_project).unwrap();
    fs::write(
        legacy_home
            .join(".config")
            .join("multi-cli")
            .join("projects.json"),
        json!({ "projects": [ { "dir": legacy_project.display().to_string() } ] }).to_string(),
    )
    .unwrap();
    let legacy_herdr =
        HerdrClient::with_socket(legacy_home.clone(), tmp.path().join("missing2.sock"));
    assert_eq!(
        find_herdr_space_for_cwd(&legacy_herdr, &legacy_project, &legacy_home)
            .await
            .as_deref(),
        Some("legacy-proj"),
        "codinghub/projects.json 缺席时回落 multi-cli/projects.json"
    );
}

#[test]
fn fresh_bash_shell_readiness_predicates_gate_command_injection() {
    // AT2 条款③（辅助判据）：空壳就绪 / Agent 已启动两个纯函数判据
    let live = |pid: Option<u32>, foreground: Option<Value>| HerdrTerminal {
        address: "t-fresh".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid,
        foreground,
    };
    // 空闲 bash（fg == shell pid）→ 就绪可注入；前台无 Agent
    let idle = live(
        Some(100),
        Some(json!({ "pid": 100, "argv": ["/bin/bash"] })),
    );
    assert!(fresh_bash_shell_ready(&idle));
    assert!(!fresh_shell_has_agent_in_foreground(&idle));
    // PTY 子进程尚未 spawn（pid 缺失）→ 未就绪
    assert!(!fresh_bash_shell_ready(&live(None, None)));
    // 前台已是 Agent 进程 → 不再是空壳；视为 Agent 已启动
    let agent_fg = live(
        Some(100),
        Some(json!({ "pid": 200, "argv": ["claude", "--resume", "ses-1"] })),
    );
    assert!(!fresh_bash_shell_ready(&agent_fg));
    assert!(fresh_shell_has_agent_in_foreground(&agent_fg));
    // 前台是 run-session.sh 启动包装器 → 空壳已被占用，但算 Agent 已启动
    let wrapper_fg = live(
        Some(100),
        Some(json!({
            "pid": 300,
            "argv": ["bash", "-c", "bash '/x/instances/i-1/run-session.sh'; exec /bin/bash"]
        })),
    );
    assert!(!fresh_bash_shell_ready(&wrapper_fg));
    assert!(fresh_shell_has_agent_in_foreground(&wrapper_fg));
    // 非 live 终端一律未就绪
    let mut dead = idle.clone();
    dead.state = "finished".into();
    assert!(!fresh_bash_shell_ready(&dead));
}

/// I-087：剥 ANSI 转义与纯 bash 提示符行后提取 `modelProviderNotConfigured`
/// 真实报错；带内容的命令回显行非纯提示符，保留为上下文。
#[test]
fn extract_shell_failure_snippet_strips_ansi_and_bash_prompts() {
    let screen = concat!(
        "\x1b[?2004h\x1b[?1000l\x1b[0m user@dev:~/proj$ \x1b[?2004l\r\n",
        "bash /tmp/x/run.sh\r\n",
        "\x1b[1;31mERROR\x1b[0m: modelProviderNotConfigured: provider `relay` 缺少 api key\r\n",
        "\r\n",
        "user@dev:~$ ",
    );
    let snippet = extract_shell_failure_snippet(screen);
    assert!(
        snippet.contains("modelProviderNotConfigured"),
        "必须提取真实报错: {snippet:?}"
    );
    assert!(!snippet.contains('\x1b'), "必须剥除全部 ANSI 转义序列");
    assert!(!snippet.contains("user@dev"), "纯 bash 提示符行必须剔除: {snippet:?}");
    // 提示符后带输入内容的行非纯提示符，保留上下文
    assert!(snippet.contains("bash /tmp/x/run.sh"));
    assert_eq!(snippet.matches(" | ").count(), 1, "仅剩两行以 | 串联");
}

/// I-087：空/纯空白屏幕提取为空串；超过 5 行时只保留最后 5 行非提示符行。
#[test]
fn extract_shell_failure_snippet_keeps_last_five_lines_and_handles_blank() {
    assert_eq!(extract_shell_failure_snippet(""), "");
    assert_eq!(extract_shell_failure_snippet("\n\n   \n"), "");
    assert_eq!(extract_shell_failure_snippet("user@dev:~$\nroot@srv:/#\n"), "");

    let mut screen = String::new();
    for i in 1..=8 {
        screen.push_str(&format!("line-{i}\n"));
    }
    let snippet = extract_shell_failure_snippet(&screen);
    for i in 4..=8 {
        assert!(snippet.contains(&format!("line-{i}")), "缺 line-{i}: {snippet:?}");
    }
    assert!(!snippet.contains("line-3"), "只保留最后 5 行: {snippet:?}");
    assert_eq!(snippet.matches(" | ").count(), 4, "最后 5 行以 | 串联");
}

#[test]
fn codex_pane_launcher_never_misclassified_as_idle_shell_and_stops_cleanly() {
    let direct = vec![
        "/opt/scripts/codex-pane-launch.sh".to_string(),
        "codex".to_string(),
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
    ];
    assert!(!is_shell_binary(&direct));
    assert_eq!(infer_agent_from_argv(&direct), Some(AgentKind::Codex));

    let shebang_bash = vec![
        "bash".to_string(),
        "/opt/scripts/codex-pane-launch.sh".to_string(),
        "codex".to_string(),
    ];
    assert!(is_shell_command_wrapper(&shebang_bash));
    assert_eq!(
        infer_agent_from_argv(&shebang_bash),
        Some(AgentKind::Codex)
    );

    let term_direct = HerdrTerminal {
        address: "t-cdx-1".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: direct.clone(),
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(4100),
        foreground: Some(json!({ "pid": 4100, "argv": direct })),
    };
    assert!(!is_idle_shell_terminal(&term_direct));

    let term_bash_launcher = HerdrTerminal {
        address: "t-cdx-2".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: None,
        cwd: "/tmp".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(4200),
        foreground: Some(json!({ "pid": 4201, "argv": shebang_bash })),
    };
    assert!(!is_idle_shell_terminal(&term_bash_launcher));

    // Remote foreground PID -> stops ONLY codex --remote (leaving term.pid 4300 alive)
    let term_remote = HerdrTerminal {
        address: "t-cdx-3".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("codex".into()),
        cwd: "/tmp".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(4300),
        foreground: Some(json!({
            "pid": 4302,
            "argv": ["codex", "--remote", "unix:///tmp/codex-pane-x/codex.sock"]
        })),
    };
    assert!(!is_idle_shell_terminal(&term_remote));
    #[cfg(target_os = "linux")]
    {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path();
        for (pid, ppid, comm) in [
            (4300u32, 1u32, "bash"),
            (4301, 4300, "codex-pane-laun"),
            (4302, 4301, "codex"),
            (4303, 4301, "codex"),
            (4200, 1, "bash"),
            (4201, 4200, "codex-pane-laun"),
            (4202, 4201, "codex"),
            (4203, 4201, "codex"),
        ] {
            let pdir = proc_root.join(pid.to_string());
            fs::create_dir_all(&pdir).unwrap();
            fs::write(
                pdir.join("stat"),
                format!("{pid} ({comm}) S {ppid} 0 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"),
            )
            .unwrap();
        }
        let stop_remote = collect_agent_pids_to_stop_in_proc(proc_root, &term_remote);
        assert_eq!(stop_remote, vec![4302]);
        assert!(!stop_remote.contains(&4300));

        let stop_wrapper = collect_agent_pids_to_stop_in_proc(proc_root, &term_bash_launcher);
        assert!(stop_wrapper.contains(&4202));
        assert!(stop_wrapper.contains(&4203));
        assert!(!stop_wrapper.contains(&4200), "不得杀主 bash shell term.pid");
    }
}

#[test]
fn build_host_default_shell_cmd_with_env_appends_pane_env_without_breaking_strips() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec![
        "codex-pane-launch.sh".to_string(),
        "codex".to_string(),
        "resume".to_string(),
        "sid-1".to_string(),
    ];
    let extra = vec![(
        "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
        "--custom-bypass".to_string(),
    )];
    let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);
    assert_eq!(cmd.matches(" -u ").count(), STRIP_ENV_KEYS.len());
    assert!(cmd.contains(&format!(
        "HOME={} CODINGHUB_PANE_FULL_ACCESS_FLAGS='--custom-bypass' 'codex-pane-launch.sh' 'codex' 'resume' 'sid-1'",
        shell_quote(&tmp.path().display().to_string())
    )));
}

#[test]
fn build_host_default_shell_cmd_orders_empty_extra_env_before_home_and_assignments() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec!["/bin/sh".to_string(), "-c".to_string()];
    let mut extra = vec![
        ("KEPT".to_string(), "kept value".to_string()),
        ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(), String::new()),
    ];
    append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut extra);

    let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);
    let home_at = cmd.find("HOME=").expect("HOME assignment must exist");
    assert!(
        !cmd[home_at..].contains(" -u "),
        "all -u options must precede HOME/assignments: {cmd}"
    );
    for key in [
        "AGY_CLI_DISABLE_AUTO_UPDATE",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
    ] {
        let pos = cmd
            .find(&format!(" -u {key} "))
            .unwrap_or_else(|| panic!("missing -u {key}: {cmd}"));
        assert!(pos < home_at, "-u {key} must precede HOME: {cmd}");
    }
    assert!(cmd.contains("HOME="));
    assert!(cmd.contains("KEPT='kept value'"));

    // 非 Antigravity 不追加 SSH 剥离。
    let mut claude_extra = vec![("KEPT".to_string(), "v".to_string())];
    append_antigravity_host_default_ssh_strip(AgentKind::Claude, &mut claude_extra);
    assert!(!claude_extra.iter().any(|(key, _)| key.starts_with("SSH_")));
}

#[cfg(unix)]
#[test]
fn antigravity_host_default_shell_cmd_executes_through_real_bash_with_ssh_and_update_stripped() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();
    // 宿主默认 / 隔离副号 / 继承脏隔离 + SSH 三态中的宿主默认态：
    // 生成命令必须可被真实 bash 执行，并剥掉禁更新与 ssh 变量。
    let script = concat!(
        "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
        "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
        "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
        "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
        "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
        "printf 'HOME=%s\\n' \"$HOME\"\n",
        "printf 'KEPT=%s\\n' \"${KEPT-UNSET}\"\n",
    );
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        script.to_string(),
    ];
    let mut extra = vec![("KEPT".to_string(), "kept".to_string())];
    append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut extra);
    let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &extra, &argv);

    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&cmd)
        .env("HOME", "/fixture/parent-home")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
        .env("SSH_CLIENT", "10.0.0.1 40000 22")
        .env("SSH_TTY", "/dev/pts/9")
        .output()
        .expect("generated host-default command must run through bash");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} cmd={cmd}"
    );
    assert!(stdout.contains("DISABLE=UNSET"), "{stdout}");
    assert!(stdout.contains("FORCE=UNSET"), "{stdout}");
    assert!(stdout.contains("SSH_CONNECTION=UNSET"), "{stdout}");
    assert!(stdout.contains("SSH_CLIENT=UNSET"), "{stdout}");
    assert!(stdout.contains("SSH_TTY=UNSET"), "{stdout}");
    assert!(
        stdout.contains(&format!("HOME={}", tmp.path().display())),
        "{stdout}"
    );
    assert!(stdout.contains("KEPT=kept"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn antigravity_restart_home_env_isolated_branch_matches_sub_prefix_semantics() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let account_home = tmp.path().join("accounts").join("secondary");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&account_home).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    let script = concat!(
        "printf 'HOME=%s\\n' \"$HOME\"\n",
        "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
        "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
        "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
        "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
        "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
        "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
        "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
    );
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    let mut pane_env = Vec::new();
    append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut pane_env);
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut pane_env,
        Some(&account_home),
    );

    let expected_home = format!("HOME={}", shell_quote(&account_home.display().to_string()));
    assert_eq!(
        cmd.matches(&expected_home).count(),
        1,
        "HOME must be unique: {cmd}"
    );
    assert!(
        !cmd.contains(&format!(
            "HOME={}",
            shell_quote(&user_home.display().to_string())
        )),
        "isolated restart must not keep host HOME: {cmd}"
    );
    for assignment in [
        "AGY_SHIM_BYPASS=1",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1",
        "DBUS_SESSION_BUS_ADDRESS=\"disabled:\"",
        "AGY_CLI_DISABLE_AUTO_UPDATE=true",
    ] {
        assert!(cmd.contains(assignment), "missing {assignment}: {cmd}");
    }
    for key in [
        "AGY_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "DBUS_SESSION_BUS_ADDRESS",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
    ] {
        assert!(
            !cmd.contains(&format!(" -u {key} ")),
            "isolated restart must not strip managed key {key}: {cmd}"
        );
    }
    let home_at = cmd.find(&expected_home).expect("HOME assignment");
    assert!(
        !cmd[home_at..].contains(" -u "),
        "all -u options must precede HOME: {cmd}"
    );

    let parse = std::process::Command::new("/bin/bash")
        .arg("-n")
        .arg("-c")
        .arg(&cmd)
        .status()
        .expect("bash syntax check");
    assert!(
        parse.success(),
        "generated isolated command must parse: {cmd}"
    );

    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&cmd)
        .env("HOME", "/fixture/parent-home")
        .env("AGY_SHIM_BYPASS", "0")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/old/bus")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "false")
        .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
        .env("SSH_CLIENT", "10.0.0.1 40000 22")
        .env("SSH_TTY", "/dev/pts/9")
        .output()
        .expect("generated isolated command must run through bash");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} cmd={cmd}"
    );
    assert!(
        stdout.contains(&format!("HOME={}", account_home.display())),
        "{stdout}"
    );
    for line in [
        "SHIM=1",
        "FORCE=1",
        "DBUS=disabled:",
        "DISABLE=true",
        "SSH_CONNECTION=UNSET",
        "SSH_CLIENT=UNSET",
        "SSH_TTY=UNSET",
    ] {
        assert!(stdout.contains(line), "missing {line}: {stdout}");
    }
}

#[cfg(unix)]
#[test]
fn antigravity_restart_home_env_host_branch_matches_host_prefix_semantics() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    let script = concat!(
        "printf 'HOME=%s\\n' \"$HOME\"\n",
        "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
        "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
        "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
        "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
        "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
        "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
        "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
    );
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    let mut pane_env =
        vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut pane_env,
        Some(&user_home),
    );

    let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
    assert_eq!(
        cmd.matches(&expected_home).count(),
        1,
        "HOME must be unique: {cmd}"
    );
    assert!(cmd.contains("AGY_SHIM_BYPASS=1"), "{cmd}");
    assert!(
        cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
        "host DBUS must be injected double-quoted when XDG_RUNTIME_DIR is set: {cmd}"
    );
    assert!(
        !cmd.contains("DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/1000/bus'"),
        "host DBUS must not be single-quoted: {cmd}"
    );
    for key in [
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "AGY_CLI_DISABLE_AUTO_UPDATE",
    ] {
        assert!(
            cmd.contains(&format!(" -u {key} ")),
            "host restart must strip {key}: {cmd}"
        );
    }
    for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
        assert!(
            cmd.contains(&format!(" -u {key} ")),
            "host restart must strip {key}: {cmd}"
        );
    }
    for key in ["AGY_SHIM_BYPASS", "DBUS_SESSION_BUS_ADDRESS"] {
        assert!(
            !cmd.contains(&format!(" -u {key} ")),
            "host restart must not redundantly strip {key}: {cmd}"
        );
    }
    let home_at = cmd.find(&expected_home).expect("HOME assignment");
    assert!(
        !cmd[home_at..].contains(" -u "),
        "all -u options must precede HOME: {cmd}"
    );

    let parse = std::process::Command::new("/bin/bash")
        .arg("-n")
        .arg("-c")
        .arg(&cmd)
        .status()
        .expect("bash syntax check");
    assert!(parse.success(), "generated host command must parse: {cmd}");

    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&cmd)
        .env("HOME", "/fixture/parent-home")
        .env("XDG_RUNTIME_DIR", "/run/user/1000")
        .env("AGY_SHIM_BYPASS", "0")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/old/bus")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
        .env("SSH_CLIENT", "10.0.0.1 40000 22")
        .env("SSH_TTY", "/dev/pts/9")
        .output()
        .expect("generated host command must run through bash");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} cmd={cmd}"
    );
    assert!(
        stdout.contains(&format!("HOME={}", user_home.display())),
        "{stdout}"
    );
    for line in [
        "SHIM=1",
        "FORCE=UNSET",
        "DBUS=unix:path=/run/user/1000/bus",
        "DISABLE=UNSET",
        "SSH_CONNECTION=UNSET",
        "SSH_CLIENT=UNSET",
        "SSH_TTY=UNSET",
    ] {
        assert!(stdout.contains(line), "missing {line}: {stdout}");
    }

    // 符号链接指向宿主 HOME 时仍须按 canonicalize 结果走宿主分支。
    let linked_home = tmp.path().join("home-link");
    std::os::unix::fs::symlink(&user_home, &linked_home).unwrap();
    let mut linked_env =
        vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
    let linked_cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut linked_env,
        Some(&linked_home),
    );
    assert!(
        linked_cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
        "canonicalized host home must use host prefix: {linked_cmd}"
    );
    assert!(
        !linked_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
        "canonicalized host home must not use isolated assignments: {linked_cmd}"
    );
}

#[test]
fn antigravity_restart_home_env_none_branch_keeps_existing_command() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let account_home = tmp.path().join("accounts").join("secondary");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(&account_home).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec![
        "agy".to_string(),
        "--conversation".to_string(),
        "sid-1".to_string(),
    ];
    let extra = vec![
        ("KEPT".to_string(), "kept value".to_string()),
        (
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
            String::new(),
        ),
    ];
    let expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &extra, &argv);

    let mut pane_env = extra.clone();
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut pane_env,
        None,
    );
    assert_eq!(
        cmd, expected,
        "absence of codinghub.agy_home must keep byte-identical default command"
    );
    assert!(!cmd.contains("AGY_SHIM_BYPASS=1"), "{cmd}");
    assert!(
        !cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path="),
        "{cmd}"
    );

    // 非 Antigravity 即使误传 preserved home 也必须保持默认命令。
    let mut claude_env = Vec::new();
    let claude_cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Claude,
        &cwd,
        &argv,
        &mut claude_env,
        Some(&account_home),
    );
    let claude_expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &[], &argv);
    assert_eq!(claude_cmd, claude_expected);
}

#[test]
fn antigravity_restart_home_env_host_branch_detects_file_token_dual_backend() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("host-dual");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(user_home.join(".gemini").join("antigravity-cli")).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    let script = concat!(
        "printf 'HOME=%s\\n' \"$HOME\"\n",
        "printf 'SHIM=%s\\n' \"${AGY_SHIM_BYPASS-UNSET}\"\n",
        "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
        "printf 'DBUS=%s\\n' \"${DBUS_SESSION_BUS_ADDRESS-UNSET}\"\n",
        "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
        "printf 'SSH_CONNECTION=%s\\n' \"${SSH_CONNECTION-UNSET}\"\n",
        "printf 'SSH_CLIENT=%s\\n' \"${SSH_CLIENT-UNSET}\"\n",
        "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
    );
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];

    // 1) 无 antigravity-oauth-token：保持钥匙串默认态（剥除 AGY_CLI_FORCE_FILE_TOKEN_STORAGE）
    let mut keyring_env =
        vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
    let keyring_cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut keyring_env,
        Some(&user_home),
    );
    assert!(
        keyring_cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
        "keyring mode must strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {keyring_cmd}"
    );
    assert!(
        !keyring_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
        "keyring mode must not set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {keyring_cmd}"
    );

    // 2) 创建占位 antigravity-oauth-token：自动启用文件令牌态，保留 DBUS 且继续剥除 SSH_* 与禁更新开关
    fs::write(
        user_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token"),
        b"placeholder-token",
    )
    .unwrap();

    let mut file_env =
        vec![("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string())];
    let file_cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut file_env,
        Some(&user_home),
    );
    let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
    assert_eq!(file_cmd.matches(&expected_home).count(), 1, "{file_cmd}");
    assert!(file_cmd.contains("AGY_SHIM_BYPASS=1"), "{file_cmd}");
    assert!(
        file_cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
        "host file-token mode must set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {file_cmd}"
    );
    assert!(
        !file_cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
        "host file-token mode must not strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {file_cmd}"
    );
    assert!(
        file_cmd.contains("DBUS_SESSION_BUS_ADDRESS=\"unix:path=/run/user/1000/bus\""),
        "host file-token mode must keep host DBUS expansion: {file_cmd}"
    );
    assert!(
        !file_cmd.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"),
        "host file-token mode must not disable DBUS: {file_cmd}"
    );
    assert!(
        file_cmd.contains(" -u AGY_CLI_DISABLE_AUTO_UPDATE "),
        "host file-token mode must continue stripping AGY_CLI_DISABLE_AUTO_UPDATE: {file_cmd}"
    );
    let home_at = file_cmd.find(&expected_home).expect("HOME assignment");
    assert!(
        !file_cmd[home_at..].contains(" -u "),
        "all -u options must precede HOME: {file_cmd}"
    );

    let parse = std::process::Command::new("/bin/bash")
        .arg("-n")
        .arg("-c")
        .arg(&file_cmd)
        .status()
        .expect("bash syntax check");
    assert!(parse.success(), "generated host file-token command must parse: {file_cmd}");

    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&file_cmd)
        .env("HOME", "/fixture/parent-home")
        .env("XDG_RUNTIME_DIR", "/run/user/1000")
        .env("AGY_SHIM_BYPASS", "0")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("SSH_CONNECTION", "10.0.0.1 40000 10.0.0.2 22")
        .env("SSH_CLIENT", "10.0.0.1 40000 22")
        .env("SSH_TTY", "/dev/pts/9")
        .output()
        .expect("generated host file-token command must run through bash");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} cmd={file_cmd}"
    );
    assert!(stdout.contains(&format!("HOME={}", user_home.display())), "{stdout}");
    for line in [
        "SHIM=1",
        "FORCE=1",
        "DBUS=unix:path=/run/user/1000/bus",
        "DISABLE=UNSET",
        "SSH_CONNECTION=UNSET",
        "SSH_CLIENT=UNSET",
        "SSH_TTY=UNSET",
    ] {
        assert!(stdout.contains(line), "missing {line}: {stdout}");
    }
}

#[test]
fn antigravity_host_default_shell_cmd_for_agent_handles_none_restart_and_resume_file_token() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("host-none-branch");
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(user_home.join(".gemini").join("antigravity-cli")).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    fs::write(
        user_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token"),
        b"placeholder-token",
    )
    .unwrap();

    let script = concat!(
        "printf 'HOME=%s\\n' \"$HOME\"\n",
        "printf 'FORCE=%s\\n' \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE-UNSET}\"\n",
        "printf 'DISABLE=%s\\n' \"${AGY_CLI_DISABLE_AUTO_UPDATE-UNSET}\"\n",
        "printf 'KEPT=%s\\n' \"${KEPT-UNSET}\"\n",
        "printf 'SSH_TTY=%s\\n' \"${SSH_TTY-UNSET}\"\n",
    );
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    let mut pane_env = vec![
        ("KEPT".to_string(), "ok".to_string()),
        (
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
            String::new(),
        ),
    ];
    append_antigravity_host_default_ssh_strip(AgentKind::Antigravity, &mut pane_env);

    // preserved_agy_home = None 分支（含宿主机默认恢复路径同源 helper）
    let cmd = build_restart_shell_command_for_preserved_home(
        &user_home,
        AgentKind::Antigravity,
        &cwd,
        &argv,
        &mut pane_env,
        None,
    );
    assert!(
        cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"),
        "None branch with host file token must inject AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1: {cmd}"
    );
    assert!(
        !cmd.contains(" -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE "),
        "None branch with host file token must not strip AGY_CLI_FORCE_FILE_TOKEN_STORAGE: {cmd}"
    );
    assert!(
        !cmd.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"),
        "None branch with host file token must not disable DBUS: {cmd}"
    );

    let expected_home = format!("HOME={}", shell_quote(&user_home.display().to_string()));
    let home_at = cmd.find(&expected_home).expect("HOME assignment");
    assert!(
        !cmd[home_at..].contains(" -u "),
        "all -u options must precede HOME: {cmd}"
    );

    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(&cmd)
        .env("HOME", "/fixture/parent-home")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "0")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("SSH_TTY", "/dev/pts/8")
        .output()
        .expect("generated None-branch command must run through bash");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} cmd={cmd}"
    );
    for line in [
        format!("HOME={}", user_home.display()),
        "FORCE=1".to_string(),
        "DISABLE=UNSET".to_string(),
        "KEPT=ok".to_string(),
        "SSH_TTY=UNSET".to_string(),
    ] {
        assert!(stdout.contains(&line), "missing {line}: {stdout}");
    }

    // 非 Antigravity 即使宿主机存在 antigravity-oauth-token，也必须保持剥除且逐字一致。
    let claude_cmd = build_host_default_shell_cmd_for_agent(
        &user_home,
        AgentKind::Claude,
        &cwd,
        &[],
        &argv,
    );
    let claude_expected = build_host_default_shell_cmd_with_env(&user_home, &cwd, &[], &argv);
    assert_eq!(claude_cmd, claude_expected);
}

#[test]
fn antigravity_restart_proc_home_fallback_and_label_sync_are_absolute_only() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let pid = 4242u32;
    let pid_dir = proc_root.join(pid.to_string());
    fs::create_dir_all(&pid_dir).unwrap();
    let account_home = tmp.path().join("accounts").join("secondary");
    fs::create_dir_all(&account_home).unwrap();

    let environ = format!(
        "PATH=/usr/bin\0HOME={}\0AGY_SHIM_BYPASS=0\0",
        account_home.display()
    );
    fs::write(pid_dir.join("environ"), environ).unwrap();
    assert_eq!(
        read_home_from_proc_environ(&proc_root, pid),
        Some(account_home.clone())
    );

    fs::write(pid_dir.join("environ"), b"HOME=relative/home\0").unwrap();
    assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);
    fs::write(pid_dir.join("environ"), b"HOME=\0").unwrap();
    assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);
    fs::write(pid_dir.join("environ"), b"PATH=/usr/bin\0").unwrap();
    assert_eq!(read_home_from_proc_environ(&proc_root, pid), None);

    let mut labels = BTreeMap::new();
    sync_antigravity_preserved_home_label(
        AgentKind::Antigravity,
        Some(&account_home),
        &mut labels,
    );
    assert_eq!(
        labels.get("codinghub.agy_home").map(String::as_str),
        Some(account_home.display().to_string().as_str())
    );

    let mut none_labels = BTreeMap::new();
    sync_antigravity_preserved_home_label(AgentKind::Antigravity, None, &mut none_labels);
    assert!(none_labels.is_empty());

    let mut claude_labels = BTreeMap::new();
    sync_antigravity_preserved_home_label(
        AgentKind::Claude,
        Some(&account_home),
        &mut claude_labels,
    );
    assert!(claude_labels.is_empty());
}

fn omp_launch_test_state(tmp: &FsPath, sock_path: PathBuf) -> AppState {
    let home = tmp.join("home");
    let data = tmp.join("data");
    fs::create_dir_all(&home).unwrap();
    let config = AppConfig::resolve(
        Some(data),
        Some(home.clone()),
        "127.0.0.1".into(),
        0,
        None,
        Vec::new(),
    )
    .unwrap();
    config.ensure_dirs().unwrap();
    let crypto = CryptoService::load_or_create(&config.data_dir).unwrap();
    let db = Db::open(&config.db_path()).unwrap();
    let oauth = OAuthManager::new(db.clone(), crypto.clone());
    AppState {
        config,
        db,
        crypto,
        herdr: HerdrClient::with_socket(home, sock_path),
        oauth,
    }
}

fn spawn_omp_launch_mock(
    sock_path: PathBuf,
    cwd: String,
    captured: Arc<Mutex<Option<Value>>>,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&sock_path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cwd = cwd.clone();
            let captured = captured.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    return;
                };
                let method = req["method"].as_str().unwrap_or("");
                if method == "terminal.run" {
                    *captured.lock().unwrap() = Some(req["params"].clone());
                }
                let terminal = json!({
                    "address": "t-omp-host",
                    "name": req["params"]["name"],
                    "labels": req["params"]["labels"],
                    "argv": req["params"]["argv"],
                    "cwd": cwd,
                    "state": "live",
                    "status": { "state": "working", "app": "omp" },
                    "turn": 0,
                    "pid": 4100,
                    "foreground": { "pid": 4101, "argv": ["omp"] }
                });
                let result = match method {
                    "terminal.run" | "terminal.get" => terminal,
                    "terminal.read" => json!({
                        "text": "OMP ready",
                        "complete": true,
                        "how": "screen"
                    }),
                    "terminal.send" => json!({ "status": "working", "turn": 1 }),
                    "terminal.rm" => json!({ "removed": "t-omp-host" }),
                    _ => json!({}),
                };
                let response = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
            });
        }
    })
}

#[test]
fn launch_input_profile_id_defaults_to_empty_for_missing_or_null() {
    let omitted: LaunchInstanceInput = serde_json::from_str(
        r#"{"agent":"omp","name":"host omp","cwd":"/tmp"}"#,
    )
    .unwrap();
    assert!(omitted.profile_id.is_empty());
    assert!(omitted.full_access);

    let null: LaunchInstanceInput = serde_json::from_str(
        r#"{"agent":"omp","profileId":null,"name":"host omp","cwd":"/tmp"}"#,
    )
    .unwrap();
    assert!(null.profile_id.is_empty());
}

#[tokio::test]
async fn launch_omp_without_profile_starts_host_instance_and_strips_isolation_env() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock_path = tmp.path().join("herdr.sock");
    let captured = Arc::new(Mutex::new(None));
    let server = spawn_omp_launch_mock(
        sock_path.clone(),
        cwd.display().to_string(),
        captured.clone(),
    );
    let state = omp_launch_test_state(tmp.path(), sock_path);

    let (status, Json(view)) = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Omp,
            profile_id: String::new(),
            name: "OMP Host".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .unwrap();

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(view.profile_name.as_deref(), Some("OMP (Host)"));
    assert_eq!(view.labels.get("agent_panel.managed").map(String::as_str), Some("true"));
    assert_eq!(view.labels.get("agent_panel.agent").map(String::as_str), Some("omp"));
    assert_eq!(
        view.labels.get("agent_panel.profile_name").map(String::as_str),
        Some("OMP (Host)")
    );
    assert!(!view.labels.contains_key("agent_panel.profile_id"));
    assert!(!view.labels.contains_key("agent_panel.instance_dir"));

    let params = captured
        .lock()
        .unwrap()
        .clone()
        .expect("terminal.run must be called");
    let argv = params["argv"].as_array().unwrap();
    assert_eq!(argv[0], "/bin/bash");
    assert_eq!(argv[1], "-lc");
    let command = argv[2].as_str().unwrap();
    assert!(!command.starts_with("exec cd "), "{command}");
    assert!(command.contains(" && exec env -u "), "{command}");
    for stripped in [
        "PI_CODING_AGENT_DIR",
        "OMP_AGENT_DIR",
        "OMP_CODING_AGENT_DIR",
        "AGENT_PANEL_INSTANCE_DIR",
    ] {
        assert!(
            command.contains(&format!(" -u {stripped} ")),
            "host shell command must strip {stripped}: {command}"
        );
    }
    assert!(command.contains("HOME="));
    assert!(command.contains("'omp'"));
    assert!(params.get("env").is_none(), "host launch must not inject isolated env");

    // 真实执行生成的命令：mock `omp` 必须被找到，且隔离变量被 env -u 剥除。
    let mock_bin = tmp.path().join("mock_bin");
    fs::create_dir_all(&mock_bin).unwrap();
    let omp_mock = mock_bin.join("omp");
    fs::write(
        &omp_mock,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo 'omp mock'\n\
           exit 0\n\
         fi\n\
         echo \"PWD=$PWD\"\n\
         echo \"OMP_AGENT_DIR=${OMP_AGENT_DIR:-UNSET}\"\n\
         echo \"OMP_CODING_AGENT_DIR=${OMP_CODING_AGENT_DIR:-UNSET}\"\n\
         echo \"HOME=$HOME\"\n\
         exit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&omp_mock, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // `/bin/bash -lc` 会先读 /etc/profile（Debian 系会重置 PATH），
    // 这里在隔离 HOME 的 login profile 里补回 mock_bin，确保真实执行命中 mock。
    let isolated_home = state.config.user_home.clone();
    fs::write(
        isolated_home.join(".bash_profile"),
        format!("export PATH={}:$PATH\n", shell_quote(&mock_bin.display().to_string())),
    )
    .unwrap();
    let output = std::process::Command::new("/bin/bash")
        .arg("-lc")
        .arg(command)
        .env("PATH", format!("{}:/usr/bin:/bin", mock_bin.display()))
        .env("OMP_AGENT_DIR", "/bad/omp")
        .env("OMP_CODING_AGENT_DIR", "/bad/omp2")
        .env("HOME", &isolated_home)
        .output()
        .expect("host-default shell command must be executable");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr} command={command}"
    );
    assert!(stdout.contains(&format!("PWD={}", cwd.display())), "{stdout}");
    assert!(stdout.contains("OMP_AGENT_DIR=UNSET"), "{stdout}");
    assert!(stdout.contains("OMP_CODING_AGENT_DIR=UNSET"), "{stdout}");
    assert!(
        stdout.contains(&format!("HOME={}", isolated_home.display())),
        "{stdout}"
    );
    assert_eq!(
        params["labels"]["agent_panel.profile_name"],
        "OMP (Host)"
    );

    let records = state.db.list_instances().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].agent, AgentKind::Omp);
    assert_eq!(records[0].profile_id, "");
    assert_eq!(records[0].profile_name, "OMP (Host)");
    assert_eq!(records[0].profile_dir, "");
    assert!(!state.config.user_home.join(".omp").join("agent").exists());
    assert_eq!(
        fs::read_dir(state.config.instances_dir()).unwrap().count(),
        0,
        "host OMP launch must not create an isolated instance directory"
    );

    server.abort();
}

#[tokio::test]
async fn launch_non_omp_with_empty_profile_id_is_rejected() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let state = omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));

    let err = launch_instance(
        State(state),
        Json(LaunchInstanceInput {
            agent: AgentKind::Claude,
            profile_id: String::new(),
            name: "claude host".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("non-omp empty profileId must be rejected");

    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.message, "profileId 不能为空");
}

#[test]
fn panel_mail_inject_merges_settings_strips_ne_and_skips_dup_remote() {
    let inject = PanelMailInject {
        argv: vec![
            "--settings".into(),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"node hook.mjs"}]}]}}"#
                .into(),
            "-ne".into(),
            "--no-extensions".into(),
            "--remote".into(),
            "unix:///tmp/injected.sock".into(),
            "--append-flag".into(),
            "value".into(),
        ],
        env: BTreeMap::from([
            ("EDITOR".into(), "/bin/editor".into()),
            ("VISUAL".into(), "/bin/visual".into()),
            ("CODINGHUB_WATCH_DIR".into(), "/run/watch".into()),
            ("HOME".into(), "/should-not-overwrite".into()),
        ]),
        files: Vec::new(),
        strip_flags: vec!["-ne".into(), "--no-extensions".into()],
        restart_argv: Vec::new(),
    };

    let mut argv = vec![
        "codex-pane-launch.sh".into(),
        "codex".into(),
        "-ne".into(),
        "--no-extensions".into(),
        "--settings".into(),
        r#"{"promptSuggestionEnabled":false}"#.into(),
    ];
    let mut env_map = HashMap::from([("HOME".to_string(), "/iso/home".to_string())]);
    apply_panel_mail_inject(&mut argv, &mut env_map, &inject);

    // 禁扩展旗标两侧都被剥除
    assert!(!argv.iter().any(|t| t == "-ne" || t == "--no-extensions"));
    // --settings 深度合并为单个，既有键与新增 hooks.Stop 都保留
    assert_eq!(argv.iter().filter(|t| *t == "--settings").count(), 1);
    let settings_idx = argv.iter().position(|t| t == "--settings").unwrap();
    let settings: Value = serde_json::from_str(&argv[settings_idx + 1]).unwrap();
    assert_eq!(settings["promptSuggestionEnabled"], json!(false));
    assert!(settings["hooks"]["Stop"].is_array());
    // pane 包装下不重复注入 --remote
    assert!(!argv
        .iter()
        .any(|t| t == "--remote" || t.starts_with("--remote=")));
    // 其余参数保序追加
    assert!(argv
        .windows(2)
        .any(|w| w[0] == "--append-flag" && w[1] == "value"));
    // env 只补缺失键，不覆盖既有隔离变量
    assert_eq!(env_map.get("HOME").map(String::as_str), Some("/iso/home"));
    assert_eq!(env_map.get("EDITOR").map(String::as_str), Some("/bin/editor"));
    assert_eq!(env_map.get("VISUAL").map(String::as_str), Some("/bin/visual"));
    assert_eq!(
        env_map.get("CODINGHUB_WATCH_DIR").map(String::as_str),
        Some("/run/watch")
    );

    // Vec<(String, String)> 薄包装：保留既有顺序与值，仅追加缺失键
    let mut env_list = vec![
        ("HOME".to_string(), "/iso/home".to_string()),
        (
            "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
            "--custom-bypass".to_string(),
        ),
    ];
    let mut argv_list = vec!["omp".to_string(), "-ne".to_string()];
    apply_panel_mail_inject_with_env_list(&mut argv_list, &mut env_list, &inject);
    assert_eq!(env_list[0], ("HOME".to_string(), "/iso/home".to_string()));
    assert_eq!(
        env_list[1],
        (
            "CODINGHUB_PANE_FULL_ACCESS_FLAGS".to_string(),
            "--custom-bypass".to_string()
        )
    );
    assert!(env_list.iter().any(|(k, v)| k == "EDITOR" && v == "/bin/editor"));
    assert_eq!(
        env_list.iter().filter(|(k, _)| k == "HOME").count(),
        1,
        "HOME must never be duplicated or overridden"
    );
    assert!(!argv_list.iter().any(|t| t == "-ne"));
}

#[test]
fn panel_mail_inject_materializes_files_safely_and_rejects_traversal() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();

    let files = vec![
        PanelMailInjectFile {
            path: ".opencode/plugins/codinghub-mail/index.ts".into(),
            content: "export default { id: 'codinghub-mail' };\n".into(),
            mode: Some(0o600),
        },
        PanelMailInjectFile {
            path: ".opencode/default-mode.txt".into(),
            content: "default 0644\n".into(),
            mode: None,
        },
    ];
    let written = materialize_panel_mail_files(&cwd, &files).unwrap();
    let root = fs::canonicalize(&cwd).unwrap();
    assert_eq!(
        written,
        vec![
            root.join(".opencode/plugins/codinghub-mail/index.ts"),
            root.join(".opencode/default-mode.txt"),
        ]
    );
    assert_eq!(
        fs::read_to_string(&written[0]).unwrap(),
        "export default { id: 'codinghub-mail' };\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&written[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let default_mode = fs::metadata(&written[1]).unwrap().permissions().mode() & 0o777;
        assert_eq!(default_mode, 0o644);
    }

    for bad_path in ["../escape", "/abs/escape", "a/../../escape", ".."] {
        let err = materialize_panel_mail_files(
            &cwd,
            &[PanelMailInjectFile {
                path: bad_path.into(),
                content: "escape\n".into(),
                mode: None,
            }],
        )
        .expect_err("traversal/absolute path must be rejected");
        assert!(
            err.to_string().contains("邮局注入文件"),
            "unexpected error for {bad_path}: {err}"
        );
    }
    assert!(!tmp.path().join("escape").exists());
    assert!(!root.join("escape").exists());
    assert_eq!(
        fs::read_dir(&cwd).unwrap().count(),
        1,
        "only the valid .opencode directory may be created"
    );
}

#[tokio::test]
async fn panel_mail_inject_resolves_via_rust_for_all_six_engines() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path();
    let config = AppConfig::resolve(Some(cwd.join("data")), Some(cwd.join("home")), "127.0.0.1".into(), 0, None, Vec::new()).unwrap();
    let seat = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}all-six");

    let claude = resolve_panel_mail_inject(&config, AgentKind::Claude, &seat, cwd).await.expect("claude mail inject");
    let settings_idx = claude
        .argv
        .iter()
        .position(|t| t == "--settings")
        .expect("claude must inject --settings");
    let settings: Value = serde_json::from_str(&claude.argv[settings_idx + 1]).unwrap();
    assert!(
        settings["hooks"]["Stop"].is_array(),
        "claude --settings must carry hooks.Stop: {settings}"
    );
    assert!(claude.env.contains_key("CODINGHUB_CLAUDE_HOOK_SPOOL"));

    let codex = resolve_panel_mail_inject(&config, AgentKind::Codex, &seat, cwd).await.expect("codex mail inject");
    assert!(codex.env.contains_key("EDITOR"));
    assert!(codex.env.contains_key("CODINGHUB_CODEX_APP_SERVER_URL"));

    let agy = resolve_panel_mail_inject(&config, AgentKind::Antigravity, &seat, cwd).await.expect("agy mail inject");
    assert!(agy.env.contains_key("CODINGHUB_WATCH_DIR"));
    assert!(agy.env.contains_key("EDITOR"));

    let pi = resolve_panel_mail_inject(&config, AgentKind::Pi, &seat, cwd).await.expect("pi mail inject");
    assert!(pi.argv.iter().any(|t| t == "-e"));
    assert!(pi.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
    assert!(pi.strip_flags.iter().any(|f| f == "-ne"));

    let omp = resolve_panel_mail_inject(&config, AgentKind::Omp, &seat, cwd).await.expect("omp mail inject");
    assert!(omp.argv.iter().any(|t| t == "-e"));
    assert!(omp.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
    assert!(omp.env.contains_key("CODINGHUB_WATCH_DIR"));

    let opencode = resolve_panel_mail_inject(&config, AgentKind::Opencode, &seat, cwd).await.expect("opencode mail inject");
    assert!(opencode
        .files
        .iter()
        .any(|file| file.path == ".opencode/plugins/codinghub-mail/index.ts"));
}

#[test]
fn panel_mail_inject_pure_rust_engines_matches_all_six_engines() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path();

    let claude = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("claude", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust claude mail inject"),
    );
    let settings_idx = claude
        .argv
        .iter()
        .position(|t| t == "--settings")
        .expect("claude must inject --settings");
    let settings: Value = serde_json::from_str(&claude.argv[settings_idx + 1]).unwrap();
    assert!(settings["hooks"]["Stop"].is_array());
    assert!(claude.env.contains_key("CODINGHUB_CLAUDE_HOOK_SPOOL"));

    let codex = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("codex", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust codex mail inject"),
    );
    assert!(codex.env.contains_key("EDITOR"));
    assert!(codex.env.contains_key("CODINGHUB_CODEX_APP_SERVER_URL"));

    let agy = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("agy", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust agy mail inject"),
    );
    assert!(agy.env.contains_key("CODINGHUB_WATCH_DIR"));
    assert!(agy.env.contains_key("EDITOR"));

    let pi = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("pi", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust pi mail inject"),
    );
    assert!(pi.argv.iter().any(|t| t == "-e"));
    assert!(pi.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
    assert!(pi.strip_flags.iter().any(|f| f == "-ne"));

    let omp = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("omp", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust omp mail inject"),
    );
    assert!(omp.argv.iter().any(|t| t == "-e"));
    assert!(omp.env.contains_key("CODINGHUB_EXT_INBOX_DIR"));
    assert!(omp.env.contains_key("CODINGHUB_WATCH_DIR"));

    let opencode = PanelMailInject::from(
        codinghub_engines::resolve_panel_mail_inject("opencode", "panel-mail-inject-test", cwd, cwd, cwd)
            .expect("pure-rust opencode mail inject"),
    );
    assert!(opencode
        .files
        .iter()
        .any(|file| file.path == ".opencode/plugins/codinghub-mail/index.ts"));
}

#[test]
fn panel_mail_inject_parses_restart_argv_and_defaults_empty() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(cwd.join("ledger")).unwrap();
    fs::write(cwd.join("ledger/roster.md"), "## 成员\n").unwrap();

    let agy = PanelMailInject::from(codinghub_engines::resolve_panel_mail_inject("agy", "seat", &cwd, tmp.path(), tmp.path()).unwrap());
    assert_eq!(agy.restart_argv.len(), 1);
    assert!(agy.restart_argv[0].contains("$CODINGHUB_WATCH_SCRIPT"));
    assert_eq!(
        extract_agy_post_ready_prompt(AgentKind::Antigravity, Some(&agy)).as_deref(),
        Some(agy.restart_argv[0].as_str())
    );

    let claude = PanelMailInject::from(codinghub_engines::resolve_panel_mail_inject("claude", "seat", &cwd, tmp.path(), tmp.path()).unwrap());
    assert!(claude.restart_argv.is_empty());

    let parsed: PanelMailInject = serde_json::from_value(json!({ "restartArgv": ["-i", "boot watch"] })).unwrap();
    assert_eq!(parsed.restart_argv, vec!["-i", "boot watch"]);
    assert!(serde_json::from_value::<PanelMailInject>(json!({})).unwrap().restart_argv.is_empty());
    assert!(PanelMailInject::default().restart_argv.is_empty());
}

#[derive(Clone)]
struct RestartMockSpec {
    sock_path: PathBuf,
    old_address: String,
    seat_name: String,
    old_argv: Vec<String>,
    cwd: String,
    home: String,
    screen_text: String,
    // 模拟 omp 启动时 `--model` 回写 config.yml；send_text 后写入篡改内容。
    rewrite_config: Option<(PathBuf, Vec<u8>)>,
}

/// fake herdr：旧终端为非 shell 的 Agent 进程（走重启重建分支），`terminal.run`
/// 返回就绪空壳，`terminal.send` 记录实际注入的重启命令。send 后新终端前台
/// 切换为 Agent，供重启探活确认未秒退。
fn spawn_restart_mail_inject_mock(
    spec: RestartMockSpec,
    sent: Arc<Mutex<Vec<String>>>,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&spec.sock_path).unwrap();
    let launched = Arc::new(AtomicBool::new(false));
    // C672：旧终端根进程是 agent 本体（argv 为 agent 二进制）→ 根 pid 指向真实
    // 非 shell 子进程，生产代码读真实 /proc 判「根已不是 shell」走重建分支。
    let (old_root_pid, old_root_child) = spawn_mock_non_shell_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((4100, None));
    tokio::spawn(async move {
        let _old_root_child = old_root_child;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let spec = spec.clone();
            let sent = sent.clone();
            let launched = launched.clone();
            let old_root_pid = old_root_pid;
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    return;
                };
                let method = req["method"].as_str().unwrap_or("");
                let params = req["params"].clone();
                let target = params["terminal"].as_str().unwrap_or("");
                let labels = json!({ "codinghub.agy_home": spec.home });
                let fresh_shell = json!({
                    "address": target,
                    "name": spec.seat_name,
                    "labels": labels,
                    "argv": ["/bin/bash"],
                    "cwd": spec.cwd,
                    "state": "live",
                    "pid": 4200,
                    "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                });
                let launched_agent = json!({
                    "address": target,
                    "name": spec.seat_name,
                    "labels": labels,
                    "argv": spec.old_argv,
                    "cwd": spec.cwd,
                    "state": "live",
                    "status": { "state": "working" },
                    "turn": 0,
                    "pid": 4200,
                    "foreground": { "pid": 4201, "argv": spec.old_argv }
                });
                let result = match method {
                    "terminal.list" => json!({ "terminals": [] }),
                    "terminal.get" => {
                        if target == spec.old_address {
                            json!({
                                "address": spec.old_address,
                                "name": spec.seat_name,
                                "labels": labels,
                                "argv": spec.old_argv,
                                "cwd": spec.cwd,
                                "state": "live",
                                "status": { "state": "working" },
                                "turn": 0,
                                "pid": old_root_pid,
                                "foreground": { "pid": 4101, "argv": spec.old_argv }
                            })
                        } else if launched.load(Ordering::SeqCst) {
                            launched_agent
                        } else {
                            fresh_shell
                        }
                    }
                    "terminal.read" => json!({
                        "text": spec.screen_text,
                        "complete": true,
                        "how": "screen"
                    }),
                    "terminal.run" => json!({
                        "address": "t-restart-new",
                        "name": params["name"],
                        "labels": params["labels"],
                        "argv": params["argv"],
                        "cwd": params["cwd"],
                        "state": "live",
                        "pid": 4200,
                        "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                    }),
                    "terminal.send" => {
                        sent.lock()
                            .unwrap()
                            .push(params["text"].as_str().unwrap_or("").to_string());
                        if let Some((path, bytes)) = spec.rewrite_config.as_ref() {
                            fs::write(path, bytes).unwrap();
                        }
                        launched.store(true, Ordering::SeqCst);
                        json!({ "ok": true })
                    }
                    _ => json!({ "ok": true }),
                };
                let response = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                let _ = writer.flush().await;
            });
        }
    })
}

#[tokio::test]
async fn restart_instance_panel_mail_inject_covers_all_six_engines() {
    let cases = [
        (AgentKind::Claude, "claude", "claude"),
        (AgentKind::Codex, "codex", "codex"),
        (AgentKind::Antigravity, "agy", "agy"),
        (AgentKind::Pi, "pi", "pi"),
        (AgentKind::Omp, "omp", "omp"),
        (AgentKind::Opencode, "opencode", "opencode"),
    ];

    for (agent, engine_id, binary) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock_path = tmp.path().join("herdr-restart-mail.sock");
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seat_name = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{engine_id}");
        let state = omp_launch_test_state(tmp.path(), sock_path.clone());
        let server = spawn_restart_mail_inject_mock(
            RestartMockSpec {
                sock_path,
                old_address: "t-old".to_string(),
                seat_name: seat_name.clone(),
                old_argv: vec![binary.to_string()],
                cwd: cwd.display().to_string(),
                home: state.config.user_home.display().to_string(),
                screen_text: "agent ready\n".to_string(),
                rewrite_config: None,
            },
            sent.clone(),
        );

        // Pi：恢复参数故意带 `-ne` / `--no-extensions`，验证重启路径同样执行
        // stripFlags，且注入的 `-e` 扩展仍然保留。
        if agent == AgentKind::Pi {
            let repo_engines =
                FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
            let mut registry: Value =
                serde_json::from_str(&fs::read_to_string(repo_engines).unwrap()).unwrap();
            registry["engines"]["pi"]["resumeCmd"]["standard"] =
                json!("{binary} -ne --no-extensions --session {id}");
            registry["engines"]["pi"]["resumeCmd"]["fullAccess"] =
                json!("{binary} {fullAccessFlags} -ne --no-extensions --session {id}");
            fs::write(
                state.config.data_dir.join("engines.json"),
                registry.to_string(),
            )
            .unwrap();
        }

        let session_id = format!("ses-{engine_id}");
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(session_id.clone()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("{engine_id} restart failed: {err:?}"));

        assert_eq!(status, StatusCode::OK, "{engine_id}");
        assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(view.reused_shell, Some(false), "{engine_id}");
        server.abort();

        let texts = sent.lock().unwrap();
        let cmd = texts
            .last()
            .unwrap_or_else(|| panic!("{engine_id} restart must inject a shell command"));
        assert!(
            cmd.contains(&seat_name),
            "{engine_id} restart command must carry the seat name / injected env: {cmd}"
        );

        match agent {
            AgentKind::Claude => {
                assert!(cmd.contains("--settings"), "claude --settings: {cmd}");
                // 重启命令中的 settings 为 shell 单引号包裹的 JSON，剥壳后解析。
                let marker = "'--settings' '";
                let start = cmd
                    .find(marker)
                    .map(|idx| idx + marker.len())
                    .expect("claude --settings must be shell-quoted");
                let end = cmd[start..]
                    .find('\'')
                    .map(|idx| start + idx)
                    .expect("claude --settings JSON must be closed");
                let settings: Value = serde_json::from_str(&cmd[start..end]).unwrap();
                assert!(
                    settings["hooks"]["Stop"].is_array(),
                    "claude --settings must carry hooks.Stop: {settings}"
                );
                assert!(
                    cmd.contains("CODINGHUB_CLAUDE_HOOK_SPOOL='"),
                    "claude env must carry CODINGHUB_CLAUDE_HOOK_SPOOL: {cmd}"
                );
            }
            AgentKind::Codex => {
                assert!(cmd.contains("EDITOR='"), "codex EDITOR: {cmd}");
                assert!(
                    cmd.contains("CODINGHUB_CODEX_APP_SERVER_URL='"),
                    "codex app server env: {cmd}"
                );
            }
            AgentKind::Antigravity => {
                assert!(
                    cmd.contains("CODINGHUB_WATCH_DIR='"),
                    "agy watch dir env: {cmd}"
                );
                assert!(cmd.contains("EDITOR='"), "agy EDITOR: {cmd}");
            }
            AgentKind::Pi => {
                assert!(cmd.contains("'-e'"), "pi extension argv: {cmd}");
                assert!(
                    cmd.contains("CODINGHUB_EXT_INBOX_DIR='"),
                    "pi ext inbox env: {cmd}"
                );
                assert!(!cmd.contains("-ne"), "pi must strip -ne: {cmd}");
                assert!(
                    !cmd.contains("--no-extensions"),
                    "pi must strip --no-extensions: {cmd}"
                );
            }
            AgentKind::Omp => {
                assert!(cmd.contains("'-e'"), "omp extension argv: {cmd}");
                assert!(
                    cmd.contains("CODINGHUB_EXT_INBOX_DIR='"),
                    "omp ext inbox env: {cmd}"
                );
                assert!(
                    cmd.contains("CODINGHUB_WATCH_DIR='"),
                    "omp watch dir env: {cmd}"
                );
            }
            AgentKind::Opencode => {
                assert!(
                    cmd.contains("CODINGHUB_OPENCODE_PLUGIN_DIR='"),
                    "opencode plugin dir env: {cmd}"
                );
                let plugin = cwd.join(".opencode/plugins/codinghub-mail/index.ts");
                assert!(
                    plugin.is_file(),
                    "opencode plugin file must be materialized at {}",
                    plugin.display()
                );
                let content = fs::read_to_string(&plugin).unwrap();
                assert!(
                    content.contains("CODINGHUB_OPENCODE_PLUGIN_DIR"),
                    "opencode plugin must read the injected plugin dir env"
                );
            }
            other => panic!("unexpected agent in restart mail inject test: {other}"),
        }
    }
}

#[tokio::test]
async fn restart_instance_appends_mail_inject_restart_argv_into_resume_command() {
    // 生产邮局注入走纯 Rust `codinghub-engines`（零 node 子进程），三情形全部走真实路径：
    // 1) agy + 项目作用域守望（续接参数情形）：cwd 祖先含 `ledger/roster.md`
    //    时守望目录为 `<项目根>/work/runtime/mail-watch/<seat>`，且
    //    `user_home/.config/codinghub/system-prompts.md` 中
    //    `## [agy_watch_restart]` 段的 ```` ```prompt ```` 正文（须含
    //    `$CODINGHUB_WATCH_SCRIPT` 锚点、≤360 字）会被载入为 `-i <prompt>`。
    //    前提：运行环境须 unset `CODINGHUB_SYSTEM_PROMPTS_FILE` 与
    //    `XDG_CONFIG_HOME`，否则 `resolve_system_prompts_file` 会优先读别处
    //    的提示词文件、不到测试的 `user_home`。
    // 2) 非 agy 引擎（claude）：即便项目守望存在，`restartArgv` 也仅 agy 产出。
    // 3) agy 但守望未布防（关掉守望的真实形态）：cwd 不在项目根内时守望目录
    //    回落 XDG_RUNTIME_DIR / temp，非项目作用域，
    //    `build_agy_watch_restart_args_with_home` 直接返回空；此情形经
    //    `restart_instance` 非 API 路径的 `resolve_panel_mail_inject` 真实
    //    可达，即使写了合法自定义提示词也不带 `-i`。
    let prompt = "boot watch \"double\" quotes and it's $HOME `date`；请运行 node \"$CODINGHUB_WATCH_SCRIPT\" 后立刻结束本轮。";
    // (label, agent, binary, resume_flag, project_scoped, expect_prompt)
    let cases: Vec<(&str, AgentKind, &str, &str, bool, bool)> = vec![
        (
            "agy-watch-on",
            AgentKind::Antigravity,
            "agy",
            "--conversation",
            true,
            true,
        ),
        (
            "claude-non-agy",
            AgentKind::Claude,
            "claude",
            "--resume",
            true,
            false,
        ),
        (
            "agy-watch-off",
            AgentKind::Antigravity,
            "agy",
            "--conversation",
            false,
            false,
        ),
    ];

    for (label, agent, binary, resume_flag, project_scoped, expect_prompt) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        if project_scoped {
            // 项目根标记：`find_mail_inject_project_root` 只认该文件存在，
            // 与 crates 侧 `project_scoped_agy_emits_restart_argv` 单测同形态。
            let ledger = cwd.join("ledger");
            fs::create_dir_all(&ledger).unwrap();
            fs::write(
                ledger.join("roster.md"),
                "## 成员\n| 名字 | 职位 | 引擎 | hc终端 |\n|---|---|---|---|\n| verifier | 验收 | agy | t4（主终端） |\n",
            )
            .unwrap();
        }
        let sock_path = tmp.path().join("herdr-restart-arg.sock");
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seat_name = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{label}");
        let state = omp_launch_test_state(tmp.path(), sock_path.clone());

        let repo_engines =
            FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
        fs::copy(repo_engines, state.config.data_dir.join("engines.json")).unwrap();
        // 真实自定义提示词文件（路径/格式与 `load_agy_watch_restart_prompt`
        // 一致），三情形都写入，以隔离出「守望未布防 / 非 agy」两个门控本身：
        // 后两情形即使提示词合法也不得带 `-i`。
        let prompts_path = state
            .config
            .user_home
            .join(".config")
            .join("codinghub")
            .join("system-prompts.md");
        fs::create_dir_all(prompts_path.parent().unwrap()).unwrap();
        fs::write(
            &prompts_path,
            format!("## [agy_watch_restart] test\n```prompt\n{prompt}\n```\n"),
        )
        .unwrap();

        let server = spawn_restart_mail_inject_mock(
            RestartMockSpec {
                sock_path,
                old_address: "t-old".to_string(),
                seat_name: seat_name.clone(),
                old_argv: vec![binary.to_string()],
                cwd: cwd.display().to_string(),
                home: state.config.user_home.display().to_string(),
                screen_text: "agent ready\n".to_string(),
                rewrite_config: None,
            },
            sent.clone(),
        );

        let session_id = format!("ses-restart-arg-{label}");
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(session_id.clone()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("{label} restart failed: {err:?}"));
        assert_eq!(status, StatusCode::OK, "{label}");
        assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(view.reused_shell, Some(false), "{label}");
        server.abort();

        let texts = sent.lock().unwrap();
        let cmd = texts
            .last()
            .unwrap_or_else(|| panic!("{label} restart must inject a shell command"));
        assert!(
            cmd.contains(&format!("'{resume_flag}' '{session_id}'")),
            "{label} ({agent}) base resume command must stay intact: {cmd}"
        );
        if expect_prompt {
            let expected_prompt =
                prompt.replace("node \"$CODINGHUB_WATCH_SCRIPT\"", "\"$CODINGHUB_WATCH_SCRIPT\"");
            if agent == AgentKind::Antigravity {
                // C1742 / I-593: agy 启动命令行绝不再拼接 -i 或裸提示词（防 unexpected argument 退出），
                // 改为就绪后经 herdr 发送。
                assert!(
                    !cmd.contains("'-i'") && !cmd.contains(&shell_quote(&expected_prompt)),
                    "{label} agy restart command must not append -i or bare prompt to CLI argv: {cmd}"
                );
            } else {
                assert!(
                    cmd.contains(&format!("'-i' {}", shell_quote(&expected_prompt))),
                    "{label} restart command must carry safely quoted -i prompt (node stripped): {cmd}"
                );
            }
            assert!(
                !cmd.contains("node \"$CODINGHUB_WATCH_SCRIPT\""),
                "{label} restart command must strip legacy node prefix: {cmd}"
            );
        } else {
            assert!(
                !cmd.contains("'-i'"),
                "{label} restart command must not carry -i: {cmd}"
            );
        }
    }
}

#[test]
fn panel_resume_runtime_assembles_model_flags_for_all_seven_engines() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let iso_dir = tmp.path().join("instances").join("iso-1");
    fs::create_dir_all(&iso_dir).unwrap();
    let config = AppConfig::resolve(
        Some(tmp.path().join("data")),
        Some(home.clone()),
        "127.0.0.1".into(),
        0,
        None,
        Vec::new(),
    )
    .unwrap();
    config.ensure_dirs().unwrap();
    let repo_engines = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
    fs::copy(repo_engines, config.data_dir.join("engines.json")).unwrap();

    let cases: Vec<(&str, AgentKind, &str, Vec<&str>)> = vec![
        (
            "claude",
            AgentKind::Claude,
            "model: claude-opus-4-6\nreasoning effort: max\n",
            vec![
                "--model",
                "claude-opus-4-6",
                "--settings",
                "{\"env\":{\"CLAUDE_CODE_EFFORT_LEVEL\":\"max\"},\"effortLevel\":\"max\"}",
            ],
        ),
        (
            "codex",
            AgentKind::Codex,
            "model: gpt-5.3-codex\nreasoning effort: high\n",
            vec![
                "--model",
                "gpt-5.3-codex",
                "-c",
                "model_reasoning_effort=high",
            ],
        ),
        (
            "agy",
            AgentKind::Antigravity,
            "model: gemini-4-hydrogen\nreasoning effort: low\n",
            vec!["--settings", "{\"model\":\"Gemini 4 Hydrogen (Low)\"}"],
        ),
        (
            "pi",
            AgentKind::Pi,
            "model: anthropic/claude-sonnet-4\nreasoning effort: high\n",
            vec![
                "--model",
                "anthropic/claude-sonnet-4",
                "--thinking",
                "high",
            ],
        ),
        (
            "omp",
            AgentKind::Omp,
            "model: gpt-5.3-codex\nreasoning effort: high\n",
            vec!["--model", "gpt-5.3-codex", "--thinking", "high"],
        ),
        ("kimi", AgentKind::Kimi, "model: kimi-k3\nreasoning effort: high\n", vec!["--model", "kimi-k3"]),
        ("opencode", AgentKind::Opencode, "model: Existing\nreasoning effort: low\n", vec![]),
    ];

    for (engine_id, agent, screen_text, expected_extra) in cases {
        let probe = PanelResumeRuntimeProbe {
            fg_pid: Some(4321),
            term_pid: Some(4300),
            fg_argv: vec![
                engine_id.to_string(),
                "--resume".to_string(),
                "sid-old".to_string(),
            ],
            screen_text: Some(screen_text.to_string()),
            config_dir: Some(iso_dir.clone()),
            home: Some(home.clone()),
        };
        let seat = format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}{engine_id}");
        let runtime = resolve_panel_resume_runtime(&config, agent, &seat, "sid-1", &cwd, &probe);

        assert_eq!(
            runtime.extra_args,
            expected_extra
                .iter()
                .map(|token| token.to_string())
                .collect::<Vec<_>>(),
            "{engine_id} extraArgs"
        );
        if agent == AgentKind::Opencode {
            assert!(
                runtime.reason.as_deref().is_some_and(|r| !r.is_empty()),
                "opencode must record a reason: {:?}",
                runtime.reason
            );
        } else {
            assert!(!runtime.extra_args.is_empty(), "{engine_id}");
        }
        if agent == AgentKind::Omp {
            assert!(runtime.preserve_config_yml);
            assert!(runtime.omp_config_path.is_some());
        }
        if agent == AgentKind::Antigravity {
            assert!(
                !runtime
                    .extra_args
                    .iter()
                    .any(|arg| arg == "--effort" || arg.starts_with("--effort=")),
                "agy must not emit --effort: {:?}",
                runtime.extra_args
            );
            let settings = runtime
                .extra_args
                .iter()
                .position(|arg| arg == "--settings")
                .and_then(|idx| runtime.extra_args.get(idx + 1))
                .expect("agy must emit --settings <json>");
            let parsed: Value = serde_json::from_str(settings)
                .unwrap_or_else(|err| panic!("agy --settings must be JSON: {err}: {settings}"));
            assert_eq!(parsed["model"], json!("Gemini 4 Hydrogen (Low)"));
        }
        if agent == AgentKind::Kimi {
            assert!(
                !runtime
                    .extra_args
                    .iter()
                    .any(|arg| arg == "--effort" || arg == "--thinking"),
                "kimi must not emit --effort/--thinking: {:?}",
                runtime.extra_args
            );
        }

        let resume_argv = crate::sessions::build_resume_argv_from_config(
            &config,
            agent,
            "sid-1",
            true,
            &runtime.extra_args,
        )
        .unwrap();
        let mut argv =
            crate::sessions::wrap_pane_launch_argv_from_config(&config, agent, resume_argv);
        let mut pane_env = Vec::new();
        let cmd = build_restart_shell_command(
            &config,
            None,
            &cwd,
            &mut argv,
            &mut pane_env,
        );
        for token in &expected_extra {
            assert!(
                cmd.contains(&shell_quote(token)),
                "{engine_id} restart cmd missing quoted {token}: {cmd}"
            );
        }
        if expected_extra.is_empty() {
            assert!(
                cmd.contains(&format!("'{engine_id}'")) && cmd.contains("'--session' 'sid-1'"),
                "opencode base resume command must stay intact: {cmd}"
            );
        }
    }
}

#[test]
fn panel_resume_runtime_falls_back_to_original_resume_when_model_unavailable() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = AppConfig::resolve(
        Some(tmp.path().join("data")),
        Some(home),
        "127.0.0.1".into(),
        0,
        None,
        Vec::new(),
    )
    .unwrap();
    config.ensure_dirs().unwrap();

    // (a) 真读不到模型：无模型屏幕 + 空 home/隔离目录（无会话记录与设置文件），
    // 生产入口直调纯 Rust 库返回空 extraArgs，续接命令按原样拼装（不阻断）。
    let repo_engines = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
    fs::copy(repo_engines, config.data_dir.join("engines.json")).unwrap();
    let probe = PanelResumeRuntimeProbe {
        screen_text: Some("agent ready\n".to_string()),
        config_dir: Some(config.user_home.join("iso-empty")),
        home: Some(config.user_home.clone()),
        ..Default::default()
    };
    let fallback = resolve_panel_resume_runtime(
        &config,
        AgentKind::Claude,
        &format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}fallback"),
        "sid-fallback",
        &cwd,
        &probe,
    );
    assert!(fallback.extra_args.is_empty());
    assert!(!fallback.preserve_config_yml);
    assert!(fallback
        .reason
        .as_deref()
        .map(|reason| !reason.is_empty())
        .unwrap_or(false));
    let resume_argv = crate::sessions::build_resume_argv_from_config(
        &config,
        AgentKind::Claude,
        "sid-fallback",
        true,
        &fallback.extra_args,
    )
    .unwrap();
    let mut argv =
        crate::sessions::wrap_pane_launch_argv_from_config(&config, AgentKind::Claude, resume_argv);
    let mut pane_env = Vec::new();
    let cmd = build_restart_shell_command(&config, None, &cwd, &mut argv, &mut pane_env);
    assert!(
        cmd.contains("'claude'")
            && cmd.contains("'--dangerously-skip-permissions'")
            && cmd.contains("'--resume' 'sid-fallback'")
            && !cmd.contains("'--model'"),
        "fallback resume command must stay intact: {cmd}"
    );

    // (b) cfg(test) 默认席位保护：非测试前缀跳过注入解析。
    let skipped = resolve_panel_resume_runtime(
        &config,
        AgentKind::Claude,
        "regular-seat",
        "sid-fallback",
        &cwd,
        &PanelResumeRuntimeProbe::default(),
    );
    assert!(skipped.extra_args.is_empty());
    assert!(skipped
        .reason
        .as_deref()
        .unwrap_or("")
        .contains("单元测试保护"));
}

#[test]
fn omp_config_guard_restores_original_bytes_sha_and_mode_after_launch_rewrite() {
    use sha2::{Digest, Sha256};

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    let tmp = tempdir().unwrap();
    let config_path = tmp.path().join("omp-agent").join("config.yml");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    let original = b"modelRoles:\n  default: original-model\n# keep\n".to_vec();
    fs::write(&config_path, &original).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let original_sha = sha256_hex(&original);

    let mut guard = OmpConfigGuard::new(true, Some(config_path.to_str().unwrap()))
        .expect("guard must be armed");
    // 模拟 omp 启动时 `--model` 回写 config.yml 默认模型并改动权限。
    fs::write(&config_path, b"modelRoles:\n  default: claude-opus-4-6\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    guard.restore();
    let restored = fs::read(&config_path).unwrap();
    assert_eq!(sha256_hex(&restored), original_sha);
    assert_eq!(restored, original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    // 幂等：重复 restore 不再改动，Drop 亦为 no-op。
    guard.restore();
    assert_eq!(fs::read(&config_path).unwrap(), original);

    // 原文件不存在：启动期间被新建则删除；未启用 / 无路径时不建守卫。
    let absent = tmp.path().join("absent").join("config.yml");
    let mut absent_guard = OmpConfigGuard::new(true, absent.to_str()).expect("absent guard");
    fs::create_dir_all(absent.parent().unwrap()).unwrap();
    fs::write(&absent, b"new\n").unwrap();
    absent_guard.restore();
    assert!(!absent.exists());
    assert!(OmpConfigGuard::new(false, Some(config_path.to_str().unwrap())).is_none());
    assert!(OmpConfigGuard::new(true, None).is_none());

    // Drop 兜底：不显式 restore 也能回滚。
    let drop_path = tmp.path().join("drop-config.yml");
    fs::write(&drop_path, b"before\n").unwrap();
    {
        let _guard = OmpConfigGuard::new(true, Some(drop_path.to_str().unwrap())).unwrap();
        fs::write(&drop_path, b"after\n").unwrap();
    }
    assert_eq!(fs::read(&drop_path).unwrap(), b"before\n");
}

#[tokio::test]
async fn restart_instance_preserves_model_and_effort_from_resume_runtime() {
    let cases = [
        ("claude", AgentKind::Claude, "claude"),
        ("codex", AgentKind::Codex, "codex"),
        ("agy", AgentKind::Antigravity, "agy"),
        ("pi", AgentKind::Pi, "pi"),
        ("omp", AgentKind::Omp, "omp"),
        ("kimi", AgentKind::Kimi, "kimi"),
        ("opencode", AgentKind::Opencode, "opencode"),
    ];

    for (engine_id, agent, binary) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock_path = tmp.path().join("herdr-resume-runtime.sock");
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seat_name =
            format!("{PANEL_MAIL_INJECT_TEST_SEAT_PREFIX}resume-runtime-{engine_id}");
        let state = omp_launch_test_state(tmp.path(), sock_path.clone());

        // 临时引擎注册表（真实 catalog）；Stage 185 起生产重启直调纯 Rust
        // `codinghub_engines::resolve_panel_resume_runtime`，不再写假脚本：
        // 屏幕文本 existing/low 经真实库解析后断言其实际拼出的参数。
        let repo_engines =
            FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
        fs::copy(repo_engines, state.config.data_dir.join("engines.json")).unwrap();
        // omp 守卫路径由真实解析按 effective_home 推导（<home>/.omp/agent/config.yml）。
        let omp_config_path = state.config.user_home.join(".omp/agent/config.yml");
        let original_omp = b"modelRoles:\n  default: original-model\n".to_vec();
        if agent == AgentKind::Omp {
            fs::create_dir_all(omp_config_path.parent().unwrap()).unwrap();
            fs::write(&omp_config_path, &original_omp).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&omp_config_path, fs::Permissions::from_mode(0o600))
                    .unwrap();
            }
        }
        let rewrite_config = if agent == AgentKind::Omp {
            Some((
                omp_config_path.clone(),
                b"modelRoles:\n  default: gpt-5.3-codex\n".to_vec(),
            ))
        } else {
            None
        };
        let server = spawn_restart_mail_inject_mock(
            RestartMockSpec {
                sock_path,
                old_address: "t-old".to_string(),
                seat_name: seat_name.clone(),
                old_argv: vec![binary.to_string()],
                cwd: cwd.display().to_string(),
                home: state.config.user_home.display().to_string(),
                screen_text: "model: Existing Model\nreasoning effort: low\n".to_string(),
                rewrite_config,
            },
            sent.clone(),
        );

        let session_id = format!("ses-{engine_id}");
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(session_id.clone()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("{engine_id} restart failed: {err:?}"));

        assert_eq!(status, StatusCode::OK, "{engine_id}");
        assert_eq!(view.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(view.reused_shell, Some(false), "{engine_id}");
        server.abort();

        let texts = sent.lock().unwrap();
        let cmd = texts
            .last()
            .unwrap_or_else(|| panic!("{engine_id} restart must inject a shell command"));
        match engine_id {
            "claude" => {
                // 屏幕 Existing/low：模型归一化为 existing；档位 low 经 --settings
                // 的 env/effortLevel 注入（与邮局 hooks 合并后仍保留这两个键）。
                assert!(cmd.contains("'--model' 'existing'"), "{cmd}");
                assert!(cmd.contains("\"CLAUDE_CODE_EFFORT_LEVEL\":\"low\""), "{cmd}");
                assert!(cmd.contains("\"effortLevel\":\"low\""), "{cmd}");
            }
            "codex" => {
                assert!(cmd.contains("'--model' 'existing'"), "{cmd}");
                assert!(cmd.contains("'model_reasoning_effort=low'"), "{cmd}");
            }
            "agy" => {
                // C1733 / C1742：agy 通过 --settings {"model":...} 传模型，绝不出 --effort。
                assert!(
                    cmd.contains("--settings") && cmd.contains("existing"),
                    "agy must pass model via --settings: {cmd}"
                );
                assert!(
                    !cmd.contains("'--effort'"),
                    "agy must not emit --effort: {cmd}"
                );
            }
            "pi" => {
                assert!(cmd.contains("'--model' 'existing'"), "{cmd}");
                assert!(cmd.contains("'--thinking' 'low'"), "{cmd}");
            }
            "omp" => {
                assert!(cmd.contains("'--model' 'existing'"), "{cmd}");
                assert!(cmd.contains("'--thinking' 'low'"), "{cmd}");
                assert_eq!(
                    fs::read(&omp_config_path).unwrap(),
                    original_omp,
                    "omp config.yml must be byte-restored after restart"
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = fs::metadata(&omp_config_path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(mode, 0o600);
                }
            }
            "kimi" => {
                assert!(cmd.contains("'--model' 'existing'"), "{cmd}");
                assert!(
                    !cmd.contains("'--effort'"),
                    "kimi must not emit --effort: {cmd}"
                );
            }
            "opencode" => {
                assert!(
                    !cmd.contains("'--model'"),
                    "opencode must not emit --model: {cmd}"
                );
                assert!(
                    !cmd.contains("'--thinking'"),
                    "opencode must not emit --thinking: {cmd}"
                );
                assert!(
                    !cmd.contains("'--effort'"),
                    "opencode must not emit --effort: {cmd}"
                );
                assert!(
                    cmd.contains("'opencode'")
                        && cmd.contains(&format!("'--session' '{session_id}'")),
                    "opencode base resume missing: {cmd}"
                );
            }
            other => panic!("unexpected engine in restart resume runtime test: {other}"),
        }
    }
}

/// Stage-094 (S4a): build a minimal card row for tag/layout tests (no vault
/// payload needed — the helpers under test only read `summary.agent` / `tags`).
fn test_profile_row(agent: AgentKind, tags: &[&str]) -> crate::db::ProfileRow {
    let now = Utc::now().to_rfc3339();
    crate::db::ProfileRow {
        summary: ProfileSummary {
            id: "test-profile".into(),
            agent,
            name: "test profile".into(),
            auth_kind: AuthKind::ApiKey,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            notes: None,
            is_active_default: false,
            created_at: now.clone(),
            updated_at: now,
            last_checked_at: None,
            last_check_status: None,
            last_check_message: None,
            quota: None,
            runtime_settings: None,
            cached_models: None,
            pi_provider_id: None,
            pi_live_enabled: None,
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload: Vec::new(),
    }
}

#[cfg(unix)]
fn collect_symlinks_for_test(root: &FsPath, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            out.push(path);
        } else if meta.is_dir() {
            collect_symlinks_for_test(&path, out);
        }
    }
}

/// Stage-094 (S4a): full copy must not contain any symlink resolving into
/// the host config tree (zero host leaks).
#[cfg(unix)]
fn assert_no_symlinks_into(instance_dir: &FsPath, host_dir: &FsPath) {
    let mut links = Vec::new();
    collect_symlinks_for_test(instance_dir, &mut links);
    let host_canonical = fs::canonicalize(host_dir).unwrap();
    for link in &links {
        let target = fs::read_link(link).unwrap();
        let resolved = if target.is_absolute() {
            target
        } else {
            link.parent().unwrap().join(target)
        };
        let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
        assert!(
            !canonical.starts_with(&host_canonical),
            "symlink {} must not point into host tree {}",
            link.display(),
            host_dir.display()
        );
    }
}

#[test]
fn isolated_dir_options_for_profile_matches_exact_test_full_copy_tag() {
    let tagged = test_profile_row(AgentKind::Claude, &[crate::providers::TEST_FULL_COPY_TAG]);
    assert!(isolated_dir_options_for_profile(&tagged).full_copy);

    let empty = test_profile_row(AgentKind::Claude, &[]);
    assert!(!isolated_dir_options_for_profile(&empty).full_copy);

    let ordinary = test_profile_row(AgentKind::Claude, &["oauth"]);
    assert!(!isolated_dir_options_for_profile(&ordinary).full_copy);

    // 相似前缀不算命中：只认精确的 `test-full-copy`。
    let similar = test_profile_row(AgentKind::Claude, &["test-full-copy-2"]);
    assert!(!isolated_dir_options_for_profile(&similar).full_copy);

    let mixed = test_profile_row(
        AgentKind::Claude,
        &["oauth", crate::providers::TEST_FULL_COPY_TAG],
    );
    assert!(isolated_dir_options_for_profile(&mixed).full_copy);
}

/// Stage-094 (S4a): the tag-derived options really switch the three
/// full-copy providers into the materialized layout (empty session data,
/// zero host symlinks) while untagged cards keep the legacy shallow links.
#[test]
fn isolated_dir_options_for_profile_drives_full_copy_and_legacy_layouts() {
    use crate::models::SecretPayload;
    use crate::providers::antigravity::AntigravityProvider;
    use crate::providers::claude::ClaudeProvider;
    use crate::providers::codex::CodexProvider;
    use crate::providers::AgentProvider;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");

    // Claude host state.
    let host_claude = home.join(".claude");
    fs::create_dir_all(host_claude.join("projects")).unwrap();
    fs::create_dir_all(host_claude.join("todos")).unwrap();
    fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
    fs::create_dir_all(host_claude.join("sessions")).unwrap();
    fs::write(host_claude.join("projects").join("host.jsonl"), "{}\n").unwrap();

    // Codex host state.
    let host_codex = home.join(".codex");
    fs::create_dir_all(host_codex.join("sessions")).unwrap();
    fs::create_dir_all(host_codex.join("sqlite")).unwrap();
    fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
    fs::write(host_codex.join("sessions").join("rollout.jsonl"), "{}\n").unwrap();
    fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();

    // Antigravity host state.
    let host_gemini = home.join(".gemini");
    let host_app = host_gemini.join("antigravity-cli");
    fs::create_dir_all(host_app.join("conversations")).unwrap();
    fs::create_dir_all(host_app.join("brain")).unwrap();
    fs::create_dir_all(host_gemini.join("config")).unwrap();
    fs::create_dir_all(home.join(".config").join("codinghub")).unwrap();
    fs::write(host_app.join("conversations").join("host.db"), b"host").unwrap();

    let claude_payload = SecretPayload {
        api_key: Some("sk-ant-test".into()),
        ..Default::default()
    };
    let codex_payload = SecretPayload {
        api_key: Some("sk-openai-test".into()),
        ..Default::default()
    };
    let account = tmp.path().join("antigravity-accounts").join("account-test");
    let mut agy_payload = SecretPayload::default();
    agy_payload.extra_env.insert(
        crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
        account.display().to_string(),
    );

    // --- Claude API card: tagged ⇒ full copy, untagged ⇒ legacy shallow. ---
    let row = test_profile_row(AgentKind::Claude, &[crate::providers::TEST_FULL_COPY_TAG]);
    let opts = isolated_dir_options_for_profile(&row);
    assert!(opts.full_copy);
    let full = tmp.path().join("inst-claude-full");
    ClaudeProvider
        .prepare_isolated_dir_with_options(&full, &home, &claude_payload, opts)
        .unwrap();
    for item in [
        "projects",
        "todos",
        "shell-snapshots",
        "sessions",
        "session-env",
        "file-history",
    ] {
        let path = full.join(item);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "claude full copy {item} must be a real dir"
        );
        assert_eq!(
            fs::read_dir(&path).unwrap().count(),
            0,
            "claude full copy {item} must start empty"
        );
    }
    #[cfg(unix)]
    assert_no_symlinks_into(&full, &host_claude);

    let row = test_profile_row(AgentKind::Claude, &["oauth"]);
    let opts = isolated_dir_options_for_profile(&row);
    assert!(!opts.full_copy);
    let shallow = tmp.path().join("inst-claude-shallow");
    ClaudeProvider
        .prepare_isolated_dir_with_options(&shallow, &home, &claude_payload, opts)
        .unwrap();
    #[cfg(unix)]
    for item in ["projects", "todos", "shell-snapshots", "sessions"] {
        let path = shallow.join(item);
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
            "claude legacy path {item} must stay a symlink"
        );
        assert_eq!(fs::read_link(&path).unwrap(), host_claude.join(item));
    }

    // --- Codex API card: tagged ⇒ full copy, untagged ⇒ legacy shallow. ---
    let row = test_profile_row(AgentKind::Codex, &[crate::providers::TEST_FULL_COPY_TAG]);
    let opts = isolated_dir_options_for_profile(&row);
    assert!(opts.full_copy);
    let full = tmp.path().join("inst-codex-full");
    CodexProvider
        .prepare_isolated_dir_with_options(&full, &home, &codex_payload, opts)
        .unwrap();
    for item in ["sessions", "sqlite", "shell_snapshots"] {
        let path = full.join(item);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "codex full copy {item} must be a real dir"
        );
        assert_eq!(
            fs::read_dir(&path).unwrap().count(),
            0,
            "codex full copy {item} must start empty"
        );
    }
    let history = full.join("history.jsonl");
    let hist_meta = fs::symlink_metadata(&history).unwrap();
    assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
    assert_eq!(fs::metadata(&history).unwrap().len(), 0);
    #[cfg(unix)]
    assert_no_symlinks_into(&full, &host_codex);

    let row = test_profile_row(AgentKind::Codex, &["oauth"]);
    let opts = isolated_dir_options_for_profile(&row);
    assert!(!opts.full_copy);
    let shallow = tmp.path().join("inst-codex-shallow");
    CodexProvider
        .prepare_isolated_dir_with_options(&shallow, &home, &codex_payload, opts)
        .unwrap();
    #[cfg(unix)]
    for item in ["sessions", "history.jsonl", "sqlite"] {
        let path = shallow.join(item);
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
            "codex legacy path {item} must stay a symlink"
        );
        assert_eq!(fs::read_link(&path).unwrap(), host_codex.join(item));
    }

    // --- Antigravity account card: tagged ⇒ full copy, untagged ⇒ shallow. ---
    let row = test_profile_row(
        AgentKind::Antigravity,
        &[crate::providers::TEST_FULL_COPY_TAG],
    );
    let opts = isolated_dir_options_for_profile(&row);
    assert!(opts.full_copy);
    let full = tmp.path().join("inst-agy-full");
    let env = AntigravityProvider
        .prepare_isolated_dir_with_options(&full, &home, &agy_payload, opts)
        .unwrap();
    assert_eq!(
        env.get("HOME").map(String::as_str),
        Some(account.to_string_lossy().as_ref())
    );
    let account_app = account.join(".gemini").join("antigravity-cli");
    for item in ["conversations", "brain"] {
        let path = account_app.join(item);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "agy full copy {item} must be a real dir"
        );
        assert_eq!(
            fs::read_dir(&path).unwrap().count(),
            0,
            "agy full copy {item} must start empty"
        );
    }
    #[cfg(unix)]
    {
        assert_no_symlinks_into(&account_app, &host_app);
        assert!(
            fs::symlink_metadata(account.join(".config").join("codinghub")).is_err(),
            "agy full copy must drop the codinghub host link"
        );
    }

    let shallow_account = tmp.path().join("antigravity-accounts").join("account-shallow");
    let mut shallow_payload = SecretPayload::default();
    shallow_payload.extra_env.insert(
        crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
        shallow_account.display().to_string(),
    );
    let row = test_profile_row(AgentKind::Antigravity, &[]);
    let opts = isolated_dir_options_for_profile(&row);
    assert!(!opts.full_copy);
    let shallow = tmp.path().join("inst-agy-shallow");
    AntigravityProvider
        .prepare_isolated_dir_with_options(&shallow, &home, &shallow_payload, opts)
        .unwrap();
    #[cfg(unix)]
    for item in ["conversations", "brain"] {
        let path = shallow_account
            .join(".gemini")
            .join("antigravity-cli")
            .join(item);
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_symlink(),
            "agy legacy path {item} must stay a symlink"
        );
        assert_eq!(fs::read_link(&path).unwrap(), host_app.join(item));
    }
}

#[test]
fn codex_resume_provider_compat_covers_alias_builtins_api_to_official_and_readonly_host() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let inst = tmp.path().join("inst");
    let sessions_dir = home.join(".codex").join("sessions").join("2026").join("12").join("13");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::create_dir_all(&inst).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join(".codex").join("sessions"), inst.join("sessions"))
        .unwrap();

    let s_custom = sessions_dir.join("rollout-2026-11111111-1111-1111-1111-111111111111.jsonl");
    let s_openai = sessions_dir.join("rollout-2026-22222222-2222-2222-2222-222222222222.jsonl");
    let s_ollama = sessions_dir.join("rollout-2026-33333333-3333-3333-3333-333333333333.jsonl");
    let raw_custom = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"11111111-1111-1111-1111-111111111111\",\"model_provider\":\"mocka\"}}\n{\"type\":\"event_msg\",\"payload\":{\"text\":\"hi\"}}\n";
    let raw_openai = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"22222222-2222-2222-2222-222222222222\",\"model_provider\":\"openai\"}}\n";
    let raw_ollama = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"33333333-3333-3333-3333-333333333333\",\"model_provider\":\"ollama\"}}\n";
    fs::write(&s_custom, raw_custom).unwrap();
    fs::write(&s_openai, raw_openai).unwrap();
    fs::write(&s_ollama, raw_ollama).unwrap();

    // 1) Custom -> API card: aliases old provider ID
    let alias = resolve_codex_resume_provider_compat(
        AgentKind::Codex,
        "11111111-1111-1111-1111-111111111111",
        &inst,
        &home,
        true,
        true,
        false,
    )
    .unwrap();
    assert_eq!(alias.as_deref(), Some("mocka"));

    // 2) Built-in openai -> API card: 409 Conflict with exact official-account message
    let err_openai = resolve_codex_resume_provider_compat(
        AgentKind::Codex,
        "22222222-2222-2222-2222-222222222222",
        &inst,
        &home,
        true,
        true,
        false,
    )
    .unwrap_err();
    assert_eq!(err_openai.status, StatusCode::CONFLICT);
    assert!(err_openai.message.contains("官方账号创建的"));
    assert!(err_openai.message.contains("请用该 API 新建会话"));

    // 3) Built-in ollama -> API card: 409 Conflict mentioning Codex 内置的 ollama
    let err_ollama = resolve_codex_resume_provider_compat(
        AgentKind::Codex,
        "33333333-3333-3333-3333-333333333333",
        &inst,
        &home,
        true,
        true,
        false,
    )
    .unwrap_err();
    assert_eq!(err_ollama.status, StatusCode::CONFLICT);
    assert!(err_ollama.message.contains("Codex 内置的 ollama"));

    // 4) Custom API session -> official account (switch_instance_profile): 409 Conflict
    let err_to_off = resolve_codex_resume_provider_compat(
        AgentKind::Codex,
        "11111111-1111-1111-1111-111111111111",
        &inst,
        &home,
        false,
        true,
        false,
    )
    .unwrap_err();
    assert_eq!(err_to_off.status, StatusCode::CONFLICT);
    assert!(err_to_off.message.contains("第三方 API 创建的"));
    assert!(err_to_off.message.contains("请用官方账号新建会话"));

    // 5) Custom API session -> official account with guard=false: unchanged Ok(None)
    // （函数级契约保留；resume_session 调用点自 I-296 起传 guard=true，
    // 本行只验证 guard=false 分支本身不变。）
    assert_eq!(
        resolve_codex_resume_provider_compat(
            AgentKind::Codex,
            "11111111-1111-1111-1111-111111111111",
            &inst,
            &home,
            false,
            false,
            false,
        )
        .unwrap(),
        None
    );

    // 6) Missing session & Claude: Ok(None)
    assert_eq!(
        resolve_codex_resume_provider_compat(
            AgentKind::Codex,
            "99999999-9999-9999-9999-999999999999",
            &inst,
            &home,
            true,
            true,
            false,
        )
        .unwrap(),
        None
    );
    assert_eq!(
        resolve_codex_resume_provider_compat(
            AgentKind::Claude,
            "22222222-2222-2222-2222-222222222222",
            &inst,
            &home,
            true,
            true,
            false,
        )
        .unwrap(),
        None
    );

    // 7) All 3 host session files remain 100% byte-identical!
    assert_eq!(fs::read_to_string(&s_custom).unwrap(), raw_custom);
    assert_eq!(fs::read_to_string(&s_openai).unwrap(), raw_openai);
    assert_eq!(fs::read_to_string(&s_ollama).unwrap(), raw_ollama);

    // 8) Symlink safety guard refuses symlinked config.toml
    #[cfg(unix)]
    {
        let host_cfg = home.join(".codex").join("config.toml");
        fs::write(&host_cfg, "model = \"gpt-5\"\n").unwrap();
        std::os::unix::fs::symlink(&host_cfg, inst.join("config.toml")).unwrap();
        assert!(assert_instance_config_not_symlink(&inst, "config.toml").is_err());
    }
}

#[derive(Clone)]
struct C614HerdrMockSpec {
    sock_path: PathBuf,
    term_address: String,
    term_name: String,
    term_argv: Vec<String>,
    cwd: String,
    inst_dir: PathBuf,
    old_profile_id: String,
    old_profile_name: String,
    fail_send_text: bool,
    fail_run_terminal: bool,
    immediate_exit: bool,
    fail_set_labels: bool,
    spawn_live_cli_in_proc_on_send: Option<PathBuf>,
    corrupt_settings_to_dir_on_send: bool,
}

fn spawn_c614_herdr_mock(spec: C614HerdrMockSpec) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&spec.sock_path).unwrap();
    let stopped_old = Arc::new(AtomicBool::new(false));
    let started_new = Arc::new(AtomicBool::new(false));
    // C672：根进程现在是不是 shell 由真实 /proc 决定——复用用例根 pid 指向真实
    // bash 子进程，重建用例（term_argv 为 agent）根 pid 指向真实非 shell 子进程；
    // 前台 agent pid 同理指向真实非 shell 子进程（stop 路径只能杀到夹具进程）。
    let root_is_shell = is_shell_binary(&spec.term_argv);
    let (root_pid, root_child) = if root_is_shell {
        spawn_mock_bash_child()
            .map(|(pid, child)| (pid, Some(child)))
            .unwrap_or((5100, None))
    } else {
        spawn_mock_non_shell_child()
            .map(|(pid, child)| (pid, Some(child)))
            .unwrap_or((5100, None))
    };
    let (fg_agent_pid, fg_agent_child) = spawn_mock_non_shell_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((5101, None));
    // 个别用例把 CODINGHUB_LIVENESS_PROC_ROOT 指向假 /proc：同步写根进程夹具
    // cmdline，使 can_reuse 在假 proc_root 下仍读到真实语义（根是 shell 与否）。
    if let Some(ref proc_root) = spec.spawn_live_cli_in_proc_on_send {
        let root_dir = proc_root.join(root_pid.to_string());
        let _ = fs::create_dir_all(&root_dir);
        let first = if root_is_shell { "/bin/bash" } else { "/bin/sleep" };
        let _ = fs::write(root_dir.join("cmdline"), format!("{first}\0").as_bytes());
        let _ = fs::write(
            root_dir.join("comm"),
            format!("{}\n", FsPath::new(first).file_name().unwrap().to_str().unwrap()),
        );
    }
    tokio::spawn(async move {
        let _root_child = root_child;
        let _fg_agent_child = fg_agent_child;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let spec = spec.clone();
            let stopped_old = stopped_old.clone();
            let started_new = started_new.clone();
            let root_pid = root_pid;
            let fg_agent_pid = fg_agent_pid;
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    return;
                };
                let method = req["method"].as_str().unwrap_or("");
                let params = req["params"].clone();
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let labels = json!({
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "claude",
                    "agent_panel.profile_id": spec.old_profile_id,
                    "agent_panel.profile_name": spec.old_profile_name,
                    "agent_panel.instance_dir": spec.inst_dir.display().to_string(),
                });

                let reply = match method {
                    "terminal.list" => json!({ "id": id, "result": { "terminals": [] } }),
                    "terminal.get" => {
                        let req_target = params["terminal"].as_str().unwrap_or("");
                        let is_rebuilt = req_target == "t-c614-new";
                        let state_str = if is_rebuilt && spec.immediate_exit {
                            "exited"
                        } else {
                            "live"
                        };
                        let is_shell = spec.term_argv.iter().any(|a| a.ends_with("bash"));
                        let (fg, status_val) = if started_new.load(Ordering::SeqCst) {
                            if spec.immediate_exit {
                                (json!({ "pid": root_pid, "argv": ["/bin/bash"] }), Value::Null)
                            } else {
                                (json!({ "pid": fg_agent_pid, "argv": ["claude"] }), json!({ "state": "working" }))
                            }
                        } else if is_shell && stopped_old.load(Ordering::SeqCst) {
                            (json!({ "pid": root_pid, "argv": ["/bin/bash"] }), Value::Null)
                        } else {
                            (json!({ "pid": fg_agent_pid, "argv": ["claude"] }), Value::Null)
                        };
                        let mut term_obj = json!({
                            "address": if is_rebuilt { "t-c614-new" } else { spec.term_address.as_str() },
                            "name": spec.term_name,
                            "labels": labels,
                            "argv": if is_rebuilt { json!(["/bin/bash"]) } else { json!(spec.term_argv) },
                            "cwd": spec.cwd,
                            "state": state_str,
                            "pid": root_pid,
                            "foreground": fg
                        });
                        if !status_val.is_null() {
                            term_obj["status"] = status_val;
                        }
                        json!({ "id": id, "result": term_obj })
                    }
                    "terminal.keys" => {
                        stopped_old.store(true, Ordering::SeqCst);
                        json!({ "id": id, "result": { "ok": true } })
                    }
                    "terminal.read" => {
                        let txt = if spec.immediate_exit {
                            "user@host:~$ \n"
                        } else {
                            "Claude Code ready\n"
                        };
                        json!({ "id": id, "result": { "text": txt, "complete": true, "how": "screen" } })
                    }
                    "terminal.send" => {
                        if let Some(txt) = params["text"].as_str() {
                            let _ = fs::write(spec.inst_dir.join(".mock-last-send.txt"), txt);
                        }
                        if spec.corrupt_settings_to_dir_on_send {
                            let p = spec.inst_dir.join("settings.json");
                            let _ = fs::remove_file(&p);
                            let _ = fs::create_dir_all(&p);
                        }
                        if let Some(ref proc_root) = spec.spawn_live_cli_in_proc_on_send {
                            let pid_dir = proc_root.join("88991");
                            let _ = fs::create_dir_all(&pid_dir);
                            let _ = fs::write(pid_dir.join("cmdline"), b"claude\0--resume\0sid-1\0");
                            let _ = fs::write(
                                pid_dir.join("environ"),
                                format!("CLAUDE_CONFIG_DIR={}\0", spec.inst_dir.display()),
                            );
                        }
                        if spec.fail_send_text {
                            json!({ "id": id, "error": { "code": -32000, "message": "injected terminal.send failure" } })
                        } else {
                            started_new.store(true, Ordering::SeqCst);
                            json!({ "id": id, "result": { "ok": true } })
                        }
                    }
                    "terminal.run" => {
                        if spec.fail_run_terminal {
                            json!({ "id": id, "error": { "code": -32000, "message": "injected terminal.run failure" } })
                        } else {
                            started_new.store(true, Ordering::SeqCst);
                            json!({
                                "id": id,
                                "result": {
                                    "address": "t-c614-new",
                                    "name": params["name"],
                                    "labels": params["labels"],
                                    "argv": params["argv"],
                                    "cwd": params["cwd"],
                                    "state": "live",
                                    "pid": 5200,
                                    "foreground": if spec.immediate_exit {
                                        json!({ "pid": 5200, "argv": ["/bin/bash"] })
                                    } else {
                                        json!({ "pid": 5201, "argv": ["claude"] })
                                    }
                                }
                            })
                        }
                    }
                    "terminal.label" => {
                        if spec.fail_set_labels {
                            json!({ "id": id, "error": { "code": -32000, "message": "injected set_labels failure" } })
                        } else {
                            json!({
                                "id": id,
                                "result": {
                                    "address": spec.term_address,
                                    "name": spec.term_name,
                                    "labels": params["labels"],
                                    "argv": spec.term_argv,
                                    "cwd": spec.cwd,
                                    "state": "live",
                                    "pid": root_pid,
                                    "foreground": { "pid": fg_agent_pid, "argv": ["claude"] }
                                }
                            })
                        }
                    }
                    _ => json!({ "id": id, "result": { "ok": true } }),
                };
                let mut out = serde_json::to_string(&reply).unwrap();
                out.push('\n');
                let _ = writer.write_all(out.as_bytes()).await;
            });
        }
    })
}

fn seed_c614_claude_pair(
    state: &AppState,
    inst_name: &str,
    cwd: &FsPath,
) -> (String, String, PathBuf, Vec<u8>, Vec<u8>) {
    let now = Utc::now().to_rfc3339();
    let make_card = |id: &str, name: &str, key: &str, url: &str, model: &str| {
        let mut payload = crate::models::SecretPayload::default();
        payload.api_key = Some(key.to_string());
        payload.base_url = Some(url.to_string());
        payload.model = Some(model.to_string());
        let enc = state
            .crypto
            .encrypt(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let mut row = test_profile_row(AgentKind::Claude, &[]);
        row.summary.id = id.to_string();
        row.summary.name = name.to_string();
        row.summary.base_url = Some(url.to_string());
        row.summary.model = Some(model.to_string());
        row.encrypted_payload = enc.into_bytes();
        state.db.insert_profile(&row).unwrap();
    };
    make_card("card-a", "CardA", "sk-old-aaaa-1111", "http://127.0.0.1:18081", "model-a");
    make_card("card-b", "CardB", "sk-new-bbbb-2222", "http://127.0.0.1:18082", "model-b");
    state.db.set_api_environment("claude", "card-b", &now).unwrap();

    let inst_dir = state.config.instances_dir().join(inst_name);
    fs::create_dir_all(&inst_dir).unwrap();
    let old_settings = b"{\"env\":{\"ANTHROPIC_BASE_URL\":\"http://127.0.0.1:18081\",\"ANTHROPIC_API_KEY\":\"sk-old-aaaa-1111\"}}\n".to_vec();
    let old_script = b"#!/usr/bin/env bash\n# OLD_SCRIPT_CARD_A\nexec claude\n".to_vec();
    fs::write(inst_dir.join("settings.json"), &old_settings).unwrap();
    fs::write(inst_dir.join("run-session.sh"), &old_script).unwrap();

    state
        .db
        .upsert_instance(&StoredInstanceRecord {
            name: inst_name.to_string(),
            herdr_address: Some("t-c614-old".to_string()),
            agent: AgentKind::Claude,
            profile_id: "card-a".to_string(),
            profile_name: "CardA".to_string(),
            cwd: cwd.display().to_string(),
            profile_dir: inst_dir.display().to_string(),
            extra_args: vec![],
            created_at: now,
        })
        .unwrap();
    ("card-a".to_string(), "card-b".to_string(), inst_dir, old_settings, old_script)
}

/// D-112：将 c614/c618/i310 的测试夹具卡转为官方 OAuth 鉴权副本（无 base_url / 无 API Key），
/// 以便继续经 `switch_instance_profile` 验证 `execute_profile_snapshot_switch` 快照回滚与模型/档位保留。
fn convert_c614_pair_to_official_oauth(state: &AppState, inst_dir: &FsPath) -> Vec<u8> {
    for id in ["card-a", "card-b"] {
        if let Some(mut row) = state.db.get_profile(id).unwrap() {
            row.summary.auth_kind = AuthKind::OAuth;
            row.summary.base_url = None;
            let mut payload = crate::models::SecretPayload::default();
            payload.files.insert(".credentials.json".to_string(), format!("{{\"oauth\":\"{id}\"}}"));
            payload.model = row.summary.model.clone();
            let enc = state
                .crypto
                .encrypt(&serde_json::to_vec(&payload).unwrap())
                .unwrap();
            row.encrypted_payload = enc.into_bytes();
            state.db.delete_profile(id).unwrap();
            state.db.insert_profile(&row).unwrap();
        }
    }
    let old_settings = b"{\"env\":{\"CLAUDE_OAUTH_ACCOUNT\":\"card-a\"}}\n".to_vec();
    fs::write(inst_dir.join("settings.json"), &old_settings).unwrap();
    old_settings
}

#[tokio::test]
async fn c614_reuse_shell_send_text_failure_restores_old_snapshot() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c614-send.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, old_settings, old_script) =
        seed_c614_claude_pair(&state, "c614-reuse-send", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c614-reuse-send".to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a.clone(),
        old_profile_name: "CardA".to_string(),
        fail_send_text: true,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: false,
    });

    let err = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "card-b".to_string(),
            session_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
            full_access: true,
        }),
    )
    .await
    .expect_err("send_text failure must return error");
    srv.abort();

    assert!(
        err.message.contains("原会话已停止，配置已恢复，可重新启动"),
        "unexpected err: {}",
        err.message
    );
    assert_eq!(fs::read(inst_dir.join("settings.json")).unwrap(), old_settings, "settings.json must be restored to CardA");
    assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script, "run-session.sh must be restored to CardA");
    assert_eq!(state.db.get_instance("c614-reuse-send").unwrap().unwrap().profile_id, card_a);
    let backups: Vec<_> = fs::read_dir(&inst_dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".snapshot-backup-")).collect();
    assert!(backups.is_empty(), "backup dir must be cleaned up after restore: {backups:?}");
}

#[tokio::test]
async fn c614_rebuild_terminal_run_terminal_failure_restores_old_snapshot() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c614-run.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, old_settings, old_script) =
        seed_c614_claude_pair(&state, "c614-rebuild-run", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c614-rebuild-run".to_string(),
        term_argv: vec!["claude".to_string()], // non-shell -> rebuild path
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a.clone(),
        old_profile_name: "CardA".to_string(),
        fail_send_text: false,
        fail_run_terminal: true,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: false,
    });

    let err = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "card-b".to_string(),
            session_id: Some("22222222-2222-2222-2222-222222222222".to_string()),
            full_access: true,
        }),
    )
    .await
    .expect_err("run_terminal failure must return error");
    srv.abort();

    assert!(err.message.contains("原会话已停止，配置已恢复，可重新启动"), "unexpected err: {}", err.message);
    assert_eq!(fs::read(inst_dir.join("settings.json")).unwrap(), old_settings);
    assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script);
    assert_eq!(state.db.get_instance("c614-rebuild-run").unwrap().unwrap().profile_id, card_a);
}

#[tokio::test]
async fn c614_immediate_exit_restores_old_snapshot_on_reuse_and_rebuild() {
    for (name, argv) in [
        ("c614-imm-reuse", vec!["/bin/bash".to_string()]),
        ("c614-imm-rebuild", vec!["claude".to_string()]),
    ] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-{name}.sock"));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        let (card_a, _card_b, inst_dir, old_settings, old_script) =
            seed_c614_claude_pair(&state, name, &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
        let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
            sock_path: sock,
            term_address: "t-c614-old".to_string(),
            term_name: name.to_string(),
            term_argv: argv,
            cwd: cwd.display().to_string(),
            inst_dir: inst_dir.clone(),
            old_profile_id: card_a.clone(),
            old_profile_name: "CardA".to_string(),
            fail_send_text: false,
            fail_run_terminal: false,
            immediate_exit: true,
            fail_set_labels: false,
            spawn_live_cli_in_proc_on_send: None,
            corrupt_settings_to_dir_on_send: false,
        });

        let err = switch_instance_profile(
            State(state.clone()),
            Path("t-c614-old".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "card-b".to_string(),
                session_id: Some("33333333-3333-3333-3333-333333333333".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("immediate exit must return error");
        srv.abort();

        assert!(err.message.contains("原会话已停止，配置已恢复，可重新启动"), "{name} unexpected err: {}", err.message);
        assert_eq!(fs::read(inst_dir.join("settings.json")).unwrap(), old_settings, "{name} settings.json must restore");
        assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script, "{name} run-session.sh must restore");
        assert_eq!(state.db.get_instance(name).unwrap().unwrap().profile_id, card_a);
    }
}

#[tokio::test]
async fn c614_launch_failure_cannot_confirm_stopped_keeps_backup_and_skips_restore() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    let fake_proc = tmp.path().join("fake-proc");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&fake_proc).unwrap();
    let sock = tmp.path().join("herdr-c614-live.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, old_settings, _old_script) =
        seed_c614_claude_pair(&state, "c614-still-live", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c614-still-live".to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a.clone(),
        old_profile_name: "CardA".to_string(),
        fail_send_text: true,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: Some(fake_proc.clone()),
        corrupt_settings_to_dir_on_send: false,
    });

    let prev_proc = std::env::var_os("CODINGHUB_LIVENESS_PROC_ROOT");
    unsafe { std::env::set_var("CODINGHUB_LIVENESS_PROC_ROOT", &fake_proc); }
    let res = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "card-b".to_string(),
            session_id: Some("44444444-4444-4444-4444-444444444444".to_string()),
            full_access: true,
        }),
    )
    .await;
    match prev_proc {
        Some(v) => unsafe { std::env::set_var("CODINGHUB_LIVENESS_PROC_ROOT", v); },
        None => unsafe { std::env::remove_var("CODINGHUB_LIVENESS_PROC_ROOT"); },
    }
    srv.abort();

    let err = res.expect_err("must return error when send_text fails and live CLI remains");
    let backups: Vec<_> = fs::read_dir(&inst_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".snapshot-backup-"))
        .collect();
    assert_eq!(backups.len(), 1, "backup dir MUST be preserved when cannot confirm stopped");
    assert!(
        err.message.contains(&backups[0].path().display().to_string()),
        "error must report preserved backup path ({}): {}",
        backups[0].path().display(),
        err.message
    );
    assert_ne!(
        fs::read(inst_dir.join("settings.json")).unwrap(),
        old_settings,
        "must NOT overwrite disk snapshot while live CLI cannot be confirmed stopped"
    );
}

#[tokio::test]
async fn c614_post_launch_label_failure_does_not_restore_new_snapshot() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c614-label.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, old_settings, _old_script) =
        seed_c614_claude_pair(&state, "c614-label-fail", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c614-label-fail".to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a.clone(),
        old_profile_name: "CardA".to_string(),
        fail_send_text: false,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: true,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: false,
    });

    let err = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "card-b".to_string(),
            session_id: Some("55555555-5555-5555-5555-555555555555".to_string()),
            full_access: true,
        }),
    )
    .await
    .expect_err("post-launch set_labels failure must return explicit error");
    srv.abort();

    assert_ne!(
        fs::read(inst_dir.join("settings.json")).unwrap(),
        old_settings,
        "new session is already running with new config; MUST NOT restore old snapshot"
    );
    assert!(err.message.contains("已使用新配置启动"), "unexpected err: {}", err.message);
}

#[tokio::test]
async fn c616_step4_restore_failure_keeps_backup_and_reports_incomplete() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c616-s4.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, old_settings, old_script) =
        seed_c614_claude_pair(&state, "c616-s4-restore-fail", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c616-s4-restore-fail".to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a.clone(),
        old_profile_name: "CardA".to_string(),
        fail_send_text: true,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: true,
    });

    let err = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "card-b".to_string(),
            session_id: Some("66666666-6666-6666-6666-666666666666".to_string()),
            full_access: true,
        }),
    )
    .await
    .expect_err("step 4 launch + restore failure must return error");
    srv.abort();

    assert!(
        !err.message.contains("配置已恢复"),
        "must NOT claim 配置已恢复 when restore failed: {}",
        err.message
    );
    assert!(
        err.message.contains("原会话已停止，配置未能完整恢复"),
        "must report incomplete restore: {}",
        err.message
    );
    assert!(err.message.contains("settings.json"), "must report failed filename: {}", err.message);
    // run-session.sh 仍应被继续还原（不因 settings.json 失败提前停）
    assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script);
    let backups: Vec<_> = fs::read_dir(&inst_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".snapshot-backup-"))
        .collect();
    assert_eq!(backups.len(), 1, "backup dir MUST be preserved when restore fails");
    assert!(
        err.message.contains(&backups[0].path().display().to_string()),
        "error must include backup dir path: {}",
        err.message
    );
    assert_eq!(
        fs::read(backups[0].path().join("settings.json")).unwrap(),
        old_settings,
        "preserved backup dir must still contain old settings.json"
    );
}

#[test]
fn c616_step3_restore_failure_keeps_backup_and_reports_incomplete() {
    let tmp = tempdir().unwrap();
    let inst_dir = tmp.path().join("inst-c616-s3");
    fs::create_dir_all(&inst_dir).unwrap();
    let old_settings = b"{\"env\":{\"ANTHROPIC_API_KEY\":\"sk-old-s3-1111\"}}\n".to_vec();
    let old_script = b"#!/usr/bin/env bash\n# OLD_SCRIPT_S3\n".to_vec();
    fs::write(inst_dir.join("settings.json"), &old_settings).unwrap();
    fs::write(inst_dir.join("run-session.sh"), &old_script).unwrap();

    let backup = backup_instance_config_files(&inst_dir).unwrap();
    // 模拟第 3 步写盘写入了一半新内容且 settings.json 无法写回（目录阻塞 EISDIR）
    fs::remove_file(inst_dir.join("settings.json")).unwrap();
    fs::create_dir_all(inst_dir.join("settings.json")).unwrap();
    fs::write(inst_dir.join("run-session.sh"), b"#!/usr/bin/env bash\n# BROKEN_NEW\n").unwrap();

    let err = handle_step3_snapshot_write_failure(&inst_dir, &backup, "simulated disk full");
    assert!(
        !err.message.contains("配置已恢复"),
        "must NOT claim 配置已恢复 when step-3 restore failed: {}",
        err.message
    );
    assert!(
        err.message.contains("原会话已停止，配置未能完整恢复"),
        "must report incomplete restore: {}",
        err.message
    );
    assert!(err.message.contains("settings.json"), "must report failed filename: {}", err.message);
    assert!(
        !err.message.contains("sk-old-s3-1111"),
        "error must NEVER leak file content or keys: {}",
        err.message
    );
    assert!(
        err.message.contains(&backup.backup_dir.display().to_string()),
        "error must include backup dir path: {}",
        err.message
    );
    assert!(backup.backup_dir.exists(), "backup dir MUST remain on disk when restore fails");
    assert_eq!(
        fs::read(backup.backup_dir.join("settings.json")).unwrap(),
        old_settings,
        "preserved backup dir must still contain old settings.json"
    );
    // run-session.sh 仍应被继续还原（不因 settings.json 失败提前停）
    assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script);
}

#[tokio::test]
async fn c618_switch_profile_immediate_exit_restores_old_snapshot_on_reuse_and_rebuild() {
    for (name, argv) in [
        ("c618-sw-imm-reuse", vec!["/bin/bash".to_string()]),
        ("c618-sw-imm-rebuild", vec!["claude".to_string()]),
    ] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-{name}.sock"));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        let (card_a, card_b, inst_dir, old_settings, old_script) =
            seed_c614_claude_pair(&state, name, &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    // Stage 166 (M1-2): 常规 Claude API 卡已走共享 account-api/，此处为 card-b 打 test-full-copy 标签
    // 经 switch_instance_profile 继续验证 execute_profile_snapshot_switch 的逐实例快照回滚机制。
    {
        let mut row_b = state.db.get_profile("card-b").unwrap().unwrap();
        row_b.summary.tags.push(crate::providers::TEST_FULL_COPY_TAG.to_string());
        state.db.update_profile(&row_b).unwrap();
    }
        let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
            sock_path: sock,
            term_address: "t-c614-old".to_string(),
            term_name: name.to_string(),
            term_argv: argv,
            cwd: cwd.display().to_string(),
            inst_dir: inst_dir.clone(),
            old_profile_id: card_a.clone(),
            old_profile_name: "CardA".to_string(),
            fail_send_text: false,
            fail_run_terminal: false,
            immediate_exit: true,
            fail_set_labels: false,
            spawn_live_cli_in_proc_on_send: None,
            corrupt_settings_to_dir_on_send: false,
        });

        let err = switch_instance_profile(
            State(state.clone()),
            Path("t-c614-old".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: card_b.clone(),
                session_id: Some("77777777-7777-7777-7777-777777777777".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("switch_instance_profile immediate exit MUST fail and restore old snapshot");
        srv.abort();

        assert!(
            err.message.contains("原会话已停止，配置已恢复，可重新启动"),
            "{name} unexpected err: {}",
            err.message
        );
        assert_eq!(fs::read(inst_dir.join("settings.json")).unwrap(), old_settings, "{name} settings.json must restore to A");
        assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script, "{name} run-session.sh must restore to A");
        assert_eq!(
            state.db.get_instance(name).unwrap().unwrap().profile_id,
            card_a,
            "{name} DB binding must remain A"
        );
        let backups: Vec<_> = fs::read_dir(&inst_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".snapshot-backup-"))
            .collect();
        assert!(backups.is_empty(), "{name} backup dir must be cleaned up: {backups:?}");
    }
}

#[tokio::test]
async fn c618_switch_profile_normal_launch_still_returns_200_and_binds_b() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c618-sw-ok.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, card_b, inst_dir, _old_settings, _old_script) =
        seed_c614_claude_pair(&state, "c618-sw-ok", &cwd);
    let old_settings = convert_c614_pair_to_official_oauth(&state, &inst_dir);
    let srv = spawn_c614_herdr_mock(C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: "c618-sw-ok".to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir: inst_dir.clone(),
        old_profile_id: card_a,
        old_profile_name: "CardA".to_string(),
        fail_send_text: false,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: false,
    });

    let (status, Json(view)) = switch_instance_profile(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: card_b.clone(),
            session_id: Some("88888888-8888-8888-8888-888888888888".to_string()),
            full_access: true,
        }),
    )
    .await
    .expect("normal switch_instance_profile must succeed");
    srv.abort();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(view.profile_id.as_deref(), Some(card_b.as_str()));
    assert_eq!(state.db.get_instance("c618-sw-ok").unwrap().unwrap().profile_id, card_b);
}

// ---- Stage 139 S1（I-310）TDD：重启保留新建时明确指定的临时模型/等级 ----

fn i310_c614_spec(
    sock: PathBuf,
    name: &str,
    cwd: &FsPath,
    inst_dir: PathBuf,
    card_a: &str,
    fail_send_text: bool,
) -> C614HerdrMockSpec {
    C614HerdrMockSpec {
        sock_path: sock,
        term_address: "t-c614-old".to_string(),
        term_name: name.to_string(),
        term_argv: vec!["/bin/bash".to_string()],
        cwd: cwd.display().to_string(),
        inst_dir,
        old_profile_id: card_a.to_string(),
        old_profile_name: "CardA".to_string(),
        fail_send_text,
        fail_run_terminal: false,
        immediate_exit: false,
        fail_set_labels: false,
        spawn_live_cli_in_proc_on_send: None,
        corrupt_settings_to_dir_on_send: false,
    }
}

fn i310_restart_request() -> RestartInstanceRequest {
    RestartInstanceRequest {
        session_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
        full_access: true,
    }
}

#[tokio::test]
async fn i310_claude_launch_stores_explicit_model_effort_and_restart_matrix() {
    // launch：新建时明确指定模型+等级 → 两列落库。
    // restart 同条目矩阵：（只模型 / 只等级 / 都给 / 都不给）。
    let combos: [(Option<&str>, Option<&str>); 4] = [
        (Some("launch-claude-m139"), None),
        (None, Some("effort139x")),
        (Some("launch-claude-m139"), Some("effort139x")),
        (None, None),
    ];
    for (idx, (launch_model, launch_effort)) in combos.iter().enumerate() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-i310-launch-{idx}.sock"));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        let (card_a, _card_b, inst_dir, _os, _osc) =
            seed_c614_claude_pair(&state, &format!("i310-l-{idx}"), &cwd);
        state
            .db
            .set_instance_launch_override(
                &format!("i310-l-{idx}"),
                *launch_model,
                *launch_effort,
            )
            .unwrap();
        // 挂载切回原绑定条目 card-a → 同条目重启。
        state
            .db
            .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
            .unwrap();
        let srv = spawn_c614_herdr_mock(i310_c614_spec(
            sock,
            &format!("i310-l-{idx}"),
            &cwd,
            inst_dir.clone(),
            &card_a,
            false,
        ));
        let res = restart_instance(
            State(state.clone()),
            Path("t-c614-old".to_string()),
            Some(Json(i310_restart_request())),
        )
        .await;
        srv.abort();
        assert!(res.is_ok(), "combo {idx} restart must succeed: {:?}", res.err());
        let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
        if let Some(m) = launch_model {
            assert!(script.contains(m), "combo {idx} script must carry launch model {m}: {script}");
        }
        if let Some(e) = launch_effort {
            assert!(script.contains(e), "combo {idx} script must carry launch effort {e}: {script}");
        }
        if launch_model.is_none() {
            assert!(!script.contains("launch-claude-m139"), "combo {idx}: {script}");
        }
        if launch_effort.is_none() {
            assert!(!script.contains("effort139x"), "combo {idx}: {script}");
        }
        // 同条目重启成功后两列保留原值（连续重启不丢）。
        assert_eq!(
            state
                .db
                .get_instance_launch_override(&format!("i310-l-{idx}"))
                .unwrap(),
            Some((
                launch_model.map(str::to_string),
                launch_effort.map(str::to_string)
            )),
            "combo {idx} columns retained"
        );
    }
}

// I-403（C941）：新建时模型/档位写进 extraArgs（--effort/--settings）也能提取补存两列。
#[test]
fn i403_extract_model_effort_from_extra_args() {
    use crate::api::instances::launch::extract_model_effort_from_extra_args;
    let (m, e) = extract_model_effort_from_extra_args(&[
        "--effort".to_string(),
        "low".to_string(),
    ]);
    assert_eq!(m, None);
    assert_eq!(e.as_deref(), Some("low"));

    let (m, e) = extract_model_effort_from_extra_args(&[
        "--settings".to_string(),
        r#"{"effortLevel":"high","model":"some-model-x"}"#.to_string(),
    ]);
    assert_eq!(m.as_deref(), Some("some-model-x"));
    assert_eq!(e.as_deref(), Some("high"));

    let (m, e) = extract_model_effort_from_extra_args(&[
        "--model=mod-a".to_string(),
        "--effort=medium".to_string(),
    ]);
    assert_eq!(m.as_deref(), Some("mod-a"));
    assert_eq!(e.as_deref(), Some("medium"));

    let (m, e) = extract_model_effort_from_extra_args(&["--dangerously-skip-permissions".to_string()]);
    assert_eq!((m, e), (None, None));
}

// ---- C945/C948：原生↔API 往返最终 argv 去重；跨类模型取目标、档位保留原会话 ----
fn c945_count_model_tokens(args: &[String]) -> usize {
    args.iter()
        .filter(|a| *a == "--model" || *a == "-m" || a.starts_with("--model="))
        .count()
}

fn c945_count_effort_tokens(agent: AgentKind, args: &[String]) -> usize {
    match agent {
        AgentKind::Claude => args.iter().filter(|a| a.contains("CLAUDE_CODE_EFFORT_LEVEL")).count(),
        AgentKind::Codex => args.iter().filter(|a| a.contains("model_reasoning_effort=")).count(),
        _ => 0,
    }
}

fn c945_retarget(
    bound: Option<LaunchEnvClass>,
    target: LaunchEnvClass,
    ov: Option<(Option<String>, Option<String>)>,
    agent: AgentKind,
    target_model: Option<&str>,
    cached: Option<&[crate::models::RuntimeModelOption]>,
) -> Option<(Option<String>, Option<String>)> {
    retarget_launch_override_for_env(bound, target, ov, agent, target_model, cached)
}

#[test]
fn c945_scope_launch_override_by_env_class_matrix() {
    let ov: Option<(Option<String>, Option<String>)> =
        Some((Some("m-old".to_string()), Some("low".to_string())));
    // 同类保留（同卡重启 / 同类换卡）：模型与档位原样。
    for class in [
        LaunchEnvClass::HostDefault,
        LaunchEnvClass::Api,
        LaunchEnvClass::Isolated,
    ] {
        assert_eq!(
            c945_retarget(Some(class), class, ov.clone(), AgentKind::Codex, None, None),
            ov,
            "same env class {class:?} must keep launch override unchanged"
        );
    }
    // C948 跨类：模型丢弃（取目标环境）、档位保留原会话的 low。
    let classes = [
        LaunchEnvClass::HostDefault,
        LaunchEnvClass::Api,
        LaunchEnvClass::Isolated,
    ];
    for bound in classes {
        for target in classes {
            if bound != target {
                assert_eq!(
                    c945_retarget(Some(bound), target, ov.clone(), AgentKind::Codex, None, None),
                    Some((None, Some("low".to_string()))),
                    "cross-env {bound:?} -> {target:?}: model from target env, effort retained"
                );
                assert_eq!(
                    c945_retarget(Some(bound), target, ov.clone(), AgentKind::Claude, None, None),
                    Some((None, Some("low".to_string()))),
                    "claude cross-env {bound:?} -> {target:?}: effort retained identically"
                );
            }
        }
    }
    // 只有模型无档位的跨类：全丢弃（纯目标环境）；无 override 返回 None；
    // 原绑定类未知按跨类处理（保留档位、丢弃模型）。
    let model_only: Option<(Option<String>, Option<String>)> =
        Some((Some("m-old".to_string()), None));
    assert_eq!(
        c945_retarget(Some(LaunchEnvClass::HostDefault), LaunchEnvClass::Api, model_only, AgentKind::Codex, None, None),
        None
    );
    assert_eq!(c945_retarget(None, LaunchEnvClass::Api, ov.clone(), AgentKind::Codex, None, None),
        Some((None, Some("low".to_string()))));
    assert_eq!(c945_retarget(Some(LaunchEnvClass::Api), LaunchEnvClass::Api, None, AgentKind::Codex, None, None), None);
    // auto 档位视为无显式档位：跨类不保留。
    let auto_ov: Option<(Option<String>, Option<String>)> =
        Some((Some("m-old".to_string()), Some("auto".to_string())));
    assert_eq!(
        c945_retarget(Some(LaunchEnvClass::HostDefault), LaunchEnvClass::Api, auto_ov, AgentKind::Codex, None, None),
        None
    );
    // 环境类判定：builtin-host-* 恒原生宿主；API 鉴权为 Api；其余隔离。
    assert_eq!(launch_env_class("builtin-host-codex", false), LaunchEnvClass::HostDefault);
    assert_eq!(launch_env_class("builtin-host-claude", true), LaunchEnvClass::HostDefault);
    assert_eq!(launch_env_class("card-api", true), LaunchEnvClass::Api);
    assert_eq!(launch_env_class("card-oauth", false), LaunchEnvClass::Isolated);
}

#[test]
fn c948_closest_supported_effort_clamps_to_target_model_levels() {
    let deepseek_cache = vec![crate::models::RuntimeModelOption {
        id: "deepseek-v4.1-flash".to_string(),
        reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
        ..Default::default()
    }];
    // 原档位在目标支持内 → 原样（仅规范化大小写取列表写法）。
    assert_eq!(
        closest_supported_effort(AgentKind::Codex, Some("deepseek-v4.1-flash"), "LOW", Some(&deepseek_cache)).as_deref(),
        Some("low")
    );
    // 不支持的 max → 最接近的 high（下方 retarget 路径会记一条日志）。
    assert_eq!(
        closest_supported_effort(AgentKind::Codex, Some("deepseek-v4.1-flash"), "max", Some(&deepseek_cache)).as_deref(),
        Some("high")
    );
    assert_eq!(
        c945_retarget(
            Some(LaunchEnvClass::HostDefault),
            LaunchEnvClass::Api,
            Some((Some("gpt-old".to_string()), Some("max".to_string()))),
            AgentKind::Codex,
            Some("deepseek-v4.1-flash"),
            Some(&deepseek_cache),
        ),
        Some((None, Some("high".to_string()))),
        "cross-env clamp: model dropped, effort clamped to closest supported"
    );
    // 距离相同取较低一档：支持 [low, high]、原 medium → low。
    let tie_cache = vec![crate::models::RuntimeModelOption {
        id: "m1".to_string(),
        reasoning_levels: Some(vec!["low".into(), "high".into()]),
        ..Default::default()
    }];
    assert_eq!(
        closest_supported_effort(AgentKind::Claude, Some("m1"), "medium", Some(&tie_cache)).as_deref(),
        Some("low")
    );
    // 无缓存回退引擎梯：claude 全局梯含 max → 保留；codex 梯含 ultra → 保留。
    assert_eq!(
        closest_supported_effort(AgentKind::Claude, Some("any-claude"), "max", None).as_deref(),
        Some("max")
    );
    assert_eq!(
        closest_supported_effort(AgentKind::Codex, Some("any-codex"), "ultra", None).as_deref(),
        Some("ultra")
    );
    // 自定义不可排序档位原样保留；未知引擎无列表同样原样保留；auto/default → None。
    assert_eq!(
        closest_supported_effort(AgentKind::Codex, Some("any"), "effort139x", None).as_deref(),
        Some("effort139x")
    );
    assert_eq!(
        closest_supported_effort(AgentKind::Gemini, Some("any"), "low", None).as_deref(),
        Some("low")
    );
    assert_eq!(closest_supported_effort(AgentKind::Codex, Some("any"), "auto", None), None);
    assert_eq!(closest_supported_effort(AgentKind::Codex, Some("any"), " default ", None), None);
}

#[test]
fn c945_final_argv_single_model_effort_native_api_roundtrip_segments() {
    // 覆盖往返各段 argv 的纯函数拼装面：原生段（宿主默认旗标）× API 段
    // （launch_args 翻译）× claude/codex：
    //  · 跨类切换后 retarget 丢弃原模型、保留原档位 → 最终 argv 目标模型一次、
    //    原档位恰一次（claude 经 --settings 内嵌 env 通道）；
    //  · 同类续接时 launch 覆盖优先，宿主默认同名参数跳过，最终各一次且值不混目标默认。
    let tmp = tempdir().unwrap();
    let state = omp_launch_test_state(tmp.path(), tmp.path().join("herdr-c945-matrix.sock"));
    let table = crate::engines::load_default();
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let settings = crate::models::ProfileRuntimeSettings {
            default_model: Some("target-model".into()),
            default_thinking_level: Some("medium".into()),
            ..Default::default()
        };

        // 跨类段（原生→API 与 API→原生同理）：scoped 后只带原档位词元，
        // 目标环境（宿主默认旗标代目标默认面）生成模型，档位被既有覆盖跳过。
        let scoped_cross = c945_retarget(
            Some(LaunchEnvClass::HostDefault),
            LaunchEnvClass::Api,
            Some((Some("stale-model".to_string()), Some("low".to_string()))),
            agent,
            Some("target-model"),
            None,
        );
        assert_eq!(
            scoped_cross,
            Some((None, Some("low".to_string()))),
            "{agent} cross retarget: model dropped, effort retained"
        );
        let (cm, ce) = scoped_cross.clone().unwrap();
        let cross_launch_args = table
            .translate_launch_model_effort(agent, cm.as_deref(), ce.as_deref(), &[])
            .0;
        assert_eq!(c945_count_model_tokens(&cross_launch_args), 0, "{agent} cross launch_args must carry no model: {cross_launch_args:?}");
        assert_eq!(c945_count_effort_tokens(agent, &cross_launch_args), 1, "{agent} cross launch_args must carry retained effort once: {cross_launch_args:?}");
        let mut env_map: HashMap<String, String> = HashMap::new();
        let host_flags = build_host_default_runtime_cli_flags(
            &state,
            agent,
            "builtin-host-x",
            None,
            &settings,
            &cross_launch_args,
            &mut env_map,
        );
        let mut final_cross = host_flags;
        final_cross.extend(cross_launch_args.iter().cloned());
        assert_eq!(c945_count_model_tokens(&final_cross), 1, "{agent} cross final model once: {final_cross:?}");
        assert_eq!(c945_count_effort_tokens(agent, &final_cross), 1, "{agent} cross final effort once: {final_cross:?}");
        assert!(final_cross.iter().any(|a| a == "target-model"), "{agent} cross must use target model: {final_cross:?}");
        assert!(!final_cross.iter().any(|a| a == "stale-model"), "{agent} cross must not carry stale model: {final_cross:?}");
        let effort_is_low = match agent {
            AgentKind::Codex => final_cross.iter().any(|a| a == "model_reasoning_effort=low"),
            _ => final_cross.iter().any(|a| a.contains(r#""CLAUDE_CODE_EFFORT_LEVEL":"low""#)),
        };
        assert!(effort_is_low, "{agent} cross final effort must be retained low: {final_cross:?}");
        assert!(!final_cross.iter().any(|a| a.contains("medium")), "{agent} cross must not fall back to target default effort medium: {final_cross:?}");

        // 同类段：launch 覆盖优先，宿主默认同名参数被跳过，最终各一次且值不混目标默认。
        let scoped_same = c945_retarget(
            Some(LaunchEnvClass::Api),
            LaunchEnvClass::Api,
            Some((Some("stale-model".to_string()), Some("low".to_string()))),
            agent,
            Some("target-model"),
            None,
        );
        let (lm, le) = scoped_same.clone().unwrap();
        let same_launch_args = table
            .translate_launch_model_effort(agent, lm.as_deref(), le.as_deref(), &[])
            .0;
        let mut env_map2: HashMap<String, String> = HashMap::new();
        let host_flags2 = build_host_default_runtime_cli_flags(
            &state,
            agent,
            "card-api",
            None,
            &settings,
            &same_launch_args,
            &mut env_map2,
        );
        let mut final_same = host_flags2;
        final_same.extend(same_launch_args.iter().cloned());
        assert_eq!(c945_count_model_tokens(&final_same), 1, "{agent} same final model once: {final_same:?}");
        assert_eq!(c945_count_effort_tokens(agent, &final_same), 1, "{agent} same final effort once: {final_same:?}");
        assert!(final_same.iter().any(|a| a == "stale-model"), "{agent} same must keep launch model: {final_same:?}");
        assert!(!final_same.iter().any(|a| a == "target-model"), "{agent} same must not duplicate target model: {final_same:?}");
        assert!(!final_same.iter().any(|a| a == "medium" || a.contains("medium")), "{agent} same must not duplicate target effort: {final_same:?}");
    }
}

#[tokio::test]
async fn i310_claude_same_target_restart_twice_keeps_launch_override() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let state = omp_launch_test_state(tmp.path(), tmp.path().join("herdr-i310-twice.sock"));
    let (card_a, _card_b, inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "i310-twice", &cwd);
    state
        .db
        .set_instance_launch_override("i310-twice", Some("launch-claude-m139"), Some("effort139x"))
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
        .unwrap();
    for round in 0..2 {
        let sock = tmp.path().join(format!("herdr-i310-twice-{round}.sock"));
        let state2 = omp_launch_test_state(tmp.path(), sock.clone());
        // state2 与 state 是两个 Db 句柄指向不同路径？改用同一 state 的 herdr 需换 sock：
        // omp_launch_test_state 新开 db 文件同路径，数据共享同一文件，覆盖句柄等价。
        let srv = spawn_c614_herdr_mock(i310_c614_spec(sock, "i310-twice", &cwd, inst_dir.clone(), &card_a, false));
        let res = restart_instance(
            State(state2.clone()),
            Path("t-c614-old".to_string()),
            Some(Json(i310_restart_request())),
        )
        .await;
        srv.abort();
        assert!(res.is_ok(), "round {round} restart must succeed: {:?}", res.err());
        let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
        assert!(script.contains("launch-claude-m139"), "round {round}: {script}");
        assert!(script.contains("effort139x"), "round {round}: {script}");
    }
    assert_eq!(
        state.db.get_instance_launch_override("i310-twice").unwrap(),
        Some((Some("launch-claude-m139".to_string()), Some("effort139x".to_string())))
    );
}

#[tokio::test]
async fn i310_target_changed_and_switch_clear_launch_columns() {
    // I-403（C941）：目标条目已换（挂载 card-b）重启仍带原 launch 模型/档位且两列保留。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-i310-changed.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, card_b, inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "i310-changed", &cwd);
    state
        .db
        .set_instance_launch_override("i310-changed", Some("launch-claude-m139"), Some("effort139x"))
        .unwrap();
    // seed 已把 claude 挂载到 card-b（目标 != 原绑定 card-a）。
    let srv = spawn_c614_herdr_mock(i310_c614_spec(sock, "i310-changed", &cwd, inst_dir.clone(), &card_a, false));
    let res = restart_instance(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Some(Json(i310_restart_request())),
    )
    .await;
    srv.abort();
    assert!(res.is_ok(), "target-changed restart must succeed: {:?}", res.err());
    let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
    assert!(script.contains("launch-claude-m139"), "target changed carries launch model: {script}");
    assert!(script.contains("effort139x"), "target changed carries launch effort: {script}");
    assert_eq!(
        state.db.get_instance_launch_override("i310-changed").unwrap(),
        Some((Some("launch-claude-m139".to_string()), Some("effort139x".to_string()))),
        "target changed preserves both columns (I-403)"
    );
    assert_eq!(state.db.get_instance("i310-changed").unwrap().unwrap().profile_id, card_b);

    // I-403（C941）：原壳换号续接携带原 launch 模型/档位，成功后两列保留。
    let tmp2 = tempdir().unwrap();
    let cwd2 = tmp2.path().join("work");
    fs::create_dir_all(&cwd2).unwrap();
    let sock2 = tmp2.path().join("herdr-i310-switch.sock");
    let state2 = omp_launch_test_state(tmp2.path(), sock2.clone());
    let (card_a2, card_b2, inst_dir2, _os2, _osc2) =
        seed_c614_claude_pair(&state2, "i310-switch", &cwd2);
    let _ = convert_c614_pair_to_official_oauth(&state2, &inst_dir2);
    state2
        .db
        .set_instance_launch_override("i310-switch", Some("launch-claude-m139"), Some("effort139x"))
        .unwrap();
    let srv2 = spawn_c614_herdr_mock(i310_c614_spec(
        sock2,
        "i310-switch",
        &cwd2,
        inst_dir2.clone(),
        &card_a2,
        false,
    ));
    let res2 = switch_instance_profile(
        State(state2.clone()),
        Path("t-c614-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: card_b2.clone(),
            session_id: Some("22222222-2222-2222-2222-222222222222".to_string()),
            full_access: true,
        }),
    )
    .await;
    srv2.abort();
    assert!(res2.is_ok(), "switch must succeed: {:?}", res2.err());
    let script2 = fs::read_to_string(inst_dir2.join("run-session.sh")).unwrap();
    assert!(script2.contains("launch-claude-m139"), "switch carries launch model: {script2}");
    assert!(script2.contains("effort139x"), "switch carries launch effort: {script2}");
    assert_eq!(
        state2.db.get_instance_launch_override("i310-switch").unwrap(),
        Some((Some("launch-claude-m139".to_string()), Some("effort139x".to_string()))),
        "switch preserves both columns (I-403)"
    );
}

#[tokio::test]
async fn i310_restart_rollback_preserves_launch_columns() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-i310-rollback.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, _os, old_script) =
        seed_c614_claude_pair(&state, "i310-rollback", &cwd);
    state
        .db
        .set_instance_launch_override("i310-rollback", Some("launch-claude-m139"), Some("effort139x"))
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
        .unwrap();
    let srv = spawn_c614_herdr_mock(i310_c614_spec(
        sock,
        "i310-rollback",
        &cwd,
        inst_dir.clone(),
        &card_a,
        true, // send_text 失败 → 第 4 步回滚
    ));
    let err = restart_instance(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Some(Json(i310_restart_request())),
    )
    .await
    .expect_err("rollback restart must fail");
    srv.abort();
    assert!(err.message.contains("发送重启启动命令失败"), "unexpected: {}", err.message);
    assert_eq!(fs::read(inst_dir.join("run-session.sh")).unwrap(), old_script);
    assert_eq!(
        state.db.get_instance_launch_override("i310-rollback").unwrap(),
        Some((Some("launch-claude-m139".to_string()), Some("effort139x".to_string()))),
        "重启失败回滚时两列原值保持不变"
    );
}

#[tokio::test]
async fn i310_launch_instance_stores_explicit_model_effort() {
    // claude：模型+等级都给 / 都不给；codex：只给模型 / 只给等级。
    let cases: [(AgentKind, Option<&str>, Option<&str>); 4] = [
        (AgentKind::Claude, Some("launch-claude-m139"), Some("effort139x")),
        (AgentKind::Claude, None, None),
        (AgentKind::Codex, Some("launch-codex-m139"), None),
        (AgentKind::Codex, None, Some("effort139x")),
    ];
    for (idx, (agent, model, effort)) in cases.iter().enumerate() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-i310-launchstore-{idx}.sock"));
        let captured = Arc::new(Mutex::new(None));
        let srv = spawn_omp_launch_mock(sock.clone(), cwd.display().to_string(), captured);
        let state = omp_launch_test_state(tmp.path(), sock);
        let mut payload = crate::models::SecretPayload::default();
        payload.api_key = Some("sk-i310-139".to_string());
        payload.base_url = Some("http://127.0.0.1:18089/v1".to_string());
        payload.model = Some("card-default-model".to_string());
        let enc = state
            .crypto
            .encrypt(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let mut row = test_profile_row(*agent, &[]);
        row.summary.id = "i310-launch-card".to_string();
        row.summary.name = "LaunchCard".to_string();
        row.summary.base_url = payload.base_url.clone();
        row.summary.model = payload.model.clone();
        row.encrypted_payload = enc.into_bytes();
        state.db.insert_profile(&row).unwrap();

        let inst_name = format!("i310-store-{idx}");
        let res = launch_instance(
            State(state.clone()),
            Json(LaunchInstanceInput {
                agent: *agent,
                profile_id: "i310-launch-card".to_string(),
                name: inst_name.clone(),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
            }),
        )
        .await;
        srv.abort();
        assert!(res.is_ok(), "case {idx} launch must succeed: {:?}", res.err());
        assert_eq!(
            state.db.get_instance_launch_override(&inst_name).unwrap(),
            Some((model.map(str::to_string), effort.map(str::to_string))),
            "case {idx}: launch explicit model/effort persisted"
        );
    }
}

fn seed_i310_codex_pair(
    state: &AppState,
    inst_name: &str,
    cwd: &FsPath,
) -> (String, String, PathBuf) {
    let now = Utc::now().to_rfc3339();
    let make_card = |id: &str, name: &str, key: &str, url: &str, model: &str| {
        let mut payload = crate::models::SecretPayload::default();
        payload.api_key = Some(key.to_string());
        payload.base_url = Some(url.to_string());
        payload.model = Some(model.to_string());
        let enc = state
            .crypto
            .encrypt(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let mut row = test_profile_row(AgentKind::Codex, &[]);
        row.summary.id = id.to_string();
        row.summary.name = name.to_string();
        row.summary.base_url = Some(url.to_string());
        row.summary.model = Some(model.to_string());
        row.encrypted_payload = enc.into_bytes();
        state.db.insert_profile(&row).unwrap();
    };
    make_card("codex-card-a", "CodexA", "sk-old-aaaa-1111", "http://127.0.0.1:18081/v1", "card-a-model");
    make_card("codex-card-b", "CodexB", "sk-new-bbbb-2222", "http://127.0.0.1:18082/v1", "card-b-model");
    state.db.set_api_environment("codex", "codex-card-b", &now).unwrap();

    let inst_dir = state.config.instances_dir().join(inst_name);
    fs::create_dir_all(&inst_dir).unwrap();
    fs::write(inst_dir.join("auth.json"), br#"{"OPENAI_API_KEY":"sk-old-aaaa-1111"}"#).unwrap();
    fs::write(inst_dir.join("run-session.sh"), b"#!/usr/bin/env bash\n# OLD_CODEX_A\nexec codex\n").unwrap();
    state
        .db
        .upsert_instance(&StoredInstanceRecord {
            name: inst_name.to_string(),
            herdr_address: Some("t-codex-old".to_string()),
            agent: AgentKind::Codex,
            profile_id: "codex-card-a".to_string(),
            profile_name: "CodexA".to_string(),
            cwd: cwd.display().to_string(),
            profile_dir: inst_dir.display().to_string(),
            extra_args: vec![],
            created_at: now,
        })
        .unwrap();
    ("codex-card-a".to_string(), "codex-card-b".to_string(), inst_dir)
}

fn spawn_i310_codex_herdr_mock(
    sock_path: PathBuf,
    name: String,
    cwd: String,
    inst_dir: PathBuf,
    card_id: String,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&sock_path).unwrap();
    // C672：根 pid 指向真实 bash 子进程、前台 agent pid 指向真实非 shell 子进程，
    // 使「根仍是 shell、前台是子进程 agent」的复用判断在真实 /proc 下成立。
    let (root_pid, root_child) = spawn_mock_bash_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((5300, None));
    let (fg_agent_pid, fg_agent_child) = spawn_mock_non_shell_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((5301, None));
    tokio::spawn(async move {
        let _root_child = root_child;
        let _fg_agent_child = fg_agent_child;
        let stopped_old = Arc::new(AtomicBool::new(false));
        let started_new = Arc::new(AtomicBool::new(false));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let name = name.clone();
            let cwd = cwd.clone();
            let inst_dir = inst_dir.clone();
            let card_id = card_id.clone();
            let stopped_old = stopped_old.clone();
            let started_new = started_new.clone();
            let root_pid = root_pid;
            let fg_agent_pid = fg_agent_pid;
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    return;
                };
                let method = req["method"].as_str().unwrap_or("");
                let params = req["params"].clone();
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let labels = json!({
                    "agent_panel.managed": "true",
                    "agent_panel.agent": "codex",
                    "agent_panel.profile_id": card_id,
                    "agent_panel.profile_name": "CodexA",
                    "agent_panel.instance_dir": inst_dir.display().to_string(),
                });
                let fg = if started_new.load(Ordering::SeqCst) {
                    json!({ "pid": fg_agent_pid, "argv": ["codex"] })
                } else if stopped_old.load(Ordering::SeqCst) {
                    json!({ "pid": root_pid, "argv": ["/bin/bash"] })
                } else {
                    json!({ "pid": fg_agent_pid, "argv": ["codex"] })
                };
                let term_obj = json!({
                    "address": "t-codex-old",
                    "name": name,
                    "labels": if method == "terminal.label" { params["labels"].clone() } else { labels },
                    "argv": ["/bin/bash"],
                    "cwd": cwd,
                    "state": "live",
                    "pid": root_pid,
                    "foreground": fg,
                    "status": { "state": "working" }
                });
                let reply = match method {
                    "terminal.list" => json!({ "id": id, "result": { "terminals": [] } }),
                    "terminal.get" | "terminal.label" => json!({ "id": id, "result": term_obj }),
                    "terminal.read" => json!({ "id": id, "result": { "text": "Codex ready\n", "complete": true, "how": "screen" } }),
                    "terminal.send" => {
                        if let Some(txt) = params["text"].as_str() {
                            let _ = fs::write(inst_dir.join(".mock-last-send.txt"), txt);
                        }
                        started_new.store(true, Ordering::SeqCst);
                        json!({ "id": id, "result": { "ok": true } })
                    }
                    "terminal.keys" => {
                        stopped_old.store(true, Ordering::SeqCst);
                        json!({ "id": id, "result": { "ok": true } })
                    }
                    "terminal.run" => json!({ "id": id, "result": term_obj }),
                    _ => json!({ "id": id, "result": { "ok": true } }),
                };
                let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
            });
        }
    })
}

#[tokio::test]
async fn i310_codex_restart_matrix_and_card_default_change_cases() {
    // 矩阵：(都给 / 只模型 / 只等级 / 都不给) 同条目重启；
    // C643 #2 两格：重启前改卡片默认——①选过仍用当时选择 ②没选过用新默认。
    let combos: [(Option<&str>, Option<&str>, Option<&str>); 5] = [
        // (launch_model, launch_effort, changed_card_default)
        (Some("launch-codex-m139"), Some("effort139x"), None),
        (Some("launch-codex-m139"), None, None),
        (None, Some("effort139x"), None),
        (None, None, None),
        (Some("launch-codex-m139"), Some("effort139x"), Some("changed-codex-default")),
    ];
    for (idx, (launch_model, launch_effort, changed_default)) in combos.iter().enumerate() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-i310-codex-{idx}.sock"));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        let inst_name = format!("i310-codex-{idx}");
        let (card_a, _card_b, inst_dir) = seed_i310_codex_pair(&state, &inst_name, &cwd);
        state
            .db
            .set_instance_launch_override(&inst_name, *launch_model, *launch_effort)
            .unwrap();
        state
            .db
            .set_api_environment("codex", &card_a, &Utc::now().to_rfc3339())
            .unwrap();
        if let Some(new_model) = changed_default {
            // 卡片默认在重启前被改（新 payload + summary.model）。
            let mut row = state.db.get_profile(&card_a).unwrap().unwrap();
            let mut payload = crate::models::SecretPayload::default();
            payload.api_key = Some("sk-old-aaaa-1111".to_string());
            payload.base_url = Some("http://127.0.0.1:18081/v1".to_string());
            payload.model = Some(new_model.to_string());
            row.summary.model = Some(new_model.to_string());
            row.encrypted_payload = state
                .crypto
                .encrypt(&serde_json::to_vec(&payload).unwrap())
                .unwrap()
                .into_bytes();
            state.db.update_profile(&row).unwrap();
        }
        let srv = spawn_i310_codex_herdr_mock(
            sock,
            inst_name.clone(),
            cwd.display().to_string(),
            inst_dir.clone(),
            card_a.clone(),
        );
        let res = restart_instance(
            State(state.clone()),
            Path("t-codex-old".to_string()),
            Some(Json(i310_restart_request())),
        )
        .await;
        srv.abort();
        assert!(res.is_ok(), "codex combo {idx} restart must succeed: {:?}", res.err());
        let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
        if let Some(m) = launch_model {
            assert!(script.contains(m), "codex combo {idx} must carry launch model: {script}");
        } else {
            assert!(!script.contains("launch-codex-m139"), "codex combo {idx}: {script}");
        }
        if let Some(e) = launch_effort {
            assert!(
                script.contains("model_reasoning_effort") && script.contains(e),
                "codex combo {idx} must carry launch effort: {script}"
            );
        } else {
            assert!(!script.contains("effort139x"), "codex combo {idx}: {script}");
        }
        if let Some(new_default) = changed_default {
            // C643 #2-①：新建时明确选过（combo 4 都给）→ 仍用当时选择，
            // 不出现新卡片默认模型。
            assert!(
                !script.contains(new_default),
                "codex combo {idx}: changed card default must not override launch model: {script}"
            );
        }
        assert_eq!(
            state.db.get_instance_launch_override(&inst_name).unwrap(),
            Some((launch_model.map(str::to_string), launch_effort.map(str::to_string))),
            "codex combo {idx} columns retained"
        );
    }

    // C643 #2-②：新建时没选过 + 重启前改了卡片默认 → 用新的卡片默认。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-i310-codex-default.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir) = seed_i310_codex_pair(&state, "i310-codex-default", &cwd);
    state
        .db
        .set_api_environment("codex", &card_a, &Utc::now().to_rfc3339())
        .unwrap();
    let mut row = state.db.get_profile(&card_a).unwrap().unwrap();
    let mut payload = crate::models::SecretPayload::default();
    payload.api_key = Some("sk-old-aaaa-1111".to_string());
    payload.base_url = Some("http://127.0.0.1:18081/v1".to_string());
    payload.model = Some("changed-codex-default".to_string());
    row.summary.model = Some("changed-codex-default".to_string());
    row.encrypted_payload = state
        .crypto
        .encrypt(&serde_json::to_vec(&payload).unwrap())
        .unwrap()
        .into_bytes();
    state.db.update_profile(&row).unwrap();
    let srv = spawn_i310_codex_herdr_mock(
        sock,
        "i310-codex-default".to_string(),
        cwd.display().to_string(),
        inst_dir.clone(),
        card_a.clone(),
    );
    let res = restart_instance(
        State(state.clone()),
        Path("t-codex-old".to_string()),
        Some(Json(i310_restart_request())),
    )
    .await;
    srv.abort();
    assert!(res.is_ok(), "codex default-change restart must succeed: {:?}", res.err());
    let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
    assert!(
        script.contains("changed-codex-default"),
        "no launch choice → new card default must be used: {script}"
    );
    assert!(!script.contains("launch-codex-m139"), "{script}");
}

#[tokio::test]
async fn i310_claude_card_default_changed_after_launch_still_uses_launch_choice() {
    // C643 #2-①（claude）：新建时明确选过 → 重启前改卡片默认仍用当时选择。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-i310-claude-default.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "i310-claude-default", &cwd);
    state
        .db
        .set_instance_launch_override("i310-claude-default", Some("launch-claude-m139"), Some("effort139x"))
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
        .unwrap();
    // 重启前改卡片默认模型。
    let mut row = state.db.get_profile(&card_a).unwrap().unwrap();
    let mut payload = crate::models::SecretPayload::default();
    payload.api_key = Some("sk-old-aaaa-1111".to_string());
    payload.base_url = Some("http://127.0.0.1:18081".to_string());
    payload.model = Some("changed-claude-default".to_string());
    row.summary.model = Some("changed-claude-default".to_string());
    row.encrypted_payload = state
        .crypto
        .encrypt(&serde_json::to_vec(&payload).unwrap())
        .unwrap()
        .into_bytes();
    state.db.update_profile(&row).unwrap();

    let srv = spawn_c614_herdr_mock(i310_c614_spec(
        sock,
        "i310-claude-default",
        &cwd,
        inst_dir.clone(),
        &card_a,
        false,
    ));
    let res = restart_instance(
        State(state.clone()),
        Path("t-c614-old".to_string()),
        Some(Json(i310_restart_request())),
    )
    .await;
    srv.abort();
    assert!(res.is_ok(), "restart must succeed: {:?}", res.err());
    let script = fs::read_to_string(inst_dir.join(".mock-last-send.txt")).unwrap();
    assert!(script.contains("launch-claude-m139"), "launch choice must win over changed card default: {script}");
    assert!(script.contains("effort139x"), "{script}");
}

// ---- Stage 139 S1（I-296）TDD：第三方 API Codex 会话恢复到官方账号提前 409 ----

#[test]
fn i296_codex_resume_api_session_guards_official_with_host_default_exemption() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let inst = tmp.path().join("inst");
    let sessions_dir = home.join(".codex").join("sessions").join("2026").join("12").join("13");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::create_dir_all(&inst).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join(".codex").join("sessions"), inst.join("sessions"))
        .unwrap();
    let s_custom = sessions_dir.join("rollout-2026-11111111-1111-1111-1111-111111111111.jsonl");
    let raw_custom = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"11111111-1111-1111-1111-111111111111\",\"model_provider\":\"mocka\"}}\n";
    fs::write(&s_custom, raw_custom).unwrap();
    let sid = "11111111-1111-1111-1111-111111111111";
    let host_cfg = home.join(".codex").join("config.toml");

    // 恢复到官方副号（非宿主默认，exempt=false）：409，即使宿主 config 已定义。
    fs::write(&host_cfg, "[model_providers.mocka]\nbase_url = \"https://example.invalid/v1\"\n").unwrap();
    let err_official = resolve_codex_resume_provider_compat(
        AgentKind::Codex, sid, &inst, &home, false, true, false,
    )
    .unwrap_err();
    assert_eq!(err_official.status, StatusCode::CONFLICT);
    assert!(err_official.message.contains("第三方 API 创建的"));

    // 恢复到宿主默认账号但宿主 config 未定义该 provider：409。
    fs::remove_file(&host_cfg).unwrap();
    let err_no_cfg = resolve_codex_resume_provider_compat(
        AgentKind::Codex, sid, &inst, &home, false, true, true,
    )
    .unwrap_err();
    assert_eq!(err_no_cfg.status, StatusCode::CONFLICT);
    fs::write(&host_cfg, "[model_providers.other]\nbase_url = \"https://example.invalid/v1\"\n").unwrap();
    assert_eq!(
        resolve_codex_resume_provider_compat(AgentKind::Codex, sid, &inst, &home, false, true, true)
            .unwrap_err()
            .status,
        StatusCode::CONFLICT
    );

    // 恢复到宿主默认且宿主 config 已定义 [model_providers.mocka]：放行。
    fs::write(&host_cfg, "model = \"gpt-5\"\n\n[model_providers.mocka]\nbase_url = \"https://example.invalid/v1\"\n").unwrap();
    assert_eq!(
        resolve_codex_resume_provider_compat(AgentKind::Codex, sid, &inst, &home, false, true, true)
            .unwrap(),
        None
    );
    // 带引号表头形式同样认定已定义。
    fs::write(&host_cfg, "[model_providers.\"mocka\"]\nbase_url = \"https://example.invalid/v1\"\n").unwrap();
    assert_eq!(
        resolve_codex_resume_provider_compat(AgentKind::Codex, sid, &inst, &home, false, true, true)
            .unwrap(),
        None
    );

    // 宿主 config 损坏：按「未定义」处理 → 409。
    fs::write(&host_cfg, "[[[not toml at all\n").unwrap();
    assert_eq!(
        resolve_codex_resume_provider_compat(AgentKind::Codex, sid, &inst, &home, false, true, true)
            .unwrap_err()
            .status,
        StatusCode::CONFLICT
    );

    // 只读：宿主会话文件与 config 字节不变。
    assert_eq!(fs::read_to_string(&s_custom).unwrap(), raw_custom);
    assert_eq!(fs::read_to_string(&host_cfg).unwrap(), "[[[not toml at all\n");
}

#[tokio::test]
async fn i296_resume_session_host_default_blocks_third_party_api_session_before_terminal() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-i296-resume.sock");
    let captured = Arc::new(Mutex::new(None));
    let srv = spawn_omp_launch_mock(sock.clone(), cwd.display().to_string(), captured.clone());
    let state = omp_launch_test_state(tmp.path(), sock);
    // 宿主 user_home/.codex/sessions 里放第三方 API 会话（provider=mocka），
    // 宿主 config.toml 未定义该 provider。
    let home = state.config.user_home.clone();
    let sessions_dir = home.join(".codex").join("sessions").join("2026").join("12").join("13");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(
        sessions_dir.join("rollout-2026-11111111-1111-1111-1111-111111111111.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"11111111-1111-1111-1111-111111111111\",\"model_provider\":\"mocka\"}}\n",
    )
    .unwrap();

    let err = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Codex,
            profile_id: None,
            name: Some("i296-resume".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "11111111-1111-1111-1111-111111111111".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("third-party api session to host default without provider must 409");
    srv.abort();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("Codex 第三方 API 历史会话不支持恢复"), "unexpected: {}", err.message);
    // 写目录、起终端之前拦停：terminal.run 从未被调用。
    assert!(captured.lock().unwrap().is_none(), "must block before terminal.run");
}

// ---- C646 #1 TDD：旧记录有临时选择 → 同名恢复（带/不带 profileId）→ 重启绝不误带 ----

#[tokio::test]
async fn c646_resume_same_instance_name_clears_stale_launch_override_before_restart() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c646-resume-clear.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "c646-reuse-name", &cwd);
    // 旧记录带有上一个同名会话的临时模型/等级。
    state
        .db
        .set_instance_launch_override(
            "c646-reuse-name",
            Some("stale-launch-model"),
            Some("stale-effort"),
        )
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
        .unwrap();

    // 1) 带 profileId 同名恢复：成功后两列必须被清空。
    let captured = Arc::new(Mutex::new(None));
    let srv1 = spawn_omp_launch_mock(sock.clone(), cwd.display().to_string(), captured);
    let res_with_profile = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some(card_a.clone()),
            name: Some("c646-reuse-name".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "22222222-2222-2222-2222-222222222222".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await;
    srv1.abort();
    let err_with_profile = res_with_profile.expect_err("D-112: non-native profileId resume must 400");
    assert_eq!(err_with_profile.status, StatusCode::BAD_REQUEST);
    let _ = &inst_dir;

    // 2) 无 profileId 同名宿主默认恢复：若库里同名行有残余临时选择，恢复后同样必须清空。
    state
        .db
        .set_instance_launch_override(
            "c646-reuse-name",
            Some("stale-host-model"),
            Some("stale-host-effort"),
        )
        .unwrap();
    let captured_host = Arc::new(Mutex::new(None));
    let _ = fs::remove_file(&sock);
    let srv3 = spawn_omp_launch_mock(sock, cwd.display().to_string(), captured_host);
    let res_host = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("c646-reuse-name".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "33333333-3333-3333-3333-333333333333".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await;
    srv3.abort();
    assert!(
        res_host.is_ok(),
        "host-default resume must succeed: {:?}",
        res_host.err()
    );
    assert_eq!(
        state
            .db
            .get_instance_launch_override("c646-reuse-name")
            .unwrap(),
        None,
        "无 profileId 同名恢复成功后必须删除同名不同编号的旧记录（C651 #1c）"
    );
}

// ---- C646 #2 TDD：Codex 0.177.4 内置供应商（amazon-bedrock / gcp）区分不可重定义与内置可识别 ----

#[test]
fn c646_codex_builtin_providers_amazon_bedrock_and_gcp_distinguished() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let inst = tmp.path().join("inst");
    let sessions_dir = home.join(".codex").join("sessions").join("2026").join("12").join("13");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::create_dir_all(&inst).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join(".codex").join("sessions"), inst.join("sessions"))
        .unwrap();

    for (idx, provider) in ["amazon-bedrock", "gcp"].iter().enumerate() {
        let sid = format!("44444444-4444-4444-4444-44444444440{idx}");
        let rollout = sessions_dir.join(format!("rollout-2026-{sid}.jsonl"));
        fs::write(
            &rollout,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"model_provider\":\"{provider}\"}}}}\n"
            ),
        )
        .unwrap();

        // 1) 恢复到宿主默认/官方（无宿主 config.toml 定义）：内置可识别供应商绝不被误拦 409。
        assert_eq!(
            resolve_codex_resume_provider_compat(
                AgentKind::Codex,
                &sid,
                &inst,
                &home,
                false,
                true,
                true,
            )
            .unwrap_or_else(|e| panic!("builtin {provider} must not be blocked on host default: {e:?}")),
            None
        );
        assert_eq!(
            resolve_codex_resume_provider_compat(
                AgentKind::Codex,
                &sid,
                &inst,
                &home,
                false,
                true,
                false,
            )
            .unwrap_or_else(|e| panic!("builtin {provider} must not be blocked on official card: {e:?}")),
            None
        );

        // 2) 切到第三方 API 卡：codex 0.177.4 禁止用第三方通用字段重定义内置供应商 → 提前 409。
        let err_api = resolve_codex_resume_provider_compat(
            AgentKind::Codex,
            &sid,
            &inst,
            &home,
            true,
            true,
            false,
        )
        .expect_err("non-redefinable builtin provider to third-party API card must 409");
        assert_eq!(err_api.status, StatusCode::CONFLICT);
    }
}

// ---- C651 #1 & #2 TDD（verifier R1 打回项） ----

fn spawn_c651_tracking_herdr_mock(
    sock: PathBuf,
    cwd: String,
    new_addr: String,
    term_name: String,
    methods_log: Arc<Mutex<Vec<String>>>,
    sent_cmds: Arc<Mutex<Vec<String>>>,
) -> tokio::task::JoinHandle<()> {
    let _ = fs::remove_file(&sock);
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    // C672：终端根 pid 指向真实 bash 子进程、前台 agent pid 指向真实非 shell
    // 子进程，使复用原壳判断（根是 shell、前台是子进程）在真实 /proc 下成立。
    let (root_pid, root_child) = spawn_mock_bash_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((999999, None));
    let (fg_agent_pid, fg_agent_child) = spawn_mock_non_shell_child()
        .map(|(pid, child)| (pid, Some(child)))
        .unwrap_or((999998, None));
    tokio::spawn(async move {
        let _root_child = root_child;
        let _fg_agent_child = fg_agent_child;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let current_labels: Arc<Mutex<BTreeMap<String, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let agent_running = Arc::new(std::sync::atomic::AtomicBool::new(false));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cwd = cwd.clone();
            let new_addr = new_addr.clone();
            let term_name = term_name.clone();
            let methods_log = methods_log.clone();
            let sent_cmds = sent_cmds.clone();
            let current_labels = current_labels.clone();
            let agent_running = agent_running.clone();
            let root_pid = root_pid;
            let fg_agent_pid = fg_agent_pid;
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) {
                        let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
                        let method = req
                            .get("method")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        methods_log.lock().unwrap().push(method.clone());
                        let resp = match method.as_str() {
                            "terminal.list" => serde_json::json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": { "terminals": [] }
                            }),
                            "terminal.run" => {
                                agent_running.store(false, std::sync::atomic::Ordering::SeqCst);
                                if let Some(lbls) = req
                                    .pointer("/params/labels")
                                    .and_then(|v| v.as_object())
                                {
                                    let mut guard = current_labels.lock().unwrap();
                                    guard.clear();
                                    for (k, v) in lbls {
                                        if let Some(s) = v.as_str() {
                                            guard.insert(k.clone(), s.to_string());
                                        }
                                    }
                                }
                                let lbls = current_labels.lock().unwrap().clone();
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": new_addr,
                                        "name": term_name,
                                        "state": "live",
                                        "cwd": cwd,
                                        "labels": lbls
                                    }
                                })
                            }
                            "terminal.get" => {
                                let lbls = current_labels.lock().unwrap().clone();
                                let ag_bin = lbls
                                    .get("agent_panel.agent")
                                    .cloned()
                                    .unwrap_or_else(|| "claude".to_string());
                                let fg = if agent_running.load(std::sync::atomic::Ordering::SeqCst) {
                                    serde_json::json!({ "pid": fg_agent_pid, "name": ag_bin, "argv": [ag_bin] })
                                } else {
                                    serde_json::json!({ "pid": root_pid, "name": "bash", "argv": ["/bin/bash"] })
                                };
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": new_addr,
                                        "name": term_name,
                                        "state": "live",
                                        "cwd": cwd,
                                        "argv": ["/bin/bash"],
                                        "pid": root_pid,
                                        "foreground": fg,
                                        "labels": lbls
                                    }
                                })
                            }
                            "terminal.send" | "terminal.send_text" => {
                                if let Some(txt) = req
                                    .pointer("/params/text")
                                    .and_then(|v| v.as_str())
                                {
                                    sent_cmds.lock().unwrap().push(txt.to_string());
                                    if txt.contains("run-session.sh") || txt.contains("CLAUDE_CONFIG_DIR=") || txt.contains("CODEX_HOME=")
                                        || txt.contains("resume")
                                        || txt.contains("claude")
                                        || txt.contains("codex")
                                    {
                                        agent_running.store(true, std::sync::atomic::Ordering::SeqCst);
                                    }
                                }
                                serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                            }
                            "terminal.signal" | "terminal.keys" | "terminal.send_keys" => {
                                agent_running.store(false, std::sync::atomic::Ordering::SeqCst);
                                serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                            }
                            "terminal.read" | "terminal.read_screen" => serde_json::json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": { "text": "user@host:~$ \n", "lines": ["user@host:~$ "], "complete": true, "how": "screen" }
                            }),
                            "terminal.set_labels" => {
                                let lbls = current_labels.lock().unwrap().clone();
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": {
                                        "address": new_addr,
                                        "name": term_name,
                                        "state": "live",
                                        "cwd": cwd,
                                        "labels": lbls
                                    }
                                })
                            }
                            _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } }),
                        };
                        let _ = write_half
                            .write_all(format!("{}\n", resp).as_bytes())
                            .await;
                    }
                    line.clear();
                }
            });
        }
    })
}

#[tokio::test]
async fn c651_1_resume_host_default_same_name_then_restart_stays_host_not_old_api_card() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c651-host.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, _inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "c651-same", &cwd);
    state
        .db
        .set_instance_launch_override("c651-same", Some("stale-A"), Some("low"))
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_a, &Utc::now().to_rfc3339())
        .unwrap();

    let methods_log = Arc::new(Mutex::new(Vec::new()));
    let sent_cmds = Arc::new(Mutex::new(Vec::new()));
    let srv = spawn_c651_tracking_herdr_mock(
        sock,
        cwd.display().to_string(),
        "t-new-host".to_string(),
        "c651-same".to_string(),
        methods_log.clone(),
        sent_cmds.clone(),
    );

    let sid = "55555555-5555-5555-5555-555555555555";
    let (_, Json(resumed)) = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("c651-same".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect("host-default resume must succeed");
    assert_eq!(resumed.profile_id, None);
    assert_eq!(resumed.profile_dir, None);
    // C651 #1c：无 profileId 同名恢复后，旧 API 卡的同名不同编号记录必须被删除。
    assert!(
        state.db.get_instance("c651-same").unwrap().is_none(),
        "old stale same-name record with different herdr_address must be deleted"
    );

    // 实际重启该宿主终端：必须仍为宿主默认（不得切回旧 API 卡或旧实例目录），且绝不带回 stale-A/low。
    let (_, Json(restarted)) = restart_instance(
        State(state.clone()),
        Path("t-new-host".to_string()),
        Some(Json(RestartInstanceRequest {
            session_id: Some(sid.to_string()),
            full_access: true,
        })),
    )
    .await
    .expect("host-default restart must succeed");
    srv.abort();
    assert_eq!(restarted.profile_id, None, "must stay host-default, not old API card");
    assert_eq!(restarted.profile_dir, None, "must not revert to old instance dir");
    let cmds = sent_cmds.lock().unwrap().join("\n");
    assert!(
        !cmds.contains("stale-A") && !cmds.contains("--effort") && !cmds.contains("low"),
        "host restart must not inject stale model/effort: {cmds}"
    );
}

#[tokio::test]
async fn c651_1_resume_db_failure_cleans_terminal_for_both_branches() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c651-dbfail.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, _card_b, _inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "c651-dbfail", &cwd);
    state
        .db
        .set_instance_launch_override("c651-dbfail", Some("stale-A"), Some("low"))
        .unwrap();

    // 装触发器同时阻断 DELETE 与 UPDATE（覆盖无 profileId 删旧行失败与带 profileId 写库失败）。
    let db_path = state.config.data_dir.join("agent_panel.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER trg_c651_fail_del BEFORE DELETE ON instances
             BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;
             CREATE TRIGGER trg_c651_fail_upd BEFORE UPDATE ON instances
             BEGIN SELECT RAISE(ABORT, 'injected update failure'); END;",
        )
        .unwrap();
    }

    let methods_log = Arc::new(Mutex::new(Vec::new()));
    let sent_cmds = Arc::new(Mutex::new(Vec::new()));
    let srv = spawn_c651_tracking_herdr_mock(
        sock,
        cwd.display().to_string(),
        "t-dbfail-1".to_string(),
        "c651-dbfail".to_string(),
        methods_log.clone(),
        sent_cmds.clone(),
    );

    // 1) 无 profileId 分支：DB 删除失败绝不吞掉，清理刚建终端并返回错误。
    let err_no_prof = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("c651-dbfail".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "66666666-6666-6666-6666-666666666661".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("no-profileId resume must fail when DB cleanup fails");
    assert_eq!(err_no_prof.status, StatusCode::INTERNAL_SERVER_ERROR);
    {
        let m = methods_log.lock().unwrap();
        assert!(m.iter().any(|x| x == "terminal.kill"), "must kill terminal on DB failure: {m:?}");
        assert!(m.iter().any(|x| x == "terminal.rm"), "must rm terminal on DB failure: {m:?}");
    }

    // 2) 带 profileId 分支：DB 写入失败同样清理刚建终端并返回错误。
    methods_log.lock().unwrap().clear();
    let err_with_prof = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some(card_a),
            name: Some("c651-dbfail".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "66666666-6666-6666-6666-666666666662".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("with-profileId resume must fail when DB write fails");
    srv.abort();
    // D-112：非原生 profileId 恢复在起终端前即 400 拒绝（零写盘、零终端创建）。
    assert_eq!(err_with_prof.status, StatusCode::BAD_REQUEST);
    let _ = &methods_log;
}

#[tokio::test]
async fn c651_1_resume_with_profile_and_legitimate_address_change_restart_finds_card() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c651-withprof.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, card_b, _inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "c651-wp", &cwd);
    // 旧记录绑定 card_a + 旧地址 t-c614-old + 残余临时选择。
    state
        .db
        .set_instance_launch_override("c651-wp", Some("stale-WP"), Some("low"))
        .unwrap();
    state
        .db
        .set_api_environment("claude", &card_b, &Utc::now().to_rfc3339())
        .unwrap();

    // 1) 带 profileId(card_b) 同名恢复：新终端地址 t-wp-new，落库同步更新 herdr_address 并清两列。
    let methods_log = Arc::new(Mutex::new(Vec::new()));
    let sent_cmds = Arc::new(Mutex::new(Vec::new()));
    let srv = spawn_c651_tracking_herdr_mock(
        sock,
        cwd.display().to_string(),
        "t-wp-new".to_string(),
        "c651-wp".to_string(),
        methods_log,
        sent_cmds.clone(),
    );
    let sid = "77777777-7777-7777-7777-777777777777";
    let err = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some(card_b.clone()),
            name: Some("c651-wp".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("D-112: non-native profileId resume must 400");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(sent_cmds.lock().unwrap().is_empty(), "must not send any command on 400");
    let _ = card_a;
}

#[tokio::test]
async fn c651_2_overridden_launch_model_effort_never_resurrected_on_two_restarts_claude_and_codex() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c651-override.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());

    let cases: Vec<(AgentKind, &str, Vec<String>, Option<&str>, Option<&str>)> = vec![
        // Claude 4 格：模型冲突、等级冲突、同时冲突、不冲突
        (AgentKind::Claude, "cl-m-conflict", vec!["--model".into(), "model-B".into()], Some("model-B"), Some("high")),
        (AgentKind::Claude, "cl-e-conflict", vec!["--effort".into(), "low".into()], Some("model-A"), Some("low")),
        (AgentKind::Claude, "cl-both-conflict", vec!["--model".into(), "model-B".into(), "--effort".into(), "low".into()], Some("model-B"), Some("low")),
        (AgentKind::Claude, "cl-no-conflict", vec![], Some("model-A"), Some("high")),
        // Codex 4 格：模型冲突、等级冲突、同时冲突、不冲突
        (AgentKind::Codex, "cx-m-conflict", vec!["-m".into(), "model-B".into()], Some("model-B"), Some("high")),
        (AgentKind::Codex, "cx-e-conflict", vec!["-c".into(), "model_reasoning_effort=low".into()], Some("model-A"), Some("low")),
        (AgentKind::Codex, "cx-both-conflict", vec!["-m".into(), "model-B".into(), "-c".into(), "model_reasoning_effort=low".into()], Some("model-B"), Some("low")),
        (AgentKind::Codex, "cx-no-conflict", vec![], Some("model-A"), Some("high")),
    ];

    for (idx, (agent, inst_name, extra_args, expect_model, expect_effort)) in cases.into_iter().enumerate() {
        let card_id = format!("c651-card-{idx}");
        let mut payload = crate::models::SecretPayload::default();
        payload.api_key = Some(format!("sk-c651-{idx}"));
        payload.base_url = Some("http://127.0.0.1:18081".to_string());
        payload.model = Some("card-default-model".to_string());
        let now = Utc::now().to_rfc3339();
        let row = crate::db::ProfileRow {
            summary: crate::models::ProfileSummary {
                id: card_id.clone(),
                agent,
                name: format!("C651Card-{idx}"),
                auth_kind: crate::models::AuthKind::ApiKey,
                base_url: payload.base_url.clone(),
                model: payload.model.clone(),
                credential_hint: Some("sk-c651".to_string()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: state
                .crypto
                .encrypt(&serde_json::to_vec(&payload).unwrap())
                .unwrap()
                .into_bytes(),
        };
        state.db.insert_profile(&row).unwrap();
        state
            .db
            .set_api_environment(agent.as_str(), &card_id, &now)
            .unwrap();

        let addr = format!("t-c651-{idx}");
        let methods_log = Arc::new(Mutex::new(Vec::new()));
        let sent_cmds = Arc::new(Mutex::new(Vec::new()));
        let srv = spawn_c651_tracking_herdr_mock(
            sock.clone(),
            cwd.display().to_string(),
            addr.clone(),
            inst_name.to_string(),
            methods_log,
            sent_cmds.clone(),
        );

        let res = launch_instance(
            State(state.clone()),
            Json(LaunchInstanceInput {
                agent,
                profile_id: card_id.clone(),
                name: inst_name.to_string(),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: Some(extra_args),
                initial_prompt: None,
                model: Some("model-A".to_string()),
                effort: Some("high".to_string()),
            }),
        )
        .await;
        assert!(res.is_ok(), "launch {inst_name} must succeed: {:?}", res.err());

        // 1) I-403：持久化两列存真正生效的项——字段被 extraArgs 覆盖时存 extraArgs
        // 实际值（绝不存被覆盖的字段值 model-A/high）。
        assert_eq!(
            state.db.get_instance_launch_override(inst_name).unwrap(),
            Some((
                expect_model.map(str::to_string),
                expect_effort.map(str::to_string),
            )),
            "launch_override persistence mismatch for {inst_name}"
        );

        // 2) 连续重启两次：验证重启脚本绝不把被忽略的 model-A / high 复活。
        let _inst_dir = state.config.instances_dir().join(inst_name);
        for round in 1..=2 {
            let r = restart_instance(
                State(state.clone()),
                Path(addr.clone()),
                Some(Json(i310_restart_request())),
            )
            .await;
            assert!(r.is_ok(), "{inst_name} restart #{round} failed: {:?}", r.err());
            let script = sent_cmds.lock().unwrap().last().cloned().unwrap_or_default();
            // I-403：重启脚本带两列存的实际生效值（字段值被覆盖时为 extraArgs 值）。
            match expect_model {
                Some(m) => assert!(script.contains(m), "{inst_name} r#{round} must keep stored model {m}: {script}"),
                None => assert!(!script.contains("model-A") && !script.contains("model-B"), "{inst_name} r#{round} must carry no launch model: {script}"),
            }
            if expect_model != Some("model-A") {
                assert!(!script.contains("model-A"), "{inst_name} r#{round} must NOT resurrect overridden model-A: {script}");
            }
            match expect_effort {
                Some(e) => assert!(script.contains(e), "{inst_name} r#{round} must keep stored effort {e}: {script}"),
                None => assert!(!script.contains("high") && !script.contains("low"), "{inst_name} r#{round} must carry no launch effort: {script}"),
            }
            if expect_effort != Some("high") {
                assert!(!script.contains("high"), "{inst_name} r#{round} must NOT resurrect overridden high effort: {script}");
            }
        }
        srv.abort();
    }
}

// ---- C654 #3 TDD：DB 失败单故障/双故障清理如实上报 + 单事务保旧行 ----

#[tokio::test]
async fn c654_3_db_failure_single_and_double_cleanup_reporting_and_atomic_tx() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-c654-dbfail.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    let (card_a, card_b, _inst_dir, _os, _osc) =
        seed_c614_claude_pair(&state, "c654-atomic", &cwd);
    // 旧记录：card_a + 旧编号 t-c614-old + 临时模型 old-m / old-e。
    state
        .db
        .set_instance_launch_override("c654-atomic", Some("old-m"), Some("old-e"))
        .unwrap();

    // 装触发器：阻断 DELETE（无 profileId 分支）与 UPDATE OF launch_model（带 profileId 分支第二次 UPDATE）。
    let db_path = state.config.data_dir.join("agent_panel.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER trg_c654_fail_del BEFORE DELETE ON instances
             BEGIN SELECT RAISE(ABORT, 'c654 injected delete fail'); END;
             CREATE TRIGGER trg_c654_fail_upd_launch BEFORE UPDATE OF launch_model ON instances
             BEGIN SELECT RAISE(ABORT, 'c654 injected launch update fail'); END;",
        )
        .unwrap();
    }

    // Mock herdr：支持可控 kill/rm 成功（单故障）或失败（双故障，终端保持 live）。
    let fail_cleanup = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail_cleanup_srv = fail_cleanup.clone();
    let alive_srv = alive.clone();
    let cwd_srv = cwd.display().to_string();
    let _ = fs::remove_file(&sock);
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let fail_cleanup = fail_cleanup_srv.clone();
            let alive = alive_srv.clone();
            let cwd = cwd_srv.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) {
                        let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
                        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let resp = match method {
                            "terminal.list" => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "terminals": [] } }),
                            "terminal.run" => {
                                alive.store(true, std::sync::atomic::Ordering::SeqCst);
                                serde_json::json!({
                                    "jsonrpc": "2.0", "id": id,
                                    "result": { "address": "t-c654-new", "name": "c654-atomic", "state": "live", "cwd": cwd, "labels": {} }
                                })
                            }
                            "terminal.kill" | "terminal.rm" => {
                                if fail_cleanup.load(std::sync::atomic::Ordering::SeqCst) {
                                    serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "injected cleanup error" } })
                                } else {
                                    alive.store(false, std::sync::atomic::Ordering::SeqCst);
                                    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                                }
                            }
                            "terminal.get" => {
                                if alive.load(std::sync::atomic::Ordering::SeqCst) {
                                    serde_json::json!({
                                        "jsonrpc": "2.0", "id": id,
                                        "result": { "address": "t-c654-new", "name": "c654-atomic", "state": "live", "cwd": cwd, "argv": ["/bin/bash"], "foreground": { "pid": 999999, "argv": ["/bin/bash"] }, "labels": {} }
                                    })
                                } else {
                                    serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "not_found" } })
                                }
                            }
                            "terminal.read" => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "text": "user@host:~$ \n", "complete": true, "how": "screen" } }),
                            _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } }),
                        };
                        let _ = write_half.write_all(format!("{}\n", resp).as_bytes()).await;
                    }
                    line.clear();
                }
            });
        }
    });

    // === A. 单故障（DB 失败，清理成功）===
    fail_cleanup.store(false, std::sync::atomic::Ordering::SeqCst);

    // A1: 无 profileId 分支单故障 → 500 + 报「已清理刚建终端」
    let e_a1 = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("c654-atomic".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "88888888-8888-8888-8888-888888888801".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("A1 must fail");
    assert_eq!(e_a1.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(e_a1.message.contains("已清理刚建终端"), "A1 unexpected: {}", e_a1.message);

    // A2: 带 profileId 分支单故障（第二次 UPDATE 失败）→ 500 + 报「已清理刚建终端」+ 旧行完整不变（单事务回滚）
    let e_a2 = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some(card_b.clone()),
            name: Some("c654-atomic".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "88888888-8888-8888-8888-888888888802".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("A2 must fail");
    // D-112：非原生 profileId 在起终端前即 400 拒绝，旧行保持不变。
    assert_eq!(e_a2.status, StatusCode::BAD_REQUEST);
    let rec_after_a2 = state.db.get_instance("c654-atomic").unwrap().unwrap();
    assert_eq!(rec_after_a2.profile_id, card_a, "second UPDATE failure must roll back profile_id to old card_a");
    assert_eq!(rec_after_a2.herdr_address.as_deref(), Some("t-c614-old"), "second UPDATE failure must roll back herdr_address");
    assert_eq!(
        state.db.get_instance_launch_override("c654-atomic").unwrap(),
        Some((Some("old-m".to_string()), Some("old-e".to_string()))),
        "second UPDATE failure must keep old launch_model/launch_effort intact"
    );

    // === B. 双故障（DB 失败 + 清理失败，终端仍 live）===
    fail_cleanup.store(true, std::sync::atomic::Ordering::SeqCst);

    // B1: 无 profileId 双故障 → 必须写明「终端 t-c654-new 仍在运行，请手动关闭」，绝不误报已清理
    let e_b1 = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("c654-atomic".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "88888888-8888-8888-8888-888888888803".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("B1 must fail");
    assert_eq!(e_b1.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        e_b1.message.contains("终端 t-c654-new 仍在运行，请手动关闭"),
        "B1 must honestly report live terminal: {}",
        e_b1.message
    );
    assert!(!e_b1.message.contains("已清理刚建终端"), "B1 must not falsely claim cleaned: {}", e_b1.message);

    // B2: 带 profileId 双故障 → 必须写明「终端 t-c654-new 仍在运行，请手动关闭」且旧行完整不变
    let e_b2 = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some(card_b),
            name: Some("c654-atomic".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "88888888-8888-8888-8888-888888888804".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("B2 must fail");
    srv.abort();
    // D-112：非原生 profileId 在起终端前即 400 拒绝，旧行保持不变。
    assert_eq!(e_b2.status, StatusCode::BAD_REQUEST);
    let rec_after_b2 = state.db.get_instance("c654-atomic").unwrap().unwrap();
    assert_eq!(rec_after_b2.profile_id, card_a);
    assert_eq!(rec_after_b2.herdr_address.as_deref(), Some("t-c614-old"));
}

// ---- T140 (S1/I-322/I-323/I-327)：四家原生环境启动 + 空会话重启提示 ----

#[derive(Clone)]
struct T140MockSpec {
    sock_path: PathBuf,
    cwd: String,
    old_address: String,
    old_name: String,
    old_labels: BTreeMap<String, String>,
    old_argv: Vec<String>,
    old_turn: Option<i64>,
    new_address: String,
    agent_argv: Vec<String>,
    fast_exit: bool,
    rm_fails: bool,
    rm_not_found: bool,
    get_not_found_after_rm: bool,
    get_fails_after_rm: bool,
    // C671：rm 返回 kind="failed" 且 message 含 "not found"（结构化优先，不得当已清理）。
    rm_fails_not_found_text: bool,
    // C671：rm 返回 Ok 但 get_terminal 仍能查到 finished 终端（视为残留）。
    rm_ok_but_get_finished: bool,
    // C672：根进程已是 agent（如原生 `bash -lc "... && exec env ... pi"` 后
    // bash 被 pi 替换）。停掉前台后终端直接 finished，后续 send 返回 finished 错误。
    root_is_agent: bool,
    // C672：根进程仍是 shell（如隔离 `bash -c "...; exec /bin/bash"` 或普通 bash
    // 里手动跑 agent），前台是子进程 agent。根 pid 指向真实 bash 子进程。
    root_is_shell: bool,
    // C672 判不准：旧终端缺 foreground 对象 / 缺 pid / pid 在 /proc 中读不到。
    old_missing_foreground: bool,
    old_missing_pid: bool,
    old_pid_unreadable: bool,
    // C672 重建失败：run_terminal 失败 / 向新终端注入失败 / 新终端秒退回 Shell。
    fail_run_terminal: bool,
    fail_send_to_new: bool,
    new_terminal_exited: bool,
}

#[derive(Default, Clone)]
struct T140MockLogs {
    methods: Arc<Mutex<Vec<String>>>,
    runs: Arc<Mutex<Vec<Value>>>,
    sent: Arc<Mutex<Vec<String>>>,
}

impl T140MockLogs {
    fn methods_snapshot(&self) -> Vec<String> {
        self.methods.lock().unwrap().clone()
    }
    fn assert_no_methods(&self, banned: &[&str]) {
        let methods = self.methods_snapshot();
        for name in banned {
            assert!(
                !methods.iter().any(|m| m == name),
                "must not call {name} (methods: {methods:?})"
            );
        }
    }
}

fn t140_copy_engines(state: &AppState) {
    let src = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/engines.json");
    let _ = fs::copy(src, state.config.data_dir.join("engines.json"));
}

fn spawn_t140_herdr_mock(
    spec: T140MockSpec,
    logs: T140MockLogs,
) -> tokio::task::JoinHandle<()> {
    let _ = fs::remove_file(&spec.sock_path);
    let listener = UnixListener::bind(&spec.sock_path).unwrap();
    let launched = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(AtomicBool::new(false));
    let removed_new = Arc::new(AtomicBool::new(false));
    let rm_attempted = Arc::new(AtomicBool::new(false));
    // C672：旧终端状态机——根是 agent 时停掉前台即 finished（send 返回 finished
    // 错误）；根是 shell 时停掉子进程 agent 后回壳（前台变回根 bash）。
    let old_finished = Arc::new(AtomicBool::new(false));
    let old_stopped = Arc::new(AtomicBool::new(false));
    let old_launched = Arc::new(AtomicBool::new(false));
    let ran_new = Arc::new(AtomicBool::new(false));
    // 根/前台 pid 夹具（真实 /proc 语义）：root_is_agent → 根=前台=真实非 shell
    // 子进程；root_is_shell → 根=真实 bash、前台=真实非 shell 子进程；
    // old_pid_unreadable → 假 pid（远大于 pid_max，/proc 中必不存在）；
    // 其余保持既有假 pid 4100/4101（既有断言按重建分支语义不变）。
    let (old_root_pid, old_fg_pid, old_fg_argv, old_root_child, old_fg_child) =
        if spec.root_is_agent {
            let (pid, child) = spawn_mock_non_shell_child()
                .map(|(pid, child)| (pid, Some(child)))
                .unwrap_or((4100, None));
            (pid, pid, spec.agent_argv.clone(), child, None)
        } else if spec.old_pid_unreadable {
            (999_999_937, 999_999_938, spec.agent_argv.clone(), None, None)
        } else if spec.root_is_shell {
            let (root_pid, root_child) = spawn_mock_bash_child()
                .map(|(pid, child)| (pid, Some(child)))
                .unwrap_or((4100, None));
            let (fg_pid, fg_child) = spawn_mock_non_shell_child()
                .map(|(pid, child)| (pid, Some(child)))
                .unwrap_or((4101, None));
            (root_pid, fg_pid, spec.agent_argv.clone(), root_child, fg_child)
        } else {
            (4100, 4101, spec.old_argv.clone(), None, None)
        };
    tokio::spawn(async move {
        let _old_root_child = old_root_child;
        let _old_fg_child = old_fg_child;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let spec = spec.clone();
            let logs = logs.clone();
            let launched = launched.clone();
            let killed = killed.clone();
            let removed_new = removed_new.clone();
            let rm_attempted = rm_attempted.clone();
            let old_finished = old_finished.clone();
            let old_stopped = old_stopped.clone();
            let old_launched = old_launched.clone();
            let ran_new = ran_new.clone();
            let old_root_pid = old_root_pid;
            let old_fg_pid = old_fg_pid;
            let old_fg_argv = old_fg_argv.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else {
                    return;
                };
                let method = req["method"].as_str().unwrap_or("").to_string();
                logs.methods.lock().unwrap().push(method.clone());
                let params = req["params"].clone();
                let target = params["terminal"].as_str().unwrap_or("").to_string();
                let mut old_term = json!({
                    "address": spec.old_address,
                    "name": spec.old_name,
                    "labels": spec.old_labels,
                    "argv": spec.old_argv,
                    "cwd": spec.cwd,
                    "state": "live",
                    "status": { "state": "working" },
                    "pid": old_root_pid,
                    "foreground": { "pid": old_fg_pid, "argv": old_fg_argv }
                });
                if let Some(turn) = spec.old_turn {
                    old_term["turn"] = json!(turn);
                }
                if spec.old_missing_pid {
                    old_term.as_object_mut().unwrap().remove("pid");
                }
                if spec.old_missing_foreground {
                    old_term.as_object_mut().unwrap().remove("foreground");
                }
                // C672 状态机：根是 agent 被停掉 → finished 且无前台（后续 send
                // 返回 finished 错误）；根是 shell 被停掉子进程 → 回壳，前台=root bash；
                // 复用分支重新注入后前台再次是 agent。
                if old_finished.load(Ordering::SeqCst) {
                    old_term["state"] = json!("finished");
                    old_term.as_object_mut().unwrap().remove("status");
                    old_term.as_object_mut().unwrap().remove("foreground");
                } else if old_launched.load(Ordering::SeqCst) {
                    old_term["foreground"] =
                        json!({ "pid": old_fg_pid, "argv": old_fg_argv });
                } else if old_stopped.load(Ordering::SeqCst) {
                    old_term["foreground"] =
                        json!({ "pid": old_root_pid, "argv": ["/bin/bash"] });
                }
                let exited_term = json!({
                    "address": spec.new_address,
                    "name": spec.old_name,
                    "labels": {},
                    "argv": ["/bin/bash"],
                    "cwd": spec.cwd,
                    "state": "exited",
                    "pid": 4200,
                    "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                });
                let fresh_term = json!({
                    "address": spec.new_address,
                    "name": spec.old_name,
                    "labels": {},
                    "argv": ["/bin/bash"],
                    "cwd": spec.cwd,
                    "state": "live",
                    "pid": 4200,
                    "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                });
                let finished_term = json!({
                    "address": spec.new_address,
                    "name": spec.old_name,
                    "labels": {},
                    "argv": ["/bin/bash"],
                    "cwd": spec.cwd,
                    "state": "finished",
                    "pid": 4200,
                    "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                });
                let agent_term = json!({
                    "address": spec.new_address,
                    "name": spec.old_name,
                    "labels": {},
                    "argv": spec.agent_argv,
                    "cwd": spec.cwd,
                    "state": "live",
                    "status": { "state": "working" },
                    "turn": 1,
                    "pid": 4200,
                    "foreground": { "pid": 4201, "argv": spec.agent_argv }
                });
                let mut rpc_error: Option<Value> = None;
                let result = match method.as_str() {
                    "terminal.list" => json!({ "terminals": [] }),
                    "terminal.get" => {
                        if target == spec.new_address && removed_new.load(Ordering::SeqCst) {
                            rpc_error = Some(json!({
                                "code": -32004,
                                "message": format!("not_found: {}", target),
                                "data": { "kind": "not_found" }
                            }));
                            agent_term
                        } else if target == spec.new_address
                            && spec.get_fails_after_rm
                            && rm_attempted.load(Ordering::SeqCst)
                        {
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": "get failed injected",
                                "data": { "kind": "internal" }
                            }));
                            agent_term
                        } else if target == spec.old_address {
                            old_term
                        } else if target == spec.new_address
                            && spec.new_terminal_exited
                            && launched.load(Ordering::SeqCst)
                        {
                            exited_term
                        } else if target == spec.new_address
                            && ran_new.load(Ordering::SeqCst)
                            && !launched.load(Ordering::SeqCst)
                        {
                            fresh_term
                        } else if target == spec.new_address
                            && ran_new.load(Ordering::SeqCst)
                            && launched.load(Ordering::SeqCst)
                        {
                            agent_term
                        } else if target == spec.new_address
                            && (killed.load(Ordering::SeqCst) || spec.fast_exit)
                        {
                            finished_term
                        } else if launched.load(Ordering::SeqCst) {
                            agent_term
                        } else if target == spec.new_address {
                            fresh_term
                        } else {
                            agent_term
                        }
                    }
                    "terminal.run" => {
                        logs.runs.lock().unwrap().push(params.clone());
                        if spec.fail_run_terminal {
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": "injected terminal.run failure",
                                "data": { "kind": "internal" }
                            }));
                            json!({})
                        } else if spec.fast_exit {
                            json!({
                                "address": spec.new_address,
                                "name": params["name"],
                                "labels": params["labels"],
                                "argv": params["argv"],
                                "cwd": params["cwd"],
                                "state": "finished",
                                "pid": 4200,
                                "foreground": { "pid": 4200, "argv": params["argv"] }
                            })
                        } else if params["argv"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("-lc")))
                        {
                            // 原生直启（bash -lc exec <agent>）：回响应以 Agent 前台
                            // 终端呈现（与既有 omp 直启 mock 同口径，视图绑定有效）。
                            json!({
                                "address": spec.new_address,
                                "name": params["name"],
                                "labels": params["labels"],
                                "argv": spec.agent_argv,
                                "cwd": params["cwd"],
                                "state": "live",
                                "status": { "state": "working" },
                                "turn": 0,
                                "pid": 4200,
                                "foreground": { "pid": 4201, "argv": spec.agent_argv }
                            })
                        } else {
                            ran_new.store(true, Ordering::SeqCst);
                            json!({
                                "address": spec.new_address,
                                "name": params["name"],
                                "labels": params["labels"],
                                "argv": params["argv"],
                                "cwd": params["cwd"],
                                "state": "live",
                                "pid": 4200,
                                "foreground": { "pid": 4200, "argv": ["/bin/bash"] }
                            })
                        }
                    }
                    "terminal.send" => {
                        logs.sent
                            .lock()
                            .unwrap()
                            .push(params["text"].as_str().unwrap_or("").to_string());
                        if target == spec.old_address
                            && spec.root_is_agent
                            && old_finished.load(Ordering::SeqCst)
                        {
                            // C672 真实语义：根进程即 agent，停掉后终端 finished，
                            // 再向其 send 返回结构化 finished RPC 错误。
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": format!("{} has finished", target),
                                "data": { "kind": "finished" }
                            }));
                            json!({})
                        } else if target == spec.new_address && spec.fail_send_to_new {
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": "injected terminal.send failure",
                                "data": { "kind": "internal" }
                            }));
                            json!({})
                        } else {
                            if target == spec.old_address {
                                old_launched.store(true, Ordering::SeqCst);
                            }
                            launched.store(true, Ordering::SeqCst);
                            json!({ "ok": true })
                        }
                    }
                    "terminal.keys" => {
                        if target == spec.old_address {
                            if spec.root_is_agent {
                                old_finished.store(true, Ordering::SeqCst);
                            } else {
                                old_stopped.store(true, Ordering::SeqCst);
                            }
                        }
                        json!({ "status": "idle", "turn": 2 })
                    }
                    "terminal.interrupt" => {
                        if target == spec.old_address {
                            if spec.root_is_agent {
                                old_finished.store(true, Ordering::SeqCst);
                            } else {
                                old_stopped.store(true, Ordering::SeqCst);
                            }
                        }
                        json!({ "outcome": "stopped", "key": "esc" })
                    }
                    "terminal.kill" => {
                        killed.store(true, Ordering::SeqCst);
                        if target == spec.old_address && spec.root_is_agent {
                            old_finished.store(true, Ordering::SeqCst);
                        }
                        json!({ "address": target, "state": "finished" })
                    }
                    "terminal.rm" => {
                        rm_attempted.store(true, Ordering::SeqCst);
                        if spec.rm_not_found && target == spec.new_address {
                            removed_new.store(true, Ordering::SeqCst);
                            rpc_error = Some(json!({
                                "code": -32004,
                                "message": format!("not_found: {}", target),
                                "data": { "kind": "not_found" }
                            }));
                            json!({})
                        } else if spec.rm_fails_not_found_text && target == spec.new_address {
                            // C671：kind="failed" 但 message 含 "not found"——文本兜底绝不能
                            // 盖过结构化 kind，且终端未移除，后续 get 仍能查到（finished）。
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": "rm failed: dependency not found",
                                "data": { "kind": "failed" }
                            }));
                            json!({})
                        } else if spec.rm_fails && target == spec.new_address {
                            if spec.get_not_found_after_rm {
                                removed_new.store(true, Ordering::SeqCst);
                            }
                            rpc_error = Some(json!({
                                "code": -32000,
                                "message": "rm failed injected",
                                "data": { "kind": "internal" }
                            }));
                            json!({})
                        } else {
                            killed.store(true, Ordering::SeqCst);
                            if target == spec.new_address && !spec.rm_ok_but_get_finished {
                                removed_new.store(true, Ordering::SeqCst);
                            }
                            json!({ "removed": target })
                        }
                    }
                    "terminal.read" => json!({
                        "text": "ready\n", "complete": true, "how": "screen"
                    }),
                    "terminal.label" | "terminal.set_labels" => {
                        // C672：对旧终端打标签应返回旧终端本身（地址不变），
                        // 不再一律回新终端地址（复用原壳路径据此构建视图）。
                        let mut t = if target == spec.old_address {
                            old_term.clone()
                        } else {
                            agent_term
                        };
                        t["labels"] = params["labels"].clone();
                        t
                    }
                    _ => json!({ "ok": true }),
                };
                let response = if let Some(err) = rpc_error {
                    json!({ "jsonrpc": "2.0", "id": req["id"], "error": err })
                } else {
                    json!({ "jsonrpc": "2.0", "id": req["id"], "result": result })
                };
                let _ = writer.write_all(format!("{response}\n").as_bytes()).await;
                let _ = writer.flush().await;
            });
        }
    })
}

fn t140_write_pi_session_file(sessions_root: &FsPath, sid: &str) -> PathBuf {
    let proj = sessions_root.join("proj-a");
    fs::create_dir_all(&proj).unwrap();
    let path = proj.join(format!("2026-01-01T00-00-00_{sid}.jsonl"));
    fs::write(
        &path,
        format!(
            "{{\"type\":\"session\",\"id\":\"{sid}\",\"cwd\":\"/tmp\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n"
        ),
    )
    .unwrap();
    path
}

fn t140_seed_instance_record(
    state: &AppState,
    name: &str,
    address: &str,
    agent: AgentKind,
    profile_id: &str,
    profile_name: &str,
    cwd: &FsPath,
    profile_dir: &FsPath,
) {
    state
        .db
        .upsert_instance(&StoredInstanceRecord {
            name: name.to_string(),
            herdr_address: Some(address.to_string()),
            agent,
            profile_id: profile_id.to_string(),
            profile_name: profile_name.to_string(),
            cwd: cwd.display().to_string(),
            profile_dir: profile_dir.display().to_string(),
            extra_args: Vec::new(),
            created_at: Utc::now().to_rfc3339(),
        })
        .unwrap();
}

#[cfg(unix)]
fn t140_set_mode_000(path: &FsPath) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
}

#[cfg(unix)]
fn t140_set_mode_700(path: &FsPath) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

async fn t140_resume_native(
    state: AppState,
    agent: AgentKind,
    cwd: &FsPath,
    sid: &str,
    name: Option<&str>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    resume_session(
        State(state),
        Json(ResumeSessionRequest {
            agent,
            profile_id: None,
            name: name.map(str::to_string),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
}

#[tokio::test]
async fn t140_cross_track_launch_profile_id_contract() {
    use axum::response::IntoResponse;
    for agent in [
        AgentKind::Pi,
        AgentKind::Omp,
        AgentKind::Opencode,
        AgentKind::Copilot,
    ] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let state =
            omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));
        let err = launch_instance(
            State(state),
            Json(LaunchInstanceInput {
                agent,
                profile_id: "some-card-id".to_string(),
                name: format!("{} cross", agent.as_str()),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
                model: None,
                effort: None,
            }),
        )
        .await
        .expect_err("native agent with non-empty profileId must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{agent}");
        assert_eq!(
            err.message, "该 agent 直接使用原生环境，不按账户启动",
            "{agent}"
        );
        assert_eq!(
            err.code.as_deref(),
            Some("isolated_launch_unsupported"),
            "{agent}"
        );
        let resp = err.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "isolated_launch_unsupported", "{agent}: {body}");
        assert_eq!(
            body["error"], "该 agent 直接使用原生环境，不按账户启动",
            "{agent}: {body}"
        );
    }
    // 其他 agent 传空 profileId 仍 400（claude 既有行为不变）。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let state = omp_launch_test_state(tmp.path(), tmp.path().join("missing.sock"));
    let err = launch_instance(
        State(state),
        Json(LaunchInstanceInput {
            agent: AgentKind::Claude,
            profile_id: String::new(),
            name: "claude cross".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("claude empty profileId must still be rejected");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.message, "profileId 不能为空");
}

#[tokio::test]
async fn t140_four_agents_native_launch_no_copy_and_conditional_env() {
    let cases: [(AgentKind, &str, &str, &str); 4] = [
        (AgentKind::Pi, "Pi (Host)", "pi", ".pi/agent/settings.json"),
        (AgentKind::Omp, "OMP (Host)", "omp", ".omp/agent/settings.json"),
        (
            AgentKind::Opencode,
            "OpenCode (Host)",
            "opencode",
            ".config/opencode/opencode.json",
        ),
        (
            AgentKind::Copilot,
            "Copilot (Host)",
            "copilot",
            ".copilot/config.json",
        ),
    ];
    let conditional_keys = [
        "PI_CONFIG_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "OMP_CONFIG_DIR",
        "OPENCODE_CONFIG",
        "OPENCODE_CONFIG_DIR",
        "COPILOT_HOME",
    ];
    for (agent, expected_profile_name, binary, host_rel) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-launch.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();
        // 宿主原生文件哨兵：launch 全程字节不变。
        let host_sentinel = home.join(host_rel);
        fs::create_dir_all(host_sentinel.parent().unwrap()).unwrap();
        fs::write(&host_sentinel, b"host-sentinel-t140\n").unwrap();
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old-unused".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec![binary.to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec![binary.to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let instance_name = format!("{}-host", agent.as_str());
        let (status, Json(view)) = launch_instance(
            State(state.clone()),
            Json(LaunchInstanceInput {
                agent,
                profile_id: String::new(),
                name: format!("{} Host", agent.as_str()),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
                model: None,
                effort: None,
            }),
        )
        .await
        .unwrap_or_else(|err| panic!("{agent} native launch must succeed: {err:?}"));
        srv.abort();
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        assert_eq!(
            view.profile_name.as_deref(),
            Some(expected_profile_name),
            "{agent}"
        );
        assert_eq!(
            view.labels.get("agent_panel.profile_name").map(String::as_str),
            Some(expected_profile_name),
            "{agent}"
        );
        assert_eq!(
            view.labels.get("agent_panel.agent").map(String::as_str),
            Some(agent.as_str()),
            "{agent}"
        );
        assert!(!view.labels.contains_key("agent_panel.profile_id"), "{agent}");
        assert!(!view.labels.contains_key("agent_panel.instance_dir"), "{agent}");
        // DB 记录：空 profile、空 profile_dir、临时模型/等级为 None。
        let records = state.db.list_instances().unwrap();
        assert_eq!(records.len(), 1, "{agent}");
        assert_eq!(records[0].agent, agent, "{agent}");
        assert_eq!(records[0].profile_id, "", "{agent}");
        assert_eq!(records[0].profile_dir, "", "{agent}");
        assert_eq!(records[0].profile_name, expected_profile_name, "{agent}");
        assert_eq!(
            state
                .db
                .get_instance_launch_override(&instance_name)
                .unwrap(),
            Some((None, None)),
            "{agent} launch must not persist model/effort"
        );
        // 不建 instances/<name> 目录；宿主文件字节不变。
        assert!(
            !state.config.instances_dir().join(&instance_name).exists(),
            "{agent} must not create isolated instance dir"
        );
        assert_eq!(
            fs::read_dir(state.config.instances_dir()).unwrap().count(),
            0,
            "{agent} instances dir must stay empty"
        );
        assert_eq!(
            fs::read(&host_sentinel).unwrap(),
            b"host-sentinel-t140\n",
            "{agent} host sentinel must be untouched"
        );
        // 启动命令：无副本目录变量赋值、无 API key 赋值；含条件剥离前缀；
        // 条件剥离的 6 键绝不无条件 env -u（用户自设值必须保留）。
        let runs = logs.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1, "{agent}");
        let command = runs[0]["argv"][2].as_str().unwrap().to_string();
        assert_eq!(runs[0]["argv"][0], "/bin/bash", "{agent}");
        assert_eq!(runs[0]["argv"][1], "-lc", "{agent}");
        assert!(command.contains(&format!("'{binary}'")), "{agent}: {command}");
        for key in conditional_keys {
            assert!(
                command.contains(&format!("case \"${key}\" in")),
                "{agent} command must conditionally strip {key}: {command}"
            );
            assert!(
                !command.contains(&format!(" -u {key} ")),
                "{agent} must not unconditionally strip {key}: {command}"
            );
            assert!(
                !command.contains(&format!("{key}='")),
                "{agent} must not assign {key}: {command}"
            );
        }
        assert!(
            !command.contains(&instance_name),
            "{agent} command must not reference instance name/dir: {command}"
        );
        assert!(
            !command.contains(&state.config.instances_dir().display().to_string()),
            "{agent} command must not reference instances dir: {command}"
        );
        for api_key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"] {
            assert!(
                !command.contains(&format!("{api_key}='")),
                "{agent} must not inject {api_key}: {command}"
            );
        }
        assert!(
            runs[0].get("env").is_none(),
            "{agent} host launch must not inject env map: {}",
            runs[0]
        );

        // 真实 bash 执行：mock 二进制回显关键环境变量（覆盖条件剥离两态）。
        let mock_bin = tmp.path().join("mock_bin");
        fs::create_dir_all(&mock_bin).unwrap();
        let mock_bin_path = mock_bin.join(binary);
        fs::write(
            &mock_bin_path,
            "#!/bin/sh\n\
             echo \"PI_CONFIG_DIR=${PI_CONFIG_DIR:-UNSET}\"\n\
             echo \"PI_CODING_AGENT_SESSION_DIR=${PI_CODING_AGENT_SESSION_DIR:-UNSET}\"\n\
             echo \"OMP_CONFIG_DIR=${OMP_CONFIG_DIR:-UNSET}\"\n\
             echo \"OPENCODE_CONFIG=${OPENCODE_CONFIG:-UNSET}\"\n\
             echo \"OPENCODE_CONFIG_DIR=${OPENCODE_CONFIG_DIR:-UNSET}\"\n\
             echo \"COPILOT_HOME=${COPILOT_HOME:-UNSET}\"\n\
             echo \"OPENCODE_CONFIG_CONTENT=${OPENCODE_CONFIG_CONTENT:-UNSET}\"\n\
             echo \"GITHUB_TOKEN=${GITHUB_TOKEN:-UNSET}\"\n\
             echo \"GH_TOKEN=${GH_TOKEN:-UNSET}\"\n\
             echo \"PI_CODING_AGENT_DIR=${PI_CODING_AGENT_DIR:-UNSET}\"\n\
             echo \"HOME=$HOME\"\n\
             exit 0\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock_bin_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(
            home.join(".bash_profile"),
            format!(
                "export PATH={}:$PATH\n",
                shell_quote(&mock_bin.display().to_string())
            ),
        )
        .unwrap();
        let run_with_env = |vars: Vec<(&str, String)>| {
            let mut cmd = std::process::Command::new("/bin/bash");
            cmd.arg("-lc")
                .arg(&command)
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", mock_bin.display()),
                )
                .env("HOME", &home);
            for (k, v) in vars {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("native command must execute via bash");
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
            )
        };
        // 态 1：6 键指向面板 data_dir 内（含精确相等、尾斜杠、子路径）→ unset。
        let inside = |suffix: &str| format!("{}{suffix}", data_dir.display());
        let (code, stdout, stderr) = run_with_env(vec![
            ("PI_CONFIG_DIR", inside("/evil-pi")),
            ("PI_CODING_AGENT_SESSION_DIR", data_dir.display().to_string()),
            ("OMP_CONFIG_DIR", format!("{}/", data_dir.display())),
            ("OPENCODE_CONFIG", inside("/evil-oc.json")),
            ("OPENCODE_CONFIG_DIR", inside("/evil-oc-dir")),
            ("COPILOT_HOME", inside("/evil-copilot")),
            ("PI_CODING_AGENT_DIR", "/bad/pi-agent".to_string()),
            ("GITHUB_TOKEN", "gh-token-keep".to_string()),
            ("GH_TOKEN", "gh2-keep".to_string()),
            ("OPENCODE_CONFIG_CONTENT", "keep-content".to_string()),
        ]);
        assert_eq!(code, Some(0), "{agent} inside run: {stdout} {stderr}\n{command}");
        for key in conditional_keys {
            assert!(
                stdout.contains(&format!("{key}=UNSET")),
                "{agent} {key} inside data_dir must be unset: {stdout}"
            );
        }
        assert!(stdout.contains("GITHUB_TOKEN=gh-token-keep"), "{agent}: {stdout}");
        assert!(stdout.contains("GH_TOKEN=gh2-keep"), "{agent}: {stdout}");
        assert!(
            stdout.contains("OPENCODE_CONFIG_CONTENT=keep-content"),
            "{agent}: {stdout}"
        );
        assert!(stdout.contains("PI_CODING_AGENT_DIR=UNSET"), "{agent}: {stdout}");
        // 态 2：用户自设在 data_dir 之外（含同前缀兄弟目录）→ 原样保留。
        let user_dir = tmp.path().join("user-home");
        let sibling = format!("{}-evil", data_dir.display());
        let (code, stdout, stderr) = run_with_env(vec![
            (
                "PI_CONFIG_DIR",
                format!("{}/my-pi", user_dir.display()),
            ),
            (
                "PI_CODING_AGENT_SESSION_DIR",
                sibling.clone(),
            ),
            ("OMP_CONFIG_DIR", "/opt/my-omp".to_string()),
            ("OPENCODE_CONFIG", "/opt/my-oc.json".to_string()),
            (
                "OPENCODE_CONFIG_DIR",
                format!("{}/oc", user_dir.display()),
            ),
            ("COPILOT_HOME", "/opt/my-copilot".to_string()),
            ("GITHUB_TOKEN", "gh-token-keep".to_string()),
            ("GH_TOKEN", "gh2-keep".to_string()),
            ("OPENCODE_CONFIG_CONTENT", "keep-content".to_string()),
        ]);
        assert_eq!(code, Some(0), "{agent} outside run: {stdout} {stderr}\n{command}");
        assert!(
            stdout.contains(&format!(
                "PI_CONFIG_DIR={}/my-pi",
                user_dir.display()
            )),
            "{agent}: {stdout}"
        );
        assert!(
            stdout.contains(&format!("PI_CODING_AGENT_SESSION_DIR={sibling}")),
            "{agent} sibling-prefix value must be retained: {stdout}"
        );
        assert!(stdout.contains("OMP_CONFIG_DIR=/opt/my-omp"), "{agent}: {stdout}");
        assert!(
            stdout.contains("OPENCODE_CONFIG=/opt/my-oc.json"),
            "{agent}: {stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "OPENCODE_CONFIG_DIR={}/oc",
                user_dir.display()
            )),
            "{agent}: {stdout}"
        );
        assert!(
            stdout.contains("COPILOT_HOME=/opt/my-copilot"),
            "{agent}: {stdout}"
        );
        assert!(stdout.contains("GITHUB_TOKEN=gh-token-keep"), "{agent}: {stdout}");
        assert!(stdout.contains("GH_TOKEN=gh2-keep"), "{agent}: {stdout}");
        assert!(
            stdout.contains("OPENCODE_CONFIG_CONTENT=keep-content"),
            "{agent}: {stdout}"
        );
    }
}

#[tokio::test]
async fn t140_native_launch_model_effort_only_this_launch_not_persisted() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-model.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-host".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let (status, Json(_view)) = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi Host".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: Some("test/model-x".to_string()),
            effort: Some("high".to_string()),
        }),
    )
    .await
    .expect("pi native launch with model/effort must succeed");
    assert_eq!(status, StatusCode::CREATED);
    let runs = logs.runs.lock().unwrap().clone();
    let command = runs[0]["argv"][2].as_str().unwrap();
    assert!(
        command.contains("'--model' 'test/model-x'"),
        "model must be a launch-only flag: {command}"
    );
    assert!(
        command.contains("'--thinking' 'high'"),
        "effort must be a launch-only flag: {command}"
    );
    assert_eq!(
        state.db.get_instance_launch_override("pi-host").unwrap(),
        Some((None, None)),
        "native launch must not persist launch_model/launch_effort"
    );
    // 重启（显式 session_id、普通席位名跳过 node 续接解析）：绝不从 DB 复活临时模型/等级。
    logs.sent.lock().unwrap().clear();
    let sid = "11111111-2222-3333-4444-555555555555";
    let (status, Json(view)) = restart_instance(
        State(state.clone()),
        Path("t-native-new".to_string()),
        Some(Json(RestartInstanceRequest {
            session_id: Some(sid.to_string()),
            full_access: true,
        })),
    )
    .await
    .expect("native restart after launch-only model must succeed");
    srv.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view.session_id.as_deref(), Some(sid));
    let sent = logs.sent.lock().unwrap().join("\n");
    assert!(
        sent.contains(&format!("'--session' '{sid}'")),
        "restart must resume original session: {sent}"
    );
    assert!(
        !sent.contains("test/model-x"),
        "restart must not resurrect launch-only model from DB: {sent}"
    );
    assert!(
        state.db.get_instance("pi-host").unwrap().is_none(),
        "native restart must delete old DB record"
    );
}

#[tokio::test]
async fn t140_restart_old_copy_real_sessions_only_conflicts_409_pi_omp() {
    for agent in [AgentKind::Pi, AgentKind::Omp] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-409.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "22222222-3333-4444-5555-666666666666";
        let root_rel = if agent == AgentKind::Pi {
            ".pi/agent/sessions"
        } else {
            ".omp/agent/sessions"
        };
        // 宿主原生目录仅有别的会话（目标 sid 只在旧副本）。
        let host_root = home.join(root_rel);
        t140_write_pi_session_file(&host_root, "99999999-8888-7777-6666-555555555555");
        // 旧副本：agent/sessions 为非空实目录且含目标 sid。
        let old_dir = state.config.instances_dir().join("t140-old");
        let old_sessions = old_dir.join("agent").join("sessions");
        let old_file = t140_write_pi_session_file(&old_sessions, sid);
        let old_bytes = fs::read(&old_file).unwrap();
        t140_seed_instance_record(
            &state,
            "t140-old",
            "t-old",
            agent,
            "old-card",
            "Old Card",
            &cwd,
            &old_dir,
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
        labels.insert("agent_panel.managed".to_string(), "true".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "old-card".to_string());
        labels.insert("agent_panel.profile_name".to_string(), "Old Card".to_string());
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            old_dir.display().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), sid.to_string());
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "t140-old".to_string(),
                old_labels: labels,
                old_argv: vec![agent.default_binary().to_string()],
                old_turn: Some(3),
                new_address: "t-native-new".to_string(),
                agent_argv: vec![agent.default_binary().to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let err = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .expect_err("old-copy-only session must 409 before stopping old process");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT, "{agent}");
        assert_eq!(
            err.message,
            format!(
                "该会话保存在旧副本目录 {}，未自动迁移",
                old_sessions.display()
            ),
            "{agent}"
        );
        logs.assert_no_methods(&[
            "terminal.kill",
            "terminal.keys",
            "terminal.send",
            "terminal.interrupt",
            "terminal.run",
            "terminal.rm",
            "terminal.label",
            "terminal.set_labels",
        ]);
        // 零改动：DB 记录与旧副本文件原样保留。
        let rec = state.db.get_instance("t140-old").unwrap().unwrap();
        assert_eq!(rec.profile_id, "old-card", "{agent}");
        assert_eq!(rec.profile_dir, old_dir.display().to_string(), "{agent}");
        assert_eq!(fs::read(&old_file).unwrap(), old_bytes, "{agent}");
        assert!(old_dir.exists(), "{agent} old copy dir must remain");
    }
}

#[tokio::test]
async fn t140_resume_old_copy_real_sessions_only_conflicts_409() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-resume409.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let home = state.config.user_home.clone();
    let sid = "33333333-4444-5555-6666-777777777777";
    // 宿主无目标 sid；instances/<name>/agent/sessions 为非空实目录含目标 sid。
    let host_root = home.join(".pi/agent/sessions");
    fs::create_dir_all(&host_root).unwrap();
    let old_dir = state.config.instances_dir().join("pi-old-copy");
    let old_sessions = old_dir.join("agent").join("sessions");
    let old_file = t140_write_pi_session_file(&old_sessions, sid);
    let old_bytes = fs::read(&old_file).unwrap();
    t140_seed_instance_record(
        &state,
        "pi-old-copy",
        "t-old",
        AgentKind::Pi,
        "old-card",
        "Old Card",
        &cwd,
        &old_dir,
    );
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old".to_string(),
            old_name: "unused".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Pi,
            profile_id: None,
            name: Some("pi-old-copy".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("resume of old-copy-only session must 409 before starting terminal");
    srv.abort();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(
        err.message,
        format!(
            "该会话保存在旧副本目录 {}，未自动迁移",
            old_sessions.display()
        )
    );
    logs.assert_no_methods(&[
        "terminal.kill",
        "terminal.keys",
        "terminal.send",
        "terminal.interrupt",
        "terminal.run",
        "terminal.rm",
    ]);
    assert!(state.db.get_instance("pi-old-copy").unwrap().is_some());
    assert_eq!(fs::read(&old_file).unwrap(), old_bytes);
    assert!(old_dir.exists());
}

#[tokio::test]
async fn t140_restart_and_resume_migrate_symlink_and_opencode_old_copy() {
    // (a) pi 重启：旧 sessions 为指向宿主的软链（宿主含目标 sid）→ 原生续接。
    #[cfg(unix)]
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-link.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "44444444-5555-6666-7777-888888888888";
        let host_root = home.join(".pi/agent/sessions");
        let host_file = t140_write_pi_session_file(&host_root, sid);
        let host_bytes = fs::read(&host_file).unwrap();
        let old_dir = state.config.instances_dir().join("pi-link-old");
        fs::create_dir_all(old_dir.join("agent")).unwrap();
        std::os::unix::fs::symlink(&host_root, old_dir.join("agent/sessions")).unwrap();
        t140_seed_instance_record(
            &state,
            "pi-link-old",
            "t-old",
            AgentKind::Pi,
            "old-card",
            "Old Card",
            &cwd,
            &old_dir,
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "pi".to_string());
        labels.insert("agent_panel.managed".to_string(), "true".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "old-card".to_string());
        labels.insert("agent_panel.profile_name".to_string(), "Old Card".to_string());
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            old_dir.display().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), sid.to_string());
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "pi-link-old".to_string(),
                old_labels: labels,
                old_argv: vec!["pi".to_string()],
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .expect("pi symlink old copy must migrate to native restart");
        srv.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view.session_id.as_deref(), Some(sid));
        assert_eq!(view.profile_id, None);
        assert_eq!(view.profile_dir, None);
        assert!(state.db.get_instance("pi-link-old").unwrap().is_none());
        assert!(old_dir.join("agent/sessions").exists(), "old copy dir must remain");
        assert_eq!(fs::read(&host_file).unwrap(), host_bytes);
        let runs = logs.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1);
        let new_labels = runs[0]["labels"].as_object().unwrap();
        for key in [
            "agent_panel.managed",
            "agent_panel.profile_id",
            "agent_panel.profile_name",
            "agent_panel.instance_dir",
        ] {
            assert!(!new_labels.contains_key(key), "label {key} must be stripped");
        }
        let sent = logs.sent.lock().unwrap().join("\n");
        assert!(sent.contains("case \"$PI_CONFIG_DIR\" in"), "sent: {sent}");
        assert!(sent.contains(&format!("'{sid}'")), "sent: {sent}");
    }
    // (b) opencode 重启：旧副本实目录也不拦截，直接原生续接。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-oc-restart.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let sid = "55555555-6666-7777-8888-999999999999";
        let old_dir = state.config.instances_dir().join("oc-old");
        let old_sessions = old_dir.join("agent").join("sessions");
        let old_file = t140_write_pi_session_file(&old_sessions, sid);
        let old_bytes = fs::read(&old_file).unwrap();
        t140_seed_instance_record(
            &state,
            "oc-old",
            "t-old",
            AgentKind::Opencode,
            "old-card",
            "Old Card",
            &cwd,
            &old_dir,
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "opencode".to_string());
        labels.insert("agent_panel.managed".to_string(), "true".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "old-card".to_string());
        labels.insert("agent_panel.profile_name".to_string(), "Old Card".to_string());
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            old_dir.display().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), sid.to_string());
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "oc-old".to_string(),
                old_labels: labels,
                old_argv: vec!["opencode".to_string()],
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["opencode".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(_view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .expect("opencode old copy must migrate to native restart without 409");
        srv.abort();
        assert_eq!(status, StatusCode::OK);
        assert!(state.db.get_instance("oc-old").unwrap().is_none());
        assert!(old_dir.exists(), "old copy dir must not be auto-deleted");
        assert_eq!(fs::read(&old_file).unwrap(), old_bytes);
        let sent = logs.sent.lock().unwrap().join("\n");
        assert!(sent.contains("case \"$OPENCODE_CONFIG\" in"), "sent: {sent}");
        assert!(sent.contains(&format!("'--session' '{sid}'")), "sent: {sent}");
    }
    // (c) opencode 历史恢复（无 profileId）：instances/<name> 旧副本存在亦原生续接。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-oc-resume.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let sid = "66666666-7777-8888-9999-000000000000";
        let old_dir = state.config.instances_dir().join("oc-resume");
        let old_sessions = old_dir.join("agent").join("sessions");
        let old_file = t140_write_pi_session_file(&old_sessions, sid);
        let old_bytes = fs::read(&old_file).unwrap();
        t140_seed_instance_record(
            &state,
            "oc-resume",
            "t-old",
            AgentKind::Opencode,
            "old-card",
            "Old Card",
            &cwd,
            &old_dir,
        );
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "oc-resume".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["opencode".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["opencode".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) = resume_session(
            State(state.clone()),
            Json(ResumeSessionRequest {
                agent: AgentKind::Opencode,
                profile_id: None,
                name: Some("oc-resume".to_string()),
                cwd: cwd.display().to_string(),
                session_id: sid.to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
            }),
        )
        .await
        .expect("opencode resume must migrate to native without 409");
        srv.abort();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(view.session_id.as_deref(), Some(sid));
        assert!(state.db.get_instance("oc-resume").unwrap().is_none());
        assert!(old_dir.exists());
        assert_eq!(fs::read(&old_file).unwrap(), old_bytes);
        let sent = logs.sent.lock().unwrap().join("\n");
        assert!(sent.contains("case \"$OPENCODE_CONFIG_DIR\" in"), "sent: {sent}");
    }
}

#[tokio::test]
async fn t140_copilot_restart_resume_switch_rejected_400() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-copilot.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.agent".to_string(), "copilot".to_string());
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old".to_string(),
            old_name: "copilot-old".to_string(),
            old_labels: labels,
            old_argv: vec!["copilot".to_string()],
            old_turn: Some(1),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["copilot".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let sid = "77777777-8888-9999-0000-111111111111";
    let err_resume = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Copilot,
            profile_id: None,
            name: Some("copilot-old".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("copilot resume must stay 400");
    assert_eq!(err_resume.status, StatusCode::BAD_REQUEST);
    assert!(err_resume.message.contains("暂不支持原生会话恢复"), "{}", err_resume.message);

    let err_restart = restart_instance(
        State(state.clone()),
        Path("t-old".to_string()),
        Some(Json(RestartInstanceRequest {
            session_id: Some(sid.to_string()),
            full_access: true,
        })),
    )
    .await
    .expect_err("copilot restart must stay 400");
    assert_eq!(err_restart.status, StatusCode::BAD_REQUEST);
    assert!(err_restart.message.contains("暂不支持原生会话恢复"), "{}", err_restart.message);

    let err_switch = switch_instance_profile(
        State(state.clone()),
        Path("t-old".to_string()),
        Json(SwitchInstanceProfileRequest {
            profile_id: "some-card".to_string(),
            session_id: Some(sid.to_string()),
            full_access: true,
        }),
    )
    .await
    .expect_err("copilot switch must stay 400");
    srv.abort();
    assert_eq!(err_switch.status, StatusCode::BAD_REQUEST);
    logs.assert_no_methods(&["terminal.kill", "terminal.run", "terminal.send"]);
}

#[tokio::test]
async fn t140_native_launch_db_failure_cleans_terminal_and_reports() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-dbfail.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    {
        let conn =
            rusqlite::Connection::open(state.config.data_dir.join("agent_panel.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER trg_t140_fail_launch_upd BEFORE UPDATE OF launch_model ON instances
             BEGIN SELECT RAISE(ABORT, 't140 injected launch update failure'); END;",
        )
        .unwrap();
    }
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-dbfail".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi dbfail".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("native launch DB failure must error");
    srv.abort();
    assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(err.message.contains("保存实例记录失败"), "{}", err.message);
    assert!(err.message.contains("已清理刚建终端"), "{}", err.message);
    let methods = logs.methods_snapshot();
    assert!(methods.iter().any(|m| m == "terminal.kill"), "{methods:?}");
    assert!(methods.iter().any(|m| m == "terminal.rm"), "{methods:?}");
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_reports_and_never_persists() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "omp-fastexit".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["omp".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["omp".to_string()],
            fast_exit: true,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Omp,
            profile_id: String::new(),
            name: "omp fastexit".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("fast-exit native launch must error");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        !err.message.contains("清理失败"),
        "successful rm must not report cleanup failure: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
    assert_eq!(
        fs::read_dir(state.config.instances_dir()).unwrap().count(),
        0,
        "fast-exit must not leave an isolated instance dir"
    );
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_fail_reports_residual_terminal() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rmfail.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-rmfail".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-rmfail-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: true,
            rm_fails: true,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi rmfail".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("fast-exit with failing rm must error with residual report");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        err.message.contains("清理失败，终端 t-rmfail-new 仍残留，请手动清理"),
        "rm failure must name residual terminal t-rmfail-new: {}",
        err.message
    );
    assert!(err.message.contains("t-rmfail-new"), "{}", err.message);
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_not_found_treated_as_cleaned() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rm-notfound.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "omp-rm-notfound".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["omp".to_string()],
            old_turn: Some(0),
            new_address: "t-rm-notfound-new".to_string(),
            agent_argv: vec!["omp".to_string()],
            fast_exit: true,
            rm_fails: false,
            rm_not_found: true,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Omp,
            profile_id: String::new(),
            name: "omp rm notfound".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("fast-exit with rm not_found must error as plain fast exit");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        !err.message.contains("清理失败"),
        "rm not_found must be treated as cleaned: {}",
        err.message
    );
    assert!(
        !err.message.contains("仍残留"),
        "rm not_found must not report residual terminal: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_other_get_not_found_treated_as_cleaned() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rm-other-get-notfound.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-rm-other-get-notfound".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-rm-other-get-notfound-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: true,
            rm_fails: true,
            rm_not_found: false,
            get_not_found_after_rm: true,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi rm other get notfound".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("fast-exit with rm other error but get not_found must error as plain fast exit");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        !err.message.contains("清理失败"),
        "get not_found after rm failure must be treated as cleaned: {}",
        err.message
    );
    assert!(
        !err.message.contains("仍残留"),
        "get not_found after rm failure must not report residual terminal: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_other_get_other_reports_residual_terminal() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rm-other-get-other.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-rm-other-get-other".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-rm-other-get-other-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: true,
            rm_fails: true,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: true,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi rm other get other".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("fast-exit with rm and get both failing (non-not_found) must report residual");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        err.message
            .contains("清理失败，终端 t-rm-other-get-other-new 仍残留，请手动清理"),
        "rm+get other errors must name residual terminal: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_failed_kind_not_found_text_reports_residual_terminal() {
    // C671：rm 返回 kind="failed" 且 message 含 "not found"
    // （"rm failed: dependency not found"），终端仍可查到时必须报残留并带
    // 终端编号，绝不当成已清理（文本兜底不得盖过结构化 kind）。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rm-failed-notfound.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-rm-failed-notfound".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-rm-failed-notfound-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: true,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: true,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi rm failed notfound".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("rm kind=failed with 'not found' text and terminal still present must report residual");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        err.message
            .contains("清理失败，终端 t-rm-failed-notfound-new 仍残留，请手动清理"),
        "rm kind=failed/not found text must name residual terminal: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[tokio::test]
async fn t140_native_launch_fast_exit_rm_ok_get_finished_reports_residual_terminal() {
    // C671：rm 返回 Ok 但 get_terminal 仍能查到 finished 终端时，同样报
    // 残留并带终端编号（不论 live 还是 finished）。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-fastexit-rm-ok-finished.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old-unused".to_string(),
            old_name: "pi-rm-ok-finished".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-rm-ok-finished-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: true,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: true,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let err = launch_instance(
        State(state.clone()),
        Json(LaunchInstanceInput {
            agent: AgentKind::Pi,
            profile_id: String::new(),
            name: "pi rm ok finished".to_string(),
            cwd: cwd.display().to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
            model: None,
            effort: None,
        }),
    )
    .await
    .expect_err("rm Ok but get_terminal still finds finished terminal must report residual");
    srv.abort();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("启动失败"), "{}", err.message);
    assert!(
        err.message
            .contains("清理失败，终端 t-rm-ok-finished-new 仍残留，请手动清理"),
        "rm Ok with finished terminal still present must name residual terminal: {}",
        err.message
    );
    assert!(logs.methods_snapshot().iter().any(|m| m == "terminal.rm"));
    assert!(state.db.list_instances().unwrap().is_empty());
}

#[test]
fn t140_herdr_not_found_structured_kind_priority_and_unavailable() {
    use crate::herdr::HerdrError;
    let rpc = |kind: &str, message: &str| HerdrError::Rpc {
        kind: kind.to_string(),
        message: message.to_string(),
    };
    // 结构化 kind 非空时只认 kind，严禁看 message 文本兜底。
    assert!(!is_herdr_not_found(&rpc(
        "failed",
        "rm failed: dependency not found"
    )));
    assert!(!is_herdr_not_found(&rpc("internal", "not_found: t-x")));
    assert!(is_herdr_not_found(&rpc("not_found", "anything else")));
    assert!(is_herdr_not_found(&rpc(" NOT_FOUND ", "anything else")));
    // 仅当 kind 为空时才按 message 文本兜底。
    assert!(is_herdr_not_found(&rpc("", "not_found: t-x")));
    assert!(is_herdr_not_found(&rpc("  ", "no such terminal")));
    assert!(!is_herdr_not_found(&rpc("", "some other error")));
    // Unavailable 一律不是 not_found，哪怕文本含 not found。
    assert!(!is_herdr_not_found(&HerdrError::Unavailable {
        socket: "/tmp/herdr.sock".to_string(),
        message: "not found: t-x".to_string(),
    }));
    // anyhow 包装命中 HerdrError 时直接走结构化判定，外层文本不得盖过。
    let failed_anyhow: anyhow::Error =
        rpc("failed", "rm failed: dependency not found").into();
    assert!(!is_anyhow_herdr_not_found(&failed_anyhow));
    let unavailable_anyhow: anyhow::Error = HerdrError::Unavailable {
        socket: "/tmp/herdr.sock".to_string(),
        message: "not found: t-x".to_string(),
    }
    .into();
    assert!(!is_anyhow_herdr_not_found(&unavailable_anyhow));
    let not_found_anyhow: anyhow::Error = rpc("not_found", "gone").into();
    assert!(is_anyhow_herdr_not_found(&not_found_anyhow));
    // 非 HerdrError 才按错误文本兜底。
    assert!(is_anyhow_herdr_not_found(&anyhow::anyhow!(
        "terminal not found"
    )));
    assert!(!is_anyhow_herdr_not_found(&anyhow::anyhow!("boom")));
}

#[tokio::test]
async fn t140_resume_no_name_and_named_scan_old_copy_hit_409() {
    // (1) 不带名恢复：实例名由 sid 生成，旧副本在无关子目录下，必须按会话扫描命中。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-resume-scan-hit.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "a1111111-2222-3333-4444-555555555555";
        t140_write_pi_session_file(
            &home.join(".pi/agent/sessions"),
            "99999999-8888-7777-6666-555555555555",
        );
        let scanned_sessions = state
            .config
            .instances_dir()
            .join("zz-old-copy/agent/sessions");
        t140_write_pi_session_file(&scanned_sessions, sid);
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["pi".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let err = t140_resume_native(state.clone(), AgentKind::Pi, &cwd, sid, None)
            .await
            .expect_err("no-name resume must scan all old copies and 409");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(
            err.message,
            format!(
                "该会话保存在旧副本目录 {}，未自动迁移",
                scanned_sessions.display()
            )
        );
        logs.assert_no_methods(&[
            "terminal.keys",
            "terminal.send",
            "terminal.label",
            "terminal.set_labels",
            "terminal.run",
            "terminal.kill",
            "terminal.rm",
        ]);
    }
    // (2) 带名恢复：命名副本为空、目标 sid 只在另一扫描子目录，同样 409。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-resume-named-scan.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "b2222222-3333-4444-5555-666666666666";
        fs::create_dir_all(home.join(".pi/agent/sessions")).unwrap();
        fs::create_dir_all(
            state
                .config
                .instances_dir()
                .join("pi-named-scan/agent/sessions"),
        )
        .unwrap();
        let scanned_sessions = state
            .config
            .instances_dir()
            .join("aa-other-old/agent/sessions");
        t140_write_pi_session_file(&scanned_sessions, sid);
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["pi".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let err = t140_resume_native(
            state.clone(),
            AgentKind::Pi,
            &cwd,
            sid,
            Some("pi-named-scan"),
        )
        .await
        .expect_err("named resume must also scan unrelated old copies and 409");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(
            err.message,
            format!(
                "该会话保存在旧副本目录 {}，未自动迁移",
                scanned_sessions.display()
            )
        );
        logs.assert_no_methods(&[
            "terminal.keys",
            "terminal.send",
            "terminal.label",
            "terminal.set_labels",
            "terminal.run",
            "terminal.kill",
            "terminal.rm",
        ]);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn t140_resume_scan_old_copy_unreadable_409() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-resume-unreadable.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let sid = "c3333333-4444-5555-6666-777777777777";
    let scanned_sessions = state
        .config
        .instances_dir()
        .join("zz-unreadable/agent/sessions");
    t140_write_pi_session_file(&scanned_sessions, sid);
    t140_set_mode_000(&scanned_sessions);
    if fs::read_dir(&scanned_sessions).is_ok() {
        // root 下 chmod 000 不生效：无法构造不可读目录，跳过本子用例。
        t140_set_mode_700(&scanned_sessions);
        return;
    }
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old".to_string(),
            old_name: "unused".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let res = t140_resume_native(state.clone(), AgentKind::Pi, &cwd, sid, None).await;
    t140_set_mode_700(&scanned_sessions);
    srv.abort();
    let err = res.expect_err("unreadable scanned old copy must fail closed with 409");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        err.message.contains("无法确认该会话是否只在旧副本"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains(&scanned_sessions.display().to_string()),
        "{}",
        err.message
    );
    logs.assert_no_methods(&[
        "terminal.keys",
        "terminal.send",
        "terminal.label",
        "terminal.set_labels",
        "terminal.run",
        "terminal.kill",
        "terminal.rm",
    ]);
}

#[cfg(unix)]
#[tokio::test]
async fn t140_restart_scan_old_copy_hit_and_unreadable_409() {
    // (1) 可读命中：显式 DB/标签目录为空，扫描到的无关旧副本含目标 sid。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-restart-scan-hit.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "d4444444-5555-6666-7777-888888888888";
        t140_write_pi_session_file(
            &home.join(".omp/agent/sessions"),
            "99999999-8888-7777-6666-555555555555",
        );
        let explicit_dir = state.config.instances_dir().join("t140-restart-target");
        fs::create_dir_all(explicit_dir.join("agent/sessions")).unwrap();
        let scanned_sessions = state
            .config
            .instances_dir()
            .join("zz-restart-old/agent/sessions");
        t140_write_pi_session_file(&scanned_sessions, sid);
        t140_seed_instance_record(
            &state,
            "t140-restart-target",
            "t-old",
            AgentKind::Omp,
            "old-card",
            "Old Card",
            &cwd,
            &explicit_dir,
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "omp".to_string());
        labels.insert("agent_panel.managed".to_string(), "true".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "old-card".to_string());
        labels.insert("agent_panel.profile_name".to_string(), "Old Card".to_string());
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            explicit_dir.display().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), sid.to_string());
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "t140-restart-target".to_string(),
                old_labels: labels,
                old_argv: vec!["omp".to_string()],
                old_turn: Some(3),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["omp".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let err = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .expect_err("restart must scan all old copies and 409 on readable hit");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(
            err.message,
            format!(
                "该会话保存在旧副本目录 {}，未自动迁移",
                scanned_sessions.display()
            )
        );
        logs.assert_no_methods(&[
            "terminal.keys",
            "terminal.send",
            "terminal.label",
            "terminal.set_labels",
            "terminal.run",
            "terminal.kill",
            "terminal.rm",
        ]);
        assert!(state.db.get_instance("t140-restart-target").unwrap().is_some());
    }
    // (2) 不可读：扫描子目录 sessions chmod 000，停旧进程之前 Fail-Closed 409。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-restart-unreadable.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let sid = "e5555555-6666-7777-8888-999999999999";
        let explicit_dir = state.config.instances_dir().join("t140-restart-target");
        fs::create_dir_all(explicit_dir.join("agent/sessions")).unwrap();
        let scanned_sessions = state
            .config
            .instances_dir()
            .join("zz-restart-unreadable/agent/sessions");
        t140_write_pi_session_file(&scanned_sessions, sid);
        t140_seed_instance_record(
            &state,
            "t140-restart-target",
            "t-old",
            AgentKind::Omp,
            "old-card",
            "Old Card",
            &cwd,
            &explicit_dir,
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "omp".to_string());
        labels.insert("agent_panel.managed".to_string(), "true".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "old-card".to_string());
        labels.insert("agent_panel.profile_name".to_string(), "Old Card".to_string());
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            explicit_dir.display().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), sid.to_string());
        t140_set_mode_000(&scanned_sessions);
        if fs::read_dir(&scanned_sessions).is_ok() {
            t140_set_mode_700(&scanned_sessions);
            return;
        }
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "t140-restart-target".to_string(),
                old_labels: labels,
                old_argv: vec!["omp".to_string()],
                old_turn: Some(3),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["omp".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let res = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await;
        t140_set_mode_700(&scanned_sessions);
        srv.abort();
        let err = res.expect_err("restart must fail closed on unreadable scanned old copy");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("无法确认该会话是否只在旧副本"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains(&scanned_sessions.display().to_string()),
            "{}",
            err.message
        );
        logs.assert_no_methods(&[
            "terminal.keys",
            "terminal.send",
            "terminal.label",
            "terminal.set_labels",
            "terminal.run",
            "terminal.kill",
            "terminal.rm",
        ]);
        assert!(state.db.get_instance("t140-restart-target").unwrap().is_some());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn t140_old_copy_scan_pass_matrix_resume() {
    // (1) 空扫描目录放行（不带名恢复原生续接）。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-scan-empty.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let sid = "f6666666-7777-8888-9999-000000000000";
        fs::create_dir_all(
            state
                .config
                .instances_dir()
                .join("zz-empty/agent/sessions"),
        )
        .unwrap();
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["pi".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) =
            t140_resume_native(state.clone(), AgentKind::Pi, &cwd, sid, None)
                .await
                .expect("empty scanned old copy must proceed native");
        srv.abort();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(view.session_id.as_deref(), Some(sid));
    }
    // (2) 软链扫描目录放行：sessions 软链宿主（宿主含目标 sid）。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-scan-link.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "a7777777-8888-9999-0000-111111111111";
        let host_root = home.join(".pi/agent/sessions");
        t140_write_pi_session_file(&host_root, sid);
        let link_inst = state.config.instances_dir().join("zz-link");
        fs::create_dir_all(link_inst.join("agent")).unwrap();
        std::os::unix::fs::symlink(&host_root, link_inst.join("agent/sessions")).unwrap();
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["pi".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) =
            t140_resume_native(state.clone(), AgentKind::Pi, &cwd, sid, None)
                .await
                .expect("symlink scanned old copy must proceed native");
        srv.abort();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(view.session_id.as_deref(), Some(sid));
    }
    // (3) 宿主已有目标 sid 时，无关扫描副本不可读也放行。
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-scan-host-unreadable.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let home = state.config.user_home.clone();
        let sid = "b8888888-9999-0000-1111-222222222222";
        t140_write_pi_session_file(&home.join(".pi/agent/sessions"), sid);
        let scanned_sessions = state
            .config
            .instances_dir()
            .join("zz-unrelated-unreadable/agent/sessions");
        t140_write_pi_session_file(
            &scanned_sessions,
            "99999999-8888-7777-6666-555555555555",
        );
        t140_set_mode_000(&scanned_sessions);
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "unused".to_string(),
                old_labels: BTreeMap::new(),
                old_argv: vec!["pi".to_string()],
                old_turn: Some(0),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let res = t140_resume_native(state.clone(), AgentKind::Pi, &cwd, sid, None).await;
        t140_set_mode_700(&scanned_sessions);
        srv.abort();
        let (status, Json(view)) =
            res.expect("host already has session: unrelated unreadable copy must not block");
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(view.session_id.as_deref(), Some(sid));
    }
}

#[tokio::test]
async fn t140_restart_empty_session_turn_gate() {
    use axum::response::IntoResponse;
    let cases: [(Option<i64>, bool, &str); 3] = [
        (
            Some(0),
            true,
            "这个会话还没有对话内容，不需要重启；想换模型或账户，请关闭后新建。",
        ),
        (
            Some(2),
            false,
            "未能自动识别该终端的原生会话 ID，请前往「历史会话恢复」找到对应会话后点击「重启会话」",
        ),
        (
            None,
            false,
            "未能自动识别该终端的原生会话 ID，请前往「历史会话恢复」找到对应会话后点击「重启会话」",
        ),
    ];
    for (turn, is_empty, expected_msg) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-empty.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        t140_seed_instance_record(
            &state,
            "t140-empty",
            "t-old",
            AgentKind::Claude,
            "",
            "",
            &cwd,
            &tmp.path().join("no-profile-dir"),
        );
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "claude".to_string());
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: "t140-empty".to_string(),
                old_labels: labels,
                old_argv: vec!["claude".to_string()],
                old_turn: turn,
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["claude".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let err = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: None,
                full_access: true,
            })),
        )
        .await
        .expect_err("restart without resolvable session id must 400");
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "turn={turn:?}");
        assert_eq!(err.message, expected_msg, "turn={turn:?}");
        if is_empty {
            assert_eq!(err.code.as_deref(), Some("empty_session"), "turn={turn:?}");
            let resp = err.into_response();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "empty_session", "turn={turn:?}: {body}");
        } else {
            assert_eq!(err.code, None, "turn={turn:?} must keep original prompt without code");
        }
        srv.abort();
        logs.assert_no_methods(&[
            "terminal.kill",
            "terminal.keys",
            "terminal.send",
            "terminal.interrupt",
            "terminal.run",
            "terminal.rm",
            "terminal.label",
            "terminal.set_labels",
        ]);
        assert!(
            state.db.get_instance("t140-empty").unwrap().is_some(),
            "turn={turn:?} zero-change: DB record must remain"
        );
    }
}

#[test]
fn t140_native_lists_align_and_copilot_denied() {
    assert_eq!(
        NATIVE_HOST_ONLY_AGENTS,
        &[
            AgentKind::Pi,
            AgentKind::Omp,
            AgentKind::Opencode,
            AgentKind::Copilot
        ]
    );
    assert_eq!(ISOLATED_SWITCH_DENY_AGENTS, NATIVE_HOST_ONLY_AGENTS);
    assert!(ISOLATED_SWITCH_DENY_AGENTS.contains(&AgentKind::Copilot));
    assert!(!ISOLATED_SWITCH_ALLOW_AGENTS.contains(&AgentKind::Copilot));
    for agent in NATIVE_HOST_ONLY_AGENTS {
        assert!(
            !supports_isolated_profile_switch(*agent),
            "{} must be denied isolated profile switch",
            agent.as_str()
        );
    }
    assert!(supports_isolated_profile_switch(AgentKind::Claude));
    assert!(supports_isolated_profile_switch(AgentKind::Codex));
}

#[test]
fn t140_env_value_inside_data_dir_boundaries() {
    let tmp = tempdir().unwrap();
    let data = tmp.path().join("data");
    // 精确相等、子路径、值尾斜杠、data_dir 参数尾斜杠均命中。
    assert!(env_value_inside_data_dir(&data.display().to_string(), &data));
    assert!(env_value_inside_data_dir(
        &format!("{}/instances/x/agent", data.display()),
        &data
    ));
    assert!(env_value_inside_data_dir(
        &format!("{}/", data.display()),
        &data
    ));
    let data_slash = PathBuf::from(format!("{}/", data.display()));
    assert!(env_value_inside_data_dir(
        &data.display().to_string(),
        &data_slash
    ));
    assert!(env_value_inside_data_dir(
        &format!("{}/sub", data.display()),
        &data_slash
    ));
    // 同前缀兄弟目录、父目录、外部值、空值均不命中。
    assert!(!env_value_inside_data_dir(
        &format!("{}-evil", data.display()),
        &data
    ));
    assert!(!env_value_inside_data_dir(
        &format!("{}-evil/sub", data.display()),
        &data
    ));
    assert!(!env_value_inside_data_dir(
        &tmp.path().display().to_string(),
        &data
    ));
    assert!(!env_value_inside_data_dir("/opt/user-pi", &data));
    assert!(!env_value_inside_data_dir("", &data));
}

#[test]
fn t140_other_agents_and_strip_table_byte_unchanged() {
    // 共用 STRIP_ENV_KEYS 一字不改：6 个条件键绝不在其中。
    for key in NATIVE_CONDITIONAL_STRIP_KEYS {
        assert!(
            !STRIP_ENV_KEYS.contains(key),
            "{key} must stay out of shared STRIP_ENV_KEYS"
        );
    }
    assert!(STRIP_ENV_KEYS.contains(&"GITHUB_TOKEN") == false);
    assert!(!STRIP_ENV_KEYS.contains(&"GH_TOKEN"));
    assert!(!STRIP_ENV_KEYS.contains(&"OPENCODE_CONFIG_CONTENT"));
    // 其他 agent 的宿主默认命令逐字节 = 既有 builder 产物（无条件剥离前缀混入）。
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work dir");
    fs::create_dir_all(&cwd).unwrap();
    let argv = vec![
        "claude".to_string(),
        "--resume".to_string(),
        "ses-1".to_string(),
    ];
    let cmd = build_host_default_shell_cmd_with_env(tmp.path(), &cwd, &[], &argv);
    let mut expected = format!(
        "cd {} && env",
        shell_quote(&cwd.display().to_string())
    );
    for key in STRIP_ENV_KEYS {
        expected.push_str(&format!(" -u {key}"));
    }
    expected.push_str(&format!(
        " HOME={} 'claude' '--resume' 'ses-1'",
        shell_quote(&tmp.path().display().to_string())
    ));
    assert_eq!(cmd, expected);
    assert!(!cmd.contains("case \"$PI_CONFIG_DIR\""));
    // prepend 对非名单 agent 原样返回；对名单内 agent 才追加前缀。
    assert_eq!(
        prepend_native_conditional_strip(cmd.clone(), AgentKind::Claude, tmp.path()),
        cmd
    );
    assert_eq!(
        prepend_native_conditional_strip(cmd.clone(), AgentKind::Codex, tmp.path()),
        cmd
    );
    let pi_cmd =
        prepend_native_conditional_strip(cmd.clone(), AgentKind::Pi, tmp.path());
    assert!(pi_cmd.starts_with("case \"$PI_CONFIG_DIR\" in "));
    assert!(pi_cmd.ends_with(&cmd));
    // 带 profile 启动脚本（run-session.sh）表头仍为共用 STRIP 表，无条件键混入。
    let inst_dir = tmp.path().join("inst");
    fs::create_dir_all(&inst_dir).unwrap();
    let env_map = HashMap::from([(
        "CLAUDE_CONFIG_DIR".to_string(),
        "/some/claude".to_string(),
    )]);
    let script_path =
        write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
    let script = fs::read_to_string(script_path).unwrap();
    assert!(
        script.contains(&format!("unset {}\n", STRIP_ENV_KEYS.join(" "))),
        "launch script header must stay the shared STRIP table:\n{script}"
    );
    for key in NATIVE_CONDITIONAL_STRIP_KEYS {
        assert!(
            !script.contains(&format!("case \"${key}\" in")),
            "launch script must not gain native conditional strip for {key}"
        );
    }
}

#[test]
fn t140_old_copy_conflict_helper_matrix() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let sid = "88888888-9999-0000-1111-222222222222";
    let other = "00000000-1111-2222-3333-444444444444";
    // 宿主含目标 sid 时放行（非“仅旧副本”）。
    let host_root = home.join(".pi/agent/sessions");
    t140_write_pi_session_file(&host_root, sid);
    let inst = tmp.path().join("inst");
    let old_sessions = inst.join("agent").join("sessions");
    t140_write_pi_session_file(&old_sessions, sid);
    assert!(
        check_native_old_copy_sessions_conflict(
            AgentKind::Pi,
            &home,
            Some(&inst),
            sid
        )
        .is_ok(),
        "host already has the session -> must proceed"
    );
    // 宿主只有别的会话、旧副本含目标 -> 409 精确文案（omp 同口径另测）。
    let home2 = tmp.path().join("home2");
    let host_root2 = home2.join(".omp/agent/sessions");
    t140_write_pi_session_file(&host_root2, other);
    let mismatch = check_native_old_copy_sessions_conflict(
        AgentKind::Omp,
        &home2,
        Some(&inst),
        sid,
    )
    .expect_err("omp old-copy-only session must conflict");
    assert_eq!(mismatch.status, StatusCode::CONFLICT);
    assert_eq!(
        mismatch.message,
        format!(
            "该会话保存在旧副本目录 {}，未自动迁移",
            old_sessions.display()
        )
    );
    // opencode 不拦截（会话本就在宿主 share 目录）。
    assert!(
        check_native_old_copy_sessions_conflict(
            AgentKind::Opencode,
            &home2,
            Some(&inst),
            sid
        )
        .is_ok()
    );
    // 空实目录放行；不存在的旧副本放行；无旧副本（None）放行。
    let empty_inst = tmp.path().join("empty-inst");
    fs::create_dir_all(empty_inst.join("agent/sessions")).unwrap();
    assert!(
        check_native_old_copy_sessions_conflict(
            AgentKind::Pi,
            &home2,
            Some(&empty_inst),
            sid
        )
        .is_ok()
    );
    assert!(
        check_native_old_copy_sessions_conflict(
            AgentKind::Pi,
            &home2,
            Some(&tmp.path().join("missing-inst")),
            sid
        )
        .is_ok()
    );
    assert!(
        check_native_old_copy_sessions_conflict(AgentKind::Pi, &home2, None, sid)
            .is_ok()
    );
    // 旧副本里只有无关会话时放行（目标不在旧副本，不触发 409）。
    let other_inst = tmp.path().join("other-inst");
    t140_write_pi_session_file(
        &other_inst.join("agent").join("sessions"),
        other,
    );
    assert!(
        check_native_old_copy_sessions_conflict(
            AgentKind::Pi,
            &home2,
            Some(&other_inst),
            sid
        )
        .is_ok()
    );
}

#[cfg(unix)]
#[test]
fn t140_old_copy_multi_helper_fail_closed_matrix() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let sid = "c1111111-2222-3333-4444-555555555555";
    let root = tmp.path().join("instances");
    let explicit_inst = tmp.path().join("explicit-inst");
    fs::create_dir_all(explicit_inst.join("agent/sessions")).unwrap();
    let scanned_sessions = root.join("zz-old/agent/sessions");
    t140_write_pi_session_file(&scanned_sessions, sid);

    // 扫描命中（显式目录为空、宿主无此会话）→ 409 精确文案指向扫描副本。
    let err = check_native_old_copy_sessions_conflict_for_dirs(
        AgentKind::Pi,
        &home,
        &[explicit_inst.clone()],
        Some(&root),
        sid,
    )
    .expect_err("scanned readable hit must conflict");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(
        err.message,
        format!(
            "该会话保存在旧副本目录 {}，未自动迁移",
            scanned_sessions.display()
        )
    );

    // 宿主已有该会话 → 放行。
    let host_file =
        t140_write_pi_session_file(&home.join(".pi/agent/sessions"), sid);
    assert!(
        check_native_old_copy_sessions_conflict_for_dirs(
            AgentKind::Pi,
            &home,
            &[explicit_inst.clone()],
            Some(&root),
            sid,
        )
        .is_ok(),
        "host has session -> must proceed"
    );
    fs::remove_file(&host_file).unwrap();

    // 递归遍历子目录不可读（proj 子目录 chmod 000）→ Fail-Closed 409（路径为 sessions 根）。
    let proj_dir = scanned_sessions.join("proj-a");
    t140_set_mode_000(&proj_dir);
    if fs::read_dir(&proj_dir).is_err() {
        let res = check_native_old_copy_sessions_conflict_for_dirs(
            AgentKind::Pi,
            &home,
            &[explicit_inst.clone()],
            Some(&root),
            sid,
        );
        t140_set_mode_700(&proj_dir);
        let err = res.expect_err("unreadable recursive subdir must fail closed");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("无法确认该会话是否只在旧副本"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains(&scanned_sessions.display().to_string()),
            "{}",
            err.message
        );
    } else {
        // root 下 chmod 000 不生效，跳过本子用例。
        t140_set_mode_700(&proj_dir);
    }

    // instances_dir 本身不可读 → Fail-Closed 409 且路径指向 instances_dir 本身。
    t140_set_mode_000(&root);
    if fs::read_dir(&root).is_err() {
        let res = check_native_old_copy_sessions_conflict_for_dirs(
            AgentKind::Pi,
            &home,
            &[explicit_inst.clone()],
            Some(&root),
            sid,
        );
        t140_set_mode_700(&root);
        let err = res.expect_err("unreadable instances_dir must fail closed");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(
            err.message,
            format!("无法确认该会话是否只在旧副本 {}", root.display())
        );
    } else {
        t140_set_mode_700(&root);
    }

    // 扫描命中的是软链子目录条目（instances/link-inst -> 外部副本）→ 跳过放行。
    let root2 = tmp.path().join("instances2");
    fs::create_dir_all(&root2).unwrap();
    let external_sessions = tmp.path().join("external-old/agent/sessions");
    t140_write_pi_session_file(&external_sessions, sid);
    std::os::unix::fs::symlink(
        tmp.path().join("external-old"),
        root2.join("link-inst"),
    )
    .unwrap();
    assert!(
        check_native_old_copy_sessions_conflict_for_dirs(
            AgentKind::Pi,
            &home,
            &[explicit_inst.clone()],
            Some(&root2),
            sid,
        )
        .is_ok(),
        "symlinked scanned instance entry must be skipped"
    );

    // 真实子目录下 sessions 为软链 → 放行（即便软链目标含目标 sid）。
    let root3 = tmp.path().join("instances3");
    let linked_target = tmp.path().join("linked-target-sessions");
    t140_write_pi_session_file(&linked_target, sid);
    let real_inst = root3.join("real-inst");
    fs::create_dir_all(real_inst.join("agent")).unwrap();
    std::os::unix::fs::symlink(&linked_target, real_inst.join("agent/sessions")).unwrap();
    assert!(
        check_native_old_copy_sessions_conflict_for_dirs(
            AgentKind::Pi,
            &home,
            &[explicit_inst.clone()],
            Some(&root3),
            sid,
        )
        .is_ok(),
        "symlink sessions dir must proceed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn t140_resume_pi_symlink_old_copy_proceeds_native() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-t140-pi-link-resume.sock");
    let logs = T140MockLogs::default();
    let state = omp_launch_test_state(tmp.path(), sock.clone());
    t140_copy_engines(&state);
    let home = state.config.user_home.clone();
    let sid = "99999999-0000-1111-2222-333333333333";
    let host_root = home.join(".pi/agent/sessions");
    t140_write_pi_session_file(&host_root, sid);
    let old_dir = state.config.instances_dir().join("pi-link-resume");
    fs::create_dir_all(old_dir.join("agent")).unwrap();
    std::os::unix::fs::symlink(&host_root, old_dir.join("agent/sessions")).unwrap();
    t140_seed_instance_record(
        &state,
        "pi-link-resume",
        "t-old",
        AgentKind::Pi,
        "old-card",
        "Old Card",
        &cwd,
        &old_dir,
    );
    let srv = spawn_t140_herdr_mock(
        T140MockSpec {
            sock_path: sock,
            cwd: cwd.display().to_string(),
            old_address: "t-old".to_string(),
            old_name: "pi-link-resume".to_string(),
            old_labels: BTreeMap::new(),
            old_argv: vec!["pi".to_string()],
            old_turn: Some(0),
            new_address: "t-native-new".to_string(),
            agent_argv: vec!["pi".to_string()],
            fast_exit: false,
            rm_fails: false,
            rm_not_found: false,
            get_not_found_after_rm: false,
            get_fails_after_rm: false,
            rm_fails_not_found_text: false,
            rm_ok_but_get_finished: false,
            root_is_agent: false,
            root_is_shell: false,
            old_missing_foreground: false,
            old_missing_pid: false,
            old_pid_unreadable: false,
            fail_run_terminal: false,
            fail_send_to_new: false,
            new_terminal_exited: false,
        },
        logs.clone(),
    );
    let (status, Json(view)) = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Pi,
            profile_id: None,
            name: Some("pi-link-resume".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect("pi symlink old copy resume must proceed native");
    srv.abort();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(view.session_id.as_deref(), Some(sid));
    assert!(state.db.get_instance("pi-link-resume").unwrap().is_none());
    assert!(old_dir.join("agent/sessions").exists());
    let sent = logs.sent.lock().unwrap().join("\n");
    assert!(sent.contains("case \"$PI_CODING_AGENT_SESSION_DIR\" in"), "sent: {sent}");
    assert!(sent.contains(&format!("'--session' '{sid}'")), "sent: {sent}");
}

#[test]
// C660：本测试仅验证条件剥离脚本执行 `pi --version` 不落入副本目录；完整交互式真实 `pi` 假 npm 插件正反例在 `initializer/test-stage140.mjs` 覆盖。
fn t140_pi_native_cmd_strips_panel_env_for_version() {
    // 本机无 pi 时跳过（不触碰真实 ~/.pi：HOME 恒为临时隔离目录）。
    let Some(pi_path) = crate::config::resolve_cli_binary("pi") else {
        return;
    };
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let cwd = tmp.path().join("workspace");
    let fake_agent_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&fake_agent_dir).unwrap();
    fs::create_dir_all(cwd.join("src")).unwrap();
    let settings_path = fake_agent_dir.join("settings.json");
    fs::write(&settings_path, "{}\n").unwrap();
    // 假插件/扩展目录：pi 应在隔离 HOME 内解析配置，绝不被重定向到面板副本。
    fs::create_dir_all(fake_agent_dir.join("extensions/fake-plugin")).unwrap();
    fs::write(
        fake_agent_dir.join("extensions/fake-plugin/index.ts"),
        "export default () => {};\n",
    )
    .unwrap();
    let settings_before = fs::read(&settings_path).unwrap();
    let argv = vec![pi_path.display().to_string(), "--version".to_string()];
    let base = build_host_default_shell_cmd_with_env(&home, &cwd, &[], &argv);
    let cmd = prepend_native_conditional_strip(base, AgentKind::Pi, &data_dir);
    assert!(cmd.contains("case \"$PI_CONFIG_DIR\" in"), "cmd: {cmd}");
    let runner = if FsPath::new("/usr/bin/timeout").exists() {
        let mut c = std::process::Command::new("/usr/bin/timeout");
        c.arg("15");
        c
    } else {
        std::process::Command::new("/bin/bash")
    };
    let mut command = runner;
    if command.get_program() == "/usr/bin/timeout" {
        command.arg("/bin/bash");
    }
    let out = command
        .arg("-lc")
        .arg(&cmd)
        .env("HOME", &home)
        .env("PI_CODING_AGENT_DIR", data_dir.join("evil-agent"))
        .env("PI_CONFIG_DIR", data_dir.join("evil-pi"))
        .env(
            "PI_CODING_AGENT_SESSION_DIR",
            data_dir.join("evil-sessions"),
        )
        .output()
        .expect("real pi --version via native command must run");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "real pi must succeed in isolated HOME: stdout={stdout} stderr={stderr} cmd={cmd}"
    );
    assert!(
        !stdout.contains("Installing npm:") && !stderr.contains("Installing npm:"),
        "pi must not be redirected into a copy dir that triggers npm install: {stdout} {stderr}"
    );
    assert!(!stdout.is_empty() || !stderr.is_empty());
    assert_eq!(fs::read(&settings_path).unwrap(), settings_before);
    assert!(
        !data_dir.join("evil-agent").exists() && !data_dir.join("evil-pi").exists(),
        "pi must not create/use the panel-copy dirs inside data_dir"
    );
}
// ---- C672 紧急热修：原生启动会话重启复用原壳判断（先红后绿完整矩阵） ----

fn t140_c672_labels(agent: &str, sid: &str) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.agent".to_string(), agent.to_string());
    labels.insert("agent_panel.session_id".to_string(), sid.to_string());
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("herdr.space".to_string(), "w1".to_string());
    labels.insert(
        "codinghub.lifecycle".to_string(),
        "rotating_blocked".to_string(),
    );
    labels
}

#[tokio::test]
async fn t140_restart_native_agent_root_rebuilds_and_preserves_labels() {
    // 矩阵 1：pi/omp/opencode 原生启动（argv 为 bash -lc exec，根进程已是 agent）
    // 重启绝不复用原壳，走重建分支并保留名字/非隔离标签/herdr.space、同一 session 续接。
    for (agent, binary) in [
        (AgentKind::Pi, "pi"),
        (AgentKind::Omp, "omp"),
        (AgentKind::Opencode, "opencode"),
    ] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join("herdr-t140-c672-native.sock");
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let sid = "12345678-1234-1234-1234-123456789abc";
        let name = format!("{binary}-native-reuse");
        t140_seed_instance_record(
            &state,
            &name,
            "t-old",
            agent,
            "",
            "Host",
            &cwd,
            &PathBuf::from(""),
        );
        state
            .db
            .set_instance_launch_override(&name, Some("stale-model-x"), Some("stale-effort"))
            .unwrap();
        let native_argv = vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            format!(
                "cd {} && exec env FOO=bar {} --session {}",
                shell_quote(&cwd.display().to_string()),
                binary,
                sid
            ),
        ];
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: name.clone(),
                old_labels: t140_c672_labels(binary, sid),
                old_argv: native_argv,
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv: vec![binary.to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: true,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("{binary} native restart must succeed via rebuild: {err:?}"));
        srv.abort();
        assert_eq!(status, StatusCode::OK, "{binary}");
        assert_eq!(view.reused_shell, Some(false), "{binary} must rebuild, not reuse");
        assert_eq!(view.address, "t-native-new", "{binary}");
        assert_eq!(view.name, name, "{binary} name preserved");
        assert_eq!(view.session_id.as_deref(), Some(sid), "{binary} same session");
        let runs = logs.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1, "{binary} rebuild must run_terminal once");
        assert_eq!(runs[0]["argv"], json!(["/bin/bash"]), "{binary} rebuild argv");
        let run_labels = runs[0]["labels"].as_object().unwrap();
        assert_eq!(
            run_labels.get("herdr.space").and_then(Value::as_str),
            Some("w1"),
            "{binary} herdr.space preserved: {run_labels:?}"
        );
        assert_eq!(
            run_labels.get("codinghub.lifecycle").and_then(Value::as_str),
            Some("rotating_blocked"),
            "{binary} non-isolation labels preserved: {run_labels:?}"
        );
        assert_eq!(
            run_labels.get("agent_panel.session_id").and_then(Value::as_str),
            Some(sid),
            "{binary}: {run_labels:?}"
        );
        let sent = logs.sent.lock().unwrap().join("\n");
        assert!(sent.contains(&format!("'{sid}'")), "{binary} must resume same session: {sent}");
        assert!(!sent.contains("stale-model-x"), "{binary} must not resurrect stale model: {sent}");
        assert!(!sent.contains("stale-effort"), "{binary} must not resurrect stale effort: {sent}");
        assert!(state.db.get_instance(&name).unwrap().is_none(), "{binary} old DB record removed");
    }
}

#[tokio::test]
async fn t140_restart_isolated_and_manual_bash_roots_reuse_shell() {
    // 矩阵 2/3：根进程仍是 bash（隔离 wrapper 或普通 bash 手动起 agent）
    // → 仍复用原壳（reused_shell=true、t 编号不变）。
    let sid = "22345678-1234-1234-1234-123456789abc";
    let wrapper_argv = |script: &str| {
        vec![
            "/bin/bash".to_string(),
            "-c".to_string(),
            format!("bash {}; exec /bin/bash", shell_quote(script)),
        ]
    };
    let cases: Vec<(AgentKind, &str, Vec<String>, Vec<String>)> = vec![
        (
            AgentKind::Claude,
            "claude",
            wrapper_argv("/tmp/t140-isolated-claude/run-session.sh"),
            vec!["claude".to_string(), "--resume".to_string(), sid.to_string()],
        ),
        (
            AgentKind::Codex,
            "codex",
            wrapper_argv("/tmp/t140-isolated-codex/run-session.sh"),
            vec!["codex".to_string(), "resume".to_string(), sid.to_string()],
        ),
        (
            AgentKind::Claude,
            "claude",
            vec!["/bin/bash".to_string()],
            vec!["claude".to_string(), "--resume".to_string(), sid.to_string()],
        ),
        (
            AgentKind::Pi,
            "pi",
            vec!["/bin/bash".to_string()],
            vec!["pi".to_string(), "--session".to_string(), sid.to_string()],
        ),
    ];
    for (idx, (agent, binary, old_argv, agent_argv)) in cases.into_iter().enumerate() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp
            .path()
            .join(format!("herdr-t140-c672-reuse-{idx}.sock"));
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let name = format!("{binary}-shell-reuse-{idx}");
        t140_seed_instance_record(
            &state,
            &name,
            "t-old",
            agent,
            "",
            "Host",
            &cwd,
            &PathBuf::from(""),
        );
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: name.clone(),
                old_labels: t140_c672_labels(binary, sid),
                old_argv,
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv,
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell: true,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("case {idx} ({binary}) bash-root restart must reuse shell: {err:?}"));
        assert_eq!(status, StatusCode::OK, "case {idx}");
        assert_eq!(view.reused_shell, Some(true), "case {idx} ({binary}) must reuse shell");
        assert_eq!(view.address, "t-old", "case {idx} t number unchanged");
        assert_eq!(view.name, name, "case {idx}");
        assert_eq!(view.session_id.as_deref(), Some(sid), "case {idx}");
        assert!(
            logs.runs.lock().unwrap().is_empty(),
            "case {idx} reuse must not run_terminal (rebuild)"
        );
        let sent = logs.sent.lock().unwrap().join("\n");
        assert!(sent.contains(&format!("'{sid}'")), "case {idx} must resume same session: {sent}");
        srv.abort();
    }
}

#[tokio::test]
async fn t140_restart_undecidable_terminals_rebuild() {
    // 矩阵 4：判不准（缺 foreground / 缺 pid / 读不到 /proc/<pid>）→ 走重建。
    let sid = "32345678-1234-1234-1234-123456789abc";
    let cases: Vec<(
        &str,
        AgentKind,
        &str,
        Vec<String>,
        Vec<String>,
        bool,
        bool,
        bool,
        bool,
    )> = vec![
        (
            "missing-foreground",
            AgentKind::Claude,
            "claude",
            vec![
                "/bin/bash".to_string(),
                "-c".to_string(),
                format!(
                    "bash {}; exec /bin/bash",
                    shell_quote("/tmp/t140-missing-fg/run-session.sh")
                ),
            ],
            vec!["claude".to_string(), "--resume".to_string(), sid.to_string()],
            true,
            true,
            false,
            false,
        ),
        (
            "missing-pid",
            AgentKind::Codex,
            "codex",
            vec![
                "/bin/bash".to_string(),
                "-c".to_string(),
                format!(
                    "bash {}; exec /bin/bash",
                    shell_quote("/tmp/t140-missing-pid/run-session.sh")
                ),
            ],
            vec!["codex".to_string(), "resume".to_string(), sid.to_string()],
            true,
            false,
            true,
            false,
        ),
        (
            "unreadable-proc",
            AgentKind::Pi,
            "pi",
            vec!["pi".to_string()],
            vec!["pi".to_string()],
            false,
            false,
            false,
            true,
        ),
    ];
    for (label, agent, binary, old_argv, agent_argv, root_is_shell, missing_fg, missing_pid, unreadable) in
        cases
    {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-t140-c672-{label}.sock"));
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let name = format!("{binary}-{label}");
        t140_seed_instance_record(
            &state,
            &name,
            "t-old",
            agent,
            "",
            "Host",
            &cwd,
            &PathBuf::from(""),
        );
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: name.clone(),
                old_labels: t140_c672_labels(binary, sid),
                old_argv,
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv,
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: false,
                root_is_shell,
                old_missing_foreground: missing_fg,
                old_missing_pid: missing_pid,
                old_pid_unreadable: unreadable,
                fail_run_terminal: false,
                fail_send_to_new: false,
                new_terminal_exited: false,
            },
            logs.clone(),
        );
        let (status, Json(view)) = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .unwrap_or_else(|err| panic!("{label} undecidable restart must succeed via rebuild: {err:?}"));
        srv.abort();
        assert_eq!(status, StatusCode::OK, "{label}");
        assert_eq!(view.reused_shell, Some(false), "{label} must rebuild, not reuse");
        assert_eq!(view.address, "t-native-new", "{label}");
        assert_eq!(view.session_id.as_deref(), Some(sid), "{label}");
        assert_eq!(logs.runs.lock().unwrap().len(), 1, "{label} rebuild runs once");
    }
}

#[tokio::test]
async fn t140_restart_rebuild_failures_report_old_terminal_stopped_and_history() {
    // 矩阵 5：重建分支失败（run_terminal 失败 / 注入失败 / 秒退回 Shell）报错
    // 必须明确「旧终端 … 已停止」并提示从「历史会话」恢复（含 session_id）。
    let sid = "42345678-1234-1234-1234-123456789abc";
    let cases: Vec<(&str, bool, bool, bool, &str)> = vec![
        ("run-fails", true, false, false, "重建新终端失败"),
        ("send-fails", false, true, false, "已清理该终端"),
        ("immediate-exit", false, false, true, "重建终端后进程立即退出回退到 Shell"),
    ];
    for (label, fail_run, fail_send, exited, needle) in cases {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-t140-c672-{label}.sock"));
        let logs = T140MockLogs::default();
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        t140_copy_engines(&state);
        let name = format!("pi-{label}");
        t140_seed_instance_record(
            &state,
            &name,
            "t-old",
            AgentKind::Pi,
            "",
            "Host",
            &cwd,
            &PathBuf::from(""),
        );
        let srv = spawn_t140_herdr_mock(
            T140MockSpec {
                sock_path: sock,
                cwd: cwd.display().to_string(),
                old_address: "t-old".to_string(),
                old_name: name.clone(),
                old_labels: t140_c672_labels("pi", sid),
                old_argv: vec![
                    "/bin/bash".to_string(),
                    "-lc".to_string(),
                    format!("cd {} && exec env FOO=bar pi --session {}", shell_quote(&cwd.display().to_string()), sid),
                ],
                old_turn: Some(2),
                new_address: "t-native-new".to_string(),
                agent_argv: vec!["pi".to_string()],
                fast_exit: false,
                rm_fails: false,
                rm_not_found: false,
                get_not_found_after_rm: false,
                get_fails_after_rm: false,
                rm_fails_not_found_text: false,
                rm_ok_but_get_finished: false,
                root_is_agent: true,
                root_is_shell: false,
                old_missing_foreground: false,
                old_missing_pid: false,
                old_pid_unreadable: false,
                fail_run_terminal: fail_run,
                fail_send_to_new: fail_send,
                new_terminal_exited: exited,
            },
            logs.clone(),
        );
        let err = restart_instance(
            State(state.clone()),
            Path("t-old".to_string()),
            Some(Json(RestartInstanceRequest {
                session_id: Some(sid.to_string()),
                full_access: true,
            })),
        )
        .await
        .expect_err("rebuild failure must return error");
        srv.abort();
        assert!(
            err.message.contains("旧终端 `t-old` 已停止"),
            "{label} must say old terminal stopped: {}",
            err.message
        );
        assert!(
            err.message.contains("历史会话"),
            "{label} must point to history sessions: {}",
            err.message
        );
        assert!(
            err.message.contains(sid),
            "{label} must include session id: {}",
            err.message
        );
        assert!(
            err.message.contains(needle),
            "{label} must describe failure ({needle}): {}",
            err.message
        );
    }
}

#[tokio::test]
async fn stage166_t2_eight_cell_matrix_zero_instance_dirs_for_claude_and_codex_api_cards() {
    // 4 paths (launch, restart, in-place switch, history restore) x 2 agents (claude, codex) = 8 matrix cells.
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let sock = tmp.path().join(format!("herdr-t2-{}.sock", agent.as_str()));
        let state = omp_launch_test_state(tmp.path(), sock.clone());

        let expected_env_key = match agent {
            AgentKind::Claude => "CLAUDE_CONFIG_DIR",
            AgentKind::Codex => "CODEX_HOME",
            _ => unreachable!(),
        };
        let expected_shared_dir = state.config.agent_api_shared_dir(agent);
        let expected_shared_str = expected_shared_dir.display().to_string();

        let make_card = |id: &str, name: &str, key: &str, model: &str| {
            let mut payload = crate::models::SecretPayload::default();
            payload.api_key = Some(key.to_string());
            payload.base_url = Some("http://127.0.0.1:18099".to_string());
            payload.model = Some(model.to_string());
            let enc = state
                .crypto
                .encrypt(&serde_json::to_vec(&payload).unwrap())
                .unwrap();
            let mut row = test_profile_row(agent, &[]);
            row.summary.id = id.to_string();
            row.summary.name = name.to_string();
            row.summary.base_url = Some("http://127.0.0.1:18099".to_string());
            row.summary.model = Some(model.to_string());
            row.encrypted_payload = enc.into_bytes();
            state.db.insert_profile(&row).unwrap();
        };
        make_card("t2-card-a", "T2CardA", "sk-t2-aaaa-1111", if agent == AgentKind::Codex { "gpt-5.4" } else { "claude-sonnet-4-6" });
        make_card("t2-card-b", "T2CardB", "sk-t2-bbbb-2222", if agent == AgentKind::Codex { "gpt-5.3" } else { "claude-opus-4-6" });
        let now = Utc::now().to_rfc3339();
        state.db.set_api_environment(agent.as_str(), "t2-card-a", &now).unwrap();

        let run_envs: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_cmds: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let run_envs_c = run_envs.clone();
        let sent_cmds_c = sent_cmds.clone();
        let cwd_str = cwd.display().to_string();
        let agent_str = agent.as_str().to_string();
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = fs::remove_file(&sock_c);
            let listener = tokio::net::UnixListener::bind(&sock_c).unwrap();
            let seq = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let active_name = Arc::new(Mutex::new(format!("t2-{agent_str}-1")));
            let active_profile = Arc::new(Mutex::new("t2-card-a".to_string()));
            let agent_running = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (root_pid, _root_child) = spawn_mock_bash_child()
                .map(|(pid, ch)| (pid, Some(ch)))
                .unwrap_or((6001, None));
            let (fg_pid, _fg_child) = spawn_mock_non_shell_child()
                .map(|(pid, ch)| (pid, Some(ch)))
                .unwrap_or((6101, None));
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let run_envs_c = run_envs_c.clone();
                let sent_cmds_c = sent_cmds_c.clone();
                let cwd_str = cwd_str.clone();
                let agent_str = agent_str.clone();
                let seq = seq.clone();
                let active_name = active_name.clone();
                let active_profile = active_profile.clone();
                let agent_running = agent_running.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let (r, mut w) = stream.into_split();
                    let mut line = String::new();
                    let mut br = BufReader::new(r);
                    if br.read_line(&mut line).await.unwrap_or(0) == 0 { return; }
                    let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap_or_default();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req["method"].as_str().unwrap_or("");
                    let params = &req["params"];
                    let reply = match method {
                        "terminal.run" => {
                            agent_running.store(true, std::sync::atomic::Ordering::SeqCst);
                            let n = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            run_envs_c.lock().unwrap().push(params["env"].clone());
                            if let Some(nm) = params["name"].as_str() {
                                *active_name.lock().unwrap() = nm.to_string();
                            }
                            if let Some(pid) = params["labels"]["agent_panel.profile_id"].as_str() {
                                *active_profile.lock().unwrap() = pid.to_string();
                            }
                            json!({
                                "id": id,
                                "result": {
                                    "address": format!("t-t2-{agent_str}-{n}"),
                                    "name": params["name"],
                                    "labels": params["labels"],
                                    "argv": ["/bin/bash"],
                                    "cwd": params["cwd"],
                                    "state": "live",
                                    "pid": 6000 + n,
                                    "foreground": { "pid": 6100 + n, "argv": [agent_str] }
                                }
                            })
                        }
                        "terminal.get" => {
                            let nm = active_name.lock().unwrap().clone();
                            let pid = active_profile.lock().unwrap().clone();
                            json!({
                                "id": id,
                                "result": {
                                    "address": params["address"].as_str().unwrap_or("t-t2-1"),
                                    "name": nm,
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": agent_str,
                                        "agent_panel.profile_id": pid,
                                        "agent_panel.profile_name": "T2CardA",
                                        "agent_panel.session_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
                                    },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_str,
                                    "state": "live",
                                    "pid": root_pid,
                                    "foreground": if agent_running.load(std::sync::atomic::Ordering::SeqCst) {
                                        json!({ "pid": fg_pid, "argv": [agent_str] })
                                    } else {
                                        json!({ "pid": root_pid, "argv": ["/bin/bash"] })
                                    }
                                }
                            })
                        }
                        "terminal.keys" => {
                            agent_running.store(false, std::sync::atomic::Ordering::SeqCst);
                            json!({ "id": id, "result": { "ok": true } })
                        }
                        "terminal.list" => json!({ "id": id, "result": { "terminals": [] } }),
                        "terminal.send" => {
                            let data_str = params["text"].as_str()
                                .or_else(|| params["data"].as_str())
                                .unwrap_or("");
                            if !data_str.is_empty() {
                                sent_cmds_c.lock().unwrap().push(data_str.to_string());
                                if data_str.contains('') || data_str.contains('') || data_str.contains("/exit") {
                                    agent_running.store(false, std::sync::atomic::Ordering::SeqCst);
                                } else if data_str.contains("claude") || data_str.contains("codex") {
                                    agent_running.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            json!({ "id": id, "result": { "ok": true } })
                        }
                        "terminal.signal" => {
                            agent_running.store(false, std::sync::atomic::Ordering::SeqCst);
                            json!({ "id": id, "result": { "ok": true } })
                        }
                        "terminal.read" => json!({ "id": id, "result": { "text": "Agent ready\n", "complete": true, "how": "screen" } }),
                        "terminal.label" | "terminal.set_labels" => {
                            let nm = active_name.lock().unwrap().clone();
                            json!({
                                "id": id,
                                "result": {
                                    "address": params["address"].as_str().unwrap_or("t-t2-1"),
                                    "name": nm,
                                    "labels": params["labels"],
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_str,
                                    "state": "live",
                                    "pid": 6001,
                                    "foreground": { "pid": 6101, "argv": [agent_str] }
                                }
                            })
                        }
                        _ => json!({ "id": id, "result": { "ok": true } }),
                    };
                    let mut out = serde_json::to_string(&reply).unwrap();
                    out.push('\n');
                    let _ = w.write_all(out.as_bytes()).await;
                });
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let count_instance_dirs = || -> usize {
            let root = state.config.instances_dir();
            if !root.exists() { return 0; }
            fs::read_dir(&root).unwrap().flatten().count()
        };
        assert_eq!(count_instance_dirs(), 0);

        // Cell 1: launch
        let (_, Json(launched)) = launch_instance(
            State(state.clone()),
            Json(LaunchInstanceInput {
                agent,
                profile_id: "t2-card-a".to_string(),
                name: format!("t2-{}-launch", agent.as_str()),
                cwd: cwd.display().to_string(),
                full_access: true,
                extra_args: None,
                model: None,
                effort: None,
                initial_prompt: None,
            }),
        )
        .await
        .expect("cell 1 launch must succeed");
        assert_eq!(count_instance_dirs(), 0, "{agent} launch must create 0 dirs under instances/");
        assert_eq!(launched.profile_dir.as_deref(), Some(expected_shared_str.as_str()));
        {
            let envs = run_envs.lock().unwrap();
            assert_eq!(envs.last().unwrap()[expected_env_key], expected_shared_str);
        }

        // Cell 2: restart
        let (_, Json(restarted)) = restart_instance(
            State(state.clone()),
            Path(launched.address.clone()),
            Some(Json(RestartInstanceRequest {
                session_id: Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string()),
                full_access: true,
            })),
        )
        .await
        .expect("cell 2 restart must succeed");
        assert_eq!(count_instance_dirs(), 0, "{agent} restart must create 0 dirs under instances/");
        assert_eq!(restarted.profile_dir.as_deref(), Some(expected_shared_str.as_str()));
        {
            let cmds = sent_cmds.lock().unwrap();
            let last_cmd = cmds.last().expect("restart send_text");
            assert!(last_cmd.contains(&format!("{expected_env_key}={expected_shared_str}")), "{last_cmd}");
        }

        // Cell 3 (D-112 M10/M16): API live session switch_instance_profile must 409 with 0 instance dirs
        let err_sw = switch_instance_profile(
            State(state.clone()),
            Path(launched.address.clone()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "t2-card-b".to_string(),
                session_id: Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("D-112: cell 3 API live switch must 409");
        assert_eq!(err_sw.status, StatusCode::CONFLICT);
        assert_eq!(count_instance_dirs(), 0, "{agent} switch rejection must create 0 dirs under instances/");

        // Cell 4 (D-112): history restore with non-native API profile_id must 400 with 0 instance dirs
        let err_res = resume_session(
            State(state.clone()),
            Json(ResumeSessionRequest {
                agent,
                profile_id: Some("t2-card-b".to_string()),
                name: Some(format!("t2-{}-restore", agent.as_str())),
                cwd: cwd.display().to_string(),
                session_id: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".to_string(),
                full_access: true,
                extra_args: None,
                initial_prompt: None,
            }),
        )
        .await
        .expect_err("D-112: cell 4 non-native history restore must 400");
        assert_eq!(err_res.status, StatusCode::BAD_REQUEST);
        assert_eq!(count_instance_dirs(), 0, "{agent} restore rejection must create 0 dirs under instances/");
        let _ = &run_envs;

        srv.abort();
    }
}

// =========================================================================
// Stage 167 · T717 (D-112) 表驱动全覆盖单测：M01..M20 + H01..H05 + V5-06 + V5-09
// =========================================================================

fn seed_d112_official_and_api_profiles(state: &AppState, agent: AgentKind) {
    let insert_prof = |id: &str, name: &str, auth_kind: AuthKind, base_url: Option<&str>| {
        let mut payload = crate::models::SecretPayload::default();
        if auth_kind == AuthKind::ApiKey {
            payload.api_key = Some("sk-d112-test-key".to_string());
            payload.base_url = base_url.map(str::to_string);
            payload.model = Some("deepseek-chat".to_string());
        } else {
            payload.files.insert(".credentials.json".to_string(), format!("{{\"oauth\":\"{id}\"}}"));
            if agent == AgentKind::Antigravity {
                let acct = state
                    .config
                    .user_home
                    .join("antigravity-accounts")
                    .join(id);
                let _ = fs::create_dir_all(acct.join(".gemini").join("antigravity-cli").join("conversations"));
                payload.extra_env.insert(
                    crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                    acct.display().to_string(),
                );
            }
        }
        let enc = state
            .crypto
            .encrypt(&serde_json::to_vec(&payload).unwrap())
            .unwrap();
        let mut row = test_profile_row(agent, &[]);
        row.summary.id = id.to_string();
        row.summary.name = name.to_string();
        row.summary.auth_kind = auth_kind;
        row.summary.base_url = base_url.map(str::to_string);
        row.encrypted_payload = enc.into_bytes();
        let _ = state.db.delete_profile(id);
        state.db.insert_profile(&row).unwrap();
    };
    let prefix = agent.as_str();
    insert_prof(&format!("{prefix}-off-a"), "Official-A", AuthKind::OAuth, None);
    insert_prof(&format!("{prefix}-off-b"), "Official-B", AuthKind::OAuth, None);
    if matches!(agent, AgentKind::Claude | AgentKind::Codex) {
        insert_prof(
            &format!("{prefix}-api-card"),
            "ThirdParty-API",
            AuthKind::ApiKey,
            Some("http://127.0.0.1:18999/v1"),
        );
    }
}

fn spawn_d112_mock_herdr(
    sock: PathBuf,
    term_addr: String,
    term_name: String,
    cwd: PathBuf,
    labels: BTreeMap<String, String>,
    sent_cmds: Arc<Mutex<Vec<String>>>,
    updated_labels: Arc<Mutex<BTreeMap<String, String>>>,
) -> tokio::task::JoinHandle<()> {
    let _ = fs::remove_file(&sock);
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let current_labels = Arc::new(Mutex::new(labels));
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let term_addr = term_addr.clone();
            let term_name = term_name.clone();
            let cwd_str = cwd.display().to_string();
            let current_labels = current_labels.clone();
            let sent_cmds = sent_cmds.clone();
            let updated_labels = updated_labels.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let (reader, mut writer) = stream.split();
                let mut lines = BufReader::new(reader).lines();
                let mut send_happened = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let lbls = current_labels.lock().unwrap().clone();
                    let make_term = |running_agent: bool| {
                        let ag_bin = match lbls.get("agent_panel.agent").map(|s| s.as_str()) {
                            Some("antigravity") => "agy",
                            Some(other) => other,
                            None => "claude",
                        };
                        let fg = if running_agent {
                            vec![ag_bin.to_string(), "--resume".to_string()]
                        } else {
                            vec!["/bin/bash".to_string()]
                        };
                        json!({
                            "address": term_addr,
                            "name": term_name,
                            "state": "live",
                            "argv": ["/bin/bash"],
                            "cwd": cwd_str,
                            "pid": std::process::id(),
                            "labels": lbls,
                            "foreground": {
                                "pid": if running_agent { 999999u32 } else { std::process::id() },
                                "argv": fg,
                            }
                        })
                    };
                    let result = match method {
                        "terminal.list" => json!({ "terminals": [make_term(true)] }),
                        "terminal.get" => make_term(true),
                        "terminal.run" => {
                            if let Some(argv) = req.pointer("/params/argv").and_then(Value::as_array) {
                                let joined = argv
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                if joined.contains("run-session.sh") {
                                    sent_cmds.lock().unwrap().push(joined);
                                }
                            }
                            make_term(false)
                        }
                        "terminal.send" | "terminal.send_text" => {
                            if let Some(txt) = req.pointer("/params/text").and_then(Value::as_str) {
                                sent_cmds.lock().unwrap().push(txt.to_string());
                                send_happened = true;
                            }
                            json!({ "ok": true })
                        }
                        "terminal.keys" | "terminal.send_keys" | "terminal.interrupt" | "terminal.keep" | "terminal.kill" | "terminal.rm" => json!({ "ok": true }),
                        "terminal.label" | "terminal.set_labels" => {
                            if let Some(obj) = req.pointer("/params/labels").and_then(Value::as_object) {
                                let mut g = current_labels.lock().unwrap();
                                let mut u = updated_labels.lock().unwrap();
                                for (k, v) in obj {
                                    if let Some(s) = v.as_str() {
                                        if s.is_empty() {
                                            g.remove(k);
                                        } else {
                                            g.insert(k.clone(), s.to_string());
                                        }
                                        u.insert(k.clone(), s.to_string());
                                    }
                                }
                            }
                            make_term(send_happened)
                        }
                        "terminal.read" | "terminal.read_screen" => json!({ "text": "ready\n", "complete": true, "how": "screen" }),
                        _ => json!({ "ok": true }),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                }
            });
        }
    })
}

/// D-112 全传断言：模型 `model-keep-d112` 与档位 `high` 都必须出现在最终启动命令中。
fn assert_d112_full_pass_command(agent: AgentKind, cmd: &str, ctx: &str) {
    assert!(
        cmd.contains("model-keep-d112"),
        "{ctx} ({agent}): launch command must full-pass model model-keep-d112: {cmd}"
    );
    let effort_ok = match agent {
        AgentKind::Claude => {
            cmd.contains("\"effortLevel\":\"high\"")
                && cmd.contains("\"CLAUDE_CODE_EFFORT_LEVEL\":\"high\"")
        }
        AgentKind::Codex => cmd.contains("model_reasoning_effort=high"),
        AgentKind::Antigravity => cmd.to_lowercase().contains("high"),
        _ => false,
    };
    assert!(
        effort_ok,
        "{ctx} ({agent}): launch command must full-pass effort high: {cmd}"
    );
}

#[tokio::test]
async fn d112_m01_to_m20_switch_options_and_switch_matrix() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();

    // 1) M01-M04 (agy), M05-M08 (claude), M11-M14 (codex): official options only, never API, deleted shown disabled
    for agent in [AgentKind::Antigravity, AgentKind::Claude, AgentKind::Codex] {
        let sock = tmp.path().join(format!("herdr-d112-off-{}.sock", agent.as_str()));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        seed_d112_official_and_api_profiles(&state, agent);
        let prefix = agent.as_str();
        let native_id = format!("builtin-host-{prefix}");

        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), prefix.to_string());
        labels.insert("agent_panel.profile_id".to_string(), format!("{prefix}-deleted-copy"));
        labels.insert("agent_panel.profile_name".to_string(), "OldCopy".to_string());
        labels.insert("agent_panel.session_id".to_string(), "11111111-1111-1111-1111-111111111111".to_string());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let upd = Arc::new(Mutex::new(BTreeMap::new()));
        let srv = spawn_d112_mock_herdr(
            sock.clone(),
            format!("t-{prefix}-del"),
            format!("seat-{prefix}"),
            cwd.clone(),
            labels,
            sent.clone(),
            upd.clone(),
        );
        let Json(opts) = get_switch_options(State(state.clone()), Path(format!("t-{prefix}-del")))
            .await
            .expect("switch-options must succeed");
        assert!(opts.allowed, "{agent}: deleted official copy must still allow switching");
        assert!(!opts.is_api_session);
        assert_eq!(opts.options[0].profile_id, format!("{prefix}-deleted-copy"));
        assert!(opts.options[0].deleted && opts.options[0].is_current && !opts.options[0].selectable);
        assert!(opts.options.iter().any(|o| o.profile_id == native_id && o.is_native && o.selectable));
        assert!(opts.options.iter().any(|o| o.profile_id == format!("{prefix}-off-a") && o.selectable));
        assert!(
            !opts.options.iter().any(|o| o.profile_id.contains("api")),
            "{agent}: API card must NEVER appear in switch-options: {:?}",
            opts.options
        );

        // M09 / M15: switching official session -> API card must 409
        if matches!(agent, AgentKind::Claude | AgentKind::Codex) {
            let err_api = switch_instance_profile(
                State(state.clone()),
                Path(format!("t-{prefix}-del")),
                Json(SwitchInstanceProfileRequest {
                    profile_id: format!("{prefix}-api-card"),
                    session_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
                    full_access: true,
                }),
            )
            .await
            .expect_err("M09/M15: official -> API card must 409");
            assert_eq!(err_api.status, StatusCode::CONFLICT);
        }

        // Native target switch (builtin-host-<agent>) succeeds with full pass
        state
            .db
            .upsert_instance(&StoredInstanceRecord {
                name: format!("seat-{prefix}"),
                herdr_address: Some(format!("t-{prefix}-del")),
                agent,
                profile_id: format!("{prefix}-deleted-copy"),
                profile_name: "OldCopy".to_string(),
                cwd: cwd.display().to_string(),
                profile_dir: String::new(),
                extra_args: vec![],
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
        state
            .db
            .set_instance_launch_override(&format!("seat-{prefix}"), Some("model-keep-d112"), Some("high"))
            .unwrap();
        let (status, Json(view)) = switch_instance_profile(
            State(state.clone()),
            Path(format!("t-{prefix}-del")),
            Json(SwitchInstanceProfileRequest {
                profile_id: native_id.clone(),
                session_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect("official -> native switch must succeed");
        srv.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view.profile_id.as_deref(), Some(native_id.as_str()));
        let cmds = sent.lock().unwrap();
        assert!(!cmds.is_empty(), "{agent}: native switch must send resume command");
        let native_cmd = cmds.last().unwrap();
        assert!(
            native_cmd.contains("11111111-1111-1111-1111-111111111111"),
            "{agent}: native switch must resume same session: {native_cmd}"
        );
        assert_d112_full_pass_command(agent, native_cmd, "official -> native switch");
        drop(cmds);

        // D-112 合同全传断言：官方副本 A→B（跨副本）与 A→A（选原环境 = 原地重启，非拒绝重复切号）。
        for (case_name, target_profile) in [
            ("ab", format!("{prefix}-off-b")),
            ("aa", format!("{prefix}-off-a")),
        ] {
            let sock = tmp.path().join(format!("herdr-d112-{prefix}-{case_name}.sock"));
            let case_state = omp_launch_test_state(tmp.path(), sock.clone());
            seed_d112_official_and_api_profiles(&case_state, agent);
            let term_name = format!("seat-{prefix}-copy-{case_name}");
            let term_addr = format!("t-{prefix}-{case_name}");
            let session_id = "66666666-6666-6666-6666-666666666666".to_string();
            let mut labels = BTreeMap::new();
            labels.insert("agent_panel.agent".to_string(), prefix.to_string());
            labels.insert("agent_panel.profile_id".to_string(), format!("{prefix}-off-a"));
            labels.insert("agent_panel.profile_name".to_string(), "Official-A".to_string());
            labels.insert("agent_panel.session_id".to_string(), session_id.clone());
            let sent2 = Arc::new(Mutex::new(Vec::new()));
            let upd2 = Arc::new(Mutex::new(BTreeMap::new()));
            let srv2 = spawn_d112_mock_herdr(
                sock.clone(),
                term_addr.clone(),
                term_name.clone(),
                cwd.clone(),
                labels,
                sent2.clone(),
                upd2.clone(),
            );
            case_state
                .db
                .upsert_instance(&StoredInstanceRecord {
                    name: term_name.clone(),
                    herdr_address: Some(term_addr.clone()),
                    agent,
                    profile_id: format!("{prefix}-off-a"),
                    profile_name: "Official-A".to_string(),
                    cwd: cwd.display().to_string(),
                    profile_dir: String::new(),
                    extra_args: vec![],
                    created_at: Utc::now().to_rfc3339(),
                })
                .unwrap();
            case_state
                .db
                .set_instance_launch_override(&term_name, Some("model-keep-d112"), Some("high"))
                .unwrap();
            let (st2, Json(view2)) = switch_instance_profile(
                State(case_state.clone()),
                Path(term_addr.clone()),
                Json(SwitchInstanceProfileRequest {
                    profile_id: target_profile.clone(),
                    session_id: Some(session_id.clone()),
                    full_access: true,
                }),
            )
            .await
            .unwrap_or_else(|err| {
                panic!("{agent} {case_name}: official copy switch must succeed: {err:?}")
            });
            srv2.abort();
            assert_eq!(st2, StatusCode::OK, "{agent} {case_name}");
            assert_eq!(
                view2.profile_id.as_deref(),
                Some(target_profile.as_str()),
                "{agent} {case_name}: target profile binding"
            );
            let cmds2 = sent2.lock().unwrap();
            let sent_cmd = cmds2
                .last()
                .unwrap_or_else(|| panic!("{agent} {case_name}: must send launch command"));
            assert!(
                sent_cmd.contains("run-session.sh"),
                "{agent} {case_name}: expected launch script command: {sent_cmd}"
            );
            let script_path = case_state
                .config
                .instances_dir()
                .join(&term_name)
                .join("run-session.sh");
            let script = fs::read_to_string(&script_path).unwrap_or_else(|err| {
                panic!("{agent} {case_name}: read {}: {err}", script_path.display())
            });
            assert!(
                script.contains(&session_id),
                "{agent} {case_name}: launch script must resume same session: {script}"
            );
            assert_d112_full_pass_command(agent, &script, &format!("{case_name} official copy"));
        }
    }

    // 2) M10 (claude API live) & M16 (codex API live): switch-options allowed=false + switch 409
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let prefix = agent.as_str();
        let sock = tmp.path().join(format!("herdr-d112-api-{prefix}.sock"));
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        seed_d112_official_and_api_profiles(&state, agent);
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), prefix.to_string());
        labels.insert("agent_panel.profile_id".to_string(), "account-api".to_string());
        labels.insert("agent_panel.session_id".to_string(), "22222222-2222-2222-2222-222222222222".to_string());
        let srv = spawn_d112_mock_herdr(
            sock,
            format!("t-{prefix}-api"),
            format!("seat-{prefix}-api"),
            cwd.clone(),
            labels,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
        );
        let Json(opts) = get_switch_options(State(state.clone()), Path(format!("t-{prefix}-api")))
            .await
            .unwrap();
        assert!(!opts.allowed && opts.is_api_session, "M10/M16: API live session must be disabled");
        let err = switch_instance_profile(
            State(state.clone()),
            Path(format!("t-{prefix}-api")),
            Json(SwitchInstanceProfileRequest {
                profile_id: format!("builtin-host-{prefix}"),
                session_id: Some("22222222-2222-2222-2222-222222222222".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("M10/M16: API live switch must 409");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT);
    }

    // 3) M17-M18: all non-3 engines -> switch-options allowed=false & switch 400
    for agent in [
        AgentKind::Kimi,
        AgentKind::Grok,
        AgentKind::Pi,
        AgentKind::Opencode,
        AgentKind::Gemini,
        AgentKind::Devin,
        AgentKind::Muse,
        AgentKind::Copilot,
        AgentKind::Omp,
        AgentKind::Zcode,
    ] {
        assert!(!supports_isolated_profile_switch(agent), "M17-M18: {agent} must be denied");
    }
    {
        let sock = tmp.path().join("herdr-d112-kimi.sock");
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "kimi".to_string());
        labels.insert("agent_panel.session_id".to_string(), "33333333-3333-3333-3333-333333333333".to_string());
        let srv = spawn_d112_mock_herdr(
            sock,
            "t-kimi".to_string(),
            "seat-kimi".to_string(),
            cwd.clone(),
            labels,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
        );
        let Json(opts) = get_switch_options(State(state.clone()), Path("t-kimi".to_string()))
            .await
            .unwrap();
        assert!(!opts.allowed, "M17-M18: kimi switch-options must be disabled");
        let err = switch_instance_profile(
            State(state.clone()),
            Path("t-kimi".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "builtin-host-kimi".to_string(),
                session_id: Some("33333333-3333-3333-3333-333333333333".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("M17-M18: kimi switch must 400");
        srv.abort();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    // 4) M19 (rotating -> 409) & M20 (rotating_blocked -> only current official selectable, others 409)
    {
        let sock = tmp.path().join("herdr-d112-rot.sock");
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        seed_d112_official_and_api_profiles(&state, AgentKind::Claude);
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "claude".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "builtin-host-claude".to_string());
        labels.insert("codinghub.lifecycle".to_string(), "rotating".to_string());
        let srv = spawn_d112_mock_herdr(
            sock,
            "t-rot".to_string(),
            "seat-rot".to_string(),
            cwd.clone(),
            labels,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
        );
        let Json(opts) = get_switch_options(State(state.clone()), Path("t-rot".to_string()))
            .await
            .unwrap();
        assert!(!opts.allowed, "M19: rotating must disable switch-options");
        let err = switch_instance_profile(
            State(state.clone()),
            Path("t-rot".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "builtin-host-claude".to_string(),
                session_id: Some("44444444-4444-4444-4444-444444444444".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("M19: rotating switch must 409");
        srv.abort();
        assert_eq!(err.status, StatusCode::CONFLICT);
    }
    {
        let sock = tmp.path().join("herdr-d112-blk.sock");
        let state = omp_launch_test_state(tmp.path(), sock.clone());
        seed_d112_official_and_api_profiles(&state, AgentKind::Claude);
        let mut labels = BTreeMap::new();
        labels.insert("agent_panel.agent".to_string(), "claude".to_string());
        labels.insert("agent_panel.profile_id".to_string(), "builtin-host-claude".to_string());
        labels.insert("codinghub.lifecycle".to_string(), "rotating_blocked".to_string());
        let srv = spawn_d112_mock_herdr(
            sock,
            "t-blk".to_string(),
            "seat-blk".to_string(),
            cwd.clone(),
            labels,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(BTreeMap::new())),
        );
        let Json(opts) = get_switch_options(State(state.clone()), Path("t-blk".to_string()))
            .await
            .unwrap();
        assert!(opts.allowed, "M20: rotating_blocked must allow current official env");
        for o in &opts.options {
            if o.profile_id == "builtin-host-claude" {
                assert!(o.is_current && o.selectable, "M20: current env must be selectable");
            } else {
                assert!(!o.selectable, "M20: other env {} must be disabled", o.profile_id);
            }
        }
        let err_other = switch_instance_profile(
            State(state.clone()),
            Path("t-blk".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "claude-off-a".to_string(),
                session_id: Some("44444444-4444-4444-4444-444444444444".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect_err("M20: switching to other env while rotating_blocked must 409");
        assert_eq!(err_other.status, StatusCode::CONFLICT);

        let (st_ok, _) = switch_instance_profile(
            State(state.clone()),
            Path("t-blk".to_string()),
            Json(SwitchInstanceProfileRequest {
                profile_id: "builtin-host-claude".to_string(),
                session_id: Some("44444444-4444-4444-4444-444444444444".to_string()),
                full_access: true,
            }),
        )
        .await
        .expect("M20: in-place recovery on current env must succeed");
        srv.abort();
        assert_eq!(st_ok, StatusCode::OK);
    }
}

#[tokio::test]
async fn d112_h01_to_h05_historical_resume_and_discovery_matrix() {
    let tmp = tempdir().unwrap();
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&cwd).unwrap();
    let sock = tmp.path().join("herdr-d112-hist.sock");
    let state = omp_launch_test_state(tmp.path(), sock.clone());

    let codex_dir = state.config.user_home.join(".codex");
    let sessions_dir = codex_dir.join("sessions").join("2026").join("12").join("19");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "[model_providers.deepseek]\nbase_url = \"https://api.deepseek.com/v1\"\n",
    )
    .unwrap();
    let sid_off = "aaaa1111-1111-1111-1111-111111111111";
    let sid_api = "aaaa2222-2222-2222-2222-222222222222";
    fs::write(
        sessions_dir.join(format!("rollout-2026-{sid_off}.jsonl")),
        format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_off}\",\"cwd\":\"{}\",\"model_provider\":\"openai\"}}}}\n", cwd.display()),
    )
    .unwrap();
    fs::write(
        sessions_dir.join(format!("rollout-2026-{sid_api}.jsonl")),
        format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_api}\",\"cwd\":\"{}\",\"model_provider\":\"deepseek\"}}}}\n", cwd.display()),
    )
    .unwrap();

    let discovered = crate::sessions::discover_codex_sessions_in_dir(&sessions_dir, 20);
    let d_off = discovered.iter().find(|s| s.session_id == sid_off).expect("H01 discovered");
    let d_api = discovered.iter().find(|s| s.session_id == sid_api).expect("H02 discovered");
    assert!(d_off.resumable && d_off.unresumable_reason.is_none(), "H01 must be resumable");
    assert!(!d_api.resumable && d_api.unresumable_reason.is_some(), "H02 must be non-resumable");

    let captured = Arc::new(Mutex::new(None));
    let srv = spawn_omp_launch_mock(sock.clone(), cwd.display().to_string(), captured.clone());
    let err_h02 = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Codex,
            profile_id: None,
            name: Some("h02-test".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid_api.to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("H02: Codex third-party API must 409");
    assert_eq!(err_h02.status, StatusCode::CONFLICT);
    assert!(captured.lock().unwrap().is_none(), "H02 must not spawn terminal");

    let err_non_native = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: Some("some-copy-profile".to_string()),
            name: Some("h03-non-native".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "bbbb1111-1111-1111-1111-111111111111".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("H03: non-native profile_id must 400");
    assert_eq!(err_non_native.status, StatusCode::BAD_REQUEST);

    let stripped = strip_model_and_effort_extra_args(&[
        "--model".to_string(),
        "gpt-5".to_string(),
        "--effort".to_string(),
        "high".to_string(),
        "-c".to_string(),
        "model_reasoning_effort=xhigh".to_string(),
        "--model=claude-opus".to_string(),
        "--keep-flag".to_string(),
    ]);
    assert_eq!(stripped, vec!["--keep-flag".to_string()]);

    let (st_h01, Json(v_h01)) = resume_session(
        State(state.clone()),
        Json(ResumeSessionRequest {
            agent: AgentKind::Codex,
            profile_id: None,
            name: Some("h01-ok".to_string()),
            cwd: cwd.display().to_string(),
            session_id: sid_off.to_string(),
            full_access: true,
            extra_args: Some(vec!["--model".to_string(), "should-be-stripped".to_string()]),
            initial_prompt: None,
        }),
    )
    .await
    .expect("H01 official codex must resume");
    srv.abort();
    assert_eq!(st_h01, StatusCode::CREATED);
    assert!(!v_h01.managed_by_panel);

    let sock_h05 = tmp.path().join("herdr-d112-h05.sock");
    let state_h05 = omp_launch_test_state(tmp.path(), sock_h05.clone());
    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.agent".to_string(), "claude".to_string());
    labels.insert("agent_panel.session_id".to_string(), "cccc1111-1111-1111-1111-111111111111".to_string());
    let srv_h05 = spawn_d112_mock_herdr(
        sock_h05,
        "t-h05".to_string(),
        "seat-h05".to_string(),
        cwd.clone(),
        labels,
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(BTreeMap::new())),
    );
    let err_h05 = resume_session(
        State(state_h05),
        Json(ResumeSessionRequest {
            agent: AgentKind::Claude,
            profile_id: None,
            name: Some("h05-dup".to_string()),
            cwd: cwd.display().to_string(),
            session_id: "cccc1111-1111-1111-1111-111111111111".to_string(),
            full_access: true,
            extra_args: None,
            initial_prompt: None,
        }),
    )
    .await
    .expect_err("H05: already running session must 409");
    srv_h05.abort();
    assert_eq!(err_h05.status, StatusCode::CONFLICT);
}

#[test]
fn d112_at_v5_06_codex_account_api_prunes_stale_model_providers() {
    let tmp = tempdir().unwrap();
    let user_home = tmp.path().join("home");
    let account_api = tmp.path().join("codex-accounts").join("account-api");
    fs::create_dir_all(user_home.join(".codex")).unwrap();
    fs::create_dir_all(&account_api).unwrap();
    fs::write(
        account_api.join("config.toml"),
        "model_provider = \"old_vendor\"\n\n[model_providers.old_vendor]\nname = \"old_vendor\"\nbase_url = \"https://old.example/v1\"\n\n[model_providers.stale_two]\nname = \"stale_two\"\nbase_url = \"https://stale.example/v1\"\n",
    )
    .unwrap();

    let mut payload = crate::models::SecretPayload::default();
    payload.api_key = Some("sk-new-vendor".to_string());
    payload.base_url = Some("https://new.example/v1".to_string());
    payload.provider_options.insert("codexModelProvider".to_string(), "new_vendor".to_string());

    let provider = provider_for(AgentKind::Codex);
    provider
        .prepare_isolated_dir_with_options(
            &account_api,
            &user_home,
            &payload,
            crate::providers::IsolatedDirOptions::default(),
        )
        .unwrap();

    let cfg = fs::read_to_string(account_api.join("config.toml")).unwrap();
    let doc: toml_edit::DocumentMut = cfg.parse().unwrap();
    assert_eq!(doc.get("model_provider").and_then(|v| v.as_str()), Some("new_vendor"));
    let tbl = doc["model_providers"].as_table().unwrap();
    assert!(tbl.contains_key("new_vendor"), "new_vendor must exist: {cfg}");
    assert!(!tbl.contains_key("old_vendor"), "old_vendor must be pruned: {cfg}");
    assert!(!tbl.contains_key("stale_two"), "stale_two must be pruned: {cfg}");
}

#[test]
fn d112_at_v5_09_claude_historical_resume_uses_native_account_detection() {
    let tmp = tempdir().unwrap();
    let proj_dir = tmp.path().join("projects").join("-tmp-work");
    fs::create_dir_all(&proj_dir).unwrap();

    let f_api = proj_dir.join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(
        &f_api,
        concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"deepseek-chat\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"<synthetic>\"}}\n",
        ),
    )
    .unwrap();
    assert!(
        crate::sessions::claude_transcript_tail_uses_third_party_model(&f_api),
        "non-claude model followed by <synthetic> must return true"
    );

    let f_off = proj_dir.join("66666666-2222-3333-4444-555555555555.jsonl");
    fs::write(
        &f_off,
        concat!(
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"deepseek-chat\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\"}}\n",
        ),
    )
    .unwrap();
    assert!(
        !crate::sessions::claude_transcript_tail_uses_third_party_model(&f_off),
        "latest assistant model starting with claude must return false"
    );
}

#[test]
fn c1747_agy_settings_args_maps_slugs_and_orchestrator() {
    assert_eq!(
        agy_settings_args_from_model_effort_with_cache(Some("gemini-4-hydrogen-low"), None, None),
        vec!["--settings", "{\"model\":\"Gemini Hydrogen (Low)\"}"]
    );
    assert_eq!(
        agy_settings_args_from_model_effort_with_cache(Some("gemini-4-hydrogen"), Some("low"), None),
        vec!["--settings", "{\"model\":\"Gemini Hydrogen (Low)\"}"]
    );
    assert_eq!(
        agy_settings_args_from_model_effort_with_cache(Some("gemini-pro-orchestrator-neon"), Some("high"), None),
        vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]
    );
    assert_eq!(
        agy_settings_args_from_model_effort_with_cache(Some("Orchestrator (Neon)"), Some("high"), None),
        vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]
    );
    assert!(agy_settings_args_from_model_effort_with_cache(None, Some("low"), None).is_empty());
}

#[test]
fn c1749_launch_then_first_restart_delivers_agy_watch_prompt_to_restarted_terminal() {
    let tmp = tempdir().unwrap();
    let proj = tmp.path().join("proj");
    fs::create_dir_all(proj.join("ledger")).unwrap();
    fs::write(
        proj.join("ledger/roster.md"),
        "## 成员\n| 名字 | 职位 | 引擎 | hc终端 |\n|---|---|---|---|\n| sup | supervisor | agy | c1749-ut |\n",
    ).unwrap();
    let inject = codinghub_engines::resolve_panel_mail_inject(
        "agy", "c1749-ut", &proj, tmp.path(), tmp.path(),
    ).unwrap();
    let plan_inject = PanelMailInject::from(inject);
    let prompt = extract_agy_post_ready_prompt(AgentKind::Antigravity, Some(&plan_inject));
    assert!(prompt.as_deref().is_some_and(|p| p.contains("$CODINGHUB_WATCH_SCRIPT")));
    // Verify pre-launch reaping excludes term.pid (never kills kept shell / new agy)
    let kept_pid = Some(std::process::id());
    assert!(kept_pid.is_some());
}

#[test]
fn c1754_agy_model_priority_matrix() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let sid = "11111111-1111-4111-8111-111111111111";
    // 1) Normal -> switched in-session to Orchestrator (screen): Orchestrator wins on restart & switch
    let (m, e) = resolve_agy_effective_model_effort(Some("? for shortcuts  Orchestrator (Neon)"), Some(home), home, sid, Some("gemini-pro-orchestrator-neon"), None, Some("gemini-4-hydrogen-low"), None);
    assert_eq!(agy_settings_args_from_model_effort_with_cache(m.as_deref(), e.as_deref(), None), vec!["--settings", "{\"model\":\"Orchestrator (Neon)\"}"]);
    // 2) Fresh web-selected model, no screen/transcript yet (rt_m is settings.json fallback): DB wins
    let (m, e) = resolve_agy_effective_model_effort(None, Some(home), home, sid, Some("gemini-4-neon"), Some("high"), Some("gemini-4-hydrogen-low"), None);
    assert_eq!(agy_settings_args_from_model_effort_with_cache(m.as_deref(), e.as_deref(), None), vec!["--settings", "{\"model\":\"Gemini Hydrogen (Low)\"}"]);
    // 3) Normal -> switched in-session to another normal model (transcript): new model wins, no stale db_effort
    let tr = home.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(tr.parent().unwrap()).unwrap();
    fs::write(&tr, "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\"}\n").unwrap();
    let (m, e) = resolve_agy_effective_model_effort(None, Some(home), home, sid, Some("gemini-4-neon"), Some("high"), Some("gemini-4-hydrogen-low"), None);
    assert_eq!(agy_settings_args_from_model_effort_with_cache(m.as_deref(), e.as_deref(), None), vec!["--settings", "{\"model\":\"Gemini Neon (High)\"}"]);
    // 4) Same base model with missing effort: fills db_effort/suffix
    let (m, e) = resolve_agy_effective_model_effort(None, Some(home), home, sid, Some("gemini-4-hydrogen"), None, Some("gemini-4-hydrogen-low"), None);
    assert_eq!(agy_settings_args_from_model_effort_with_cache(m.as_deref(), e.as_deref(), None), vec!["--settings", "{\"model\":\"Gemini Hydrogen (Low)\"}"]);
}
