//! C1482 §6 非邮局 P3 越权合并补测（P3-1～P3-3，共 3 条）。
//!
//! 每条对应 scratch/test-migration.md §6.2 一节：八引擎 subcli schema
//! 逐字段定稿与全引擎环境剥离矩阵、adopt 转交保留 network 等任务
//! 元数据、commitWorktree 失败保留 worktree 与分支（真 git 仓故障
//! 注入 + 真 runner 落盘）。状态只写 tempfile 隔离目录。

use codinghub_rpc_types::subcli::*;
use codinghub_subcli::adapters::*;
use codinghub_subcli::jobs::*;
use codinghub_subcli::rpc::{SubcliService, SubcliServiceConfig};
use codinghub_subcli::worktree::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

#[test]
fn p3_1_engines_subcli_schema_env_strip_matrix() {
    // 以随仓 bundled engines.json 为定稿源逐字段断言（不依赖宿主发现链）。
    let bundled: Value =
        serde_json::from_str(codinghub_engines::BUNDLED_ENGINES_JSON).expect("bundled engines.json");
    let engines_obj = bundled
        .get("engines")
        .and_then(Value::as_object)
        .expect("engines object");
    let mut ids: Vec<String> = engines_obj.keys().cloned().collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["agy", "claude", "codex", "kimi", "omp", "opencode", "pi", "zcode"],
        "eight engines exactly"
    );

    // canSpawn / canBeSubcli 定稿表。
    let table: &[(&str, bool, bool)] = &[
        ("claude", true, false),
        ("codex", true, false),
        ("agy", true, false),
        ("zcode", false, false),
        ("pi", false, true),
        ("kimi", false, false),
        ("opencode", false, true),
        ("omp", false, true),
    ];
    for (id, can_spawn, can_be) in table {
        let spec = subcli_spec_from_engines(&bundled, id)
            .unwrap_or_else(|| panic!("subcli spec for {id}"));
        assert_eq!(spec.cli, *id);
        assert_eq!(spec.binary, *id, "{id} binary");
        assert_eq!(spec.can_spawn, *can_spawn, "{id} canSpawn");
        assert_eq!(spec.can_be_subcli, *can_be, "{id} canBeSubcli");
        assert_eq!(can_be_subcli(id), *can_be, "{id} live canBeSubcli");
        assert_eq!(can_spawn_subcli(id), *can_spawn, "{id} live canSpawn");
    }
    // 清单精确：可作 subcli 的只有 omp/opencode/pi。
    let mut listed = list_subcli_clis_from_engines(&Some(bundled.clone()));
    listed.sort();
    assert_eq!(listed, vec!["omp", "opencode", "pi"]);
    let mut live = list_subcli_clis();
    live.sort();
    assert_eq!(live, vec!["omp", "opencode", "pi"], "live listing matches bundled");

    // pi 逐字段定稿。
    {
        let s = subcli_spec_from_engines(&bundled, "pi").expect("pi spec");
        assert_eq!(s.adapter, "pi");
        assert_eq!(s.run_template, vec!["-p", "--mode", "json", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files", "--no-mcp", "--no-approve", "--no-tools"]);
        assert_eq!(s.resume_template, vec!["-p", "--mode", "json", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files", "--no-mcp", "--no-approve", "--no-tools", "--session", "{sessionId}"]);
        assert_eq!(s.tools_flag.as_deref(), Some("--tools"));
        assert_eq!(s.model_flag.as_deref(), Some("--model"));
        assert_eq!(s.effort_flag.as_deref(), Some("--thinking"));
        assert_eq!(s.session_dir_flag.as_deref(), Some("--session-dir"));
        assert_eq!(s.role_prompt_flag.as_deref(), Some("--append-system-prompt"));
        assert_eq!(s.effort_format, "");
        assert_eq!(s.agent_flag, None);
        assert_eq!(s.efforts, vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"]);
        assert_eq!(s.tools.get("read").map(String::as_str), Some("read,grep,find,ls"));
        assert_eq!(s.tools.get("write").map(String::as_str), Some("read,bash,edit,write,grep,find,ls"));
        assert_eq!(s.env.get("PI_OFFLINE").map(String::as_str), Some("1"));
        assert_eq!(s.env.get("PI_TELEMETRY").map(String::as_str), Some("0"));
        for key in ["PI_CODING_AGENT_DIR", "PI_PACKAGE_DIR", "OPENCODE_API_KEY", "KIMI_API_KEY", "XIAOMI_TOKEN_PLAN_CN_API_KEY"] {
            assert!(s.env_passthrough.iter().any(|k| k == key), "pi passthrough {key}");
        }
        assert!(s.error_patterns.quota.iter().any(|p| p.contains("quota")), "{:?}", s.error_patterns);
        assert!(s.error_patterns.config.iter().any(|p| p.contains("unauthorized")), "{:?}", s.error_patterns);
    }
    // omp 逐字段定稿。
    {
        let s = subcli_spec_from_engines(&bundled, "omp").expect("omp spec");
        assert_eq!(s.adapter, "omp");
        assert_eq!(s.run_template, vec!["-p", "--mode", "json", "--no-extensions", "--no-skills", "--no-rules", "--no-context-files", "--no-lsp", "--no-tools", "--no-title", "--auto-approve"]);
        assert_eq!(s.resume_template, vec!["-p", "--mode", "json", "--no-extensions", "--no-skills", "--no-rules", "--no-context-files", "--no-lsp", "--no-tools", "--no-title", "--auto-approve", "--resume", "{sessionId}"]);
        assert_eq!(s.tools_flag.as_deref(), Some("--tools"));
        assert_eq!(s.model_flag.as_deref(), Some("--model"));
        assert_eq!(s.effort_flag.as_deref(), Some("--thinking"));
        assert_eq!(s.session_dir_flag.as_deref(), Some("--session-dir"));
        assert_eq!(s.role_prompt_flag.as_deref(), Some("--append-system-prompt"));
        assert_eq!(s.efforts, vec!["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"]);
        assert_eq!(s.tools.get("read").map(String::as_str), Some("read,grep,glob"));
        assert_eq!(s.tools.get("write").map(String::as_str), Some("read,edit,write,bash,grep,glob"));
        assert_eq!(s.env.get("PI_NO_PTY").map(String::as_str), Some("1"));
        assert!(s.env_passthrough.iter().any(|k| k == "OMP_PROFILE"));
        assert!(s.env_passthrough.iter().any(|k| k == "PI_CODING_AGENT_DIR"));
    }
    // opencode 逐字段定稿。
    {
        let s = subcli_spec_from_engines(&bundled, "opencode").expect("opencode spec");
        assert_eq!(s.adapter, "opencode");
        assert_eq!(s.run_template, vec!["run", "--standalone", "--format", "json", "--auto"]);
        assert_eq!(s.resume_template, vec!["run", "--standalone", "--format", "json", "--auto", "--session", "{sessionId}"]);
        assert_eq!(s.model_flag.as_deref(), Some("--model"));
        assert_eq!(s.effort_format, "hashVariant");
        assert_eq!(s.agent_flag.as_deref(), Some("--agent"));
        assert_eq!(s.effort_flag, None);
        assert_eq!(s.tools_flag, None);
        assert_eq!(s.efforts, vec!["minimal", "low", "medium", "high", "xhigh", "max"]);
        assert_eq!(s.agents.get("read").map(String::as_str), Some("subcli-read"));
        assert_eq!(s.agents.get("write").map(String::as_str), Some("subcli-write"));
        assert_eq!(s.tools.get("read").map(String::as_str), Some("read,grep,glob,list"));
        assert_eq!(s.tools.get("write").map(String::as_str), Some("read,edit,write,patch,bash,shell,grep,glob,list"));
        assert_eq!(s.env.get("OPENCODE_DISABLE_AUTOUPDATE").map(String::as_str), Some("1"));
        assert!(s.env_passthrough.iter().any(|k| k == "OPENCODE_CONFIG_CONTENT"));
        assert!(s.env_passthrough.iter().any(|k| k == "OPENCODE_API_KEY"));
    }
    // 不可作 subcli 五家：adapter 回退引擎名、模板空、disableNative 定稿。
    {
        let claude = subcli_spec_from_engines(&bundled, "claude").expect("claude spec");
        assert_eq!(claude.adapter, "claude");
        assert!(claude.run_template.is_empty() && claude.resume_template.is_empty());
        assert_eq!(claude.model_flag, None);
        assert!(claude.agents.is_empty() && claude.env.is_empty() && claude.env_passthrough.is_empty());
        assert_eq!(claude.disable_native_subagent_flags, vec!["--disallowedTools=Agent,Task"]);
        let codex = subcli_spec_from_engines(&bundled, "codex").expect("codex spec");
        assert_eq!(codex.adapter, "codex");
        assert_eq!(codex.disable_native_subagent_flags, vec!["--disable", "multi_agent_v2", "--disable", "multi_agent"]);
        let agy = subcli_spec_from_engines(&bundled, "agy").expect("agy spec");
        assert_eq!(agy.adapter, "agy");
        assert!(agy.disable_native_subagent_flags.is_empty());
        for id in ["zcode", "kimi"] {
            let s = subcli_spec_from_engines(&bundled, id).expect(id);
            assert_eq!(s.adapter, id);
            assert!(s.run_template.is_empty() && s.resume_template.is_empty());
            assert!(s.disable_native_subagent_flags.is_empty());
            assert!(s.env_passthrough.is_empty() && s.tools.is_empty());
        }
    }

    // 全引擎 buildSubcliEnv 白名单剥离矩阵。
    let mut base_env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in [
        ("USER", "demo"),
        ("LOGNAME", "demo"),
        ("SHELL", "/bin/bash"),
        ("LANG", "C.UTF-8"),
        ("LC_ALL", "C.UTF-8"),
        ("PATH", "/usr/bin:/bin"),
        ("XDG_RUNTIME_DIR", "/fake/xdg"),
        ("TMPDIR", "/fake/tmp"),
        ("HOME", "/leak-seat-home"),
        ("OPENCODE_API_KEY", "oc-key"),
        ("PI_CODING_AGENT_DIR", "/pi-dir"),
        ("PI_PACKAGE_DIR", "/pi-pkg"),
        ("OMP_PROFILE", "prof1"),
        ("KIMI_CODE_HOME", "/leak-kimi"),
        ("HC_TERMINAL_ID", "term-leak"),
        ("HC_FOO", "leak"),
        ("HERDR_PANE", "leak"),
        ("HERDR_SOCKET", "leak"),
        ("TMUX", "leak"),
        ("TMUX_PANE", "%9"),
        ("CODINGHUB_PANE_X", "leak"),
        ("CLAUDE_CONFIG_DIR", "/leak/claude-cfg"),
        ("CLAUDE_CODE_TOKEN", "leak"),
        ("AWS_SECRET_ACCESS_KEY", "leak"),
        ("GITHUB_TOKEN", "leak"),
        ("MY_CUSTOM_SECRET", "leak"),
    ] {
        base_env.insert(k.to_string(), v.to_string());
    }
    let mut extra_env: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in [
        ("LEAKED_EXTRA", "kept"),
        ("HC_TERMINAL_ID", "smuggled"),
        ("CLAUDE_SMUG", "smuggled"),
        ("TMUX_SMUG", "smuggled"),
        ("HERDR_SMUG", "smuggled"),
        ("CODINGHUB_PANE_SMUG", "smuggled"),
    ] {
        extra_env.insert(k.to_string(), v.to_string());
    }
    let strip_keys = [
        "HC_TERMINAL_ID", "HC_FOO", "HERDR_PANE", "HERDR_SOCKET", "TMUX", "TMUX_PANE",
        "CODINGHUB_PANE_X", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_TOKEN", "CLAUDE_SMUG",
        "TMUX_SMUG", "HERDR_SMUG", "CODINGHUB_PANE_SMUG",
    ];
    let secret_keys = ["AWS_SECRET_ACCESS_KEY", "GITHUB_TOKEN", "MY_CUSTOM_SECRET", "KIMI_CODE_HOME"];
    for (id, _can_spawn, can_be) in table {
        let env = build_subcli_env(
            id,
            &BuildEnvOpts {
                role: "write".to_string(),
                base_env: base_env.clone(),
                extra_env: extra_env.clone(),
                home: Some("/fake/host-home".to_string()),
                job_id: Some("subx-20260101-000000-ab12".to_string()),
                project_root: Some("/fake/proj".to_string()),
                worktree_port: Some(41001),
                engines_json: Some(bundled.clone()),
                ..Default::default()
            },
        );
        assert_eq!(env.get("HOME").map(String::as_str), Some("/fake/host-home"), "{id} HOME");
        assert_eq!(env.get("PATH").map(String::as_str), Some("/fake/host-home/.cargo/bin:/fake/host-home/.local/bin:/usr/bin:/bin"), "{id} PATH");
        assert_eq!(env.get("USER").map(String::as_str), Some("demo"), "{id} USER");
        assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"), "{id} LANG");
        assert_eq!(env.get("CODINGHUB_SUBCLI_JOB").map(String::as_str), Some("subx-20260101-000000-ab12"), "{id} job");
        assert_eq!(env.get("CODINGHUB_PROJECT_ROOT").map(String::as_str), Some("/fake/proj"), "{id} root");
        assert_eq!(env.get("CODINGHUB_WORKTREE_PORT").map(String::as_str), Some("41001"), "{id} port");
        assert_eq!(env.get("CODINGHUB_TEST").map(String::as_str), Some("1"), "{id} write test mode");
        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"), "{id} TERM");
        assert_eq!(env.get("LEAKED_EXTRA").map(String::as_str), Some("kept"), "{id} non-strip extra kept");
        for k in strip_keys {
            assert!(!env.contains_key(k), "{id} must strip {k}: {env:?}");
        }
        for k in secret_keys {
            assert!(!env.contains_key(k), "{id} must not pass secret {k}");
        }
        // passthrough 只随本引擎 spec。
        let has_oc = env.contains_key("OPENCODE_API_KEY");
        let has_pi_dir = env.contains_key("PI_CODING_AGENT_DIR");
        let has_omp_profile = env.contains_key("OMP_PROFILE");
        match *id {
            "pi" => {
                assert!(has_oc && has_pi_dir, "pi passthrough: {env:?}");
                assert!(env.contains_key("PI_PACKAGE_DIR"));
                assert!(!has_omp_profile, "pi must not receive OMP_PROFILE");
                assert_eq!(env.get("PI_OFFLINE").map(String::as_str), Some("1"));
                assert_eq!(env.get("PI_TELEMETRY").map(String::as_str), Some("0"));
            }
            "omp" => {
                assert!(has_oc && has_pi_dir && has_omp_profile, "omp passthrough: {env:?}");
                assert_eq!(env.get("PI_NO_PTY").map(String::as_str), Some("1"));
            }
            "opencode" => {
                assert!(has_oc, "opencode passthrough OPENCODE_API_KEY");
                assert!(!has_pi_dir && !has_omp_profile, "opencode passthrough isolation");
                assert_eq!(env.get("OPENCODE_DISABLE_AUTOUPDATE").map(String::as_str), Some("1"));
            }
            _ => {
                assert!(!has_oc && !has_pi_dir && !has_omp_profile, "{id} receives no engine passthrough: {env:?}");
                assert!(!env.contains_key("PI_OFFLINE") && !env.contains_key("PI_NO_PTY"));
                assert!(!env.contains_key("OPENCODE_DISABLE_AUTOUPDATE"));
            }
        }
        let _ = can_be;
    }
    // read 角色不进 test mode（write 才置位）。
    let read_env = build_subcli_env(
        "opencode",
        &BuildEnvOpts {
            role: "read".to_string(),
            base_env: base_env.clone(),
            home: Some("/fake/host-home".to_string()),
            engines_json: Some(bundled),
            ..Default::default()
        },
    );
    assert!(!read_env.contains_key("CODINGHUB_TEST"), "read role has no test mode");
    assert!(!read_env.contains_key("CLAUDE_CODE_TOKEN"));
}

const ROSTER_ADOPT: &str = "\
mode: M
full_access: true
verifier_mode: leader

## 成员
| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 状态 | 备注 |
|---|---|---|---|---|---|---|
| leaderA | leader | claude | term-leader | nat-leader | 在线 |  |
| supA | supervisor | claude | term-supA | nat-supA | 在线 |  |
| supB | supervisor | pi | term-supB | nat-supB | 在线 |  |
| human | human | — | — | — | — | 宿主机 |

## subcli
max_running: 9
max_write: 9
timeout_minutes: 5
stall_minutes: 5
max_attempts: 2
backend: tmux
";

fn leader_caller(root: &Path) -> VerifiedCaller {
    VerifiedCaller {
        seat: Some("leaderA".to_string()),
        position: Some("leader".to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some("term-leader".to_string()),
        cwd: root.to_path_buf(),
        project_root: Some(root.to_path_buf()),
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

#[test]
fn p3_2_adopt_preserves_network_and_task_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("ledger")).expect("ledger");
    std::fs::write(root.join("ledger/roster.md"), ROSTER_ADOPT).expect("roster");

    let job_id = "suba-20261224-120000-ab12";
    let mut meta: SubcliJobMeta = serde_json::from_value(json!({
        "job": job_id,
        "subcli": "suba",
        "parentName": "supA",
        "parentTerm": "term-supA",
        "parentNativeId": "nat-supA",
        "parentPosition": "supervisor",
        "network": {"mode": "on", "level": 2},
        "effectiveNetwork": true,
        "cli": "pi",
        "model": "demo-model",
        "effort": "high",
        "role": "write",
        "title": "保留元数据探针",
        "cwd": "repo",
        "repo": "repo",
        "worktree": "/fake/wt-subx",
        "branch": "subcli/subx",
        "baseSha": "abc123def456",
        "baseBranch": "main",
        "seededPaths": ["seed.txt"],
        "worktreePort": 41001,
        "timeoutMinutes": 7,
        "stallMinutes": 3,
        "verify": ["test -f hello.txt"],
        "files": ["hello.txt"],
        "tmuxWindow": "win-supA",
        "status": "failed",
        "attempts": 1,
        "maxAttempts": 2,
        "createdAt": "2026-12-24T00:00:00.000Z",
        "notify": "none"
    }))
    .expect("meta value");
    meta.job = job_id.to_string();
    let task_text = "---\ntitle: 保留元数据探针\nrole: write\n---\n\n正文。\n";
    init_job_directory(&root, &meta, task_text).expect("init job dir");
    let before = read_job_meta(&job_dir_for(&root, job_id))
        .expect("read meta")
        .expect("meta exists");
    assert_eq!(before.network, Some(Some(json!({"mode": "on", "level": 2}))));
    assert_eq!(before.effective_network, Some(Some(true)));

    let service = SubcliService::new(SubcliServiceConfig {
        project_root: Some(root.clone()),
        env: BTreeMap::new(),
        install_root: None,
        tmux_socket: None,
        hc_bin: None,
        pane_bin: None,
        policy_path: None,
        backend: None,
        mail_notifier: None,
    });
    let caller = leader_caller(&root);
    let adopted = service
        .adopt(
            Some(&caller),
            &SubcliAdoptParams {
                project_root: Some(root.to_string_lossy().to_string()),
                job: job_id.to_string(),
                to: "supB".to_string(),
                extra: Default::default(),
            },
        )
        .expect("adopt to supB");
    assert!(adopted.ok, "{adopted:?}");
    assert_eq!(adopted.from.as_deref(), Some("supA"));
    assert_eq!(adopted.to, "supB");
    assert_eq!(adopted.by.as_deref(), Some("leaderA"));

    let after = read_job_meta(&job_dir_for(&root, job_id))
        .expect("read meta")
        .expect("meta exists");
    // 父级字段按预期变更。
    assert_eq!(after.parent_name, "supB");
    assert_eq!(after.parent_term, "term-supB");
    assert_eq!(after.parent_native_id, "nat-supB");
    assert_eq!(after.parent_position, Some(Some("supervisor".to_string())));
    // network 等任务元数据逐字不变。
    assert_eq!(after.network, before.network, "network preserved verbatim");
    assert_eq!(after.effective_network, before.effective_network, "effectiveNetwork preserved");
    assert_eq!(
        serde_json::to_value(&after.network).expect("network value"),
        serde_json::to_value(&before.network).expect("before value")
    );
    assert_eq!(after.cli, before.cli);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.role, before.role);
    assert_eq!(after.title, before.title);
    assert_eq!(after.subcli, before.subcli);
    assert_eq!(after.cwd, before.cwd);
    assert_eq!(after.repo, before.repo);
    assert_eq!(after.worktree, before.worktree);
    assert_eq!(after.branch, before.branch);
    assert_eq!(after.base_sha, before.base_sha);
    assert_eq!(after.base_branch, before.base_branch);
    assert_eq!(after.seeded_paths, before.seeded_paths);
    assert_eq!(after.worktree_port, before.worktree_port);
    assert_eq!(after.timeout_minutes, before.timeout_minutes);
    assert_eq!(after.stall_minutes, before.stall_minutes);
    assert_eq!(after.verify, before.verify);
    assert_eq!(after.files, before.files);
    assert_eq!(after.status, before.status);
    assert_eq!(after.attempts, before.attempts);
    assert_eq!(after.max_attempts, before.max_attempts);
    assert_eq!(after.tmux_window, before.tmux_window);
    assert_eq!(after.created_at, before.created_at);
    let adoptions = after
        .adoptions
        .clone()
        .flatten()
        .expect("adoptions trail");
    assert_eq!(adoptions.len(), 1);
    assert_eq!(adoptions[0].from.clone().flatten().as_deref(), Some("supA"));
    assert_eq!(adoptions[0].to.clone().flatten().as_deref(), Some("supB"));
    assert_eq!(adoptions[0].by.clone().flatten().as_deref(), Some("leaderA"));
    assert!(adoptions[0].at.clone().flatten().is_some_and(|s| !s.is_empty()));

    // 再次转交回 supA：元数据仍逐字不变，adoptions 累积到 2 条。
    let adopted2 = service
        .adopt(
            Some(&caller),
            &SubcliAdoptParams {
                project_root: Some(root.to_string_lossy().to_string()),
                job: job_id.to_string(),
                to: "supA".to_string(),
                extra: Default::default(),
            },
        )
        .expect("adopt back to supA");
    assert!(adopted2.ok, "{adopted2:?}");
    let after2 = read_job_meta(&job_dir_for(&root, job_id))
        .expect("read meta")
        .expect("meta exists");
    assert_eq!(after2.parent_name, "supA");
    assert_eq!(after2.network, before.network, "network preserved after second adopt");
    assert_eq!(after2.effective_network, before.effective_network);
    assert_eq!(after2.cli, before.cli);
    assert_eq!(after2.model, before.model);
    assert_eq!(after2.effort, before.effort);
    assert_eq!(after2.title, before.title);
    assert_eq!(after2.worktree, before.worktree);
    assert_eq!(after2.branch, before.branch);
    assert_eq!(after2.base_sha, before.base_sha);
    assert_eq!(after2.seeded_paths, before.seeded_paths);
    assert_eq!(after2.timeout_minutes, before.timeout_minutes);
    assert_eq!(after2.verify, before.verify);
    assert_eq!(after2.files, before.files);
    assert_eq!(after2.tmux_window, before.tmux_window);
    let trail2 = after2.adoptions.clone().flatten().expect("trail");
    assert_eq!(trail2.len(), 2);
    assert_eq!(trail2[1].from.clone().flatten().as_deref(), Some("supB"));
    assert_eq!(trail2[1].to.clone().flatten().as_deref(), Some("supA"));
}

/// Runs a git command in `cwd`, asserting success.
fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn p3_3_commit_failure_preserves_worktree_and_branch() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("ledger")).expect("ledger");
        std::fs::write(root.join("ledger/roster.md"), ROSTER_ADOPT).expect("roster");
        std::fs::create_dir_all(root.join("config")).expect("config");
        std::fs::write(
            root.join("config/subcli-policy.toml"),
            "schema_version = 1\n\n[defaults]\nallowed_read_dirs = [\"repo\", \"ref\", \"download\", \"tmp\", \"release\"]\nforbidden_dirs = [\"ledger\", \"work\", \".agents\", \".ovis\"]\n\n[profiles.default.read]\nnetwork = false\nallow_task_network_override = true\n\n[profiles.default.write]\nnetwork = false\nallow_task_network_override = false\nwrite_scope = \"worktree\"\n\n[profiles.supervisor.read]\nnetwork = false\nallow_task_network_override = true\n",
        )
        .expect("policy");
        std::fs::create_dir_all(root.join("work/stages/185-m3b")).expect("stage");
        std::fs::write(root.join("work/stages/185-m3b/contract.md"), "# stage\n").expect("contract");

        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        git_ok(&repo, &["init", "--initial-branch=main"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        git_ok(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("hello.txt"), "hello base\n").expect("hello");
        git_ok(&repo, &["add", "hello.txt"]);
        git_ok(
            &repo,
            &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "init"],
        );
        let base_head = git_ok(&repo, &["rev-parse", "HEAD"]).trim().to_string();

        // 安装根 + 真角色提示词（frontmatter 须剥离，与 tmux_e2e 同夹具口径）。
        let install_root = root.join("install");
        let roles_dir = install_root.join("scripts/subcli/roles");
        std::fs::create_dir_all(&roles_dir).expect("roles");
        std::fs::write(
            roles_dir.join("read.md"),
            "---\nname: subcli-read\ndescription: FIXTURE-FRONTMATTER\n---\n\nFIXTURE-READ-PROMPT read body.\n",
        )
        .expect("read role");
        std::fs::write(
            roles_dir.join("write.md"),
            "---\nname: subcli-write\ndescription: FIXTURE-FRONTMATTER\n---\n\nFIXTURE-WRITE-PROMPT write body.\n",
        )
        .expect("write role");

        // 假 opencode：改 hello.txt 并吐 stop 事件。
        let fake_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_dir).expect("fakebin");
        let fake_cli = fake_dir.join("fake-opencode.sh");
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nprintf 'changed by fake subcli\\n' > hello.txt\nprintf '%s\\n' '{\"timestamp\":1766500000000,\"type\":\"step_start\",\"sessionID\":\"ses_fake_1\",\"part\":{\"id\":\"prt_1\"}}'\nprintf '%s\\n' '{\"timestamp\":1766500000100,\"type\":\"text\",\"sessionID\":\"ses_fake_1\",\"part\":{\"messageID\":\"msg_1\",\"text\":\"fake done\"}}'\nprintf '%s\\n' '{\"timestamp\":1766500000300,\"type\":\"step_finish\",\"sessionID\":\"ses_fake_1\",\"part\":{\"reason\":\"stop\",\"cost\":0,\"tokens\":{\"input\":10,\"output\":5,\"cache\":{\"read\":0,\"write\":0},\"reasoning\":0}}}'\n",
        )
        .expect("fake cli");
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cli");

        let job_id = "suba-20261225-120000-cd34";
        let created = create_worktree(&CreateWorktreeOpts {
            project_root: root.clone(),
            repo_dir: repo.clone(),
            job_id: job_id.to_string(),
            allow_dirty_base: false,
            seeds: SeedSelection::List(vec![]),
            port: Some(41001),
            setup_hook: String::new(),
            setup_timeout_ms: 10_000,
            include_budget: IncludeBudget::default(),
            base_env: BTreeMap::new(),
        })
        .expect("create worktree");
        let wt_dir = created.worktree_dir.clone();
        let branch = created.branch.clone();
        assert!(wt_dir.exists(), "worktree created at {}", wt_dir.display());
        assert!(branch_exists(&repo, &branch), "branch created: {branch}");
        assert_eq!(created.base_sha, base_head);

        // 真 git 故障注入：pre-commit hook 恒失败。
        let hook_path = repo.join(".git/hooks/pre-commit");
        std::fs::write(&hook_path, "#!/bin/sh\necho hook-boom >&2\nexit 1\n").expect("hook");
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod hook");

        // 直接 commit_worktree：Err commit_failed 且现场保留。
        std::fs::write(wt_dir.join("hello.txt"), "manual change before runner\n").expect("wt edit");
        let direct = commit_worktree(&CommitWorktreeOpts {
            worktree_dir: wt_dir.clone(),
            job_id: job_id.to_string(),
            subcli_name: "suba".to_string(),
            title: "故障注入探针".to_string(),
            seeded_paths: vec![],
        });
        let direct_err = direct.expect_err("hook failure must fail commit");
        assert_eq!(direct_err.reason.as_deref(), Some("commit_failed"), "{direct_err}");
        assert!(direct_err.message.contains("hook-boom"), "{}", direct_err.message);
        assert!(wt_dir.exists(), "worktree dir preserved after direct commit failure");
        assert!(branch_exists(&repo, &branch), "branch preserved after direct commit failure");
        assert_eq!(
            git_ok(&wt_dir, &["rev-parse", "HEAD"]).trim(),
            base_head,
            "no commit landed in worktree branch"
        );

        // 经真 runner 落盘：终局 meta 标 failed/commit_failed 且保留现场。
        let mut meta: SubcliJobMeta = serde_json::from_value(json!({
            "job": job_id,
            "subcli": "suba",
            "parentName": "supA",
            "parentTerm": "term-supA",
            "parentNativeId": "nat-supA",
            "parentPosition": "supervisor",
            "cli": "opencode",
            "model": "demo-model",
            "effort": "",
            "role": "write",
            "title": "故障注入探针",
            "cwd": "repo",
            "repo": "repo",
            "status": "pending",
            "createdAt": "2026-12-25T00:00:00.000Z",
            "notify": "none"
        }))
        .expect("meta value");
        meta.job = job_id.to_string();
        meta.worktree = Some(Some(wt_dir.to_string_lossy().to_string()));
        meta.branch = Some(Some(branch.clone()));
        meta.base_sha = Some(Some(base_head.clone()));
        meta.base_branch = Some(Some(created.base_branch.clone().expect("base branch")));
        meta.worktree_port = Some(Some(41001));
        let task_text = "---\ntitle: 故障注入探针\nrole: write\nfiles:\n  - hello.txt\n---\n\n修改 hello.txt 并保持文件存在。\n";
        init_job_directory(&root, &meta, task_text).expect("init job dir");

        let fake_home = root.join("home");
        std::fs::create_dir_all(&fake_home).expect("fake home");
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "TERM"] {
            if let Ok(v) = std::env::var(key) {
                env.insert(key.to_string(), v);
            }
        }
        env.insert("HOME".to_string(), fake_home.to_string_lossy().to_string());
        env.insert(
            "CODINGHUB_SUBCLI_POLICY_PATH".to_string(),
            root.join("config/subcli-policy.toml").to_string_lossy().to_string(),
        );
        env.insert(
            "CODINGHUB_INSTALL_ROOT".to_string(),
            install_root.to_string_lossy().to_string(),
        );
        env.insert(
            "CODINGHUB_SUBCLI_BIN_OPENCODE".to_string(),
            fake_cli.to_string_lossy().to_string(),
        );
        env.insert("CODINGHUB_SUBCLI_RETRY_WAIT_MS".to_string(), "10".to_string());
        env.insert("CODINGHUB_SUBCLI_TIMEOUT_MS".to_string(), "60000".to_string());
        env.insert("CODINGHUB_SUBCLI_STALL_MS".to_string(), "60000".to_string());
        env.insert("CODINGHUB_SUBCLI_VERIFY_TIMEOUT_MS".to_string(), "60000".to_string());
        env.insert("CODINGHUB_SUBCLI_KILL_GRACE_MS".to_string(), "2000".to_string());
        env.insert("CODINGHUB_SUBCLI_RATE_LIMIT_WAIT_MS".to_string(), "10".to_string());

        let finished = codinghub_subcli::runner::run_pane_with_env(&root, job_id, &env)
            .expect("run pane settles (not a panic)");
        assert_eq!(finished.status, "failed", "{finished:?}");
        assert_eq!(
            opt_str(&finished.reason),
            Some("commit_failed"),
            "runner must mark commit_failed: {finished:?}"
        );
        let err_text = opt_str(&finished.error_message).unwrap_or_default().to_string();
        assert!(err_text.contains("提交失败"), "error mentions commit failure: {err_text}");
        assert!(err_text.contains("保留"), "error says scene preserved: {err_text}");
        assert!(wt_dir.exists(), "worktree dir preserved after runner commit failure");
        assert!(branch_exists(&repo, &branch), "branch preserved after runner commit failure");
        let hello = std::fs::read_to_string(wt_dir.join("hello.txt")).expect("hello preserved");
        assert_eq!(hello, "changed by fake subcli\n");
        assert_eq!(
            git_ok(&wt_dir, &["rev-parse", "HEAD"]).trim(),
            base_head,
            "branch head unchanged (no commit landed)"
        );
        // 落盘 meta 与返回一致。
        let persisted = read_job_meta(&job_dir_for(&root, job_id))
            .expect("read persisted")
            .expect("persisted meta");
        assert_eq!(persisted.status, "failed");
        assert_eq!(opt_str(&persisted.reason), Some("commit_failed"));
    }
}
