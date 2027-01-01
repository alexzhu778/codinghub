//! Adapter argv/env + event parsing tests against desensitized
//! fixtures (see tests/fixtures/README.md for sources).

use codinghub_subcli::adapters::*;
use codinghub_subcli::policy::{ResolvePolicyOpts, load_subcli_policy, resolve_subcli_policy_from};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixture_lines(name: &str) -> Vec<String> {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap();
    text.lines().map(str::to_string).collect()
}

fn base_env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::from([
        ("PATH".to_string(), "/usr/bin".to_string()),
        ("HOME".to_string(), "/home/demo".to_string()),
        ("LANG".to_string(), "C.UTF-8".to_string()),
        ("HC_TERMINAL_ID".to_string(), "term-supA".to_string()),
        ("TMUX_PANE".to_string(), "%1".to_string()),
    ]);
    for (k, v) in pairs {
        env.insert(k.to_string(), v.to_string());
    }
    env
}

/// Process-wide fixture install root with REAL role prompt files
/// (frontmatter must be stripped; there is no fallback text).
fn test_install_root() -> PathBuf {
    use std::sync::OnceLock;
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("ch185-adapter-roles-{}", std::process::id()));
        let roles = root.join("scripts").join("subcli").join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(
            roles.join("read.md"),
            "---\nname: subcli-read\ndescription: FRONTMATTER-ONLY-TOKEN\n---\n\nTEST-READ-PROMPT read body.\n",
        )
        .unwrap();
        std::fs::write(
            roles.join("write.md"),
            "---\nname: subcli-write\ndescription: FRONTMATTER-ONLY-TOKEN\n---\n\nTEST-WRITE-PROMPT write body.\n",
        )
        .unwrap();
        root
    })
    .clone()
}

fn argv_opts(role: &str) -> BuildArgvOpts {
    BuildArgvOpts {
        role: role.to_string(),
        base_env: base_env(&[]),
        job_id: Some("subcliA-20261224-120000-ab12".to_string()),
        worktree_port: Some(41001),
        install_root: Some(test_install_root()),
        ..Default::default()
    }
}

#[test]
fn opencode_fixture_parsing() {
    let parsed = parse_events("opencode", &fixture_lines("opencode-events.jsonl")).unwrap();
    assert_eq!(parsed.session_id.as_deref(), Some("ses_demo_opencode_1"));
    assert_eq!(parsed.final_text, "已完成只读检查。 证据见 src/lib.rs:10。");
    assert_eq!(parsed.usage.input, 120);
    assert_eq!(parsed.usage.output, 30);
    assert_eq!(parsed.usage.cache_read, 10);
    assert_eq!(parsed.usage.cache_write, 2);
    assert_eq!(parsed.usage.reasoning, 5);
    assert_eq!(parsed.usage.total_tokens, 167);
    assert!((parsed.usage.cost - 0.5).abs() < 1e-9);
    assert!(parsed.settled);
    assert_eq!(parsed.stop_reason.as_deref(), Some("stop"));
    assert_eq!(parsed.tool_calls.len(), 1);
    assert_eq!(parsed.tool_calls[0].name, "read");
    assert_eq!(parsed.tool_calls[0].status, "completed");
    let rpc = parsed.usage.to_rpc_usage();
    assert_eq!(rpc.total_tokens, 167);
}

#[test]
fn canbe_false_engines_rejected_in_parse_and_argv() {
    // engines.json: claude/codex/agy have canBeSubcli=false — the
    // legacy JS throws for both buildSubcliArgv and parseEvents.
    for engine in ["claude", "codex", "agy"] {
        let err = parse_events(engine, &["{\"type\":\"session\"}".to_string()])
            .unwrap_err();
        assert!(err.message.contains("Unsupported subcli adapter"), "{engine}: {err}");
        let err = build_subcli_argv(engine, &argv_opts("read")).unwrap_err();
        assert!(err.message.contains("cannot run as subcli"), "{engine}: {err}");
    }
}

#[test]
fn pi_and_omp_fixture_parsing() {
    let parsed = parse_events("pi", &fixture_lines("pi-events.jsonl")).unwrap();
    assert_eq!(parsed.session_id.as_deref(), Some("pi_demo_1"));
    assert_eq!(parsed.final_text, "Pi 结论：完成。");
    assert_eq!(parsed.usage.input, 10);
    assert_eq!(parsed.usage.total_tokens, 21);
    assert!((parsed.usage.cost - 0.1).abs() < 1e-9);
    // omp shares the pi parser; agent_end with isTerminal settles.
    let omp_lines = vec![
        fixture_lines("pi-events.jsonl")[0].clone(),
        "{\"type\":\"agent_end\",\"isTerminal\":true}".to_string(),
    ];
    let omp = parse_events("omp", &omp_lines).unwrap();
    assert!(omp.settled);
    // Unknown engine is an error, malformed lines are tolerated.
    assert!(parse_events("nosuchengine", &omp_lines).is_err());
    let tolerant = parse_events("pi", &["not json".to_string(), "{broken".to_string()]).unwrap();
    assert_eq!(tolerant.event_count, 0);
}

#[test]
fn opencode_argv_env_write_disconnected() {
    let mut opts = argv_opts("write");
    opts.model = Some("demo-model".to_string());
    opts.effort = Some("high".to_string());
    opts.prompt = "做任务".to_string();
    opts.extra_env
        .insert("LEAKED_SECRET_ENV".to_string(), "x".to_string());
    // CLAUDE* keys must be stripped even if smuggled via extra env.
    opts.extra_env
        .insert("CLAUDE_CODE_TOKEN".to_string(), "x".to_string());
    let built = build_subcli_argv("opencode", &opts).unwrap();
    assert_eq!(built.bin, "opencode");
    assert!(built.argv.contains(&"run".to_string()));
    // hashVariant effort: model#effort as a single --model value.
    let model_idx = built.argv.iter().position(|a| a == "--model").unwrap();
    assert_eq!(built.argv[model_idx + 1], "demo-model#high");
    let agent_idx = built.argv.iter().position(|a| a == "--agent").unwrap();
    assert_eq!(built.argv[agent_idx + 1], "subcli-write");
    assert_eq!(built.argv.last().unwrap(), "做任务");
    assert!(built.argv.contains(&"--".to_string()));
    // Env: write test mode + port + job; strip keys removed.
    assert_eq!(
        built.env.get("CODINGHUB_TEST").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        built.env.get("CODINGHUB_WORKTREE_PORT").map(String::as_str),
        Some("41001")
    );
    assert_eq!(
        built.env.get("CODINGHUB_SUBCLI_JOB").map(String::as_str),
        Some("subcliA-20261224-120000-ab12")
    );
    assert!(!built.env.contains_key("HC_TERMINAL_ID"));
    assert!(!built.env.contains_key("TMUX_PANE"));
    assert!(!built.env.contains_key("CLAUDE_CODE_TOKEN"));
    // OpenCode config content: write agent with network tools denied.
    let content = built.env.get("OPENCODE_CONFIG_CONTENT").unwrap();
    let parsed: serde_json::Value = serde_json::from_str(content).unwrap();
    assert_eq!(parsed["agent"]["subcli-write"]["permission"]["*"], "allow");
    assert_eq!(parsed["agent"]["subcli-read"]["permission"]["bash"], "deny");
    // Real role files are read and frontmatter stripped.
    assert_eq!(
        parsed["agent"]["subcli-write"]["prompt"],
        "TEST-WRITE-PROMPT write body."
    );
    assert_eq!(
        parsed["agent"]["subcli-read"]["prompt"],
        "TEST-READ-PROMPT read body."
    );
    assert!(!content.contains("FRONTMATTER-ONLY-TOKEN"), "{content}");
}

#[test]
fn read_env_has_no_test_mode() {
    let built = build_subcli_argv("opencode", &argv_opts("read")).unwrap();
    assert!(!built.env.contains_key("CODINGHUB_TEST"));
    let agent_idx = built.argv.iter().position(|a| a == "--agent").unwrap();
    assert_eq!(built.argv[agent_idx + 1], "subcli-read");
}

fn leader_read_policy(
    adapter: &str,
    project_root: &Path,
) -> codinghub_subcli::policy::ResolvedPolicy {
    let policy_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config/subcli-policy.toml");
    let policy = load_subcli_policy(&policy_path).unwrap();
    resolve_subcli_policy_from(
        &policy,
        &ResolvePolicyOpts {
            parent_position: "leader".to_string(),
            role: "read".to_string(),
            adapter: adapter.to_string(),
            task_network: None,
            project_root: project_root.to_path_buf(),
            worktree_dir: PathBuf::new(),
        },
    )
    .unwrap()
}

#[test]
fn pi_network_extension_and_tools() {
    let home = tempfile::tempdir().unwrap();
    let ext = home
        .path()
        .join(".pi/agent/npm/node_modules/pi-web-access/dist/index.js");
    std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
    std::fs::write(&ext, "// ext").unwrap();
    let mut opts = argv_opts("read");
    opts.base_env = base_env(&[("HOME", home.path().to_str().unwrap())]);
    opts.home = Some(home.path().to_string_lossy().into_owned());
    opts.policy = Some(leader_read_policy("pi", home.path()));
    let built = build_subcli_argv("pi", &opts).unwrap();
    let ext_idx = built.argv.iter().position(|a| a == "-e").expect("-e flag");
    assert!(built.argv[ext_idx + 1].ends_with("dist/index.js"));
    assert_eq!(
        built
            .env
            .get("PI_WEB_ACCESS_RETRIEVAL_ONLY")
            .map(String::as_str),
        Some("1")
    );
    let tools_idx = built.argv.iter().position(|a| a == "--tools").unwrap();
    let tools = &built.argv[tools_idx + 1];
    assert!(tools.contains("web_search"), "{tools}");
    assert!(!tools.split(',').any(|t| t == "bash"), "{tools}");
    assert!(tools.starts_with("read,grep,find,ls"), "{tools}");
}

fn pi_policy_for(
    pos: &str,
    role: &str,
    project_root: &Path,
) -> codinghub_subcli::policy::ResolvedPolicy {
    let policy_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config/subcli-policy.toml");
    let policy = load_subcli_policy(&policy_path).unwrap();
    resolve_subcli_policy_from(
        &policy,
        &ResolvePolicyOpts {
            parent_position: pos.to_string(),
            role: role.to_string(),
            adapter: "pi".to_string(),
            task_network: None,
            project_root: project_root.to_path_buf(),
            worktree_dir: PathBuf::new(),
        },
    )
    .unwrap()
}

fn ext_args(argv: &[String]) -> Vec<String> {
    argv.windows(2)
        .filter_map(|w| (w[0] == "-e").then(|| w[1].clone()))
        .collect()
}

#[test]
fn pi_command_code_extension_allowlist() {
    let empty_home = tempfile::tempdir().unwrap();
    // (a) pi-command-code not installed -> no -e, no error.
    let mut missing = argv_opts("read");
    missing.base_env = base_env(&[("HOME", empty_home.path().to_str().unwrap())]);
    missing.home = Some(empty_home.path().to_string_lossy().into_owned());
    missing.model = Some("command-code/meta/muse-ember".to_string());
    missing.policy = Some(pi_policy_for("supervisor", "read", empty_home.path()));
    let built = build_subcli_argv("pi", &missing).unwrap();
    assert!(built.argv.contains(&"--no-extensions".to_string()));
    assert!(ext_args(&built.argv).is_empty(), "{:?}", built.argv);

    // Install both pi-web-access and pi-command-code.
    let home = tempfile::tempdir().unwrap();
    let web_ext = home
        .path()
        .join(".pi/agent/npm/node_modules/pi-web-access/dist/index.js");
    let cc_ext = home
        .path()
        .join(".pi/agent/npm/node_modules/pi-command-code/dist/index.js");
    std::fs::create_dir_all(web_ext.parent().unwrap()).unwrap();
    std::fs::write(&web_ext, "// web").unwrap();
    std::fs::create_dir_all(cc_ext.parent().unwrap()).unwrap();
    std::fs::write(&cc_ext, "// cc").unwrap();

    // (b) Non-command-code model -> no pi-command-code -e.
    let mut other_model = argv_opts("write");
    other_model.base_env = base_env(&[("HOME", home.path().to_str().unwrap())]);
    other_model.home = Some(home.path().to_string_lossy().into_owned());
    other_model.model = Some("deepseek/deepseek-v4.1-flash".to_string());
    other_model.policy = Some(pi_policy_for("default", "write", home.path()));
    let built = build_subcli_argv("pi", &other_model).unwrap();
    assert!(built.argv.contains(&"--no-extensions".to_string()));
    assert!(ext_args(&built.argv).is_empty(), "{:?}", built.argv);

    // (c) role: write + network=false + command-code/* -> -e pi-command-code only, no extra tools, offline.
    let mut write_cc = argv_opts("write");
    write_cc.base_env = base_env(&[("HOME", home.path().to_str().unwrap())]);
    write_cc.home = Some(home.path().to_string_lossy().into_owned());
    write_cc.model = Some("command-code/meta/muse-ember".to_string());
    let write_policy = pi_policy_for("default", "write", home.path());
    assert!(!write_policy.network);
    write_cc.policy = Some(write_policy);
    let built = build_subcli_argv("pi", &write_cc).unwrap();
    assert!(built.argv.contains(&"--no-extensions".to_string()));
    let exts = ext_args(&built.argv);
    assert_eq!(exts.len(), 1, "{exts:?}");
    assert!(exts[0].ends_with("pi-command-code/dist/index.js"), "{exts:?}");
    assert!(!built.env.contains_key("PI_WEB_ACCESS_RETRIEVAL_ONLY"));
    let tools_idx = built.argv.iter().position(|a| a == "--tools").unwrap();
    let tools = &built.argv[tools_idx + 1];
    assert!(!tools.contains("web_search"), "{tools}");

    // role: read + network=false + command-code/* -> only pi-command-code -e.
    let mut read_offline = argv_opts("read");
    read_offline.base_env = base_env(&[("HOME", home.path().to_str().unwrap())]);
    read_offline.home = Some(home.path().to_string_lossy().into_owned());
    read_offline.model = Some("command-code/meta/muse-ember".to_string());
    read_offline.policy = Some(pi_policy_for("supervisor", "read", home.path()));
    let built = build_subcli_argv("pi", &read_offline).unwrap();
    assert!(built.argv.contains(&"--no-extensions".to_string()));
    let exts = ext_args(&built.argv);
    assert_eq!(exts.len(), 1, "{exts:?}");
    assert!(exts[0].ends_with("pi-command-code/dist/index.js"), "{exts:?}");
    assert!(!built.env.contains_key("PI_WEB_ACCESS_RETRIEVAL_ONLY"));
    let tools_idx = built.argv.iter().position(|a| a == "--tools").unwrap();
    assert!(!built.argv[tools_idx + 1].contains("web_search"));

    // role: read + network=true + command-code/* -> BOTH -e flags injected cleanly.
    let mut read_net = argv_opts("read");
    read_net.base_env = base_env(&[("HOME", home.path().to_str().unwrap())]);
    read_net.home = Some(home.path().to_string_lossy().into_owned());
    read_net.model = Some("command-code/meta/muse-ember".to_string());
    read_net.policy = Some(pi_policy_for("leader", "read", home.path()));
    let built = build_subcli_argv("pi", &read_net).unwrap();
    assert!(built.argv.contains(&"--no-extensions".to_string()));
    let exts = ext_args(&built.argv);
    assert_eq!(exts.len(), 2, "{exts:?}");
    assert!(exts.iter().any(|e| e.ends_with("pi-web-access/dist/index.js")));
    assert!(exts.iter().any(|e| e.ends_with("pi-command-code/dist/index.js")));
    assert_eq!(
        built
            .env
            .get("PI_WEB_ACCESS_RETRIEVAL_ONLY")
            .map(String::as_str),
        Some("1")
    );
    let tools_idx = built.argv.iter().position(|a| a == "--tools").unwrap();
    assert!(built.argv[tools_idx + 1].contains("web_search"));
}

#[test]
fn omp_network_tools_merge_and_resume() {
    // omp read+network merges policy network tools.
    let mut omp_opts = argv_opts("read");
    omp_opts.policy = Some(leader_read_policy("omp", Path::new("/tmp")));
    let omp = build_subcli_argv("omp", &omp_opts).unwrap();
    let tools_idx = omp.argv.iter().position(|a| a == "--tools").unwrap();
    assert!(
        omp.argv[tools_idx + 1].contains("web_search"),
        "{:?}",
        omp.argv
    );
    // Resume requires a session id for allowed engines too.
    let mut resume = argv_opts("read");
    resume.mode = "resume".to_string();
    assert!(build_subcli_argv("omp", &resume).is_err());
    resume.session_id = Some("omp_demo_1".to_string());
    let resumed = build_subcli_argv("omp", &resume).unwrap();
    assert!(resumed.argv.contains(&"omp_demo_1".to_string()));
}

#[test]
fn error_classification_and_needs_context() {
    assert_eq!(
        classify_error("pi", "429 too many requests"),
        ErrorClass::RateLimit
    );
    assert_eq!(
        classify_error("pi", "credit balance exhausted"),
        ErrorClass::Quota
    );
    assert_eq!(
        classify_error("pi", "insufficient_quota for billing"),
        ErrorClass::Quota
    );
    assert_eq!(
        classify_error("opencode", "401 invalid api key"),
        ErrorClass::Config
    );
    assert_eq!(
        classify_error("nosuchengine", "something odd happened"),
        ErrorClass::Transient
    );
    assert_eq!(classify_error("pi", ""), ErrorClass::Transient);
    assert!(is_rate_limit_message("omp", "rate_limit exceeded"));
    assert!(!is_rate_limit_message("omp", "quota exhausted 429"));
    assert_eq!(
        detect_needs_context("NEEDS_CONTEXT: 缺少参数\n第二行").as_deref(),
        Some("缺少参数\n第二行")
    );
    assert_eq!(detect_needs_context("正常结论"), None);
    // Spec capability flags follow the engine config.
    assert!(can_be_subcli("opencode") && can_be_subcli("pi") && can_be_subcli("omp"));
    assert!(!can_be_subcli("claude") && !can_be_subcli("codex") && !can_be_subcli("agy"));
    assert!(can_spawn_subcli("claude") && can_spawn_subcli("codex") && can_spawn_subcli("agy"));
    let mut clis = list_subcli_clis();
    clis.sort();
    assert_eq!(clis, vec!["omp", "opencode", "pi"]);
    assert!(has_adapter("opencode") && has_adapter("pi"));
}

#[test]
fn invalid_argv_rejected() {
    let mut bad_role = argv_opts("admin");
    assert!(build_subcli_argv("pi", &bad_role).is_err());
    bad_role.role = "read".to_string();
    bad_role.effort = Some("turbo".to_string());
    assert!(build_subcli_argv("pi", &bad_role).is_err());
    assert!(build_subcli_argv("nosuch", &argv_opts("read")).is_err());
}

#[test]
fn dynamic_engines_json_drives_binary_template_and_env() {
    // A custom engines.json (binary/template/env/passthrough)
    // must fully drive the build — nothing is hardcoded.
    let dir = tempfile::tempdir().unwrap();
    let doc = serde_json::json!({
        "schemaVersion": 1,
        "engines": {
            "opencode": {
                "binary": "opencode-custom-bin",
                "subcli": {
                    "canSpawn": false,
                    "canBeSubcli": true,
                    "adapter": "opencode",
                    "run": ["custom-run", "--fast"],
                    "resume": ["custom-run", "--session", "{sessionId}"],
                    "modelFlag": "--model",
                    "effortFormat": "hashVariant",
                    "agentFlag": "--agent",
                    "efforts": ["high"],
                    "envPassthrough": ["MY_CUSTOM_KEY"],
                    "tools": {"read": "read,grep", "write": "read,edit"},
                    "agents": {"read": "subcli-read", "write": "subcli-write"},
                    "env": {"MY_FIXED": "1"},
                    "errorPatterns": {"quota": ["quota"], "config": ["bad config"]}
                }
            }
        }
    });
    let path = dir.path().join("engines.json");
    std::fs::write(&path, doc.to_string()).unwrap();
    let spec = subcli_spec_from_engines(&doc, "opencode").unwrap();
    assert_eq!(spec.binary, "opencode-custom-bin");
    assert!(spec.can_be_subcli);
    let mut opts = argv_opts("write");
    opts.engines_json_path = Some(path.clone());
    opts.base_env = base_env(&[("MY_CUSTOM_KEY", "custom-value")]);
    let built = build_subcli_argv("opencode", &opts).unwrap();
    assert_eq!(built.bin, "opencode-custom-bin");
    assert!(built.argv.contains(&"custom-run".to_string()));
    assert_eq!(built.env.get("MY_FIXED").map(String::as_str), Some("1"));
    assert_eq!(
        built.env.get("MY_CUSTOM_KEY").map(String::as_str),
        Some("custom-value")
    );
}

#[test]
fn opencode_role_prompts_missing_file_is_an_error() {
    // No fallback prompt text: missing role files fail the build.
    let empty = tempfile::tempdir().unwrap();
    let mut opts = argv_opts("read");
    opts.install_root = None;
    opts.role_prompt_dir = Some(empty.path().to_path_buf());
    opts.role_prompt_file = None;
    let err = build_subcli_argv("opencode", &opts).unwrap_err();
    assert!(err.message.contains("角色提示词"), "{err}");
    // Only one of the two files present still fails (both roles
    // are embedded in the opencode config content).
    std::fs::write(empty.path().join("read.md"), "only read body\n").unwrap();
    assert!(build_subcli_argv("opencode", &opts).is_err());
}

#[test]
fn pi_role_prompt_flag_gets_absolute_path() {
    let mut opts = argv_opts("read");
    opts.role_prompt_file = Some("/abs/install/scripts/subcli/roles/read.md".to_string());
    let built = build_subcli_argv("pi", &opts).unwrap();
    let idx = built
        .argv
        .iter()
        .position(|a| a == "--append-system-prompt")
        .unwrap();
    assert_eq!(built.argv[idx + 1], "/abs/install/scripts/subcli/roles/read.md");
}

#[test]
fn env_home_is_real_os_home_and_cargo_target_trimmed() {
    // HOME comes from the passwd lookup (or the single test
    // override), never the inherited seat HOME.
    let mut env = base_env(&[("HOME", "/home/isolated-seat")]);
    env.insert(
        "CODINGHUB_SUBCLI_JOBS_HOME".to_string(),
        "/tmp/ch185-fake-host-home".to_string(),
    );
    let built = build_subcli_env(
        "pi",
        &BuildEnvOpts {
            role: "write".to_string(),
            base_env: env.clone(),
            cargo_target_dir: Some("  /tmp/cargo-x  ".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(
        built.get("HOME").map(String::as_str),
        Some("/tmp/ch185-fake-host-home")
    );
    assert_eq!(
        built.get("CARGO_TARGET_DIR").map(String::as_str),
        Some("/tmp/cargo-x")
    );
    // Whitespace-only CARGO_TARGET_DIR is never written.
    let blank = build_subcli_env(
        "pi",
        &BuildEnvOpts {
            role: "write".to_string(),
            base_env: base_env(&[("CARGO_TARGET_DIR", "   ")]),
            ..Default::default()
        },
    );
    assert!(!blank.contains_key("CARGO_TARGET_DIR"));
    // The passwd home itself is absolute and never the seat home.
    let os_home = codinghub_subcli::backends::os_host_home();
    assert!(os_home.starts_with('/'), "{os_home}");
    assert_ne!(os_home, "/home/isolated-seat");
}

#[test]
fn forward_env_collects_all_engine_passthrough_union() {
    // MOONSHOT_API_KEY is only in pi's envPassthrough; the union
    // across engines must forward it through the pane shell env.
    let mut base = base_env(&[
        ("MOONSHOT_API_KEY", "moon-value"),
        ("OPENCODE_API_KEY", "oc-value"),
        ("HOME", "/home/isolated-seat"),
    ]);
    base.insert(
        "CODINGHUB_SUBCLI_JOBS_HOME".to_string(),
        "/tmp/ch185-fake-host-home".to_string(),
    );
    let forwarded = codinghub_subcli::backends::collect_forward_env(&base, &BTreeMap::new());
    assert_eq!(
        forwarded.get("MOONSHOT_API_KEY").map(String::as_str),
        Some("moon-value")
    );
    assert_eq!(
        forwarded.get("OPENCODE_API_KEY").map(String::as_str),
        Some("oc-value")
    );
    assert_eq!(
        forwarded.get("HOME").map(String::as_str),
        Some("/tmp/ch185-fake-host-home")
    );
}

#[test]
fn t890_launch_seam_matrix_12_cells_unchanged_only_pi_subcli_injects_ext() {
    let raw: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/engines.json"),
        )
        .unwrap(),
    )
    .unwrap();
    // 5 engines x 3 seat entrypoints (start / rotate / revive) = 15 cells verbatim vs baseline
    let baseline: [(&str, &str, &str, &str); 5] = [
        ("claude", "{binary} {fullAccessFlags}", "transcript_latest", "{binary} {fullAccessFlags} --resume {id}"),
        ("codex", "{binary} {fullAccessFlags}", "rollout_or_status", "{binary} resume {fullAccessFlags} {id}"),
        ("agy", "{binary} {fullAccessFlags}", "conversations_latest", "{binary} {fullAccessFlags} --conversation {id}"),
        ("pi", "{binary} {fullAccessFlags}", "session_jsonl_latest", "{binary} {fullAccessFlags} --session {id}"),
        ("kimi", "{binary} {fullAccessFlags}", "screen_regex", "{binary} {fullAccessFlags} --session {id}"),
    ];
    for (engine, exp_start, exp_rotate, exp_revive) in baseline {
        let e = &raw["engines"][engine];
        let start = e["launchCmd"]["fullAccess"].as_str().unwrap();
        let rotate = e["rotate"]["newIdSource"].as_str().unwrap();
        let revive = e["resumeCmd"]["fullAccess"].as_str().unwrap();
        assert_eq!((start, rotate, revive), (exp_start, exp_rotate, exp_revive), "seam drift on {engine}");
        assert!(!start.contains("pi-command-code") && !revive.contains("pi-command-code"));
    }
    // Only subcli pi injects -e <pi-command-code> when extension is installed
    let tmp = tempfile::tempdir().unwrap();
    let ext = tmp.path().join(".pi/agent/npm/node_modules/pi-command-code/dist/index.js");
    std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
    std::fs::write(&ext, "// stub").unwrap();
    let mut opts = BuildArgvOpts { role: "read".into(), prompt: "p".into(), ..Default::default() };
    opts.home = Some(tmp.path().to_string_lossy().into_owned());
    opts.model = Some("command-code/deepseek/deepseek-v4.1-flash".into());
    opts.policy = Some(pi_policy_for("supervisor", "read", tmp.path()));
    let pi_argv = build_subcli_argv("pi", &opts).unwrap().argv;
    let e_pos = pi_argv.iter().position(|a| a == "-e").expect("pi subcli must inject -e");
    assert_eq!(pi_argv[e_pos + 1], ext.to_string_lossy());
    assert!(pi_argv.iter().any(|a| a == "--no-extensions"));
}
