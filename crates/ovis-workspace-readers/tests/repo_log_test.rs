//! Self-contained port of `ovis/server/repo-log.test.ts`.

use std::fs;
use std::path::Path;
use std::process::Command;

use ovis_git_pr_watch::command::SystemCommandRunner;
use ovis_git_pr_watch::repo_diff::{
    EMPTY_TREE_OIDS, RepoDiffOptions, RepoDiffQuery, repo_diff_file, repo_diff_files,
};
use ovis_workspace_readers::repo_log::{
    REPO_LOG_MAX_LIMIT, RepoLogKind, RepoLogOptions, RepoLogParams, repo_branches, repo_commit,
    repo_log, repo_log_response,
};
use tempfile::TempDir;

fn git(cwd: &Path, args: &[&str], at: Option<i64>) -> String {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
        "-C",
    ])
    .arg(cwd)
    .args(args)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_AUTHOR_NAME", "Fixture")
    .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
    .env("GIT_COMMITTER_NAME", "Fixture")
    .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    if let Some(ts) = at {
        let date = format!("{ts} +0900");
        cmd.env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
    }
    let output = cmd.output().expect("git command");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn repository(scratch: &Path, name: &str) -> std::path::PathBuf {
    let root = scratch.join(name);
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"], None);
    root
}

fn commit(root: &Path, message: &str, at: i64, file: &str) -> String {
    fs::write(root.join(file), format!("{message}\n")).unwrap();
    git(root, &["add", "--", file], None);
    git(root, &["commit", "-q", "-m", message], Some(at));
    git(root, &["rev-parse", "HEAD"], None)
}

#[test]
fn pages_from_pinned_commit_newest_first_with_full_refs() {
    let scratch = TempDir::new().unwrap();
    let root = repository(scratch.path(), "log");
    let oids: Vec<String> = (1..=5)
        .map(|n| {
            commit(
                &root,
                &format!("commit {n}"),
                1_700_000_000 + n * 60,
                "a.txt",
            )
        })
        .collect();
    git(&root, &["branch", "feat/a,b", &oids[2]], None);
    git(
        &root,
        &["tag", "-a", "v1.0", "-m", "release", &oids[0]],
        None,
    );
    git(
        &root,
        &["update-ref", "refs/remotes/origin/main", &oids[3]],
        None,
    );
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
        None,
    );

    let runner = SystemCommandRunner;
    let opts = RepoLogOptions::default();

    let first = repo_log(
        &root,
        &RepoLogParams {
            limit: Some("2".to_owned()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(first.r#ref, "HEAD");
    assert_eq!(first.oid.as_deref(), Some(oids[4].as_str()));
    let subjects: Vec<&str> = first.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["commit 5", "commit 4"]);
    assert_eq!(first.commits[0].oid, oids[4]);
    assert_eq!(first.commits[0].parents, vec![oids[3].clone()]);
    assert_eq!(first.commits[0].author.name, "Fixture");
    assert_eq!(first.commits[0].author.email, "fixture@example.invalid");
    assert_eq!(first.commits[0].author.time, "2023-11-15T07:18:20+09:00");
    assert_eq!(first.commits[0].refs, vec!["refs/heads/main"]);
    assert_eq!(first.commits[1].refs, vec!["refs/remotes/origin/main"]);
    assert_eq!(first.next_skip, Some(2));

    commit(&root, "commit 6", 1_700_000_000 + 6 * 60, "a.txt");
    let second = repo_log(
        &root,
        &RepoLogParams {
            limit: Some("2".to_owned()),
            oid: first.oid.clone(),
            skip: first.next_skip.map(|s| s.to_string()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(second.commits[0].subject, "commit 3");
    assert_eq!(second.commits[0].refs, vec!["refs/heads/feat/a,b"]);
    assert_eq!(second.commits[1].subject, "commit 2");
    assert!(second.commits[1].refs.is_empty());

    let last = repo_log(
        &root,
        &RepoLogParams {
            limit: Some("2".to_owned()),
            oid: first.oid.clone(),
            skip: Some("4".to_owned()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(last.commits.len(), 1);
    assert_eq!(last.commits[0].subject, "commit 1");
    assert!(last.commits[0].parents.is_empty());
    assert_eq!(last.commits[0].refs, vec!["refs/tags/v1.0"]);
    assert_eq!(last.next_skip, None);

    let branch = repo_log(
        &root,
        &RepoLogParams {
            r#ref: Some("refs/heads/feat/a,b".to_owned()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(branch.oid.as_deref(), Some(oids[2].as_str()));
    let b_subs: Vec<&str> = branch.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(b_subs, vec!["commit 3", "commit 2", "commit 1"]);
    assert_eq!(branch.next_skip, None);
}

#[test]
fn answers_empty_page_for_unborn_repo_and_refuses_invalid_params() {
    let scratch = TempDir::new().unwrap();
    let empty = repository(scratch.path(), "unborn");
    let runner = SystemCommandRunner;
    let opts = RepoLogOptions::default();

    let page = repo_log(&empty, &RepoLogParams::default(), &opts, &runner).unwrap();
    assert_eq!(page.oid, None);
    assert!(page.commits.is_empty());
    assert_eq!(page.next_skip, None);
    assert!(page.repository.unborn);

    let root = repository(scratch.path(), "valid");
    commit(&root, "one", 1_700_000_000, "a.txt");
    let bad_cases = [
        (
            RepoLogParams {
                r#ref: Some("--all".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_revision",
        ),
        (
            RepoLogParams {
                r#ref: Some("main..feat".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_revision",
        ),
        (
            RepoLogParams {
                r#ref: Some("nope".to_owned()),
                ..RepoLogParams::default()
            },
            "revision_not_found",
        ),
        (
            RepoLogParams {
                oid: Some("main".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_revision",
        ),
        (
            RepoLogParams {
                oid: Some("0".repeat(40)),
                ..RepoLogParams::default()
            },
            "revision_not_found",
        ),
        (
            RepoLogParams {
                limit: Some("0".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_limit",
        ),
        (
            RepoLogParams {
                limit: Some((REPO_LOG_MAX_LIMIT + 1).to_string()),
                ..RepoLogParams::default()
            },
            "invalid_limit",
        ),
        (
            RepoLogParams {
                skip: Some("-1".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_skip",
        ),
        (
            RepoLogParams {
                skip: Some("x".to_owned()),
                ..RepoLogParams::default()
            },
            "invalid_skip",
        ),
    ];
    for (params, expected_code) in bad_cases {
        let err = repo_log(&root, &params, &opts, &runner).unwrap_err();
        assert_eq!(err.code(), expected_code, "for params {params:?}");
    }
}

#[test]
fn lists_branches_current_first_then_newest_with_upstream_tracking() {
    let scratch = TempDir::new().unwrap();
    let root = repository(scratch.path(), "branches");
    let base = commit(&root, "base", 1_700_000_000, "a.txt");
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        None,
    );
    git(
        &root,
        &["update-ref", "refs/remotes/origin/main", &base],
        None,
    );
    git(
        &root,
        &["branch", "--set-upstream-to=origin/main", "main"],
        None,
    );
    commit(&root, "ahead on main", 1_700_000_100, "a.txt");
    git(&root, &["checkout", "-q", "-b", "old", &base], None);
    commit(&root, "old work", 1_700_000_050, "b.txt");
    git(&root, &["checkout", "-q", "-b", "newest"], None);
    commit(&root, "newest work", 1_700_000_200, "c.txt");
    git(
        &root,
        &["update-ref", "refs/remotes/origin/gone", &base],
        None,
    );
    git(
        &root,
        &["branch", "--set-upstream-to=origin/gone", "old"],
        None,
    );
    git(
        &root,
        &["update-ref", "-d", "refs/remotes/origin/gone"],
        None,
    );
    git(&root, &["checkout", "-q", "main"], None);

    let runner = SystemCommandRunner;
    let listed = repo_branches(&root, &RepoLogOptions::default(), &runner).unwrap();
    let summary: Vec<_> = listed
        .branches
        .iter()
        .map(|b| {
            (
                b.name.as_str(),
                b.current,
                b.upstream.as_deref(),
                b.ahead,
                b.behind,
                b.upstream_gone,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "refs/heads/main",
                true,
                Some("refs/remotes/origin/main"),
                Some(1),
                Some(0),
                false
            ),
            ("refs/heads/newest", false, None, None, None, false),
            (
                "refs/heads/old",
                false,
                Some("refs/remotes/origin/gone"),
                None,
                None,
                true
            ),
        ]
    );
    assert_eq!(listed.branches[0].subject, "ahead on main");
    assert_eq!(listed.branches[0].committed_at, "2023-11-15T07:15:00+09:00");
    assert!(!listed.truncated);

    let cut = repo_branches(
        &root,
        &RepoLogOptions {
            diff: RepoDiffOptions {
                max_refs: Some(1),
                ..RepoDiffOptions::default()
            },
            max_message_bytes: None,
        },
        &runner,
    )
    .unwrap();
    assert_eq!(cut.branches.len(), 1);
    assert_eq!(cut.branches[0].name, "refs/heads/main");
    assert!(cut.truncated);
}

#[test]
fn shows_commit_message_parents_empty_tree_shallow_boundary_and_truncation() {
    let scratch = TempDir::new().unwrap();
    let root = repository(scratch.path(), "show");
    let first = commit(&root, "root commit", 1_700_000_000, "a.txt");
    git(&root, &["checkout", "-q", "-b", "side"], None);
    commit(&root, "side work", 1_700_000_100, "side.txt");
    git(&root, &["checkout", "-q", "main"], None);
    let main_tip = commit(&root, "main work", 1_700_000_200, "main.txt");
    git(
        &root,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge side\n\nThe whole story, line one.\nLine two, ünïcode.",
            "side",
        ],
        Some(1_700_000_300),
    );
    let merge = git(&root, &["rev-parse", "HEAD"], None);
    assert_eq!(git(&root, &["rev-parse", "HEAD^1"], None), main_tip);

    let runner = SystemCommandRunner;
    let opts = RepoLogOptions::default();

    let detail = repo_commit(
        &root,
        &RepoLogParams {
            rev: Some("HEAD".to_owned()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(detail.commit.oid, merge);
    assert_eq!(detail.commit.parents.len(), 2);
    assert_eq!(
        detail.message,
        "Merge side\n\nThe whole story, line one.\nLine two, ünïcode."
    );
    assert!(!detail.message_truncated);
    assert_eq!(
        detail.base.as_deref(),
        Some(detail.commit.parents[0].as_str())
    );
    assert_eq!(detail.commit.refs, vec!["refs/heads/main"]);
    assert!(!detail.refs_truncated);

    // Cross-check with ovis-git-pr-watch repo_diff_files
    let changes = repo_diff_files(
        &root,
        &RepoDiffQuery {
            scope: Some("commit".to_owned()),
            base: detail.base.clone(),
            head: Some(detail.commit.oid.clone()),
            ..RepoDiffQuery::default()
        },
        &RepoDiffOptions::default(),
        &runner,
    )
    .unwrap();
    let paths: Vec<&str> = changes.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["side.txt"]);

    // Root commit uses EMPTY_TREE
    let root_detail = repo_commit(
        &root,
        &RepoLogParams {
            rev: Some(first.clone()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert!(root_detail.commit.parents.is_empty());
    assert_eq!(root_detail.base.as_deref(), Some(EMPTY_TREE_OIDS[0]));
    let root_patch = repo_diff_file(
        &root,
        &RepoDiffQuery {
            scope: Some("commit".to_owned()),
            base: Some(EMPTY_TREE_OIDS[0].to_owned()),
            head: Some(first.clone()),
            path: Some("a.txt".to_owned()),
            ..RepoDiffQuery::default()
        },
        &RepoDiffOptions::default(),
        &runner,
    )
    .unwrap();
    assert!(
        root_patch
            .patch
            .as_deref()
            .unwrap_or("")
            .contains("\n+root commit\n")
    );

    // Shallow clone boundary has base = None
    let shallow = scratch.path().join("show-shallow");
    let url = format!("file://{}", root.display());
    git(
        scratch.path(),
        &["clone", "-q", "--depth=1", &url, &shallow.to_string_lossy()],
        None,
    );
    let boundary = repo_commit(
        &shallow,
        &RepoLogParams {
            rev: Some("HEAD".to_owned()),
            ..RepoLogParams::default()
        },
        &opts,
        &runner,
    )
    .unwrap();
    assert_eq!(boundary.commit.oid, merge);
    assert!(boundary.commit.parents.is_empty());
    assert_eq!(boundary.base, None);

    // Exact cap vs truncated cap
    let whole = repo_commit(
        &root,
        &RepoLogParams {
            rev: Some(first),
            ..RepoLogParams::default()
        },
        &RepoLogOptions {
            diff: RepoDiffOptions::default(),
            max_message_bytes: Some("root commit".len()),
        },
        &runner,
    )
    .unwrap();
    assert_eq!(whole.message, "root commit");
    assert!(!whole.message_truncated);

    let cut = repo_commit(
        &root,
        &RepoLogParams {
            rev: Some(merge),
            ..RepoLogParams::default()
        },
        &RepoLogOptions {
            diff: RepoDiffOptions::default(),
            max_message_bytes: Some(12),
        },
        &runner,
    )
    .unwrap();
    assert_eq!(cut.message, "Merge side\n\n");
    assert!(cut.message_truncated);

    // HTTP envelope wrapper
    let ok_resp = repo_log_response(
        RepoLogKind::Log,
        &root,
        &RepoLogParams::default(),
        &opts,
        &runner,
    );
    assert_eq!(ok_resp.status, 200);
    assert_eq!(
        ok_resp.headers,
        vec![("cache-control".to_owned(), "private, no-store".to_owned())]
    );
    let err_resp = repo_log_response(
        RepoLogKind::Show,
        &root,
        &RepoLogParams::default(),
        &opts,
        &runner,
    );
    assert_eq!(err_resp.status, 400);
    assert_eq!(err_resp.body["error"]["code"], "invalid_revision");
    let not_repo = repo_log_response(
        RepoLogKind::Log,
        scratch.path(),
        &RepoLogParams::default(),
        &opts,
        &runner,
    );
    assert_eq!(not_repo.status, 409);
    assert_eq!(not_repo.body["error"]["code"], "not_a_repository");
}
