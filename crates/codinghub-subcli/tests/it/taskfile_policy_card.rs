//! Taskfile / policy / card tests.

use codinghub_rpc_types::subcli::SubcliJobMeta;
use codinghub_subcli::card::{format_card_markdown, format_result_markdown};
use codinghub_subcli::policy::{
    ResolvePolicyOpts, load_subcli_policy, parse_subcli_policy, resolve_pi_network_extension,
    resolve_subcli_policy_from,
};
use codinghub_subcli::taskfile::{
    ParseTaskOpts, build_initial_prompt, find_out_of_scope_files, load_task_file,
    parse_task_markdown,
};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn parse(
    text: &str,
) -> Result<codinghub_subcli::taskfile::ParsedTask, codinghub_subcli::SubcliError> {
    parse_task_markdown(
        text,
        &ParseTaskOpts {
            project_root: PathBuf::new(),
            role_override: None,
            default_timeout_minutes: 60,
        },
    )
}

#[test]
fn taskfile_valid_read_and_write() {
    let read = parse(
        "---\ntitle: 只读排查\nrole: read\ncwd: repo\nverify:\n  - cargo test\n  - echo ok # 行内注释\nfiles:\n  - src/**\n---\n\n正文第一行。\n",
    )
    .unwrap();
    assert_eq!(read.title, "只读排查");
    assert_eq!(read.role.as_str(), "read");
    assert_eq!(read.cwd, "repo");
    assert_eq!(read.verify, vec!["cargo test", "echo ok"]);
    assert_eq!(read.files, vec!["src/**"]);
    assert!(read.body.starts_with("正文第一行。"));

    let write = parse("---\ntitle: 写任务\nrole: write\nrepo: repo\ntimeout: 30\nnetwork: false\nrust: true\n---\n做事。\n").unwrap();
    assert_eq!(write.role.as_str(), "write");
    assert_eq!(write.cwd, ".");
    assert_eq!(write.timeout_minutes, 30);
    assert_eq!(write.network, Some(false));
    assert!(write.network_explicit);
    assert_eq!(write.rust, Some(true));

    // Scalar list shorthand + [] empty list.
    let scalar =
        parse("---\ntitle: t\nrole: read\nverify: cargo test\nfiles: []\n---\nbody\n").unwrap();
    assert_eq!(scalar.verify, vec!["cargo test"]);
    assert!(scalar.files.is_empty());
}

#[test]
fn taskfile_rejects_bad_shapes() {
    // Unknown key.
    let err = parse("---\ntitle: t\nrole: read\nbogus: 1\n---\nbody\n").unwrap_err();
    assert_eq!(err.exit_code, 2);
    assert!(err.message.contains("不支持的字段"));
    // Missing title.
    let err = parse("---\nrole: read\n---\nbody\n").unwrap_err();
    assert!(err.message.contains("缺少必填字段 title"));
    // Title too long.
    let long_title = "x".repeat(81);
    let err = parse(&format!(
        "---\ntitle: {long_title}\nrole: read\n---\nbody\n"
    ))
    .unwrap_err();
    assert!(err.message.contains("超过 80 字"));
    // Duplicate key.
    let err = parse("---\ntitle: a\ntitle: b\nrole: read\n---\nbody\n").unwrap_err();
    assert!(err.message.contains("重复字段"));
    // Nested indent.
    let err = parse("---\ntitle: t\nrole: read\n  nested: 1\n---\nbody\n").unwrap_err();
    assert!(err.message.contains("嵌套缩进"));
    // Inline collection.
    let err = parse("---\ntitle: t\nrole: read\nfiles: [a]\n---\nbody\n").unwrap_err();
    assert!(err.message.contains("内联集合"));
    // Bad role / timeout / rust / network.
    for (text, needle) in [
        (
            "---\ntitle: t\nrole: admin\n---\nbody\n",
            "role 必须为 read 或 write",
        ),
        (
            "---\ntitle: t\nrole: read\ntimeout: 999\n---\nbody\n",
            "超出范围",
        ),
        (
            "---\ntitle: t\nrole: read\ntimeout: abc\n---\nbody\n",
            "timeout 必须为",
        ),
        (
            "---\ntitle: t\nrole: read\nrust: yes\n---\nbody\n",
            "rust 必须为",
        ),
        (
            "---\ntitle: t\nrole: read\nnetwork: maybe\n---\nbody\n",
            "network 必须为",
        ),
    ] {
        let err = parse(text).unwrap_err();
        assert!(err.message.contains(needle), "{text} -> {}", err.message);
    }
    // Missing frontmatter.
    let err = parse("no frontmatter\n").unwrap_err();
    assert!(err.message.contains("缺少合法 YAML 头部"));
    // Role override wins and validates.
    let overridden = parse_task_markdown(
        "---\ntitle: t\nrole: read\n---\nbody\n",
        &ParseTaskOpts {
            project_root: PathBuf::new(),
            role_override: Some("write".to_string()),
            default_timeout_minutes: 60,
        },
    )
    .unwrap();
    assert_eq!(overridden.role.as_str(), "write");
}

#[test]
fn taskfile_path_escape_and_load() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("repo")).unwrap();
    let opts = ParseTaskOpts {
        project_root: root.path().to_path_buf(),
        role_override: None,
        default_timeout_minutes: 60,
    };
    let err = parse_task_markdown(
        "---\ntitle: t\nrole: write\nrepo: ../outside\n---\nbody\n",
        &opts,
    )
    .unwrap_err();
    assert!(err.message.contains("越出项目根"), "{}", err.message);
    let err = parse_task_markdown(
        "---\ntitle: t\nrole: write\nrepo: /abs/path\n---\nbody\n",
        &opts,
    )
    .unwrap_err();
    assert!(
        err.message.contains("必须为相对项目根的路径"),
        "{}",
        err.message
    );
    // read cwd must exist.
    let err = parse_task_markdown(
        "---\ntitle: t\nrole: read\ncwd: missing-dir\n---\nbody\n",
        &opts,
    )
    .unwrap_err();
    assert!(err.message.contains("工作目录不存在"), "{}", err.message);

    let task_path = root.path().join("task.md");
    std::fs::write(&task_path, "---\ntitle: 加载任务\nrole: read\n---\n正文\n").unwrap();
    let loaded = load_task_file(&task_path, &opts).unwrap();
    assert_eq!(loaded.title, "加载任务");
    assert!(loaded.task_file_path.is_some());
    let err = load_task_file(&root.path().join("nope.md"), &opts).unwrap_err();
    assert!(err.message.contains("文件不存在"));
}

#[test]
fn taskfile_prompt_and_scope() {
    let prompt = build_initial_prompt(
        "做这件事",
        "subcliX-20261224-120000-ab12",
        "write",
        "/tmp/wt",
        &["cargo test".to_string()],
        &["crates/**".to_string()],
    );
    assert!(prompt.contains("做这件事\n\n---\n[subcli 任务约定]"));
    assert!(prompt.contains("任务号：subcliX-20261224-120000-ab12"));
    assert!(prompt.contains("允许改动范围：crates/**"));
    assert!(prompt.contains("  - cargo test"));
    let empty = build_initial_prompt("", "job1", "read", "repo", &[], &[]);
    assert!(empty.starts_with("---"));
    assert!(empty.contains("（未限定）"));

    let changed = vec![
        "src/main.rs".to_string(),
        "docs/readme.md".to_string(),
        "src/sub/deep.rs".to_string(),
    ];
    assert_eq!(
        find_out_of_scope_files(&changed, &["src/**".to_string()]),
        vec!["docs/readme.md"]
    );
    assert!(find_out_of_scope_files(&changed, &[]).is_empty());
    assert_eq!(
        find_out_of_scope_files(&changed, &["src/main.rs".to_string()]),
        vec!["docs/readme.md", "src/sub/deep.rs"]
    );
}

fn real_policy() -> codinghub_subcli::policy::SubcliPolicyFile {
    let path = repo_root().join("config").join("subcli-policy.toml");
    load_subcli_policy(&path).expect("real policy loads")
}

#[test]
fn policy_real_file_resolution_matrix() {
    let policy = real_policy();
    assert_eq!(policy.schema_version, 1);
    let resolve = |pos: &str, role: &str, adapter: &str, net: Option<bool>| {
        resolve_subcli_policy_from(
            &policy,
            &ResolvePolicyOpts {
                parent_position: pos.to_string(),
                role: role.to_string(),
                adapter: adapter.to_string(),
                task_network: net,
                project_root: repo_root(),
                worktree_dir: PathBuf::from("/tmp/some-worktree"),
            },
        )
    };
    // leader read: network on by profile; pi adapter tools listed.
    let leader = resolve("leader", "read", "pi", None).unwrap();
    assert!(leader.network);
    assert!(leader.network_tools.contains(&"web_search".to_string()));
    assert_eq!(leader.network_extension_package, "pi-web-access");
    assert_eq!(
        leader.model_extension_packages.get("command-code").map(String::as_str),
        Some("pi-command-code")
    );
    assert_eq!(
        leader.model_extension_entries,
        vec!["dist/index.js", "index.ts"]
    );
    // supervisor read: network off by profile, override allowed.
    let sup = resolve("supervisor", "read", "opencode", None).unwrap();
    assert!(!sup.network);
    let sup_net = resolve("supervisor", "read", "opencode", Some(true)).unwrap();
    assert!(sup_net.network);
    assert!(
        sup_net
            .allowed_read_abs_dirs
            .iter()
            .any(|p| p.ends_with("repo"))
    );
    assert!(sup_net.forbidden_dirs.iter().any(|d| d == "ledger"));
    // verifier read: cannot override network on.
    let rejected = resolve("verifier", "read", "pi", Some(true)).unwrap_err();
    assert_eq!(rejected.code, "NETWORK_OVERRIDE_FORBIDDEN");
    // write always offline, even with override request allowed=false.
    let write_backed = resolve("leader", "write", "pi", Some(false)).unwrap();
    assert!(!write_backed.network);
    assert_eq!(write_backed.role, "write");
    assert_eq!(
        write_backed
            .model_extension_packages
            .get("command-code")
            .map(String::as_str),
        Some("pi-command-code")
    );
    let write_rejected = resolve("leader", "write", "pi", Some(true)).unwrap_err();
    assert_eq!(write_rejected.code, "NETWORK_OVERRIDE_FORBIDDEN");
    // Unknown position falls back to default profile.
    let fallback = resolve("architect", "read", "omp", None).unwrap();
    assert!(!fallback.network);
    assert_eq!(fallback.parent_position, "architect");
}

#[test]
fn policy_validation_errors() {
    let bad_overlap = "schema_version = 1\n[defaults]\nallowed_read_dirs = [\"repo\", \"ledger\"]\nforbidden_dirs = [\"ledger\"]\n[profiles.default.read]\nnetwork = false\nallow_task_network_override = true\n[profiles.default.write]\nnetwork = false\nallow_task_network_override = false\n";
    let err = parse_subcli_policy(bad_overlap, Path::new("bad.toml")).unwrap_err();
    assert!(err.message.contains("不得交叠"), "{}", err.message);
    let bad_schema = bad_overlap.replace("schema_version = 1", "schema_version = 2");
    let err = parse_subcli_policy(&bad_schema, Path::new("bad.toml")).unwrap_err();
    assert!(
        err.message.contains("schema_version 必须为 1"),
        "{}",
        err.message
    );
    let bad_segment = bad_overlap.replace("\"ledger\"]\nforbidden", "\"../x\"]\nforbidden");
    let err = parse_subcli_policy(&bad_segment, Path::new("bad.toml")).unwrap_err();
    assert!(err.message.contains("单段相对目录名"), "{}", err.message);
    let base_ok = bad_overlap.replace("[\"repo\", \"ledger\"]", "[\"repo\"]");
    let bad_model_ext = format!(
        "{base_ok}[adapters.pi]\nmodel_extension_packages = [\"command-code\"]\n"
    );
    let err = parse_subcli_policy(&bad_model_ext, Path::new("bad.toml")).unwrap_err();
    assert!(err.message.contains("provider=package"), "{}", err.message);
    let bad_model_pkg = format!(
        "{base_ok}[adapters.pi]\nmodel_extension_packages = [\"command-code=../evil\"]\n"
    );
    let err = parse_subcli_policy(&bad_model_pkg, Path::new("bad.toml")).unwrap_err();
    assert!(err.message.contains("项非法"), "{}", err.message);
    let bad_model_entry = format!(
        "{base_ok}[adapters.pi]\nmodel_extension_entries = [\"../index.js\"]\n"
    );
    let err = parse_subcli_policy(&bad_model_entry, Path::new("bad.toml")).unwrap_err();
    assert!(err.message.contains("相对路径"), "{}", err.message);
}

#[test]
fn pi_extension_discovery() {
    let home = tempfile::tempdir().unwrap();
    let ext_dir = home
        .path()
        .join(".pi/agent/npm/node_modules/pi-web-access/dist");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("index.js"), "// ext").unwrap();
    let found = resolve_pi_network_extension(
        Some(home.path()),
        None,
        "pi-web-access",
        &["dist/index.js".to_string(), "index.ts".to_string()],
        None,
    );
    assert_eq!(found, Some(ext_dir.join("index.js")));
    // Missing extension degrades to None.
    let empty_home = tempfile::tempdir().unwrap();
    assert!(
        resolve_pi_network_extension(
            Some(empty_home.path()),
            None,
            "pi-web-access",
            &["dist/index.js".to_string()],
            None,
        )
        .is_none()
    );
    // Traversal entry is ignored.
    assert!(
        resolve_pi_network_extension(
            Some(home.path()),
            None,
            "pi-web-access",
            &["../escape.js".to_string()],
            None,
        )
        .is_none()
    );
}

fn sample_meta() -> SubcliJobMeta {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta-sample-full.json"),
    )
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn card_and_result_redact_and_truncate() {
    let root = repo_root();
    let mut meta = sample_meta();
    let fake = ["sk-", "Xk9mP2qR", "7sT4vW8y", "Z3aB5cD6", "eF9gH2jK"].concat();
    meta.title = format!("标题 {fake}");
    meta.status = "done".to_string();
    meta.role = codinghub_rpc_types::subcli::SubcliRole::Write;
    let final_text = format!("结论正文 {} 已脱敏。", fake);
    let card = format_card_markdown(&meta, &root, &final_text, "scripts/subcli.mjs");
    assert!(!card.contains(&fake), "card must redact: {card}");
    assert!(card.contains("[密钥已删除]"));
    assert!(
        card.chars().count() <= 1200,
        "card too long: {}",
        card.chars().count()
    );
    assert!(card.contains("SUBCLI_DONE"));
    assert!(card.contains("下一步："));
    let result = format_result_markdown(&meta, &final_text, &format!("verify {fake}"));
    assert!(!result.contains(&fake));
    assert!(result.contains("## 基本信息"));
    assert!(result.contains("## 改动与范围核对"));
    // Oversized final text still fits the card budget.
    let huge = "长".repeat(5000);
    let card2 = format_card_markdown(&meta, &root, &huge, "scripts/subcli.mjs");
    assert!(card2.chars().count() <= 1200, "{}", card2.chars().count());
}

#[test]
fn roles_files_loadable() {
    // The card/policy pipeline reads the same role files in wave 2;
    // here we only prove the in-repo role files exist and parse as
    // task-independent text (frontmatter stripped by adapters).
    for role in ["read", "write"] {
        let path = repo_root()
            .join("scripts/subcli/roles")
            .join(format!("{role}.md"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("subcli-{role}")), "{role}.md shape");
        assert!(text.contains("硬性纪律"));
    }
}

#[test]
fn scope_without_glob_requires_segment_boundary() {
    // C1410 #6: pattern `src/foo` must not match `src/foobar`.
    assert_eq!(
        find_out_of_scope_files(&["src/foobar".to_string()], &["src/foo".to_string()]),
        vec!["src/foobar".to_string()]
    );
    assert!(find_out_of_scope_files(
        &["src/foo".to_string(), "src/foo/bar.rs".to_string()],
        &["src/foo".to_string()]
    )
    .is_empty());
}

const POLICY_BASE: &str = "\
schema_version = 1\n\
[defaults]\n\
allowed_read_dirs = [\"repo\"]\n\
forbidden_dirs = [\"ledger\"]\n\
[profiles.default.read]\n\
network = false\n\
allow_task_network_override = true\n\
[profiles.default.write]\n\
network = false\n\
allow_task_network_override = false\n";

#[test]
fn policy_toml_strict_parsing() {
    // C1410 #3: schema_version must be the strict integer 1.
    let err = parse_subcli_policy(
        &POLICY_BASE.replace("schema_version = 1", "schema_version = \"1\""),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("schema_version 必须为 1"), "{}", err.message);
    // Non-empty line without '='.
    let err = parse_subcli_policy(
        &POLICY_BASE.replace("[defaults]", "[defaults]\nthis line is broken"),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("缺少 ="), "{}", err.message);
    // Duplicate key.
    let err = parse_subcli_policy(
        &POLICY_BASE.replace(
            "allow_task_network_override = true\n",
            "allow_task_network_override = true\nallow_task_network_override = false\n",
        ),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("重复键"), "{}", err.message);
    // Duplicate table.
    let err = parse_subcli_policy(
        &format!("{POLICY_BASE}[defaults]\n"),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("重复表"), "{}", err.message);
    // Bare-word value is a type error, not a silent string.
    let err = parse_subcli_policy(
        &POLICY_BASE.replace("network = false\nallow_task_network_override = true", "network = yes\nallow_task_network_override = true"),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("类型不合法"), "{}", err.message);
    // Non-string array items are a type error.
    let err = parse_subcli_policy(
        &POLICY_BASE.replace("[\"repo\"]", "[1, 2]"),
        Path::new("bad.toml"),
    )
    .unwrap_err();
    assert!(err.message.contains("类型不合法"), "{}", err.message);
    // The valid base still parses.
    assert!(parse_subcli_policy(POLICY_BASE, Path::new("ok.toml")).is_ok());
}

#[test]
fn card_first_paragraph_and_codinghub_command() {
    // C1410 #12: first paragraph splits on blank lines carrying
    // spaces/tabs/CRLF; next-step commands use `codinghub subcli`.
    let root = repo_root();
    let mut meta = sample_meta();
    meta.status = "done".to_string();
    meta.role = codinghub_rpc_types::subcli::SubcliRole::Write;
    let card = format_card_markdown(
        &meta,
        &root,
        "第一段结论\r\n \t\r\n第二段不应进入卡片结论行",
        "scripts/subcli.mjs",
    );
    assert!(card.contains("结论：第一段结论"), "{card}");
    assert!(!card.contains("第二段不应进入卡片结论行"), "{card}");
    assert!(card.contains("codinghub subcli merge"), "{card}");
    assert!(!card.contains("node \"scripts/subcli.mjs\""), "{card}");
    assert!(!card.contains("scripts/subcli.mjs"), "{card}");
}
