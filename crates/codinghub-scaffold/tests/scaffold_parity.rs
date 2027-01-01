//! Parity tests for `codinghub-scaffold` (T833 M3a-A).
//!
//! Everything runs under `tempfile::TempDir` isolation: fixture template
//! trees, target projects, registries, and backups all live in temp
//! dirs. No host home/registry path is ever written (registry and
//! backup locations are passed explicitly).
//!
//! The optional `optional_real_js_parity` test additionally compares
//! against the real JS implementation when
//! `CODINGHUB_SCAFFOLD_PARITY_REPO` points at a checkout containing
//! `initializer/src/scaffold.mjs` and `node` is available.

use codinghub_scaffold::{
    ParseRosterOptions, Roster, RosterMember, RosterRenderOptions, SubcliRow, SyncOptions,
    allowlist, derive_agents_md_text, parse_roster_content, parse_roster_text, read_registry,
    roster_md, scaffold_project, sha1_hex, sync_project, upgrade_roster_text,
    ScaffoldOptions,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// Fixture layout mirroring a toolbox checkout:
/// `<tmp>/toolbox/initializer/templates/...` and `<tmp>/toolbox/scripts/...`.
fn make_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let toolbox = dir.path().join("toolbox");
    let templates = toolbox.join("initializer").join("templates");
    let scripts = toolbox.join("scripts");

    write_file(
        &templates.join("AGENTS.md.toolbox"),
        "# CodingHub 文件架构契约（AGENTS.md）\n\nIntro.（工具箱自身为 `repo/CHANGELOG.md`，随产物分发）\n\n- **CodingHub 工具箱自身（十一类）**：`AGENTS.md`·`ledger/`。\n  continuation of the toolbox bullet (never survives derivation)\n- **目标项目（initializer 铺设产物）**：三层布局 kept.\n\nBody text.\n",
    );
    write_file(&templates.join("CLAUDE.md"), "# CLAUDE.md\n\n@AGENTS.md\n");
    for (rel, body) in [
        ("work/stages/_template/contract.md", "contract-template\n"),
        ("work/stages/_template/execution.md", "execution-template\n"),
        ("work/stages/_template/submission.md", "submission-template\n"),
        ("skills/codinghub-discipline/SKILL.md", "discipline-skill\n"),
        ("skills/codinghub-discipline/references/engineering-prefs.md", "prefs\n"),
        ("m/work/coordination-README.md", "coordination-readme\n"),
        ("m/work/status-README.md", "status-readme\n"),
        ("m/work/verification-README.md", "verification-readme\n"),
        ("m/work/runtime/gate.py", "gate-template\n"),
    ] { write_file(&templates.join(rel), body); }
    for role in ["leader", "architect", "supervisor", "verifier"] {
        write_file(&templates.join(format!("m/skills/codinghub-{role}/SKILL.md")), &format!("{role}-skill\n"));
    }
    write_file(&scripts.join("send.mjs"), "send-v2\n");
    write_file(&scripts.join("roster.mjs"), "roster-script-v2\n");
    write_file(&scripts.join("sub/helper.mjs"), "helper-v1\n");

    (dir, templates, scripts)
}

fn member(name: &str, position: &str, engine: &str, hc: &str) -> RosterMember {
    RosterMember::new(
        name,
        position,
        engine,
        hc,
        &format!("sid-{name}"),
        "/home/test/project",
        "main",
        "local",
        "🟢",
        "",
    )
}

fn default_members() -> Vec<RosterMember> {
    vec![
        member("leader", "leader", "claude", "t1"),
        member("supervisor", "supervisor", "agy", "t2"),
    ]
}

fn scaffold_opts(
    target: &Path,
    templates: &Path,
    scripts: &Path,
    registry: &Path,
    backup: &Path,
) -> ScaffoldOptions {
    let mut opts = ScaffoldOptions::new(target.to_path_buf(), templates.to_path_buf());
    opts.scripts_src = Some(scripts.to_path_buf());
    opts.members = default_members();
    opts.registry_path = Some(registry.to_path_buf());
    opts.backup_dir = Some(backup.to_path_buf());
    opts
}

#[test]
fn new_project_tree_and_contents() {
    let (dir, templates, scripts) = make_fixture();
    let target = dir.path().join("project");
    let registry = dir.path().join("registry/projects.json");
    let backup = dir.path().join("backups");
    let opts = scaffold_opts(&target, &templates, &scripts, &registry, &backup);

    let plan = codinghub_scaffold::build_plan(&opts).unwrap();
    assert!(!plan.is_unsafe);
    assert_eq!(plan.mode, "M");
    assert_eq!(plan.verifier_mode, "leader");
    assert!(plan.files.iter().any(|f| f.path == "repo" && f.source == "mkdir:repo"));
    assert!(
        !plan.files.iter().any(|f| f.path == "scripts"),
        "new projects must not lay down a root scripts/ copy"
    );

    let result = scaffold_project(&opts).unwrap();
    let validation = result.validation.as_ref().expect("validation present");
    assert!(validation.ok, "missing={:?} mode_ok={}", validation.missing, validation.mode_ok);

    // Three-layer layout: no root scripts/, empty repo/.
    assert!(!target.join("scripts").exists());
    assert!(target.join("repo").is_dir());
    assert_eq!(std::fs::read_dir(target.join("repo")).unwrap().count(), 0);

    // Ledger headers.
    let tasks = std::fs::read_to_string(target.join("ledger/tasks.md")).unwrap();
    assert!(tasks.starts_with("# 任务进度（tasks）——任务总表\n"));
    assert!(tasks.contains("| 编号 | 任务 | 状态 | 指针 |"));
    for f in [
        "log.md",
        "decisions.md",
        "gotchas.md",
        "issues.md",
        "params.md",
        "experiments.md",
        "research.md",
    ] {
        assert!(target.join("ledger").join(f).exists(), "{f} missing");
    }
    assert!(target.join("ledger/archive/.keep").exists());

    // Derived AGENTS.md + copied CLAUDE.md.
    let agents = std::fs::read_to_string(target.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("# 项目文件架构契约（AGENTS.md）\n"));
    assert!(agents.contains("目标项目（initializer 铺设产物）"));
    assert!(!agents.contains("CodingHub 工具箱自身（十一类）"));
    assert_eq!(
        std::fs::read_to_string(target.join("CLAUDE.md")).unwrap(),
        "# CLAUDE.md\n\n@AGENTS.md\n"
    );

    // Templates and skills.
    assert_eq!(
        std::fs::read_to_string(target.join("work/stages/_template/contract.md")).unwrap(),
        "contract-template\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("work/stages/_template/submission.md")).unwrap(),
        "submission-template\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join(".agents/skills/codinghub-leader/SKILL.md")).unwrap(),
        "leader-skill\n"
    );
    assert_eq!(std::fs::read_to_string(target.join("work/coordination/README.md")).unwrap(), "coordination-readme\n");
    let gate_path = target.join("work/runtime/gate.py");
    assert_eq!(std::fs::read_to_string(&gate_path).unwrap(), "gate-template\n");
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&gate_path).unwrap().permissions().mode() & 0o777, 0o755); }

    // Roster content.
    let roster_text = std::fs::read_to_string(target.join("ledger/roster.md")).unwrap();
    assert!(roster_text.contains("mode: M\nfull_access: true\nverifier_mode: leader"));
    assert!(roster_text.contains(
        "| leader | leader | claude | t1 | sid-leader | /home/test/project | main | 🟢 |  |"
    ));
    assert!(roster_text.contains("max_running: 4\ntimeout_minutes: 60"));
    assert!(roster_text.contains("worktree_seed:\n"));
    assert!(!roster_text.contains("运行归属"));
    assert!(!roster_text.contains("## 席位环境"));
    let parsed = parse_roster_text(&roster_text);
    assert_eq!(parsed.members.len(), 2);
    assert_eq!(parsed.mode.as_deref(), Some("M"));
    let leader_def = parsed
        .role_defs
        .iter()
        .find(|d| d.role == "leader")
        .expect("leader role def");
    assert!(
        leader_def.write.iter().any(|w| w == "work/verification/"),
        "leader+verifier_mode=leader must gain work/verification/: {:?}",
        leader_def.write
    );

    // Member runtime dirs.
    assert_eq!(
        std::fs::read_to_string(target.join("work/status/leader.md")).unwrap(),
        "🟢闲：待派单\n"
    );
    assert!(target.join("work/handoffs/supervisor/archive/.keep").exists());

    // .gitignore guard (base entries only for a fresh M project).
    let gitignore = std::fs::read_to_string(target.join(".gitignore")).unwrap();
    assert_eq!(
        gitignore,
        "# codinghub local collaboration workbench (do not commit to business branches)\n/AGENTS.md\n/CLAUDE.md\n/ledger/\n/work/\n/.agents/\n/.ovis/\n/ref/\n/download/\n/tmp/\n/release/\n"
    );

    // Registry registration went to the isolated temp file.
    let reg = read_registry(&registry);
    assert_eq!(reg.projects.len(), 1);
    assert_eq!(reg.projects[0].mode.as_deref(), Some("M"));
    let expected_dir = std::fs::canonicalize(&target).unwrap().display().to_string();
    assert_eq!(reg.projects[0].dir, expected_dir);
}

#[test]
fn sync_preserves_ledger_and_restores_missing_governance() {
    let (dir, templates, scripts) = make_fixture();
    let target = dir.path().join("project");
    let registry = dir.path().join("registry/projects.json");
    let backup = dir.path().join("backups");
    let opts = scaffold_opts(&target, &templates, &scripts, &registry, &backup);
    scaffold_project(&opts).unwrap();

    // User ledger content + damage governance files + legacy scripts/.
    let tasks_path = target.join("ledger/tasks.md");
    let mut tasks = std::fs::read_to_string(&tasks_path).unwrap();
    tasks.push_str("\n| T999 | user work | doing |\n");
    std::fs::write(&tasks_path, &tasks).unwrap();
    let roster_before = std::fs::read_to_string(target.join("ledger/roster.md")).unwrap();
    std::fs::write(target.join("AGENTS.md"), "my old custom agents doc\n").unwrap();
    std::fs::remove_file(target.join("work/stages/_template/contract.md")).unwrap();
    std::fs::remove_file(target.join(".agents/skills/codinghub-leader/SKILL.md")).unwrap();
    std::fs::write(
        target.join("work/coordination/README.md"),
        "custom coordination notes\n",
    )
    .unwrap();
    write_file(&target.join("scripts/send.mjs"), "send-v1-old\n");
    write_file(&target.join("scripts/my-business.mjs"), "keep-me\n");

    let mut sync_opts = SyncOptions::new(target.clone(), templates.clone());
    sync_opts.scripts_src = Some(scripts.clone());
    sync_opts.backup_dir = Some(backup.clone());
    let result = sync_project(&sync_opts).unwrap();
    assert!(!result.missing);
    assert!(result.updated.iter().any(|u| u == "AGENTS.md"), "{:?}", result.updated);
    assert!(result.updated.iter().any(|u| u == "scripts"), "{:?}", result.updated);
    assert!(
        result
            .updated
            .iter()
            .any(|u| u.starts_with(".gitignore")),
        "{:?}",
        result.updated
    );

    // Ledger + roster untouched; governance restored.
    assert_eq!(std::fs::read_to_string(&tasks_path).unwrap(), tasks);
    assert_eq!(
        std::fs::read_to_string(target.join("ledger/roster.md")).unwrap(),
        roster_before
    );
    let agents = std::fs::read_to_string(target.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("# 项目文件架构契约（AGENTS.md）\n"));
    assert_eq!(
        std::fs::read_to_string(target.join("work/stages/_template/contract.md")).unwrap(),
        "contract-template\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join(".agents/skills/codinghub-leader/SKILL.md")).unwrap(),
        "leader-skill\n"
    );
    // file_if_missing preserves the customised README.
    assert_eq!(std::fs::read_to_string(target.join("work/coordination/README.md")).unwrap(), "custom coordination notes\n");
    let (gate_dst, runtime_state) = (target.join("work/runtime/gate.py"), target.join("work/runtime/active-batch.json"));
    write_file(&runtime_state, "{\"batch\":\"keep\"}\n");
    std::fs::remove_file(&gate_dst).unwrap();
    let res_add = sync_project(&sync_opts).unwrap();
    assert!(res_add.updated.iter().any(|u| u == "work/runtime/gate.py") && std::fs::read_to_string(&gate_dst).unwrap() == "gate-template\n");
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&gate_dst).unwrap().permissions().mode() & 0o777, 0o755); }
    std::fs::write(&gate_dst, "# custom-gate\n").unwrap();
    let res_keep = sync_project(&sync_opts).unwrap();
    assert!(!res_keep.updated.iter().any(|u| u == "work/runtime/gate.py") && std::fs::read_to_string(&gate_dst).unwrap() == "# custom-gate\n" && std::fs::read_to_string(&runtime_state).unwrap() == "{\"batch\":\"keep\"}\n");
    // Legacy scripts refreshed, business script kept.
    assert_eq!(
        std::fs::read_to_string(target.join("scripts/send.mjs")).unwrap(),
        "send-v2\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("scripts/sub/helper.mjs")).unwrap(),
        "helper-v1\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("scripts/my-business.mjs")).unwrap(),
        "keep-me\n"
    );
    // Pre-existing custom AGENTS.md was backed up under the temp backup dir.
    let mut backed_up = false;
    fn scan(dir: &Path, backed_up: &mut bool) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    scan(&p, backed_up);
                } else if std::fs::read_to_string(&p)
                    .map(|s| s == "my old custom agents doc\n")
                    .unwrap_or(false)
                {
                    *backed_up = true;
                }
            }
        }
    }
    scan(&backup, &mut backed_up);
    assert!(backed_up, "custom AGENTS.md backup must exist under temp backup dir");

    // .gitignore gained per-file script entries but no blanket /scripts/.
    let gitignore = std::fs::read_to_string(target.join(".gitignore")).unwrap();
    assert!(gitignore.contains("/scripts/send.mjs"), "{gitignore}");
    assert!(gitignore.contains("/scripts/sub/helper.mjs"), "{gitignore}");
    assert!(!gitignore.lines().any(|l| l == "/scripts/"), "{gitignore}");
    assert!(target.join("repo").is_dir());
}

fn make_existing_project(root: &Path, gitignore_seed: Option<&str>) {
    let members = default_members();
    let roster_text = roster_md(
        Some("M"),
        &members,
        &[],
        &RosterRenderOptions {
            verifier_mode: Some("leader".to_string()),
            ..RosterRenderOptions::default()
        },
    );
    write_file(&root.join("ledger/roster.md"), &roster_text);
    write_file(&root.join("ledger/tasks.md"), "user tasks keep\n");
    write_file(&root.join("repo/keep.txt"), "repo-business\n");
    if let Some(seed) = gitignore_seed {
        write_file(&root.join(".gitignore"), seed);
    }
}

#[test]
fn prune_scripts_safety() {
    let (dir, templates, scripts) = make_fixture();

    // Case 1: mixed toolbox + business scripts.
    let target = dir.path().join("mixed");
    make_existing_project(
        &target,
        Some("/scripts/send.mjs\n/scripts/\n/custom/\n"),
    );
    write_file(&target.join("scripts/send.mjs"), "send-v1\n");
    write_file(&target.join("scripts/send.mjs.bak-1"), "backup copy\n");
    write_file(&target.join("scripts/sub/helper.mjs"), "helper-old\n");
    write_file(&target.join("scripts/my-business.mjs"), "keep-me\n");
    write_file(&target.join("scripts/sub/keep2.mjs"), "keep2\n");

    let mut sync_opts = SyncOptions::new(target.clone(), templates.clone());
    sync_opts.scripts_src = Some(scripts.clone());
    sync_opts.prune_scripts = true;
    sync_opts.backup_dir = Some(dir.path().join("backups1"));
    let result = sync_project(&sync_opts).unwrap();
    let pruned = result.pruned.expect("prune result");
    assert!(pruned.existed);
    assert_eq!(
        pruned.removed_files,
        vec!["send.mjs", "send.mjs.bak-1", "sub/helper.mjs"]
    );
    assert_eq!(pruned.kept_foreign_files, vec!["my-business.mjs", "sub/keep2.mjs"]);
    assert!(!pruned.removed_dir);
    assert!(!target.join("scripts/send.mjs").exists());
    assert_eq!(
        std::fs::read_to_string(target.join("scripts/my-business.mjs")).unwrap(),
        "keep-me\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("ledger/tasks.md")).unwrap(),
        "user tasks keep\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("repo/keep.txt")).unwrap(),
        "repo-business\n"
    );
    let gitignore = std::fs::read_to_string(target.join(".gitignore")).unwrap();
    assert!(!gitignore.lines().any(|l| l == "/scripts/send.mjs"), "{gitignore}");
    assert!(!gitignore.lines().any(|l| l == "/scripts/"), "{gitignore}");
    assert!(gitignore.lines().any(|l| l == "/custom/"), "{gitignore}");

    // Case 2: only toolbox scripts -> the scripts/ dir itself is removed.
    let target2 = dir.path().join("pure");
    make_existing_project(&target2, None);
    write_file(&target2.join("scripts/send.mjs"), "send-v1\n");
    write_file(&target2.join("scripts/sub/helper.mjs"), "helper-old\n");
    let mut sync_opts2 = SyncOptions::new(target2.clone(), templates.clone());
    sync_opts2.scripts_src = Some(scripts.clone());
    sync_opts2.prune_scripts = true;
    sync_opts2.backup_dir = Some(dir.path().join("backups2"));
    let result2 = sync_project(&sync_opts2).unwrap();
    let pruned2 = result2.pruned.expect("prune result 2");
    assert!(pruned2.removed_dir);
    assert!(!target2.join("scripts").exists());
    assert!(target2.join("repo/keep.txt").exists());
}

const V35_SAMPLE: &str = r##"# roster（唯一配置文件 · 花名册 · hc 终端地址簿 · 角色定义）

## 模式

mode: M
full_access: false
verifier_mode: standalone

## 成员

| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |
|---|---|---|---|---|---|---|---|---|
| human | human | — | — | — | — | — | — | 决策者 |
| leader | leader | claude | t1 | sid1 | /home/x | main | 🟢 | boss |
| verifier | verifier | codex | t9 | sid9 | — | — | 🟡 | check |

## 角色定义（写权限 / 模型档位；地址只在上方成员表，此处不放地址）

### leader
- model: opus
- write: ledger/ · custom/path/

### verifier
- model:
- write: work/verification/

## subcli

max_running: 7
timeout_minutes: 90
worktree_seed: link node_modules · copy cache/data
backend: tmux
| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |
|---|---|---|---|---|---|---|---|
| sub1 | leader | t1 | pi | model1 | — | 🟢 | note |

## 席位环境

| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |
|---|---|---|---|---|
| leader | claude | sid1 | ~/acct-leader | ~/inst-leader |
"##;

#[test]
fn roster_versions_roundtrip_and_upgrade() {
    // v3.5 hand-written sample: parse with render opts + explicit home.
    let mut opts = ParseRosterOptions::for_render_text();
    opts.home_dir = Some(PathBuf::from("/home/testhome"));
    let parsed = parse_roster_content(V35_SAMPLE, &opts);
    assert_eq!(parsed.mode.as_deref(), Some("M"));
    assert!(!parsed.full_access);
    assert_eq!(parsed.verifier_mode, "standalone");
    // human excluded by parseRosterText options.
    assert_eq!(parsed.members.len(), 2);
    assert_eq!(parsed.members[0].name, "leader");
    assert_eq!(parsed.members[1].position, "verifier");
    assert_eq!(
        parsed.subcli_config.max_running, 7,
        "subcli scalars parsed"
    );
    assert_eq!(parsed.subcli_config.timeout_minutes, 90);
    assert_eq!(parsed.subcli_config.rate_limit_wait_seconds, None);
    assert_eq!(parsed.subcli_config.backend.as_deref(), Some("tmux"));
    assert_eq!(parsed.subcli_config.worktree_seed.len(), 2);
    assert_eq!(parsed.subcli_config.worktree_seed[0].mode, "link");
    assert_eq!(parsed.subclis.len(), 1);
    assert_eq!(parsed.subclis[0].effort, "", "— effort normalises to empty");
    assert_eq!(
        parsed.seat_envs[0].account_home.as_deref(),
        Some("/home/testhome/acct-leader")
    );
    let leader_def = parsed.role_defs.iter().find(|d| d.role == "leader").unwrap();
    assert_eq!(leader_def.model, "opus");
    assert_eq!(leader_def.write, vec!["ledger/", "custom/path/"]);

    // Render -> reparse -> render must be a fixed point, byte for byte.
    let render_opts = RosterRenderOptions {
        full_access: parsed.full_access,
        verifier_mode: Some(parsed.verifier_mode.clone()),
        subcli_config: Some(parsed.subcli_config.clone()),
        subclis: parsed.subclis.clone(),
        seat_envs: parsed.seat_envs.clone(),
        home_dir: Some(PathBuf::from("/home/testhome")),
        ..RosterRenderOptions::default()
    };
    let text1 = roster_md(parsed.mode.as_deref(), &parsed.members, &parsed.role_defs, &render_opts);
    assert!(text1.contains("verifier_mode: standalone"));
    assert!(text1.contains("worktree_seed: link node_modules · copy cache/data"));
    assert!(text1.contains("~/acct-leader"));
    assert!(!text1.contains("rate_limit_wait_seconds"));
    let mut opts2 = ParseRosterOptions::for_render_text();
    opts2.home_dir = Some(PathBuf::from("/home/testhome"));
    let parsed2 = parse_roster_content(&text1, &opts2);
    let text2 = roster_md(
        parsed2.mode.as_deref(),
        &parsed2.members,
        &parsed2.role_defs,
        &render_opts,
    );
    assert_eq!(text1, text2, "roster render must be idempotent round-trip");

    // v3.4 legacy header (职位 first column, 8 columns).
    let v34 = "## 成员\n\n| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | claude | t1 | sid1 | /home/x | main | 🟢 | boss |\n| human | human | — | — | — | — | — | 决策者 |\n";
    let legacy = parse_roster_text(v34);
    assert_eq!(legacy.members.len(), 1, "strip-parens branch drops human");
    let m = &legacy.members[0];
    assert_eq!(m.name, "leader");
    assert_eq!(m.position, "leader");
    assert_eq!(m.engine.as_deref(), Some("claude"));
    assert_eq!(m.hc_term.as_deref(), Some("t1"));
    assert_eq!(m.native_id.as_deref(), Some("sid1"));
    assert_eq!(m.home.as_deref(), Some("/home/x"));
    assert_eq!(m.space.as_deref(), Some("main"));
    assert_eq!(m.status.as_deref(), Some("🟢"));
    assert_eq!(m.note, "boss");

    // v2 five-column legacy row: native/status/note only, hcTerm is —.
    let v2 = "## 成员\n\n| 职位 | 引擎 | 原生会话id | 状态 | 备注 |\n|---|---|---|---|---|\n| leader | claude | sid1 | 🟢 | boss |\n";
    let legacy2 = parse_roster_text(v2);
    assert_eq!(legacy2.members.len(), 1);
    let m2 = &legacy2.members[0];
    assert_eq!(m2.hc_term.as_deref(), Some("—"));
    assert_eq!(m2.native_id.as_deref(), Some("sid1"));
    assert_eq!(m2.home, None);
    assert_eq!(m2.note, "boss");

    // Upgrade v3.4 -> v3.5 inserts the 名字 column and appends ## subcli.
    let upgraded = upgrade_roster_text(v34);
    assert!(upgraded.contains("| 名字 | 职位 | 引擎 | hc终端 |"), "{upgraded}");
    assert!(upgraded.contains("| human | human | — |"), "{upgraded}");
    assert!(upgraded.contains("| leader | leader | claude | t1 |"), "{upgraded}");
    assert!(upgraded.contains("\n\n## subcli\n\nmax_running: 4\n"), "{upgraded}");
    assert!(upgraded.contains("worktree_seed:\n"), "{upgraded}");
    assert_eq!(upgrade_roster_text(&upgraded), upgraded, "upgrade is idempotent");
    // Already-v3.5 text with a subcli section is returned byte-identical.
    assert_eq!(upgrade_roster_text(V35_SAMPLE), V35_SAMPLE);
}

#[test]
fn agents_md_derivation_and_allowlist_boundaries() {
    let input = "# CodingHub 文件架构契约（AGENTS.md）\n\nIntro （D-022） tail D-023 end.\n\n- **CodingHub 工具箱自身（十一类）**：`x`。\n  continuation skipped\n- **目标项目（布局）**：kept （工具箱自身为 `repo/CHANGELOG.md`，随产物分发）\n\nText D-030 and （D-031，note） end.\n\n\n\nAfter blanks.\n";
    let expected = "# 项目文件架构契约（AGENTS.md）\n\nIntro  tail  end.\n\n- **目标项目（布局）**：kept （随产物分发）\n\nText  and  end.\n\nAfter blanks.\n";
    assert_eq!(derive_agents_md_text(input), expected);

    // SHA-1 vectors (backup dir naming parity with JS crypto sha1).
    assert_eq!(
        sha1_hex(""),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    assert_eq!(
        sha1_hex("abc"),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );

    // Allowlist with explicit roots (no process-env mutation).
    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().join("allowed");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    write_file(&outside.join("secret.txt"), "secret\n");
    let roots = vec![allowed.clone()];

    let browse_root = allowlist::for_browse_with_roots(&allowed, &roots);
    assert!(browse_root.ok, "browse may name the root itself");
    assert_eq!(browse_root.resolved.as_ref(), Some(&allowed));

    let reject_root = allowlist::for_browse_with_roots(Path::new("/"), &roots);
    assert!(!reject_root.ok);
    assert!(reject_root.reason.unwrap().contains("拒绝根目录"));

    let target_root = allowlist::for_target_with_roots(&allowed, &roots);
    assert!(!target_root.ok);
    assert!(target_root.reason.unwrap().contains("不允许把允许根本身当目标"));

    let deep_new = allowed.join("new/deep");
    assert!(allowlist::for_target_with_roots(&deep_new, &roots).ok);

    let outside_hit = allowlist::for_browse_with_roots(&outside.join("secret.txt"), &roots);
    assert!(!outside_hit.ok);
    assert!(outside_hit.reason.unwrap().contains("不在允许根"));

    // Symlink escape: link inside the root pointing outside must be refused.
    std::os::unix::fs::symlink(&outside, allowed.join("escape")).unwrap();
    let escape_hit =
        allowlist::for_browse_with_roots(&allowed.join("escape/secret.txt"), &roots);
    assert!(!escape_hit.ok, "symlink escape must be rejected: {escape_hit:?}");
    assert!(escape_hit.reason.unwrap().contains("逃出允许根"));

    // forSaveFile: existing symlink refused, fresh file under root allowed.
    std::os::unix::fs::symlink(
        outside.join("secret.txt"),
        allowed.join("linkfile.txt"),
    )
    .unwrap();
    let save_link = allowlist::for_save_file_with_roots(&allowed.join("linkfile.txt"), &roots);
    assert!(!save_link.ok);
    assert!(save_link.reason.unwrap().contains("符号链接"));
    assert!(allowlist::for_save_file_with_roots(&allowed.join("newfile.txt"), &roots).ok);
    assert!(!allowlist::for_save_file_with_roots(&outside.join("new.txt"), &roots).ok);

    // Env splitting helper (JS currentRoots split logic).
    let parsed_roots =
        allowlist::parse_allowed_roots_env("/tmp/alpha:/tmp/beta:");
    assert_eq!(parsed_roots.len(), 2);
    assert_eq!(parsed_roots[0], PathBuf::from("/tmp/alpha"));
}

#[test]
fn subcli_validation_and_selection_i194() {
    let members = vec![
        member("leader", "leader", "claude", "t1"),
        member("supervisor", "supervisor", "agy", "t2"),
        member("supervisor2", "supervisor", "pi", "t3"),
    ];
    let rows = vec![
        SubcliRow {
            name: "subcli1".to_string(),
            parent_name: "supervisor".to_string(),
            parent_term: "t2".to_string(),
            cli: "pi".to_string(),
            model: "m1".to_string(),
            effort: "low".to_string(),
            ..SubcliRow::default()
        },
        SubcliRow {
            name: "subcli2".to_string(),
            parent_name: "supervisor2".to_string(),
            parent_term: "t3".to_string(),
            cli: "pi".to_string(),
            model: "m1".to_string(),
            effort: "low".to_string(),
            ..SubcliRow::default()
        },
    ];
    let v = codinghub_scaffold::validate_subcli_rows(&members, &rows, None);
    assert!(!v.ok);
    assert_eq!(v.rows.len(), 2);
    assert!(v.rows[0].ok, "subcli1 must be valid: {:?}", v.rows[0].errors);
    assert!(!v.rows[1].ok);
    assert!(
        v.rows[1].errors[0].contains("canSpawn=false"),
        "{:?}",
        v.rows[1].errors
    );

    let roster = Roster {
        mode: Some("M".to_string()),
        members: members.clone(),
        subclis: rows.clone(),
        ..Default::default()
    };
    let detected = codinghub_scaffold::DetectedCaller {
        name: Some("supervisor".to_string()),
        role: Some("supervisor".to_string()),
        in_hc: true,
    };
    let picked = codinghub_scaffold::select_subcli_row_for_spawn(
        &roster,
        &detected,
        &codinghub_scaffold::SelectSubcliOptions::default(),
    );
    assert!(picked.ok, "{:?}", picked.message);
    assert_eq!(picked.selected.as_ref().unwrap().name, "subcli1");
    assert_eq!(picked.selected_index, Some(0));
    assert_eq!(
        picked.parent_member.as_ref().unwrap().name,
        "supervisor"
    );
    // The other (invalid) row only warns; it never blocks dispatch.
    assert_eq!(picked.warnings.len(), 1);
    assert!(picked.warnings[0].contains("subcli[1]"), "{}", picked.warnings[0]);

    // --parent from a non-host caller is refused with exit code 2.
    let hijack = codinghub_scaffold::select_subcli_row_for_spawn(
        &roster,
        &detected,
        &codinghub_scaffold::SelectSubcliOptions {
            parent: Some("supervisor2".to_string()),
            subcli: None,
        },
    );
    assert!(!hijack.ok);
    assert_eq!(hijack.exit_code, 2);

    // Name validation positives/negatives (JS regex + reserved set).
    assert!(codinghub_scaffold::is_valid_subcli_name("subcli1"));
    assert!(codinghub_scaffold::is_valid_subcli_name("a_b-c1"));
    assert!(codinghub_scaffold::is_valid_subcli_name(&"a".repeat(32)));
    for bad in ["", "1abc", "Subcli", "a.b", "human", "watchdog", "subcli"] {
        assert!(!codinghub_scaffold::is_valid_subcli_name(bad), "{bad}");
    }
    assert!(!codinghub_scaffold::is_valid_subcli_name(&"a".repeat(33)));
}

#[test]
fn roster_atomic_member_and_seat_env_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    write_file(&root.join("ledger/roster.md"), V35_SAMPLE);

    // updateRosterMember: hcTerm change also syncs ## subcli parent terminal.
    let patch = codinghub_scaffold::RosterMemberPatch {
        hc_term: Some("t99".to_string()),
        native_id: Some("sid-new".to_string()),
        ..codinghub_scaffold::RosterMemberPatch::default()
    };
    let res =
        codinghub_scaffold::update_roster_member(&root, "leader", &patch, |_, _| {}).unwrap();
    assert!(res.ok, "{:?}", res.error);
    assert!(res.matched);
    assert_eq!(res.updated_subcli_rows, 1);
    let text = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap();
    assert!(text.contains("| leader | leader | claude | t99 | sid-new |"), "{text}");
    assert!(text.contains("| sub1 | leader | t99 |"), "{text}");

    // Invalid native id is refused before any write.
    let bad_patch = codinghub_scaffold::RosterMemberPatch {
        native_id: Some("bad id!".to_string()),
        ..codinghub_scaffold::RosterMemberPatch::default()
    };
    let bad =
        codinghub_scaffold::update_roster_member(&root, "leader", &bad_patch, |_, _| {}).unwrap();
    assert!(!bad.ok);
    assert!(bad.error.unwrap().contains("非法会话 id"));
    assert_eq!(
        std::fs::read_to_string(root.join("ledger/roster.md")).unwrap(),
        text
    );

    // upsertRosterSeatEnv: new section appended, ~-compressed, idempotent.
    let entries = vec![codinghub_scaffold::SeatEnv {
        name: "leader".to_string(),
        engine: "claude".to_string(),
        native_id: "sid-new".to_string(),
        account_home: Some("/home/testhome/acct-leader".to_string()),
        instance_dir: Some("/home/testhome/inst-leader".to_string()),
    }];
    let upsert_opts = codinghub_scaffold::UpsertSeatEnvOptions {
        home_dir: Some(PathBuf::from("/home/testhome")),
    };
    let up1 =
        codinghub_scaffold::upsert_roster_seat_env(&root, &entries, &upsert_opts).unwrap();
    assert!(up1.ok && up1.changed, "{up1:?}");
    assert_eq!(up1.count, 1);
    let text2 = std::fs::read_to_string(root.join("ledger/roster.md")).unwrap();
    assert!(text2.contains("## 席位环境"), "{text2}");
    assert!(text2.contains("~/acct-leader"), "{text2}");
    let up2 =
        codinghub_scaffold::upsert_roster_seat_env(&root, &entries, &upsert_opts).unwrap();
    assert!(up2.ok && !up2.changed, "{up2:?}");

    // readProject sees the updated roster.
    let info = codinghub_scaffold::read_project(&root).unwrap();
    assert!(info.initialized);
    assert_eq!(info.members[0].hc_term.as_deref(), Some("t99"));
    assert_eq!(info.seat_envs.len(), 1);

    // upgradeRoster (file form): backup written once, second run is a no-op.
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path().join("legacy");
    let v34 = "## 成员\n\n| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | claude | t1 | sid1 | /home/x | main | 🟢 | boss |\n";
    write_file(&root2.join("ledger/roster.md"), v34);
    let up = codinghub_scaffold::upgrade_roster(&root2, false).unwrap();
    assert!(up.changed);
    let backup_path = up.backup_path.expect("backup path");
    assert_eq!(std::fs::read_to_string(&backup_path).unwrap(), v34);
    let upgraded = std::fs::read_to_string(root2.join("ledger/roster.md")).unwrap();
    assert!(upgraded.contains("| 名字 | 职位 |"));
    let up_again = codinghub_scaffold::upgrade_roster(&root2, false).unwrap();
    assert!(!up_again.changed);
    let archive_count = std::fs::read_dir(root2.join("ledger/archive"))
        .unwrap()
        .count();
    assert_eq!(archive_count, 1);
}

// Golden JS parity (captured from historical initializer/src/{scaffold,agents-md,render}.mjs + scripts/roster.mjs; zero node spawn)
fn collect_tree_hashes(root: &Path, prefix: &str, out: &mut BTreeMap<String, Option<String>>) {
    let mut names: Vec<_> = std::fs::read_dir(root).into_iter().flatten().flatten().collect();
    names.sort_by_key(|e| e.file_name());
    for ent in names {
        let name = ent.file_name().to_string_lossy().to_string();
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        if ent.file_type().ok().is_some_and(|t| t.is_dir()) {
            out.insert(format!("{rel}/"), None);
            collect_tree_hashes(&ent.path(), &rel, out);
        } else {
            out.insert(rel, Some(format!("{:x}", Sha256::digest(std::fs::read(ent.path()).unwrap_or_default()))));
        }
    }
}

#[test]
fn golden_js_parity() {
    let golden: serde_json::Value = serde_json::from_str(include_str!("fixtures/scaffold_parity_golden.json")).unwrap();
    let members = default_members();
    let derive_input = "# CodingHub 文件架构契约（AGENTS.md）\n\nIntro （D-022） tail D-023 end.\n\n- **CodingHub 工具箱自身（十一类）**：`x`。\n  continuation skipped\n- **目标项目（布局）**：kept （工具箱自身为 `repo/CHANGELOG.md`，随产物分发）\n\nText D-030 and （D-031，note） end.\n\n\n\nAfter blanks.\n";
    assert_eq!(golden["derive"].as_str().unwrap(), derive_agents_md_text(derive_input), "derive parity");

    let rust_roster = roster_md(Some("M"), &members, &[], &RosterRenderOptions { verifier_mode: Some("leader".to_string()), ..RosterRenderOptions::default() });
    assert_eq!(golden["rosterMd"].as_str().unwrap(), rust_roster, "rosterMd parity");
    assert_eq!(golden["parse"], serde_json::to_value(parse_roster_text(&rust_roster)).unwrap(), "parseRosterText parity");

    let v34 = "## 成员\n\n| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | 决策者 |\n| leader | claude | t1 | sid1 | /home/x | main | 🟡 | boss |\n";
    assert_eq!(golden["upgrade"].as_str().unwrap(), upgrade_roster_text(v34), "upgrade parity");

    let vm = vec![member("leader", "leader", "claude", "t1"), member("supervisor", "supervisor", "agy", "t2"), member("supervisor2", "supervisor", "pi", "t3")];
    let vr = vec![
        SubcliRow { name: "subcli1".into(), parent_name: "supervisor".into(), parent_term: "t2".into(), cli: "pi".into(), model: "m1".into(), effort: "low".into(), status: "🟢".into(), ..SubcliRow::default() },
        SubcliRow { name: "subcli2".into(), parent_name: "supervisor2".into(), parent_term: "t3".into(), cli: "pi".into(), model: "m1".into(), effort: "low".into(), status: "🟢".into(), ..SubcliRow::default() },
    ];
    assert_eq!(golden["validate"], serde_json::to_value(codinghub_scaffold::validate_subcli_rows(&vm, &vr, None)).unwrap(), "validate parity");

    let (tmp, templates, _scripts) = make_fixture();
    let rs_target = tmp.path().join("rs-project");
    let mut rs_opts = ScaffoldOptions::new(rs_target.clone(), templates);
    rs_opts.members = members;
    rs_opts.skip_registry = true;
    scaffold_project(&rs_opts).unwrap();
    let mut rs_tree = BTreeMap::new();
    collect_tree_hashes(&rs_target, "", &mut rs_tree);
    assert_eq!(golden["tree"], serde_json::to_value(&rs_tree).unwrap(), "scaffold tree parity");
}
