//! Worktree lifecycle integration tests against throwaway git repos
//! in tempdirs (never the real tree): create/seed/hooks, the four
//! fail-closed red lines, secret gate, rollback, discard, GC, and
//! the `worktree --repo` flag handling.

use codinghub_subcli::cli_spec::parse_cli_args;
use codinghub_subcli::jobs::*;
use codinghub_subcli::worktree::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;


/// Official `VerifiedCaller` literal (C1417 test construction).
fn host_caller_official() -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::new(),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    }
}

fn seat_caller_official(name: &str, position: &str) -> VerifiedCaller {
    VerifiedCaller {
        seat: Some(name.to_string()),
        position: Some(position.to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: Some(format!("term-{name}")),
        cwd: PathBuf::new(),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: None,
        lang: None,
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    project: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--initial-branch=main"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "base.txt"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );
        let project = tmp.path().to_path_buf();
        Fixture {
            _tmp: tmp,
            project,
            repo,
        }
    }

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn status_porcelain(&self) -> String {
        git(&self.repo, &["status", "--porcelain"])
    }

    fn branch_exists(&self, branch: &str) -> bool {
        Command::new("git")
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(&self.repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn create_opts(&self, job: &str) -> CreateWorktreeOpts {
        CreateWorktreeOpts {
            project_root: self.project.clone(),
            repo_dir: self.repo.clone(),
            job_id: job.to_string(),
            allow_dirty_base: false,
            seeds: SeedSelection::List(vec![]),
            port: Some(41001),
            setup_hook: String::new(),
            setup_timeout_ms: 10_000,
            include_budget: IncludeBudget::default(),
            base_env: BTreeMap::new(),
        }
    }

    fn commit_in(&self, wt: &Path, job: &str, title: &str) -> CommitWorktreeResult {
        commit_worktree(&CommitWorktreeOpts {
            worktree_dir: wt.to_path_buf(),
            job_id: job.to_string(),
            subcli_name: "test".to_string(),
            title: title.to_string(),
            seeded_paths: vec![],
        })
        .unwrap()
    }
}

fn long_named() -> String {
    [
        "Mv3nB7xK", "9pQ2wR5t", "Y6zA8cD4", "fG1hJ3kL", "5mN9pS2r", "tU8vW5xQ",
    ]
    .concat()
}

#[test]
fn create_worktree_basic_and_repo_flag() {
    // CLI: --repo must parse (legacy unknown-option bug fixed).
    let parsed = parse_cli_args(&[
        "worktree".to_string(),
        "--title".to_string(),
        "副本任务".to_string(),
        "--repo".to_string(),
        "custom-repo".to_string(),
        "--project-root".to_string(),
        "/tmp/x".to_string(),
    ])
    .unwrap();
    assert_eq!(parsed.opt("repo"), Some("custom-repo"));
    assert_eq!(parsed.opt("title"), Some("副本任务"));
    assert_eq!(parsed.subcommand(), Some("worktree"));
    // Unknown option still rejected.
    assert!(parse_cli_args(&["worktree".to_string(), "--nope".to_string()]).is_err());

    let fx = Fixture::new();
    // Custom repo path outside project `repo/` works via repo_dir.
    let custom = fx.project.join("custom-repo");
    std::fs::create_dir_all(&custom).unwrap();
    git(&custom, &["init", "--initial-branch=main"]);
    git(&custom, &["config", "user.name", "Test"]);
    git(&custom, &["config", "user.email", "test@example.com"]);
    std::fs::write(custom.join("a.txt"), "a\n").unwrap();
    git(&custom, &["add", "a.txt"]);
    git(
        &custom,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
    let mut opts = fx.create_opts("job-custom1");
    opts.repo_dir = custom.clone();
    let created = create_worktree(&opts).unwrap();
    assert_eq!(created.branch, "subcli/job-custom1");
    assert!(!created.base_sha.is_empty());
    assert_eq!(created.base_branch.as_deref(), Some("main"));
    assert!(created.worktree_dir.join("a.txt").exists());
    assert_eq!(created.worktree_port, Some(41001));
    // Duplicate creation fails closed.
    let again = create_worktree(&opts).unwrap_err();
    assert_eq!(again.reason.as_deref(), Some("worktree_exists"));
}

#[test]
fn redline1_dirty_base_and_dirty_main_merge() {
    let fx = Fixture::new();
    // Dirty base: create fails closed, no worktree/branch left behind.
    std::fs::write(fx.repo.join("base.txt"), "dirty\n").unwrap();
    let err = create_worktree(&fx.create_opts("job-dirtybase")).unwrap_err();
    assert_eq!(err.code, "DIRTY_BASE");
    assert_eq!(err.exit_code, 4);
    assert_eq!(err.reason.as_deref(), Some("dirty_base"));
    let wt = worktree_dir_for(&fx.project, "job-dirtybase");
    assert!(!wt.exists());
    assert!(!fx.branch_exists("subcli/job-dirtybase"));
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("base.txt")).unwrap(),
        "dirty\n"
    );
    // allow-dirty-base opts in explicitly.
    let mut opts = fx.create_opts("job-dirtybase");
    opts.allow_dirty_base = true;
    let created = create_worktree(&opts).unwrap();
    assert!(created.dirty_base);
    // Clean the main tree by committing the dirty change on main is
    // not allowed implicitly — restore instead.
    git(&fx.repo, &["checkout", "--", "base.txt"]);

    // Commit a clean branch change, then dirty the main tree: merge
    // must fail closed with HEAD and files untouched.
    std::fs::write(created.worktree_dir.join("clean.txt"), "clean work\n").unwrap();
    fx.commit_in(&created.worktree_dir, "job-dirtybase", "clean change");
    let head_before = fx.head();
    std::fs::write(fx.repo.join("base.txt"), "dirty main\n").unwrap();
    let err = merge_job(&MergeJobOpts {
        repo_dir: fx.repo.clone(),
        worktree_dir: Some(created.worktree_dir.clone()),
        job_id: "job-dirtybase".to_string(),
        branch: Some(created.branch.clone()),
        base_branch: Some("main".to_string()),
        base_sha: None,
        title: Some("clean change".to_string()),
        message: None,
        force: false,
        status: Some("done".to_string()),
        worktree_port: None,
        teardown_hook: String::new(),
        teardown_timeout_ms: 10_000,
        base_env: BTreeMap::new(),
        seeded_paths: vec![],
    })
    .unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("dirty_main"));
    assert_eq!(err.exit_code, 4);
    assert_eq!(fx.head(), head_before);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("base.txt")).unwrap(),
        "dirty main\n"
    );
    assert!(!fx.repo.join("clean.txt").exists());
    assert!(created.worktree_dir.exists());
    assert!(fx.branch_exists(&created.branch));
}

#[test]
fn include_seeds_budget_traversal_and_hooks() {
    let fx = Fixture::new();
    // .worktreeinclude: copy a gitignored seed file, skip missing and non-ignored.
    std::fs::write(fx.repo.join(".gitignore"), "seed-data.txt\nnode_modules/\n").unwrap();
    std::fs::write(
        fx.repo.join(".worktreeinclude"),
        "seed-data.txt\nmissing.txt\nbase.txt\n",
    )
    .unwrap();
    git(&fx.repo, &["add", ".gitignore", ".worktreeinclude"]);
    git(
        &fx.repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "seed config",
        ],
    );
    std::fs::write(fx.repo.join("seed-data.txt"), "seed body\n").unwrap();
    let created = create_worktree(&fx.create_opts("job-seed1")).unwrap();
    assert_eq!(created.worktree_include_paths, vec!["seed-data.txt"]);
    assert_eq!(
        std::fs::read_to_string(created.worktree_dir.join("seed-data.txt")).unwrap(),
        "seed body\n"
    );
    // node_modules auto-link seeds.
    let nm = fx.repo.join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("pkg.js"), "pkg").unwrap();
    let mut auto_opts = fx.create_opts("job-seed2");
    auto_opts.seeds = SeedSelection::Auto;
    let created2 = create_worktree(&auto_opts).unwrap();
    let link_path = created2.worktree_dir.join("node_modules");
    assert!(link_path.exists() && link_path.is_symlink());
    assert_eq!(
        std::fs::read_to_string(link_path.join("pkg.js")).unwrap(),
        "pkg"
    );

    // Traversal in .worktreeinclude fails closed and rolls back.
    std::fs::write(fx.repo.join(".worktreeinclude"), "../escape.txt\n").unwrap();
    let head_before = fx.head();
    let mut traversal_opts = fx.create_opts("job-seed3");
    traversal_opts.allow_dirty_base = true;
    let err = create_worktree(&traversal_opts).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("invalid_worktreeinclude_path"));
    assert!(!worktree_dir_for(&fx.project, "job-seed3").exists());
    assert!(!fx.branch_exists("subcli/job-seed3"));
    assert_eq!(fx.head(), head_before);
    git(&fx.repo, &["checkout", "--", ".worktreeinclude"]);

    // Budget exceeded also rolls back.
    let mut budget_opts = fx.create_opts("job-seed4");
    budget_opts.include_budget = IncludeBudget {
        max_files: 0,
        max_bytes: 1_000_000,
    };
    let err = create_worktree(&budget_opts).unwrap_err();
    assert_eq!(
        err.reason.as_deref(),
        Some("worktreeinclude_budget_exceeded")
    );
    assert!(!worktree_dir_for(&fx.project, "job-seed4").exists());
    assert!(!fx.branch_exists("subcli/job-seed4"));

    // Setup hook success runs inside the worktree; failure rolls back.
    let mut hook_opts = fx.create_opts("job-hook1");
    hook_opts.setup_hook = "printf hook-ok > setup.marker".to_string();
    let hooked = create_worktree(&hook_opts).unwrap();
    assert!(hooked.setup_hook_ran);
    assert_eq!(
        std::fs::read_to_string(hooked.worktree_dir.join("setup.marker")).unwrap(),
        "hook-ok"
    );
    let mut bad_hook = fx.create_opts("job-hook2");
    bad_hook.setup_hook = "echo boom >&2; exit 3".to_string();
    let err = create_worktree(&bad_hook).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("worktree_setup_failed"));
    assert!(err.message.contains("boom"), "{}", err.message);
    assert!(!worktree_dir_for(&fx.project, "job-hook2").exists());
    assert!(!fx.branch_exists("subcli/job-hook2"));
}

#[test]
fn merge_clean_secret_gate_and_conflict() {
    let fx = Fixture::new();
    // Secret gate: blocked with exit 4, zero mutation.
    let secret = create_worktree(&fx.create_opts("job-secret1")).unwrap();
    std::fs::write(
        secret.worktree_dir.join("leaked.txt"),
        format!("clean first line\ntoken={}\n", long_named()),
    )
    .unwrap();
    fx.commit_in(&secret.worktree_dir, "job-secret1", "leak");
    let head_before = fx.head();
    let err = merge_job(&MergeJobOpts {
        repo_dir: fx.repo.clone(),
        worktree_dir: Some(secret.worktree_dir.clone()),
        job_id: "job-secret1".to_string(),
        branch: Some(secret.branch.clone()),
        base_branch: Some("main".to_string()),
        base_sha: None,
        title: Some("leak".to_string()),
        message: None,
        force: false,
        status: Some("done".to_string()),
        worktree_port: None,
        teardown_hook: String::new(),
        teardown_timeout_ms: 10_000,
        base_env: BTreeMap::new(),
        seeded_paths: vec![],
    })
    .unwrap_err();
    assert_eq!(err.code, "SECRET_GATE_BLOCKED");
    assert_eq!(err.exit_code, 4);
    assert_eq!(err.reason.as_deref(), Some("secret_in_diff"));
    assert!(err.message.contains("leaked.txt:2"), "{}", err.message);
    assert!(err.message.contains("named-secret"), "{}", err.message);
    assert!(!err.message.contains(&long_named()));
    assert_eq!(fx.head(), head_before);
    assert!(!fx.repo.join("leaked.txt").exists());
    assert!(secret.worktree_dir.exists());
    assert!(fx.branch_exists(&secret.branch));
    assert_eq!(fx.status_porcelain(), "");

    // Merge conflict: main restored clean, HEAD unchanged, wt/branch kept.
    let conflict = create_worktree(&fx.create_opts("job-conflict1")).unwrap();
    std::fs::write(conflict.worktree_dir.join("base.txt"), "branch version\n").unwrap();
    fx.commit_in(&conflict.worktree_dir, "job-conflict1", "branch change");
    std::fs::write(fx.repo.join("base.txt"), "main version\n").unwrap();
    git(&fx.repo, &["add", "base.txt"]);
    git(
        &fx.repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "main change",
        ],
    );
    let head_before = fx.head();
    let err = merge_job(&MergeJobOpts {
        repo_dir: fx.repo.clone(),
        worktree_dir: Some(conflict.worktree_dir.clone()),
        job_id: "job-conflict1".to_string(),
        branch: Some(conflict.branch.clone()),
        base_branch: Some("main".to_string()),
        base_sha: None,
        title: Some("branch change".to_string()),
        message: None,
        force: false,
        status: Some("done".to_string()),
        worktree_port: None,
        teardown_hook: String::new(),
        teardown_timeout_ms: 10_000,
        base_env: BTreeMap::new(),
        seeded_paths: vec![],
    })
    .unwrap_err();
    assert_eq!(err.code, "MERGE_CONFLICT");
    assert_eq!(err.reason.as_deref(), Some("merge_conflict"));
    assert!(err.message.contains("合并冲突文件"), "{}", err.message);
    assert_eq!(fx.head(), head_before);
    assert_eq!(
        fx.status_porcelain(),
        "",
        "main tree must be clean after conflict abort"
    );
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("base.txt")).unwrap(),
        "main version\n"
    );
    assert!(conflict.worktree_dir.exists());
    assert!(fx.branch_exists(&conflict.branch));

    // Clean merge with teardown hook + checkpoint.
    let clean = create_worktree(&fx.create_opts("job-clean1")).unwrap();
    std::fs::write(clean.worktree_dir.join("clean.txt"), "clean work\n").unwrap();
    fx.commit_in(&clean.worktree_dir, "job-clean1", "clean feature");
    let td_marker = fx.project.join("teardown.marker");
    let merged = merge_job(&MergeJobOpts {
        repo_dir: fx.repo.clone(),
        worktree_dir: Some(clean.worktree_dir.clone()),
        job_id: "job-clean1".to_string(),
        branch: Some(clean.branch.clone()),
        base_branch: Some("main".to_string()),
        base_sha: None,
        title: Some("clean feature".to_string()),
        message: None,
        force: false,
        status: Some("done".to_string()),
        worktree_port: Some(41001),
        teardown_hook: format!("printf td-ok > {}", td_marker.display()),
        teardown_timeout_ms: 10_000,
        base_env: BTreeMap::new(),
        seeded_paths: vec![],
    })
    .unwrap();
    assert!(merged.merged_sha.is_some());
    assert!(!merged.no_changes);
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("clean.txt")).unwrap(),
        "clean work\n"
    );
    assert!(!clean.worktree_dir.exists());
    assert!(!fx.branch_exists(&clean.branch));
    assert_eq!(std::fs::read_to_string(&td_marker).unwrap(), "td-ok");
    let checkpoint = merged.checkpoint.expect("checkpoint present");
    assert_eq!(checkpoint.branch, "main");
    assert_eq!(checkpoint.merged_sha, merged.merged_sha.clone().unwrap());
    assert!(!checkpoint.base_head.is_empty());
}

#[test]
fn rollback_dry_run_real_conflict_and_checkpoint_redline() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    // Prepare a merged job through the meta API.
    let job = "jobrb-20261224-120000-ab01";
    let created = create_worktree(&fx.create_opts(job)).unwrap();
    std::fs::write(created.worktree_dir.join("feat.txt"), "feature\n").unwrap();
    fx.commit_in(&created.worktree_dir, job, "feature");
    let mut meta = sample_meta_for(job, &created);
    meta.status = "done".to_string();
    write_meta_file(&fx.project, &meta);
    let merged = merge_job_meta(&fx.project, job, Some(&host), &roster, &env, None, false).unwrap();
    assert!(merged.merged_sha.is_some());
    let after_merge = read_job_meta(&job_dir_for(&fx.project, job))
        .unwrap()
        .unwrap();
    assert_eq!(after_merge.status, "merged");
    assert!(after_merge.checkpoint.is_some());
    assert!(fx.repo.join("feat.txt").exists());

    // Dry run: no mutation.
    let head_before = fx.head();
    let dry = rollback_job_meta(&fx.project, job, Some(&host), &roster, &env, true, None).unwrap();
    assert!(dry.dry_run);
    assert!(dry.clean_revert);
    assert_eq!(fx.head(), head_before);
    assert!(fx.repo.join("feat.txt").exists());
    assert_eq!(
        read_job_meta(&job_dir_for(&fx.project, job))
            .unwrap()
            .unwrap()
            .status,
        "merged"
    );

    // Real rollback.
    let rolled = rollback_job_meta(&fx.project, job, Some(&host), &roster, &env, false, None).unwrap();
    assert!(rolled.rollback_sha.is_some());
    assert!(!fx.repo.join("feat.txt").exists());
    let after = read_job_meta(&job_dir_for(&fx.project, job))
        .unwrap()
        .unwrap();
    assert_eq!(after.status, "rolled_back");
    assert_eq!(opt_str(&after.rollback_sha), rolled.rollback_sha.as_deref());
    // Second rollback refused.
    let err = rollback_job_meta(&fx.project, job, Some(&host), &roster, &env, false, None).unwrap_err();
    assert_eq!(err.exit_code, 4);

    // Red line 3: checkpoint/mergedSha missing -> fail closed.
    let job2 = "jobnc-20261224-120001-ab02";
    let created2 = create_worktree(&fx.create_opts(job2)).unwrap();
    std::fs::write(created2.worktree_dir.join("feat2.txt"), "feature2\n").unwrap();
    fx.commit_in(&created2.worktree_dir, job2, "feature2");
    let mut meta2 = sample_meta_for(job2, &created2);
    meta2.status = "merged".to_string();
    meta2.checkpoint = None;
    meta2.merged_sha = None;
    write_meta_file(&fx.project, &meta2);
    let head_before = fx.head();
    let err = rollback_job_meta(&fx.project, job2, Some(&host), &roster, &env, false, None).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("checkpoint_missing"));
    assert_eq!(err.exit_code, 4);
    assert_eq!(fx.head(), head_before);
    assert_eq!(fx.status_porcelain(), "");

    // Rollback conflict: main diverges, auto-abort leaves clean tree.
    let job3 = "jobrc-20261224-120002-ab03";
    let created3 = create_worktree(&fx.create_opts(job3)).unwrap();
    std::fs::write(created3.worktree_dir.join("feat3.txt"), "v1\n").unwrap();
    fx.commit_in(&created3.worktree_dir, job3, "feature3");
    let mut meta3 = sample_meta_for(job3, &created3);
    meta3.status = "done".to_string();
    write_meta_file(&fx.project, &meta3);
    merge_job_meta(&fx.project, job3, Some(&host), &roster, &env, None, false).unwrap();
    std::fs::write(fx.repo.join("feat3.txt"), "v2 divergent\n").unwrap();
    git(&fx.repo, &["add", "feat3.txt"]);
    git(
        &fx.repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "diverge",
        ],
    );
    let head_before = fx.head();
    let err = rollback_job_meta(&fx.project, job3, Some(&host), &roster, &env, false, None).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("revert_conflict"));
    assert_eq!(fx.head(), head_before);
    assert_eq!(
        fx.status_porcelain(),
        "",
        "revert conflict must leave a clean tree"
    );
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("feat3.txt")).unwrap(),
        "v2 divergent\n"
    );
}

fn sample_meta_for(
    job: &str,
    created: &CreateWorktreeResult,
) -> codinghub_rpc_types::subcli::SubcliJobMeta {
    let mut meta: codinghub_rpc_types::subcli::SubcliJobMeta = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta-sample-full.json"),
        )
        .unwrap(),
    )
    .unwrap();
    meta.job = job.to_string();
    meta.cli = "pi".to_string();
    meta.role = codinghub_rpc_types::subcli::SubcliRole::Write;
    meta.worktree = Some(Some(created.worktree_dir.to_string_lossy().into_owned()));
    meta.branch = Some(Some(created.branch.clone()));
    meta.base_sha = Some(Some(created.base_sha.clone()));
    meta.base_branch = Some(Some("main".to_string()));
    meta.repo = "repo".to_string();
    meta.checkpoint = None;
    meta.merged_sha = None;
    meta.merged_at = None;
    meta.runner_pid = Some(None);
    meta
}

fn write_meta_file(project: &Path, meta: &codinghub_rpc_types::subcli::SubcliJobMeta) {
    let dir = job_dir_for(project, &meta.job);
    std::fs::create_dir_all(&dir).unwrap();
    write_job_meta(&dir, meta).unwrap();
}

#[test]
fn redline4_discard_dirty_worktree_protected() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    let job = "jobdc-20261224-120003-ab04";
    let created = create_worktree(&fx.create_opts(job)).unwrap();
    let mut meta = sample_meta_for(job, &created);
    meta.status = "done".to_string();
    write_meta_file(&fx.project, &meta);
    // Uncommitted worktree content: discard (default) refuses.
    std::fs::write(created.worktree_dir.join("wip.txt"), "work in progress\n").unwrap();
    let err = discard_job_meta(&fx.project, job, Some(&host), &roster, &env, false).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("WORKTREE_DIRTY_UNCOMMITTED"));
    assert_eq!(err.exit_code, 4);
    assert!(created.worktree_dir.join("wip.txt").exists());
    assert!(fx.branch_exists(&created.branch));
    assert_eq!(
        read_job_meta(&job_dir_for(&fx.project, job))
            .unwrap()
            .unwrap()
            .status,
        "done"
    );
    // Explicit --force discards.
    let discarded = discard_job_meta(&fx.project, job, Some(&host), &roster, &env, true).unwrap();
    assert!(discarded.removed_worktree);
    assert!(!created.worktree_dir.exists());
    assert!(!fx.branch_exists(&created.branch));
    assert_eq!(
        read_job_meta(&job_dir_for(&fx.project, job))
            .unwrap()
            .unwrap()
            .status,
        "discarded"
    );
}

#[test]
fn gc_protects_unmerged_and_prunes_expired() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    // Expired merged job (old endedAt) -> deleted with days=7 at now=2026.
    let old = "jobgc-20261224-120004-ab05";
    let created_old = create_worktree(&fx.create_opts(old)).unwrap();
    let mut meta_old = sample_meta_for(old, &created_old);
    meta_old.status = "merged".to_string();
    meta_old.ended_at = Some(Some("2026-01-01T00:00:00.000Z".to_string()));
    meta_old.created_at = "2026-01-01T00:00:00.000Z".to_string();
    // Merge it for real so branch/worktree cleanup is exercised.
    std::fs::write(created_old.worktree_dir.join("old.txt"), "old\n").unwrap();
    fx.commit_in(&created_old.worktree_dir, old, "old feature");
    meta_old.status = "done".to_string();
    write_meta_file(&fx.project, &meta_old);
    merge_job_meta(&fx.project, old, Some(&host), &roster, &env, None, false).unwrap();
    let mut meta_old = read_job_meta(&job_dir_for(&fx.project, old))
        .unwrap()
        .unwrap();
    meta_old.ended_at = Some(Some("2026-01-01T00:00:00.000Z".to_string()));
    write_meta_file(&fx.project, &meta_old);
    // Unmerged write job -> protected.
    let keep = "jobgk-20261224-120005-ab06";
    let created_keep = create_worktree(&fx.create_opts(keep)).unwrap();
    let mut meta_keep = sample_meta_for(keep, &created_keep);
    meta_keep.status = "done".to_string();
    meta_keep.ended_at = Some(Some("2026-01-01T00:00:00.000Z".to_string()));
    write_meta_file(&fx.project, &meta_keep);
    // Orphan worktree dir (no meta).
    let orphan = worktree_dir_for(&fx.project, "orphan-gc-x");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("x.txt"), "orphan").unwrap();

    let now_ms = codinghub_subcli::jobs::now_ms();
    // Explicit candidate list (C1408 #1): gc_worktrees never loads
    // the project implicitly; prune_orphans=true is the privileged
    // (human/watchdog) opt-in a direct caller asserts here.
    let result = gc_worktrees(&GcWorktreesOpts {
        project_root: fx.project.clone(),
        repo_dir: fx.repo.clone(),
        jobs: list_all_job_metas(&fx.project),
        days: 7,
        force: false,
        now_ms,
        extra_known_worktrees: vec![],
        base_env: BTreeMap::new(),
        prune_orphans: true,
    })
    .unwrap();
    let deleted: Vec<String> = result
        .deleted_jobs
        .iter()
        .map(|v| v["job"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(deleted.contains(&old.to_string()), "deleted: {deleted:?}");
    assert!(!job_dir_for(&fx.project, old).exists());
    let protected: Vec<String> = result
        .protected_jobs
        .iter()
        .map(|v| v["job"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        protected.contains(&keep.to_string()),
        "protected: {protected:?}"
    );
    assert!(job_dir_for(&fx.project, keep).exists());
    assert!(created_keep.worktree_dir.exists());
    // Orphan pruning honours age: with days=7 at now 2026-12-24 the
    // just-created orphan dir is fresh, so it stays.
    assert!(orphan.exists());

    // days=0 prunes the orphan too (age >= 0), keep stays protected.
    let result0 = gc_worktrees(&GcWorktreesOpts {
        project_root: fx.project.clone(),
        repo_dir: fx.repo.clone(),
        jobs: list_all_job_metas(&fx.project),
        days: 0,
        force: false,
        now_ms,
        extra_known_worktrees: vec![],
        base_env: BTreeMap::new(),
        prune_orphans: true,
    })
    .unwrap();
    assert!(!orphan.exists(), "pruned: {:?}", result0.pruned_worktrees);
    assert!(
        created_keep.worktree_dir.exists(),
        "unmerged write still protected"
    );
}

fn seat_caller(name: &str) -> VerifiedCaller {
    seat_caller_official(name, "supervisor")
}

/// C1408 #1: seat A's `gc --days 0` must not touch seat B's jobs,
/// worktrees or branches, must not prune orphans (only
/// human/watchdog may), and a seat with zero jobs changes nothing.
#[test]
fn gc_seat_isolation_and_empty_seat() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    let mk = |fx: &Fixture, job: &str, parent: &str, status: &str| {
        let created = create_worktree(&fx.create_opts(job)).unwrap();
        let mut meta = sample_meta_for(job, &created);
        meta.parent_name = parent.to_string();
        meta.status = status.to_string();
        meta.ended_at = Some(Some("2026-01-01T00:00:00.000Z".to_string()));
        meta.created_at = "2026-01-01T00:00:00.000Z".to_string();
        meta.seeded_paths = vec![];
        write_meta_file(&fx.project, &meta);
        created
    };
    let a_keep = mk(&fx, "jobga-20261224-120100-aa01", "supA", "done");
    let b_keep = mk(&fx, "jobgb-20261224-120101-aa02", "supB", "done");
    let a_old = mk(&fx, "jobga-20261224-120102-aa03", "supA", "merged");
    let orphan = worktree_dir_for(&fx.project, "orphan-gc-x");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("x.txt"), "orphan").unwrap();

    // Seat A gc --days 0: own expired merged job deleted, own
    // unmerged protected, seat B entirely intact, orphan kept.
    let res_a = gc_jobs_meta(&fx.project, Some(&seat_caller("supA")), &roster, &env, 0, false).unwrap();
    let deleted_a: Vec<String> = res_a
        .deleted_jobs
        .iter()
        .map(|v| v["job"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        deleted_a.contains(&a_old.branch.trim_start_matches("subcli/").to_string()),
        "deleted: {deleted_a:?}"
    );
    assert!(!job_dir_for(&fx.project, "jobga-20261224-120102-aa03").exists());
    assert!(!a_old.worktree_dir.exists());
    assert!(!fx.branch_exists(&a_old.branch));
    assert!(job_dir_for(&fx.project, "jobgb-20261224-120101-aa02").exists());
    assert!(b_keep.worktree_dir.exists(), "seat B worktree untouched");
    assert!(fx.branch_exists(&b_keep.branch), "seat B branch untouched");
    assert!(job_dir_for(&fx.project, "jobga-20261224-120100-aa01").exists());
    assert!(a_keep.worktree_dir.exists());
    assert!(orphan.exists(), "non-privileged seat must not prune orphans");
    assert!(res_a.pruned_worktrees.is_empty(), "{:?}", res_a.pruned_worktrees);

    // Empty seat: zero jobs of its own -> nothing changes at all.
    let res_c = gc_jobs_meta(&fx.project, Some(&seat_caller("supC")), &roster, &env, 0, false).unwrap();
    assert!(res_c.deleted_jobs.is_empty(), "{:?}", res_c.deleted_jobs);
    assert!(res_c.pruned_worktrees.is_empty(), "{:?}", res_c.pruned_worktrees);
    assert!(job_dir_for(&fx.project, "jobgb-20261224-120101-aa02").exists());
    assert!(b_keep.worktree_dir.exists());
    assert!(fx.branch_exists(&b_keep.branch));
    assert!(a_keep.worktree_dir.exists());
    assert!(orphan.exists());

    // Only human (or watchdog) prunes orphans; unmerged writes of
    // every seat stay protected without force.
    let res_h = gc_jobs_meta(&fx.project, Some(&host), &roster, &env, 0, false).unwrap();
    assert!(!orphan.exists(), "human gc prunes orphan: {:?}", res_h.pruned_worktrees);
    assert!(b_keep.worktree_dir.exists());
    assert!(fx.branch_exists(&b_keep.branch));
    assert!(a_keep.worktree_dir.exists());
}

/// C1408 #2: corrupt/missing `meta.json` jobs are never GC'd
/// (worktree + branch survive even for human), are reported in
/// `errors`, and are listed by `status` as corrupt.
#[test]
fn gc_corrupt_meta_protected_and_status_lists_it() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    let corrupt_id = "corrupt-20261224-120103-aa04";
    let created = create_worktree(&fx.create_opts(corrupt_id)).unwrap();
    std::fs::write(created.worktree_dir.join("keep.txt"), "keep me\n").unwrap();
    let cdir = job_dir_for(&fx.project, corrupt_id);
    std::fs::create_dir_all(&cdir).unwrap();
    std::fs::write(cdir.join("meta.json"), "{ this is not json\n").unwrap();
    let missing_id = "missing-20261224-120104-aa05";
    let created2 = create_worktree(&fx.create_opts(missing_id)).unwrap();
    let mdir = job_dir_for(&fx.project, missing_id);
    std::fs::create_dir_all(&mdir).unwrap();

    let result = gc_jobs_meta(&fx.project, Some(&host), &roster, &env, 0, false).unwrap();
    assert!(created.worktree_dir.exists(), "corrupt worktree protected");
    assert!(fx.branch_exists(&created.branch), "corrupt branch protected");
    assert!(created2.worktree_dir.exists(), "missing-meta worktree protected");
    assert!(fx.branch_exists(&created2.branch));
    let err_for = |job: &str| {
        result
            .errors
            .iter()
            .find(|v| v["job"].as_str() == Some(job))
            .cloned()
    };
    let e1 = err_for(corrupt_id).expect("corrupt job reported in errors");
    assert!(
        e1["detail"].as_str().unwrap_or("").contains("解析失败"),
        "{e1}"
    );
    let e2 = err_for(missing_id).expect("missing-meta job reported in errors");
    assert!(
        e2["detail"].as_str().unwrap_or("").contains("缺失"),
        "{e2}"
    );
    assert!(
        result
            .pruned_worktrees
            .iter()
            .all(|v| !v.as_str().unwrap_or("").contains(corrupt_id)),
        "corrupt worktree must not be pruned: {:?}",
        result.pruned_worktrees
    );

    // status (--all, human) lists both corrupt jobs explicitly.
    let view = handle_status(&fx.project, &roster, Some(&host), &env, None, true).unwrap();
    let found = view
        .jobs
        .iter()
        .find(|j| j.meta.job == corrupt_id)
        .expect("corrupt job listed in status");
    assert_eq!(found.meta.status, "corrupt");
    assert_eq!(
        found.display_status,
        Some(Some("corrupt(meta不可读)".to_string()))
    );
    assert!(
        opt_str(&found.meta.error_message)
            .unwrap_or("")
            .contains("解析失败"),
        "{found:?}"
    );
    let found_json = serde_json::to_value(found).unwrap();
    assert_eq!(found_json["status"], "corrupt");
    assert_eq!(found_json["displayStatus"], "corrupt(meta不可读)");
    assert!(found_json["errorMessage"]
        .as_str()
        .unwrap_or("")
        .contains("corrupt"));
    assert!(view.jobs.iter().any(|j| j.meta.job == missing_id));
    // Single-job status also surfaces the corrupt entry.
    let single = handle_status(&fx.project, &roster, Some(&host), &env, Some(corrupt_id), false).unwrap();
    assert_eq!(single.job.expect("single corrupt job").meta.status, "corrupt");
}

/// C1408 #5: seeded paths (incl. a symlinked `node_modules`) are
/// excluded from dirty checks — seeded-only worktrees discard and
/// merge cleanly, while an extra uncommitted business file still
/// blocks discard.
#[test]
fn seeded_worktree_discards_and_merges() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    // Untracked node_modules in the main repo (not gitignored, so
    // the seeded symlink really shows up in `git status`).
    let nm = fx.repo.join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("pkg.js"), "pkg").unwrap();
    let seed_opts = |fx: &Fixture, job: &str| {
        let mut opts = fx.create_opts(job);
        opts.allow_dirty_base = true;
        opts.seeds = SeedSelection::List(vec![Seed {
            mode: "link".to_string(),
            path: "node_modules".to_string(),
        }]);
        opts
    };
    // Seeded-only: discard without force succeeds.
    let job1 = "jobseed1-20261224-120106-aa07";
    let c1 = create_worktree(&seed_opts(&fx, job1)).unwrap();
    assert_eq!(c1.seeded_paths, vec!["node_modules".to_string()]);
    assert!(c1.worktree_dir.join("node_modules").is_symlink());
    let mut m1 = sample_meta_for(job1, &c1);
    m1.status = "done".to_string();
    m1.seeded_paths = vec!["node_modules".to_string()];
    write_meta_file(&fx.project, &m1);
    // Sanity: raw status is dirty, seeded-aware listing is clean.
    assert!(worktree_has_pending_changes(&c1.worktree_dir).unwrap());
    assert!(
        list_uncommitted_non_seeded_files(&c1.worktree_dir, &["node_modules".to_string()])
            .unwrap()
            .is_empty()
    );
    let discarded = discard_job_meta(&fx.project, job1, Some(&host), &roster, &env, false).unwrap();
    assert!(discarded.removed_worktree);
    assert!(!c1.worktree_dir.exists());
    assert!(!fx.branch_exists(&c1.branch));

    // Seeded + one uncommitted business file: still blocked.
    let job2 = "jobseed2-20261224-120107-aa08";
    let c2 = create_worktree(&seed_opts(&fx, job2)).unwrap();
    let mut m2 = sample_meta_for(job2, &c2);
    m2.status = "done".to_string();
    m2.seeded_paths = vec!["node_modules".to_string()];
    write_meta_file(&fx.project, &m2);
    std::fs::write(c2.worktree_dir.join("biz.txt"), "wip\n").unwrap();
    let err = discard_job_meta(&fx.project, job2, Some(&host), &roster, &env, false).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("WORKTREE_DIRTY_UNCOMMITTED"));
    assert!(err.message.contains("biz.txt"), "{}", err.message);
    assert!(c2.worktree_dir.exists());
    assert!(fx.branch_exists(&c2.branch));
    discard_job_meta(&fx.project, job2, Some(&host), &roster, &env, true).unwrap();
    assert!(!c2.worktree_dir.exists());

    // Merge with only the seeded symlink dirty: succeeds. Remove
    // the main-repo source afterwards so the main tree is clean
    // (the worktree link dangles but still lists in git status).
    let fx2 = Fixture::new();
    let nm2 = fx2.repo.join("node_modules");
    std::fs::create_dir_all(&nm2).unwrap();
    std::fs::write(nm2.join("pkg.js"), "pkg").unwrap();
    let job3 = "jobseed3-20261224-120108-aa09";
    let c3 = create_worktree(&seed_opts(&fx2, job3)).unwrap();
    std::fs::remove_dir_all(&nm2).unwrap();
    std::fs::write(c3.worktree_dir.join("seeded-feature.txt"), "feature\n").unwrap();
    commit_worktree(&CommitWorktreeOpts {
        worktree_dir: c3.worktree_dir.clone(),
        job_id: job3.to_string(),
        subcli_name: "test".to_string(),
        title: "seeded feature".to_string(),
        seeded_paths: vec!["node_modules".to_string()],
    })
    .unwrap();
    let mut m3 = sample_meta_for(job3, &c3);
    m3.status = "done".to_string();
    m3.seeded_paths = vec!["node_modules".to_string()];
    write_meta_file(&fx2.project, &m3);
    let merged = merge_job_meta(&fx2.project, job3, Some(&host), &roster, &env, None, false).unwrap();
    assert!(merged.merged_sha.is_some());
    assert!(fx2.repo.join("seeded-feature.txt").exists());
    assert!(!c3.worktree_dir.exists());
    assert!(!fx2.branch_exists(&c3.branch));
}

/// C1408 #4: ordinary merge with uncommitted worktree content is
/// blocked before any mutation (error names the files); `--force`
/// lets it through.
#[test]
fn merge_blocks_uncommitted_then_force_passes() {
    let fx = Fixture::new();
    let roster = parse_roster_content("mode: M\n");
    let host = host_caller_official();
    let env = BTreeMap::new();
    let job = "jobmrg1-20261224-120109-aa10";
    let created = create_worktree(&fx.create_opts(job)).unwrap();
    std::fs::write(created.worktree_dir.join("committed.txt"), "committed\n").unwrap();
    fx.commit_in(&created.worktree_dir, job, "committed feature");
    std::fs::write(created.worktree_dir.join("uncommitted.txt"), "wip\n").unwrap();
    std::fs::write(created.worktree_dir.join("base.txt"), "dirty wt\n").unwrap();
    let mut meta = sample_meta_for(job, &created);
    meta.status = "done".to_string();
    meta.seeded_paths = vec![];
    write_meta_file(&fx.project, &meta);
    let head_before = fx.head();

    let err = merge_job_meta(&fx.project, job, Some(&host), &roster, &env, None, false).unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("WORKTREE_DIRTY_UNCOMMITTED"), "{err:?}");
    assert_eq!(err.exit_code, 4);
    assert!(err.message.contains("uncommitted.txt"), "{}", err.message);
    assert!(err.message.contains("base.txt"), "{}", err.message);
    // Zero mutation: HEAD, main tree, worktree, branch, meta status.
    assert_eq!(fx.head(), head_before);
    assert!(!fx.repo.join("committed.txt").exists());
    assert_eq!(std::fs::read_to_string(fx.repo.join("base.txt")).unwrap(), "base\n");
    assert_eq!(fx.status_porcelain(), "");
    assert!(created.worktree_dir.exists());
    assert_eq!(
        std::fs::read_to_string(created.worktree_dir.join("uncommitted.txt")).unwrap(),
        "wip\n"
    );
    assert!(fx.branch_exists(&created.branch));
    assert_eq!(
        read_job_meta(&job_dir_for(&fx.project, job)).unwrap().unwrap().status,
        "done"
    );

    // --force passes.
    let merged = merge_job_meta(&fx.project, job, Some(&host), &roster, &env, None, true).unwrap();
    assert!(merged.merged_sha.is_some());
    assert_eq!(
        std::fs::read_to_string(fx.repo.join("committed.txt")).unwrap(),
        "committed\n"
    );
    assert!(!created.worktree_dir.exists());
    assert!(!fx.branch_exists(&created.branch));
    assert_eq!(
        read_job_meta(&job_dir_for(&fx.project, job)).unwrap().unwrap().status,
        "merged"
    );
}

#[test]
fn allocate_port_and_diff_helpers() {
    let port = allocate_free_port().unwrap();
    assert!(port > 0);
    let fx = Fixture::new();
    let created = create_worktree(&fx.create_opts("job-diff1")).unwrap();
    std::fs::write(created.worktree_dir.join("changed.txt"), "new\n").unwrap();
    fx.commit_in(&created.worktree_dir, "job-diff1", "add changed");
    let files = changed_files(&created.worktree_dir, Some(&created.base_sha)).unwrap();
    assert_eq!(files, vec!["changed.txt"]);
    let stat = diff_stat(&created.worktree_dir, Some(&created.base_sha)).unwrap();
    assert!(stat.contains("1 file changed"), "{stat}");
    assert!(!worktree_has_pending_changes(&created.worktree_dir).unwrap());
}
