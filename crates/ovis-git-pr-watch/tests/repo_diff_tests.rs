//! 1:1 Rust port of Ovis `server/repo-diff.test.ts`.
//!
//! Completely offline and self-contained using temporary local git repositories
//! and injectable `CommandRunner` wrappers.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ovis_git_pr_watch::command::{
    CommandError, CommandOutput, CommandRunner, CommandSpec, SystemCommandRunner,
};
use ovis_git_pr_watch::repo_diff::{
    EMPTY_TREE_OIDS, REPO_DIFF_CONTEXT_LINES, REPO_DIFF_MAX_FILES, REPO_DIFF_MAX_LIST_BYTES,
    REPO_DIFF_MAX_PATCH_BYTES, REPO_DIFF_MAX_REFS, RepoBranchComparison, RepoDiffOptions,
    RepoDiffQuery, RepoDiffScope, RepoDiffStatus, RepoDiffUnavailable, is_valid_oid,
    repo_diff_file, repo_diff_files, repo_diff_refs,
};

const UNICODE_PATH: &str = "dir with space/ünï 文件.txt";

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ovis-repodiff-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = fs::canonicalize(&dir).unwrap_or(dir);
        git(&path, &["init", "-q", "-b", "main"]);
        Self { path }
    }

    fn plain(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ovis-repodiff-plain-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = fs::canonicalize(&dir).unwrap_or(dir);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-C",
        ])
        .arg(cwd)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn update_refs(cwd: &Path, commands: &[String]) {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(cwd)
        .args(["update-ref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn update-ref");
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(format!("{}\n", commands.join("\n")).as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "update-ref failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn lines(count: usize, prefix: &str) -> String {
    (1..=count)
        .map(|i| format!("{prefix} {i}\n"))
        .collect::<Vec<_>>()
        .join("")
}

fn setup_changes_repo(label: &str) -> TempRepo {
    let repo = TempRepo::new(label);
    let root = repo.path();
    fs::create_dir_all(root.join("dir with space")).unwrap();
    fs::write(root.join("keep.txt"), "a\nb\nc\n").unwrap();
    fs::write(root.join("gone.txt"), "going\n").unwrap();
    fs::write(root.join("moved-from.txt"), lines(12, "line")).unwrap();
    fs::write(root.join("pic.bin"), [0u8, 1, 2, 3, 0, 255]).unwrap();
    fs::write(root.join(UNICODE_PATH), "eins\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);

    git(root, &["mv", "moved-from.txt", "moved-to.txt"]);
    fs::write(
        root.join("moved-to.txt"),
        lines(12, "line").replace("line 3\n", "line three\n"),
    )
    .unwrap();
    fs::write(root.join("staged-new.txt"), "fresh\n").unwrap();
    git(root, &["add", "moved-to.txt", "staged-new.txt"]);

    fs::write(root.join("keep.txt"), "a\nB\nc\nd\n").unwrap();
    fs::remove_file(root.join("gone.txt")).unwrap();
    fs::write(root.join("pic.bin"), [9u8, 0, 9, 0]).unwrap();
    fs::write(root.join(UNICODE_PATH), "zwei\n").unwrap();
    fs::write(root.join("new file.txt"), "one\ntwo\n").unwrap();
    fs::write(root.join("blob.bin"), [1u8, 0, 2, 0]).unwrap();
    repo
}

struct BranchFixture {
    repo: TempRepo,
    fork: String,
    base_tip: String,
    head: String,
}

fn setup_branch_repo(label: &str) -> BranchFixture {
    let repo = TempRepo::new(label);
    let root = repo.path();
    fs::write(root.join("shared.txt"), lines(6, "line")).unwrap();
    fs::write(root.join("base-only.txt"), "base\n").unwrap();
    fs::write(root.join("moved-from.txt"), lines(12, "line")).unwrap();
    fs::write(root.join("gone.txt"), "going\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "fork point"]);
    let fork = git(root, &["rev-parse", "HEAD"]).trim().to_string();

    git(root, &["checkout", "-q", "-b", "feature"]);
    fs::write(root.join("feature.txt"), "committed on the branch\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "branch work"]);

    git(root, &["checkout", "-q", "main"]);
    fs::write(root.join("base-only.txt"), "base moved on\n").unwrap();
    fs::write(
        root.join("shared.txt"),
        lines(6, "line").replace("line 1\n", "base edit\n"),
    )
    .unwrap();
    git(root, &["commit", "-q", "-a", "-m", "base moves on"]);
    let base_tip = git(root, &["rev-parse", "HEAD"]).trim().to_string();

    git(root, &["checkout", "-q", "feature"]);
    let head = git(root, &["rev-parse", "HEAD"]).trim().to_string();
    git(root, &["mv", "moved-from.txt", "moved-to.txt"]);
    fs::write(
        root.join("moved-to.txt"),
        lines(12, "line").replace("line 3\n", "line three\n"),
    )
    .unwrap();
    git(root, &["add", "moved-to.txt"]);
    fs::write(
        root.join("shared.txt"),
        lines(6, "line").replace("line 6\n", "branch edit\n"),
    )
    .unwrap();
    fs::remove_file(root.join("gone.txt")).unwrap();
    fs::write(root.join("untracked.txt"), "never added\n").unwrap();
    fs::write(root.join("untracked.bin"), [0u8, 1, 2, 0]).unwrap();

    BranchFixture {
        repo,
        fork,
        base_tip,
        head,
    }
}

struct RecordingRunner {
    inner: SystemCommandRunner,
    specs: Mutex<Vec<CommandSpec>>,
}

impl RecordingRunner {
    fn new() -> Self {
        Self {
            inner: SystemCommandRunner,
            specs: Mutex::new(Vec::new()),
        }
    }
    fn recorded(&self) -> Vec<CommandSpec> {
        self.specs.lock().unwrap().clone()
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        self.specs.lock().unwrap().push(spec.clone());
        self.inner.run(spec)
    }
}

// =========================================================================
// workspace and staged changes
// =========================================================================

// Original: "lists unstaged and untracked files with status, counts and the repository they are in"
#[test]
fn lists_unstaged_and_untracked_files_with_status_counts_and_repo() {
    let repo = setup_changes_repo("ws1");
    let head = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();
    let list = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.repository.root, repo.path().to_string_lossy());
    assert_eq!(list.repository.branch.as_deref(), Some("main"));
    assert_eq!(list.repository.head.as_deref(), Some(head.as_str()));
    assert!(!list.repository.detached);
    assert!(!list.repository.unborn);
    assert_eq!(list.scope, RepoDiffScope::Workspace);
    assert_eq!(list.total, Some(6));
    assert!(!list.truncated);
    assert_eq!(list.limits.max_files, REPO_DIFF_MAX_FILES);
    assert_eq!(list.limits.max_list_bytes, REPO_DIFF_MAX_LIST_BYTES);

    let summary: Vec<_> = list
        .files
        .iter()
        .map(|f| {
            (
                f.path.as_str(),
                f.status,
                f.additions,
                f.deletions,
                f.binary,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("blob.bin", RepoDiffStatus::Untracked, None, None, None),
            (
                UNICODE_PATH,
                RepoDiffStatus::Modified,
                Some(1),
                Some(1),
                Some(false)
            ),
            (
                "gone.txt",
                RepoDiffStatus::Deleted,
                Some(0),
                Some(1),
                Some(false)
            ),
            (
                "keep.txt",
                RepoDiffStatus::Modified,
                Some(2),
                Some(1),
                Some(false)
            ),
            ("new file.txt", RepoDiffStatus::Untracked, None, None, None),
            ("pic.bin", RepoDiffStatus::Modified, None, None, Some(true)),
        ]
    );
    assert!(list.files.iter().all(|f| f.revision.is_some()));
}

// Original: "answers the same list from a folder below the repository's top"
#[test]
fn answers_same_list_from_subfolder() {
    let repo = setup_changes_repo("ws2");
    let list = repo_diff_files(
        &repo.path().join("dir with space"),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.repository.root, repo.path().to_string_lossy());
    assert!(list.files.iter().any(|f| f.path == "keep.txt"));
}

// Original: "lists staged files apart, a rename with where it came from"
#[test]
fn lists_staged_files_apart_with_rename_old_path() {
    let repo = setup_changes_repo("ws3");
    let list = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.files.len(), 2);
    assert_eq!(list.files[0].path, "moved-to.txt");
    assert_eq!(list.files[0].old_path.as_deref(), Some("moved-from.txt"));
    assert_eq!(list.files[0].status, RepoDiffStatus::Renamed);
    assert_eq!(list.files[1].path, "staged-new.txt");
    assert_eq!(list.files[1].status, RepoDiffStatus::Added);
}

// Original: "gives each text file one whole patch: edit, deletion, untracked, addition, rename"
#[test]
fn gives_whole_patch_for_edit_deletion_untracked_addition_rename() {
    let repo = setup_changes_repo("ws4");
    let runner = &SystemCommandRunner;
    let opts = &RepoDiffOptions::default();

    let edit = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("keep.txt".to_string()),
            ..Default::default()
        },
        opts,
        runner,
    )
    .unwrap();
    assert_eq!(edit.unavailable, None);
    assert!(!edit.truncated);
    assert_eq!(edit.limits.max_patch_bytes, REPO_DIFF_MAX_PATCH_BYTES);
    assert_eq!(edit.limits.context_lines, REPO_DIFF_CONTEXT_LINES);
    assert!(
        edit.patch
            .as_deref()
            .unwrap()
            .starts_with("diff --git a/keep.txt b/keep.txt\n")
    );

    let deleted = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("gone.txt".to_string()),
            ..Default::default()
        },
        opts,
        runner,
    )
    .unwrap();
    assert!(
        deleted
            .patch
            .as_deref()
            .unwrap()
            .contains("deleted file mode")
    );

    let untracked = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("new file.txt".to_string()),
            ..Default::default()
        },
        opts,
        runner,
    )
    .unwrap();
    assert_eq!(untracked.file.binary, Some(false));
    assert!(untracked.patch.as_deref().unwrap().contains("+one\n+two\n"));

    let added = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            path: Some("staged-new.txt".to_string()),
            ..Default::default()
        },
        opts,
        runner,
    )
    .unwrap();
    assert!(added.patch.as_deref().unwrap().contains("+fresh\n"));

    let renamed = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            path: Some("moved-to.txt".to_string()),
            old_path: Some("moved-from.txt".to_string()),
            ..Default::default()
        },
        opts,
        runner,
    )
    .unwrap();
    assert_eq!(renamed.file.status, RepoDiffStatus::Renamed);
    assert_eq!(renamed.file.old_path.as_deref(), Some("moved-from.txt"));
    assert!(
        renamed
            .patch
            .as_deref()
            .unwrap()
            .contains("rename from moved-from.txt")
    );
}

// Original: "keeps a path with spaces and non-ASCII letters as it is, in the list and in the patch"
#[test]
fn keeps_unicode_and_spaces_unquoted_in_list_and_patch() {
    let repo = setup_changes_repo("ws5");
    let answer = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some(UNICODE_PATH.to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(answer.file.path, UNICODE_PATH);
    assert!(
        answer
            .patch
            .as_deref()
            .unwrap()
            .starts_with(&format!("diff --git a/{UNICODE_PATH} b/{UNICODE_PATH}\n"))
    );
}

// Original: "says a binary file is binary instead of sending a patch, tracked or not"
#[test]
fn says_binary_file_is_binary_tracked_or_untracked() {
    let repo = setup_changes_repo("ws6");
    for path in ["pic.bin", "blob.bin"] {
        let answer = repo_diff_file(
            repo.path(),
            &RepoDiffQuery {
                path: Some(path.to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap();
        assert_eq!(answer.patch, None);
        assert_eq!(answer.unavailable, Some(RepoDiffUnavailable::Binary));
        assert!(!answer.truncated);
        assert_eq!(answer.file.binary, Some(true));
    }
}

// Original: "refuses a path that is not one inside the repository, and one where nothing changed"
#[test]
fn refuses_invalid_paths_and_unchanged_or_glob_paths() {
    let repo = setup_changes_repo("ws7");
    for bad in [
        "",
        "../outside.txt",
        "/etc/hosts",
        "a//b",
        "dir/../keep.txt",
        "./keep.txt",
        "keep.txt\0",
    ] {
        let err = repo_diff_file(
            repo.path(),
            &RepoDiffQuery {
                path: Some(bad.to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap_err();
        assert_eq!(
            (err.code(), err.status()),
            ("invalid_path", 400),
            "bad={bad:?}"
        );
    }
    let bad_old = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("keep.txt".to_string()),
            old_path: Some("../x".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((bad_old.code(), bad_old.status()), ("invalid_path", 400));

    for not_found in ["staged-new.txt", "*.txt", ":(glob)**", ":/keep.txt"] {
        let err = repo_diff_file(
            repo.path(),
            &RepoDiffQuery {
                path: Some(not_found.to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap_err();
        assert_eq!((err.code(), err.status()), ("not_found", 404));
    }
}

// Original: "refuses an unknown scope, and revisions outside the commit scope"
#[test]
fn refuses_unknown_scope_and_revisions_outside_commit_scope() {
    let repo = setup_changes_repo("ws8");
    let err1 = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("everything".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err1.code(), err1.status()), ("invalid_scope", 400));

    let err2 = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            base: Some("HEAD".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err2.code(), err2.status()), ("invalid_revision", 400));
}

// Original: "changes revision on same-count tracked and untracked edits but not timestamp-only changes"
#[test]
fn changes_revision_on_same_size_edits_not_timestamp_only() {
    let repo = TempRepo::new("rev-change");
    fs::write(repo.path().join("tracked.txt"), "alpha\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);

    fs::write(repo.path().join("tracked.txt"), "bravo\n").unwrap();
    fs::write(repo.path().join("notes.txt"), "first\n").unwrap();
    let before = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let t_before = before
        .files
        .iter()
        .find(|f| f.path == "tracked.txt")
        .unwrap();
    let u_before = before.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(t_before.revision.is_some());
    assert!(u_before.revision.is_some());

    // Touch timestamps using `touch -t`
    for name in ["tracked.txt", "notes.txt"] {
        let _ = Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(repo.path().join(name))
            .status();
    }
    let touched = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let before_revs: Vec<_> = before.files.iter().map(|f| &f.revision).collect();
    let touched_revs: Vec<_> = touched.files.iter().map(|f| &f.revision).collect();
    assert_eq!(before_revs, touched_revs);

    // Same-length content change must alter revision
    fs::write(repo.path().join("tracked.txt"), "charl\n").unwrap();
    fs::write(repo.path().join("notes.txt"), "secnd\n").unwrap();
    let after = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let t_after = after
        .files
        .iter()
        .find(|f| f.path == "tracked.txt")
        .unwrap();
    let u_after = after.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert_ne!(t_after.revision, t_before.revision);
    assert_ne!(u_after.revision, u_before.revision);
}

// Original: "refuses an unrelated old path instead of returning another file's patch first"
#[test]
fn refuses_unrelated_old_path() {
    let repo = setup_changes_repo("ws9");
    let err = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("keep.txt".to_string()),
            old_path: Some(UNICODE_PATH.to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_path", 400));
}

// Original: "refuses stale rename metadata after the original path is reused"
#[test]
fn refuses_stale_rename_metadata_after_original_path_reused() {
    let repo = TempRepo::new("reused-rename");
    fs::write(repo.path().join("old.txt"), lines(12, "line")).unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    git(repo.path(), &["mv", "old.txt", "new.txt"]);
    fs::write(repo.path().join("old.txt"), "replacement\n").unwrap();
    git(repo.path(), &["add", "."]);

    let err = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            path: Some("new.txt".to_string()),
            old_path: Some("old.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_path", 400));

    let ok = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            path: Some("new.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(
        ok.patch
            .as_deref()
            .unwrap()
            .contains("diff --git a/new.txt b/new.txt")
    );
}

// =========================================================================
// comparing two commits
// =========================================================================

// Original: "lists and patches what differs between the two, named as full hashes"
#[test]
fn commit_scope_lists_and_patches_with_full_hashes() {
    let repo = TempRepo::new("commits1");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    let first = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();
    fs::write(repo.path().join("a.txt"), "one\ntwo\n").unwrap();
    fs::write(repo.path().join("b.txt"), "new\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "second"]);
    let second = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();
    git(repo.path(), &["tag", "v1", &first]);
    fs::write(repo.path().join("a.txt"), "dirty\n").unwrap();

    for (base, head) in [
        ("HEAD~1", None),
        ("v1", Some("main")),
        (first.as_str(), Some(second.as_str())),
    ] {
        let list = repo_diff_files(
            repo.path(),
            &RepoDiffQuery {
                scope: Some("commit".to_string()),
                base: Some(base.to_string()),
                head: head.map(ToString::to_string),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap();
        assert_eq!(list.base.as_deref(), Some(first.as_str()));
        assert_eq!(list.head.as_deref(), Some(second.as_str()));
        assert_eq!(list.total, Some(2));
        assert_eq!(list.files[0].path, "a.txt");
        assert_eq!(list.files[1].path, "b.txt");
    }

    let patch = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            base: Some(first.clone()),
            head: Some(second.clone()),
            path: Some("a.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let p = patch.patch.as_deref().unwrap();
    assert!(p.contains("+two\n"));
    assert!(!p.contains("dirty"));

    let empty = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            base: Some(second.clone()),
            head: Some(second),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(empty.files.is_empty());
}

// Original: commit scope against empty tree OID (root commit diff)
#[test]
fn commit_scope_supports_empty_tree_oid_for_root_commit() {
    let repo = TempRepo::new("commits-empty-tree");
    fs::write(repo.path().join("init.txt"), "hello\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "root"]);

    let list = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            base: Some(EMPTY_TREE_OIDS[0].to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.files.len(), 1);
    assert_eq!(list.files[0].path, "init.txt");
    assert_eq!(list.files[0].status, RepoDiffStatus::Added);
}

// Original: "refuses a revision that is an option, a range or malformed, and one that names no commit"
#[test]
fn commit_scope_refuses_option_range_malformed_and_missing_revisions() {
    let repo = TempRepo::new("commits2");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    let first = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();

    let marker = repo.path().join("option-ran");
    let opt = format!("--output={}", marker.display());
    let long = "x".repeat(201);
    for base in [
        opt.as_str(),
        "-p",
        "HEAD..main",
        "HEAD:a.txt",
        "HEAD main",
        "",
        long.as_str(),
    ] {
        let err = repo_diff_files(
            repo.path(),
            &RepoDiffQuery {
                scope: Some("commit".to_string()),
                base: Some(base.to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap_err();
        assert_eq!((err.code(), err.status()), ("invalid_revision", 400));
    }
    assert!(!marker.exists());

    let missing_base = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (missing_base.code(), missing_base.status()),
        ("invalid_revision", 400)
    );

    let not_found = repo_diff_files(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            base: Some("no-such-branch".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (not_found.code(), not_found.status()),
        ("revision_not_found", 404)
    );

    let bad_head = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            scope: Some("commit".to_string()),
            base: Some(first),
            head: Some("deadbeef".to_string()),
            path: Some("a.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (bad_head.code(), bad_head.status()),
        ("revision_not_found", 404)
    );
}

// =========================================================================
// a branch against a base
// =========================================================================

// Original: "branch compares merge base including untracked"
#[test]
fn branch_compares_merge_base_including_untracked() {
    let f = setup_branch_repo("br1");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let expected_comp = RepoBranchComparison {
        repository_root: root.to_string_lossy().into_owned(),
        head_oid: f.head.clone(),
        base_oid: f.base_tip.clone(),
        merge_base_oid: f.fork.clone(),
    };
    assert_eq!(list.comparison.as_ref(), Some(&expected_comp));
    assert_eq!(list.total, Some(6));
    let paths: Vec<&str> = list.files.iter().map(|x| x.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "feature.txt",
            "gone.txt",
            "moved-to.txt",
            "shared.txt",
            "untracked.bin",
            "untracked.txt"
        ]
    );

    let comp_json = serde_json::to_string(&expected_comp).unwrap();
    let shared = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json.clone()),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let p = shared.patch.as_deref().unwrap();
    assert!(p.contains("-line 6\n+branch edit\n"));
    assert!(!p.contains("base edit"));

    let bin = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json.clone()),
            path: Some("untracked.bin".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(bin.unavailable, Some(RepoDiffUnavailable::Binary));

    let too_large = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json.clone()),
            path: Some("untracked.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions {
            max_patch_bytes: Some(16),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(too_large.unavailable, Some(RepoDiffUnavailable::TooLarge));
    assert!(too_large.truncated);

    let base_only = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json),
            path: Some("base-only.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((base_only.code(), base_only.status()), ("not_found", 404));
}

// Original: "detached HEAD is valid"
#[test]
fn branch_detached_head_is_valid() {
    let f = setup_branch_repo("br2");
    let root = f.repo.path();
    git(root, &["checkout", "-q", "--detach"]);
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(list.repository.detached);
    assert_eq!(list.repository.branch, None);
    assert_eq!(list.repository.head.as_deref(), Some(f.head.as_str()));
    assert_eq!(list.files.len(), 6);
}

// Original: "unborn and unrelated histories fail"
#[test]
fn branch_unborn_and_unrelated_histories_fail() {
    let unborn = TempRepo::new("br-unborn");
    let err = repo_diff_files(
        unborn.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("unborn_head", 409));

    let bad_rev = repo_diff_files(
        unborn.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("-p".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (bad_rev.code(), bad_rev.status()),
        ("invalid_revision", 400)
    );

    let orphan = TempRepo::new("br-orphan");
    fs::write(orphan.path().join("a.txt"), "one\n").unwrap();
    git(orphan.path(), &["add", "."]);
    git(orphan.path(), &["commit", "-q", "-m", "main"]);
    git(orphan.path(), &["checkout", "-q", "--orphan", "island"]);
    fs::write(orphan.path().join("b.txt"), "two\n").unwrap();
    git(orphan.path(), &["add", "."]);
    git(orphan.path(), &["commit", "-q", "-m", "island"]);

    let no_anc = repo_diff_files(
        orphan.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (no_anc.code(), no_anc.status()),
        ("no_common_ancestor", 409)
    );

    let head_err = repo_diff_files(
        orphan.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            head: Some("HEAD".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (head_err.code(), head_err.status()),
        ("invalid_revision", 400)
    );
}

// Original: "base moves retain pinned comparison"
#[test]
fn branch_base_moves_retain_pinned_comparison() {
    let f = setup_branch_repo("br3");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let tree = git(root, &["rev-parse", &format!("{}^{{tree}}", f.base_tip)])
        .trim()
        .to_string();
    let moved_tip = git(
        root,
        &[
            "commit-tree",
            &tree,
            "-p",
            &f.base_tip,
            "-m",
            "base moves again",
        ],
    )
    .trim()
    .to_string();
    git(root, &["update-ref", "refs/heads/main", &moved_tip]);

    let comp_json = serde_json::to_string(list.comparison.as_ref().unwrap()).unwrap();
    let answer = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(answer.comparison, list.comparison);
    assert_eq!(answer.base.as_deref(), Some(f.base_tip.as_str()));
}

// Original: "HEAD or repository move requires refresh"
#[test]
fn branch_head_or_repo_move_requires_refresh_and_malformed_comparisons_rejected() {
    let f = setup_branch_repo("br4");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let identity = list.comparison.clone().unwrap();
    let id_json = serde_json::to_string(&identity).unwrap();

    // Move HEAD
    let tree = git(root, &["rev-parse", &format!("{}^{{tree}}", f.head)])
        .trim()
        .to_string();
    let moved = git(
        root,
        &["commit-tree", &tree, "-p", &f.head, "-m", "more work"],
    )
    .trim()
    .to_string();
    git(root, &["update-ref", "refs/heads/feature", &moved]);

    let changed = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(id_json.clone()),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (changed.code(), changed.status()),
        ("comparison_changed", 409)
    );

    // Restore HEAD and test other repo + malformed comparisons
    git(root, &["update-ref", "refs/heads/feature", &f.head]);
    let other = TempRepo::new("br4-other");
    fs::write(other.path().join("shared.txt"), "elsewhere\n").unwrap();
    git(other.path(), &["add", "."]);
    git(other.path(), &["commit", "-q", "-m", "other"]);
    let wrong_repo = repo_diff_file(
        other.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(id_json),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (wrong_repo.code(), wrong_repo.status()),
        ("comparison_changed", 409)
    );

    let too_big = "x".repeat(9_000);
    for bad in ["{", "[]", "null", too_big.as_str()] {
        let err = repo_diff_file(
            root,
            &RepoDiffQuery {
                scope: Some("branch".to_string()),
                comparison: Some(bad.to_string()),
                path: Some("shared.txt".to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap_err();
        assert_eq!((err.code(), err.status()), ("invalid_comparison", 400));
    }

    // Wrong merge_base_oid
    let forged = serde_json::to_string(&RepoBranchComparison {
        merge_base_oid: f.base_tip.clone(),
        ..identity.clone()
    })
    .unwrap();
    let err_forged = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(forged),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (err_forged.code(), err_forged.status()),
        ("invalid_comparison", 400)
    );
}

// Original: "refs are bounded and remote symbolic HEAD is omitted"
#[test]
fn refs_are_bounded_and_remote_symbolic_head_omitted() {
    let f = setup_branch_repo("br-refs");
    let root = f.repo.path();
    let refs = repo_diff_refs(root, &RepoDiffOptions::default(), &SystemCommandRunner).unwrap();
    assert!(!refs.truncated);
    assert_eq!(refs.limits.max_refs, REPO_DIFF_MAX_REFS);
    assert_eq!(refs.refs.len(), 2);

    git(
        root,
        &["update-ref", "refs/remotes/origin/main", &f.base_tip],
    );
    git(
        root,
        &["update-ref", "refs/remotes/origin/feature", &f.head],
    );
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(root, &["tag", "v1", &f.fork]);
    let with_remote =
        repo_diff_refs(root, &RepoDiffOptions::default(), &SystemCommandRunner).unwrap();
    let names: Vec<&str> = with_remote.refs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "refs/heads/feature",
            "refs/heads/main",
            "refs/remotes/origin/feature",
            "refs/remotes/origin/main"
        ]
    );

    let many: Vec<String> = (0..210)
        .map(|i| format!("create refs/heads/many/{i:03} {}", f.fork))
        .collect();
    update_refs(root, &many);
    let crowded = repo_diff_refs(root, &RepoDiffOptions::default(), &SystemCommandRunner).unwrap();
    assert_eq!(crowded.refs.len(), REPO_DIFF_MAX_REFS);
    assert!(crowded.truncated);
    assert!(crowded.refs.iter().all(|r| is_valid_oid(&r.oid)));

    let few = repo_diff_refs(
        root,
        &RepoDiffOptions {
            max_refs: Some(3),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(few.refs.len(), 3);
    assert!(few.truncated);

    let cut = repo_diff_refs(
        root,
        &RepoDiffOptions {
            max_list_bytes: Some(256),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(cut.truncated);
    assert!(!cut.refs.is_empty());
}

// Original: "compares every branch the refs list offers, by its full name, and still refuses expressions in that shape"
#[test]
fn compares_full_refnames_including_plus_unicode_and_long_and_refuses_expressions() {
    let f = setup_branch_repo("br-fullrefs");
    let root = f.repo.path();
    let long_ref = format!("refs/heads/topic/{}", "x".repeat(192));
    let offered = [
        "refs/heads/topic+base".to_string(),
        "refs/heads/topic/한글".to_string(),
        long_ref,
        "refs/remotes/origin/release+1".to_string(),
    ];
    let cmds: Vec<String> = offered
        .iter()
        .map(|n| format!("create {n} {}", f.fork))
        .collect();
    update_refs(root, &cmds);

    let listed: Vec<String> =
        repo_diff_refs(root, &RepoDiffOptions::default(), &SystemCommandRunner)
            .unwrap()
            .refs
            .into_iter()
            .map(|r| r.name)
            .collect();
    for name in &offered {
        assert!(listed.contains(name), "missing {name}");
        let list = repo_diff_files(
            root,
            &RepoDiffQuery {
                scope: Some("branch".to_string()),
                base: Some(name.clone()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap();
        assert_eq!(list.comparison.as_ref().unwrap().base_oid, f.fork);
    }

    let too_long = format!("refs/heads/topic+{}", "x".repeat(1_100));
    for bad in [
        "refs/heads/topic+base..main",
        "refs/heads/topic+base@{1}",
        "refs/heads/topic+base^{tree}",
        "refs/heads/topic+base~1",
        "refs/heads/topic+base:feature.txt",
        "refs/heads/topic+base ",
        "refs/heads/topic+base.lock",
        "refs/heads/topic+base/",
        too_long.as_str(),
        "refs/tags/v1+x",
        "refs/heads/topic+base\0",
    ] {
        let err = repo_diff_files(
            root,
            &RepoDiffQuery {
                scope: Some("branch".to_string()),
                base: Some(bad.to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &SystemCommandRunner,
        )
        .unwrap_err();
        assert_eq!(
            (err.code(), err.status()),
            ("invalid_revision", 400),
            "bad={bad:?}"
        );
    }

    let opt_like = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("refs/heads/-p".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (opt_like.code(), opt_like.status()),
        ("revision_not_found", 404)
    );
}

// Original: "refuses a patch when a checkout lands while it is read, never answering it under the old identity"
#[test]
fn refuses_patch_when_checkout_lands_during_read() {
    let repo = TempRepo::new("br-race");
    let root = repo.path();
    fs::write(root.join("a.txt"), "base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    git(root, &["checkout", "-q", "-b", "other"]);
    fs::write(root.join("a.txt"), "other-branch-content\n").unwrap();
    git(root, &["commit", "-q", "-a", "-m", "other"]);
    git(root, &["checkout", "-q", "-b", "feature", "main"]);
    fs::write(root.join("a.txt"), "feature-content\n").unwrap();
    git(root, &["commit", "-q", "-a", "-m", "feature"]);

    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let comp_json = serde_json::to_string(list.comparison.as_ref().unwrap()).unwrap();

    struct RacingRunner {
        repo_path: PathBuf,
        target: &'static str,
        trigger: &'static str,
        fired: AtomicBool,
    }
    impl CommandRunner for RacingRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
            if spec.args.iter().any(|a| a == self.trigger)
                && !self.fired.swap(true, Ordering::SeqCst)
            {
                git(&self.repo_path, &["checkout", "-q", self.target]);
            }
            SystemCommandRunner.run(spec)
        }
    }

    for (trigger, target) in [("-U3", "other"), ("-U3", "main"), ("--raw", "main")] {
        let racer = RacingRunner {
            repo_path: root.to_path_buf(),
            target,
            trigger,
            fired: AtomicBool::new(false),
        };
        let err = repo_diff_file(
            root,
            &RepoDiffQuery {
                scope: Some("branch".to_string()),
                comparison: Some(comp_json.clone()),
                path: Some("a.txt".to_string()),
                ..Default::default()
            },
            &RepoDiffOptions::default(),
            &racer,
        )
        .unwrap_err();
        assert_eq!((err.code(), err.status()), ("comparison_changed", 409));
        assert!(racer.fired.load(Ordering::SeqCst));
        git(root, &["checkout", "-q", "feature"]);
    }
}

// Original: "returns 409 not_a_repository without running secondary git lookups on non-worktree paths"
#[test]
fn returns_not_a_repository_without_secondary_git_lookups() {
    let repo = TempRepo::new("dotgit");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "initial"]);

    let recorder = RecordingRunner::new();
    let err = repo_diff_files(
        &repo.path().join(".git"),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &recorder,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("not_a_repository", 409));
    assert_eq!(recorder.recorded().len(), 1);
}

// Original: "preserves a trailing CR in a POSIX repository root"
#[test]
fn preserves_trailing_cr_in_posix_repository_root() {
    let parent = TempRepo::plain("cr-parent");
    let with_cr = parent.path().join("cr-repo\r");
    fs::create_dir(&with_cr).unwrap();
    git(&with_cr, &["init", "-q", "-b", "cr-branch"]);
    fs::write(with_cr.join("a.txt"), "cr-content\n").unwrap();
    git(&with_cr, &["add", "."]);
    git(&with_cr, &["commit", "-q", "-m", "cr"]);
    let cr_head = git(&with_cr, &["rev-parse", "HEAD"]).trim().to_string();

    let list = repo_diff_files(
        &with_cr,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.repository.root, with_cr.to_string_lossy());
    assert_eq!(list.repository.branch.as_deref(), Some("cr-branch"));
    assert_eq!(list.repository.head.as_deref(), Some(cr_head.as_str()));
}

// Original: "never fetches, checks out or writes while comparing a branch"
#[test]
fn never_fetches_checks_out_or_writes_while_comparing_branch() {
    let f = setup_branch_repo("readonly");
    let root = f.repo.path();
    let recorder = RecordingRunner::new();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &recorder,
    )
    .unwrap();
    let comp_json = serde_json::to_string(list.comparison.as_ref().unwrap()).unwrap();
    let _ = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &recorder,
    )
    .unwrap();
    let _ = repo_diff_refs(root, &RepoDiffOptions::default(), &recorder).unwrap();

    let subcommands: HashSet<String> = recorder
        .recorded()
        .into_iter()
        .filter_map(|spec| {
            let pos = spec.args.iter().position(|a| a == "-C")?;
            spec.args.get(pos + 2).cloned()
        })
        .collect();
    let allowed: HashSet<String> = [
        "rev-parse",
        "symbolic-ref",
        "merge-base",
        "diff",
        "ls-files",
        "for-each-ref",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(subcommands, allowed);
}

// =========================================================================
// repositories in an unusual state
// =========================================================================

// Original: "reads a repository with no commit yet: nothing, then untracked, then staged"
#[test]
fn reads_unborn_repository_empty_untracked_and_staged() {
    let repo = TempRepo::new("unborn");
    let root = repo.path();
    let empty = repo_diff_files(
        root,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(empty.repository.unborn);
    assert_eq!(empty.repository.head, None);
    assert_eq!(empty.repository.branch.as_deref(), Some("main"));
    assert!(empty.files.is_empty());

    fs::write(root.join("first.txt"), "hello\n").unwrap();
    let untracked = repo_diff_files(
        root,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(untracked.files.len(), 1);
    assert_eq!(untracked.files[0].status, RepoDiffStatus::Untracked);

    git(root, &["add", "first.txt"]);
    let staged = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("staged".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(staged.files[0].status, RepoDiffStatus::Added);

    let refs = repo_diff_refs(root, &RepoDiffOptions::default(), &SystemCommandRunner).unwrap();
    assert!(refs.refs.is_empty());
}

// Original: "reads a detached HEAD and a clean tree"
#[test]
fn reads_detached_head_and_clean_tree() {
    let repo = TempRepo::new("detached");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    let head = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();
    git(repo.path(), &["checkout", "-q", "--detach"]);

    let list = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert!(list.repository.detached);
    assert_eq!(list.repository.branch, None);
    assert_eq!(list.repository.head.as_deref(), Some(head.as_str()));
    assert!(list.files.is_empty());
}

// Original: "says a folder outside any repository is not one, and that a conflicted file has no unified patch"
#[test]
fn non_repo_returns_409_and_unmerged_conflict_returns_unavailable() {
    let plain = TempRepo::plain("not-a-repo");
    let err = repo_diff_files(
        plain.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("not_a_repository", 409));

    let missing = plain.path().join("missing-dir");
    let err_missing = repo_diff_files(
        &missing,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (err_missing.code(), err_missing.status()),
        ("not_a_repository", 409)
    );

    let conflict = TempRepo::new("conflict");
    let root = conflict.path();
    fs::write(root.join("c.txt"), "base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    git(root, &["checkout", "-q", "-b", "side"]);
    fs::write(root.join("c.txt"), "side\n").unwrap();
    git(root, &["commit", "-q", "-a", "-m", "side"]);
    git(root, &["checkout", "-q", "main"]);
    fs::write(root.join("c.txt"), "main\n").unwrap();
    git(root, &["commit", "-q", "-a", "-m", "main"]);
    let status = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-C",
        ])
        .arg(root)
        .args(["merge", "side"])
        .status()
        .unwrap();
    assert!(!status.success());

    let list = repo_diff_files(
        root,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.files.len(), 1);
    assert_eq!(list.files[0].status, RepoDiffStatus::Unmerged);
    assert_eq!(list.files[0].additions, None);

    let patch = repo_diff_file(
        root,
        &RepoDiffQuery {
            path: Some("c.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(patch.patch, None);
    assert_eq!(patch.unavailable, Some(RepoDiffUnavailable::Unmerged));
}

// =========================================================================
// bounds & security hardening
// =========================================================================

// Original: "cuts a list at the file cap and says how many there were"
#[test]
fn cuts_list_at_file_cap_and_reports_total() {
    let repo = TempRepo::new("bounds-files");
    let root = repo.path();
    fs::write(root.join("big.txt"), lines(400, "line")).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);
    fs::write(root.join("big.txt"), lines(400, "changed")).unwrap();
    for i in 0..30 {
        fs::write(root.join(format!("f{i:02}.txt")), "x\n").unwrap();
    }

    let list = repo_diff_files(
        root,
        &RepoDiffQuery::default(),
        &RepoDiffOptions {
            max_files: Some(5),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.total, Some(31));
    assert!(list.truncated);
    assert_eq!(list.files.len(), 5);
    assert_eq!(list.files[0].path, "big.txt");
    assert_eq!(list.files[1].path, "f00.txt");
}

// Original: "cuts a list at the byte cap on a whole name, with the total unknown"
#[test]
fn cuts_list_at_byte_cap_with_unknown_total() {
    let repo = TempRepo::new("bounds-bytes");
    let root = repo.path();
    fs::write(root.join("big.txt"), "a\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);
    for i in 0..30 {
        fs::write(root.join(format!("f{i:02}.txt")), "x\n").unwrap();
    }

    let list = repo_diff_files(
        root,
        &RepoDiffQuery::default(),
        &RepoDiffOptions {
            max_list_bytes: Some(64),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(list.total, None);
    assert!(list.truncated);
    assert!(!list.files.is_empty());
    assert!(list.files.len() < 30);
}

// Original: "sends no part of a patch past the cap, for a tracked and an untracked file"
#[test]
fn sends_no_part_of_patch_past_cap_tracked_or_untracked() {
    let repo = TempRepo::new("bounds-patch");
    let root = repo.path();
    fs::write(root.join("big.txt"), lines(400, "line")).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);
    fs::write(root.join("big.txt"), lines(400, "changed")).unwrap();
    fs::write(root.join("untracked-big.txt"), lines(200, "line")).unwrap();

    let capped = repo_diff_file(
        root,
        &RepoDiffQuery {
            path: Some("big.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions {
            max_patch_bytes: Some(512),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(capped.patch, None);
    assert_eq!(capped.unavailable, Some(RepoDiffUnavailable::TooLarge));
    assert!(capped.truncated);

    let untracked_capped = repo_diff_file(
        root,
        &RepoDiffQuery {
            path: Some("untracked-big.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions {
            max_patch_bytes: Some(512),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(untracked_capped.patch, None);
    assert_eq!(
        untracked_capped.unavailable,
        Some(RepoDiffUnavailable::TooLarge)
    );
    assert!(untracked_capped.truncated);
}

// Original: "does not follow an untracked link out of the repository"
#[test]
fn does_not_follow_untracked_symlink_out_of_repository() {
    let repo = TempRepo::new("symlink");
    let outside = TempRepo::plain("secret");
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "do not read\n").unwrap();
    symlink(&secret, repo.path().join("link.txt")).unwrap();

    let res = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("link.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(res.patch, None);
    assert_eq!(res.unavailable, Some(RepoDiffUnavailable::Unsupported));
    assert!(!res.truncated);
}

// Original: "stops a git that does not answer by its deadline, and says when there is no git"
#[test]
fn reports_git_timeout_and_git_unavailable() {
    struct FailRunner(bool);
    impl CommandRunner for FailRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
            if self.0 {
                Err(CommandError::TimedOut {
                    deadline_ms: spec.deadline_ms,
                })
            } else {
                Err(CommandError::SpawnFailed {
                    program: spec.program.clone(),
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing"),
                })
            }
        }
    }

    let timeout_err = repo_diff_files(
        Path::new("/tmp"),
        &RepoDiffQuery::default(),
        &RepoDiffOptions {
            deadline_ms: Some(50),
            ..Default::default()
        },
        &FailRunner(true),
    )
    .unwrap_err();
    assert_eq!(
        (timeout_err.code(), timeout_err.status()),
        ("git_timeout", 504)
    );

    let missing_err = repo_diff_files(
        Path::new("/tmp"),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &FailRunner(false),
    )
    .unwrap_err();
    assert_eq!(
        (missing_err.code(), missing_err.status()),
        ("git_unavailable", 503)
    );
}

// Original: "runs none of the programs a repository's configuration names"
#[test]
fn disables_external_diff_textconv_and_fsmonitor_in_git_argv() {
    let repo = TempRepo::new("hooked");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    fs::write(repo.path().join("a.txt"), "two\n").unwrap();

    let recorder = RecordingRunner::new();
    let _ = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &recorder,
    )
    .unwrap();
    let _ = repo_diff_file(
        repo.path(),
        &RepoDiffQuery {
            path: Some("a.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &recorder,
    )
    .unwrap();

    for spec in recorder.recorded() {
        assert!(spec.args.windows(2).any(|w| w == ["-c", "core.fsmonitor="]));
        assert!(!spec.args.iter().any(|a| a == "core.fsmonitor=false"));
        assert!(spec.env_remove.iter().any(|k| k == "GIT_COMMON_DIR"));
        assert!(spec.env_remove.iter().any(|k| k == "GIT_EXTERNAL_DIFF"));
    }
}

// Original: "refuses a patch when a retargetable symlink swaps checkouts during final confirmation"
#[test]
fn refuses_patch_when_retargetable_symlink_swaps_checkouts_during_confirmation() {
    let repo_a = TempRepo::new("symlink-race-a");
    fs::write(repo_a.path().join("a.txt"), "base\n").unwrap();
    git(repo_a.path(), &["add", "."]);
    git(repo_a.path(), &["commit", "-q", "-m", "base"]);
    git(repo_a.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo_a.path().join("a.txt"), "h1\n").unwrap();
    git(repo_a.path(), &["commit", "-q", "-a", "-m", "h1"]);
    let h1 = git(repo_a.path(), &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    let parent = TempRepo::plain("symlink-race-wrap");
    let repo_b = parent.path().join("repo-b");
    let clone_ok = Command::new("git")
        .args(["clone", "-q"])
        .arg(repo_a.path())
        .arg(&repo_b)
        .status()
        .unwrap();
    assert!(clone_ok.success());
    assert_eq!(git(&repo_b, &["rev-parse", "HEAD"]).trim(), h1);

    let link = parent.path().join("link");
    symlink(repo_a.path(), &link).unwrap();
    let list = repo_diff_files(
        &link,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let comp_json = serde_json::to_string(list.comparison.as_ref().unwrap()).unwrap();

    struct SymlinkRacer {
        repo_a: PathBuf,
        repo_b: PathBuf,
        link: PathBuf,
        moved: AtomicBool,
        swapped: AtomicBool,
    }
    impl CommandRunner for SymlinkRacer {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
            if spec.args.iter().any(|a| a == "-U3") && !self.moved.swap(true, Ordering::SeqCst) {
                fs::write(self.repo_a.join("a.txt"), "h2\n").unwrap();
                git(&self.repo_a, &["commit", "-q", "-a", "-m", "h2"]);
            }
            let out = SystemCommandRunner.run(spec)?;
            if spec.args.iter().any(|a| a == "--show-toplevel")
                && self.moved.load(Ordering::SeqCst)
                && !self.swapped.swap(true, Ordering::SeqCst)
            {
                let _ = fs::remove_file(&self.link);
                symlink(&self.repo_b, &self.link).unwrap();
            }
            Ok(out)
        }
    }

    let racer = SymlinkRacer {
        repo_a: repo_a.path().to_path_buf(),
        repo_b,
        link: link.clone(),
        moved: AtomicBool::new(false),
        swapped: AtomicBool::new(false),
    };
    let err = repo_diff_file(
        &link,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(comp_json),
            path: Some("a.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &racer,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("comparison_changed", 409));
    assert!(racer.moved.load(Ordering::SeqCst));
    assert!(racer.swapped.load(Ordering::SeqCst));
}

// Original: "retains branch and HEAD metadata when a nested directory is renamed after root resolution"
#[test]
fn retains_branch_and_head_when_nested_dir_renamed_after_root_resolution() {
    let repo = TempRepo::new("nested-rename");
    let sub = repo.path().join("nested");
    let moved = repo.path().join("nested-moved");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "initial"]);
    let expected_head = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();

    struct RenameAfterRoot {
        sub: PathBuf,
        moved: PathBuf,
        done: AtomicBool,
    }
    impl CommandRunner for RenameAfterRoot {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
            let out = SystemCommandRunner.run(spec)?;
            if spec.args.iter().any(|a| a == "--show-toplevel")
                && !self.done.swap(true, Ordering::SeqCst)
            {
                fs::rename(&self.sub, &self.moved).unwrap();
            }
            Ok(out)
        }
    }

    let runner = RenameAfterRoot {
        sub: sub.clone(),
        moved: moved.clone(),
        done: AtomicBool::new(false),
    };
    let list = repo_diff_files(
        &sub,
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &runner,
    )
    .unwrap();
    assert_eq!(list.repository.branch.as_deref(), Some("main"));
    assert_eq!(
        list.repository.head.as_deref(),
        Some(expected_head.as_str())
    );
    assert!(moved.exists());
}

// Original: comparison OID length boundaries (39, 41, 63, 65) and extra keys rejected
#[test]
fn rejects_comparison_with_invalid_oid_lengths_or_extra_keys() {
    let f = setup_branch_repo("oid-lens");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let id = list.comparison.unwrap();

    for len in [39usize, 41, 63, 65] {
        let bad_oid = "a".repeat(len);
        for field in ["head_oid", "base_oid", "merge_base_oid"] {
            let mut obj = serde_json::to_value(&id).unwrap();
            obj.as_object_mut().unwrap().insert(
                field.to_string(),
                serde_json::Value::String(bad_oid.clone()),
            );
            let err = repo_diff_file(
                root,
                &RepoDiffQuery {
                    scope: Some("branch".to_string()),
                    comparison: Some(obj.to_string()),
                    path: Some("shared.txt".to_string()),
                    ..Default::default()
                },
                &RepoDiffOptions::default(),
                &SystemCommandRunner,
            )
            .unwrap_err();
            assert_eq!((err.code(), err.status()), ("invalid_comparison", 400));
        }
    }

    let mut with_extra = serde_json::to_value(&id).unwrap();
    with_extra
        .as_object_mut()
        .unwrap()
        .insert("extra".to_string(), serde_json::json!(1));
    let err = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(with_extra.to_string()),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_comparison", 400));
}

// Original: comparison param rejected on files endpoint and non-branch scopes
#[test]
fn rejects_comparison_on_files_endpoint_and_non_branch_scopes() {
    let f = setup_branch_repo("comp-placement");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let id_json = serde_json::to_string(list.comparison.as_ref().unwrap()).unwrap();

    // Missing comparison on branch file read
    let err1 = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err1.code(), err1.status()), ("invalid_comparison", 400));

    // Comparison passed to branch files list
    let err2 = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(id_json.clone()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err2.code(), err2.status()), ("invalid_comparison", 400));

    // Comparison passed to workspace scope
    let err3 = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("workspace".to_string()),
            comparison: Some(id_json),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err3.code(), err3.status()), ("invalid_comparison", 400));
}

// Original: full refname beats shadowing tag of same short name
#[test]
fn full_refname_disambiguates_from_shadowing_tag() {
    let f = setup_branch_repo("tag-shadow");
    let root = f.repo.path();
    git(root, &["tag", "main", &f.fork]);

    let by_full = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("refs/heads/main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(by_full.comparison.unwrap().base_oid, f.base_tip);

    let by_short = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    assert_eq!(by_short.comparison.unwrap().base_oid, f.fork);
}

// Original: no_lazy_fetch sets GIT_NO_LAZY_FETCH=1 in environment
#[test]
fn no_lazy_fetch_option_sets_git_no_lazy_fetch_env() {
    let repo = TempRepo::new("no-lazy");
    fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);

    let recorder = RecordingRunner::new();
    let _ = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions {
            no_lazy_fetch: Some(true),
            ..Default::default()
        },
        &recorder,
    )
    .unwrap();
    assert!(recorder.recorded().iter().all(|s| {
        s.env_set
            .iter()
            .any(|(k, v)| k == "GIT_NO_LAZY_FETCH" && v == "1")
    }));
}

// Original: large (>256KiB) untracked file revision sampling
#[test]
fn large_untracked_file_produces_sampled_worktree_revision() {
    let repo = TempRepo::new("large-rev");
    let big_path = repo.path().join("large.bin");
    let mut data = vec![b'A'; 300 * 1024];
    fs::write(&big_path, &data).unwrap();
    let before = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let rev1 = before.files[0].revision.clone().unwrap();

    // Flip last byte in the sampled tail
    *data.last_mut().unwrap() = b'Z';
    fs::write(&big_path, &data).unwrap();
    let after = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let rev2 = after.files[0].revision.clone().unwrap();
    assert_ne!(rev1, rev2);
}

// Original: SystemCommandRunner real timeout and missing binary handling
#[test]
fn system_command_runner_enforces_real_deadline_and_missing_binary() {
    let repo = TempRepo::new("sys-timeout");
    let err_missing = repo_diff_files(
        repo.path(),
        &RepoDiffQuery::default(),
        &RepoDiffOptions {
            git: Some("/nonexistent-ovis-git-binary".to_string()),
            ..Default::default()
        },
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!(
        (err_missing.code(), err_missing.status()),
        ("git_unavailable", 503)
    );

    // Real timeout via `sleep` command directly
    let res = SystemCommandRunner.run(&CommandSpec {
        program: "sleep".to_string(),
        args: vec!["5".to_string()],
        cwd: None,
        env_set: Vec::new(),
        env_remove: Vec::new(),
        max_stdout_bytes: 1024,
        stdout_cap_mode: ovis_git_pr_watch::command::OutputCapMode::HeadCap,
        max_stderr_bytes: 0,
        deadline_ms: 80,
    });
    assert!(matches!(
        res,
        Err(CommandError::TimedOut { deadline_ms: 80 })
    ));
}

// Original: non-existent base_oid in pinned comparison returns revision_not_found 404
#[test]
fn pinned_comparison_with_missing_base_oid_returns_revision_not_found() {
    let f = setup_branch_repo("missing-base-oid");
    let root = f.repo.path();
    let list = repo_diff_files(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            base: Some("main".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap();
    let mut id = list.comparison.unwrap();
    id.base_oid = "f".repeat(40);
    let err = repo_diff_file(
        root,
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            comparison: Some(serde_json::to_string(&id).unwrap()),
            path: Some("shared.txt".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("revision_not_found", 404));
}

// Original: branch scope missing base returns invalid_revision 400
#[test]
fn branch_scope_without_base_returns_invalid_revision() {
    let f = setup_branch_repo("no-base");
    let err = repo_diff_files(
        f.repo.path(),
        &RepoDiffQuery {
            scope: Some("branch".to_string()),
            ..Default::default()
        },
        &RepoDiffOptions::default(),
        &SystemCommandRunner,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_revision", 400));
}
