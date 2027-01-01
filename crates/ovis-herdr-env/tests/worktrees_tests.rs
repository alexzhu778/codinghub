//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/worktrees.test.ts` plus comprehensive boundary tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ovis_herdr_env::env_traits::{
    CommandOutput, CommandRequest, CommandRunner, EnvMap, SystemCommandRunner, current_env,
};
use ovis_herdr_env::error::{CommandError, WorktreeError};
use ovis_herdr_env::worktrees::{
    Checkout, GitEnvironmentOptions, HerdrWorkspaceWorktree, STRIPPED_GIT_VARS, WORKTREE_LABEL,
    WorkspaceWorktreeInfo, checkout_holding, default_checkout_path, facts_of, git_dir_identity,
    git_environment, labeled_worktree, parse_checkouts, real_path, repository_of, worktree_folder,
    worktree_label, worktree_label_with_id, worktree_of_labels,
};

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct ClosureRunner<F>(F);
impl<F> CommandRunner for ClosureRunner<F>
where
    F: Fn(&CommandRequest) -> Result<CommandOutput, CommandError>,
{
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        (self.0)(req)
    }
}

// 1. Original test from worktrees.test.ts:
// "reads a repository through the git it is given, and names no path from this disk"
#[test]
fn t01_reads_repository_through_given_git_and_names_no_disk_path() {
    let asked = Mutex::new(Vec::<Vec<String>>::new());
    let runner = ClosureRunner(|req: &CommandRequest| {
        assert_eq!(req.program, "git");
        asked.lock().expect("lock").push(req.args.clone());
        let stdout = if req.args.iter().any(|a| a == "rev-parse") {
            "/srv/lab/wt\n/srv/lab/.git\n/srv/lab/.git/worktrees/wt\n"
        } else {
            "worktree /srv/lab\0HEAD abc\0branch refs/heads/main\0\0worktree /srv/lab/wt\0HEAD def\0branch refs/heads/fix\0\0"
        };
        Ok(CommandOutput {
            code: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });

    let repo = repository_of("/srv/lab/wt/src", &runner, &EnvMap::new(), &|p| {
        p.to_owned()
    })
    .expect("repository_of");
    assert_eq!(repo.repo_key, "/srv/lab/.git");
    assert_eq!(repo.repo_name, "lab");
    assert_eq!(repo.repo_root, "/srv/lab");
    assert_eq!(repo.checkout, "/srv/lab/wt");
    assert_eq!(repo.git_dir, "/srv/lab/.git/worktrees/wt");
    let paths: Vec<&str> = repo.checkouts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, vec!["/srv/lab", "/srv/lab/wt"]);
    assert!(
        asked
            .lock()
            .expect("lock")
            .iter()
            .all(|argv| argv.len() >= 2 && argv[0] == "-C" && argv[1] == "/srv/lab/wt/src")
    );
}

#[test]
fn t02_worktree_folder_and_default_checkout_path() {
    assert_eq!(worktree_folder("  feat/login/v2  "), "feat-login-v2");
    assert_eq!(worktree_folder("main"), "main");
    assert_eq!(worktree_folder("\u{00A0}fix/a/b\u{3000}"), "fix-a-b");
    assert_eq!(
        default_checkout_path("/home/alice", "ovis", "feat/worktrees"),
        "/home/alice/.herdr/worktrees/ovis/feat-worktrees"
    );
}

#[test]
fn t03_labeled_worktree_and_worktree_of_labels_roundtrip_and_invalid() {
    let facts = WorkspaceWorktreeInfo {
        repo_key: "/srv/lab/.git".to_owned(),
        repo_name: "lab".to_owned(),
        repo_root: "/srv/lab".to_owned(),
        checkout_path: "/srv/lab/wt".to_owned(),
        is_linked_worktree: true,
    };

    // With git_id
    let mut labels = BTreeMap::new();
    labels.insert(
        WORKTREE_LABEL.to_owned(),
        worktree_label_with_id(&facts, Some("1:2:3")),
    );
    let parsed = labeled_worktree(Some(&labels)).expect("parsed");
    assert_eq!(parsed.facts, facts);
    assert_eq!(parsed.git_id.as_deref(), Some("1:2:3"));
    assert_eq!(
        worktree_of_labels(Some(&labels)),
        Some(HerdrWorkspaceWorktree {
            repo_key: facts.repo_key.clone(),
            repo_name: facts.repo_name.clone(),
            repo_root: facts.repo_root.clone(),
            checkout_path: facts.checkout_path.clone(),
            is_linked_worktree: true,
            git_id: Some("1:2:3".to_owned()),
        })
    );

    // Empty git_id omitted in worktree_of_labels
    labels.insert(
        WORKTREE_LABEL.to_owned(),
        worktree_label_with_id(&facts, Some("")),
    );
    assert_eq!(
        worktree_of_labels(Some(&labels)).expect("some").git_id,
        None
    );

    // Null git_id
    labels.insert(
        WORKTREE_LABEL.to_owned(),
        worktree_label_with_id(&facts, None),
    );
    assert_eq!(labeled_worktree(Some(&labels)).expect("some").git_id, None);
    assert_eq!(
        worktree_of_labels(Some(&labels)).expect("some").git_id,
        None
    );

    // Invalid inputs
    assert_eq!(labeled_worktree(None), None);
    assert_eq!(labeled_worktree(Some(&BTreeMap::new())), None);
    for bad in [
        "",
        "not json",
        "[]",
        "null",
        r#"{"repo_key":"a"}"#,
        r#"{"repo_key":"a","repo_name":"b","repo_root":"c","checkout_path":"d","is_linked_worktree":"yes"}"#,
    ] {
        labels.insert(WORKTREE_LABEL.to_owned(), bad.to_owned());
        assert_eq!(labeled_worktree(Some(&labels)), None, "bad={bad}");
    }
}

#[test]
fn t04_git_environment_strips_overrides_and_sets_flags() {
    let mut base = EnvMap::new();
    for var in STRIPPED_GIT_VARS {
        base.insert((*var).to_owned(), "override".to_owned());
    }
    base.insert("KEEP_ME".to_owned(), "ok".to_owned());

    let def = git_environment(&base, GitEnvironmentOptions::default());
    for var in STRIPPED_GIT_VARS {
        assert!(!def.contains_key(*var), "should strip {var}");
    }
    assert_eq!(def.get("KEEP_ME").map(String::as_str), Some("ok"));
    assert_eq!(
        def.get("GIT_TERMINAL_PROMPT").map(String::as_str),
        Some("0")
    );
    assert_eq!(def.get("GIT_OPTIONAL_LOCKS").map(String::as_str), Some("0"));
    assert!(!def.contains_key("GIT_NO_LAZY_FETCH"));
    assert_eq!(def.get("LC_ALL").map(String::as_str), Some("C"));

    let custom = git_environment(
        &base,
        GitEnvironmentOptions {
            optional_locks: false,
            no_lazy_fetch: true,
        },
    );
    assert!(!custom.contains_key("GIT_OPTIONAL_LOCKS"));
    assert_eq!(
        custom.get("GIT_NO_LAZY_FETCH").map(String::as_str),
        Some("1")
    );
}

#[test]
fn t05_parse_checkouts_nul_and_newline_modes() {
    let nul_porcelain = concat!(
        "worktree /repo\0HEAD 111\0branch refs/heads/main\0\0",
        "worktree /repo-bare\0bare\0\0",
        "worktree /repo-detached\0HEAD 222\0detached\0\0",
        "worktree /repo-prunable\0HEAD 333\0branch refs/heads/old\0prunable gitdir file points to non-existent location\0\0",
        "HEAD orphan-no-worktree\0\0",
    );
    let checkouts = parse_checkouts(nul_porcelain, '\0');
    assert_eq!(
        checkouts,
        vec![
            Checkout {
                path: "/repo".to_owned(),
                branch: Some("main".to_owned()),
                is_bare: false,
                is_detached: false,
                is_prunable: false,
            },
            Checkout {
                path: "/repo-bare".to_owned(),
                branch: None,
                is_bare: true,
                is_detached: false,
                is_prunable: false,
            },
            Checkout {
                path: "/repo-detached".to_owned(),
                branch: None,
                is_bare: false,
                is_detached: true,
                is_prunable: false,
            },
            Checkout {
                path: "/repo-prunable".to_owned(),
                branch: Some("old".to_owned()),
                is_bare: false,
                is_detached: false,
                is_prunable: true,
            },
        ]
    );

    let nl_porcelain = "worktree /a\nHEAD 111\nbranch refs/heads/feat/x\nprunable\n\nworktree /b\nHEAD 222\ndetached\n";
    let by_line = parse_checkouts(nl_porcelain, '\n');
    assert_eq!(by_line.len(), 2);
    assert_eq!(by_line[0].branch.as_deref(), Some("feat/x"));
    assert!(by_line[0].is_prunable);
    assert!(by_line[1].is_detached);
}

#[test]
fn t06_repository_of_error_paths_and_git_234_fallback() {
    // 1. Not a git worktree
    let not_git = ClosureRunner(|_: &CommandRequest| {
        Ok(CommandOutput {
            code: Some(128),
            stdout: Vec::new(),
            stderr: b"fatal: not a git repository".to_vec(),
            timed_out: false,
            truncated: false,
        })
    });
    let err = repository_of("/tmp/no-git", &not_git, &EnvMap::new(), &|p| p.to_owned())
        .expect_err("not git");
    assert_eq!(err.code(), "not_git_worktree");
    assert!(matches!(err, WorktreeError::NotGitWorktree { .. }));

    // 2. Git older than 2.31 echoes --path-format=absolute
    let old_git = ClosureRunner(|_: &CommandRequest| {
        Ok(CommandOutput {
            code: Some(0),
            stdout: b"--path-format=absolute\n/srv/lab\n.git\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let err_old = repository_of("/srv/lab", &old_git, &EnvMap::new(), &|p| p.to_owned())
        .expect_err("old git");
    assert_eq!(err_old.code(), "worktree_list_failed");
    assert!(err_old.to_string().contains("2.31"));

    // 3. Git 2.34 fallback when -z returns "unknown switch"
    let fallback_git = ClosureRunner(|req: &CommandRequest| {
        if req.args.iter().any(|a| a == "rev-parse") {
            return Ok(CommandOutput {
                code: Some(0),
                stdout: b"/srv/lab\n/srv/lab/.git\n/srv/lab/.git\n".to_vec(),
                stderr: Vec::new(),
                timed_out: false,
                truncated: false,
            });
        }
        if req.args.iter().any(|a| a == "-z") {
            return Ok(CommandOutput {
                code: Some(129),
                stdout: Vec::new(),
                stderr: b"error: unknown switch `z'\n".to_vec(),
                timed_out: false,
                truncated: false,
            });
        }
        Ok(CommandOutput {
            code: Some(0),
            stdout: b"worktree /srv/lab\nHEAD abc\nbranch refs/heads/main\n\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let repo = repository_of("/srv/lab", &fallback_git, &EnvMap::new(), &|p| p.to_owned())
        .expect("fallback succeeds");
    assert_eq!(repo.checkouts.len(), 1);
    assert_eq!(repo.checkouts[0].branch.as_deref(), Some("main"));

    // 4. Spawn failure -> worktree_list_failed
    let spawn_fail = ClosureRunner(|_: &CommandRequest| {
        Err(CommandError::SpawnFailed {
            program: "git".to_owned(),
            message: "ENOENT".to_owned(),
        })
    });
    let err_spawn = repository_of("/srv/lab", &spawn_fail, &EnvMap::new(), &|p| p.to_owned())
        .expect_err("spawn fail");
    assert_eq!(err_spawn.code(), "worktree_list_failed");
}

#[test]
fn t07_facts_of_and_checkout_holding_nested_and_prefix_traps() {
    let checkouts = vec![
        Checkout {
            path: "/srv/repo".to_owned(),
            branch: Some("main".to_owned()),
            is_bare: false,
            is_detached: false,
            is_prunable: false,
        },
        Checkout {
            path: "/srv/repo/nested/wt".to_owned(),
            branch: Some("feat".to_owned()),
            is_bare: false,
            is_detached: false,
            is_prunable: false,
        },
    ];
    assert_eq!(
        checkout_holding(&checkouts, "/srv/repo"),
        Some("/srv/repo".to_owned())
    );
    assert_eq!(
        checkout_holding(&checkouts, "/srv/repo/src/lib.rs"),
        Some("/srv/repo".to_owned())
    );
    assert_eq!(
        checkout_holding(&checkouts, "/srv/repo/nested/wt/sub"),
        Some("/srv/repo/nested/wt".to_owned())
    );
    // Sibling prefix trap: /srv/repo2 must NOT match /srv/repo
    assert_eq!(checkout_holding(&checkouts, "/srv/repo2/file"), None);
    assert_eq!(checkout_holding(&checkouts, "/other"), None);

    let repo = ovis_herdr_env::worktrees::Repository {
        repo_key: "/srv/repo/.git".to_owned(),
        repo_name: "repo".to_owned(),
        repo_root: "/srv/repo".to_owned(),
        checkout: "/srv/repo/nested/wt".to_owned(),
        git_dir: "/srv/repo/.git/worktrees/wt".to_owned(),
        checkouts,
    };
    assert!(!facts_of(&repo, "/srv/repo").is_linked_worktree);
    assert!(facts_of(&repo, "/srv/repo/nested/wt").is_linked_worktree);
}

#[test]
fn t08_real_isolated_temp_git_repo_and_worktree_label() {
    let id = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let root = PathBuf::from("/tmp").join(format!("ovis-wt-test-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let main_repo = root.join("demo");
    fs::create_dir_all(&main_repo).expect("mkdir");

    let run_git = |cwd: &PathBuf, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&main_repo, &["init", "-b", "main"]);
    fs::write(main_repo.join("README.md"), "hi\n").expect("write");
    run_git(&main_repo, &["add", "README.md"]);
    run_git(&main_repo, &["commit", "-m", "init"]);
    let wt_dir = root.join("demo-wt");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/test",
            &wt_dir.to_string_lossy(),
        ],
    );

    let runner = SystemCommandRunner::new();
    let repo = repository_of(
        &wt_dir.to_string_lossy(),
        &runner,
        &current_env(),
        &real_path,
    )
    .expect("repository_of real git");
    assert_eq!(repo.repo_name, "demo");
    assert_eq!(repo.checkouts.len(), 2);
    assert_eq!(
        checkout_holding(&repo.checkouts, &wt_dir.to_string_lossy()),
        Some(real_path(&wt_dir.to_string_lossy()))
    );

    let facts = facts_of(&repo, &repo.checkout);
    assert!(facts.is_linked_worktree);
    let git_id = git_dir_identity(std::path::Path::new(&repo.git_dir));
    assert!(git_id.is_some());
    let label_str = worktree_label(&facts, std::path::Path::new(&repo.git_dir));
    let mut map = BTreeMap::new();
    map.insert(WORKTREE_LABEL.to_owned(), label_str);
    let roundtrip = worktree_of_labels(Some(&map)).expect("roundtrip");
    assert_eq!(roundtrip.repo_name, "demo");
    assert_eq!(roundtrip.git_id, git_id);

    let _ = fs::remove_dir_all(&root);
}
