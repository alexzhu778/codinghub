//! Self-contained port of `ovis/server/files.test.ts`.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ovis_git_pr_watch::command::{
    CommandError, CommandOutput, CommandRunner, CommandSpec, SystemCommandRunner,
};
use ovis_workspace_readers::files::{
    FileInventoryStore, GIT_LIST_DEADLINE_MS, GIT_LIST_MAX_BYTES, GitListOptionsPatch,
    MARKDOWN_READ_MS, MAX_MARKDOWN_DOCUMENTS, clear_file_cache, files_named, git_list_argv,
    listed_names, pane_documents, pane_files, read_markdown_documents, set_git_list_options,
    walk_files,
};
use tempfile::TempDir;

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("src/components")).unwrap();
    fs::create_dir_all(root.join("node_modules/hidden")).unwrap();
    fs::write(root.join("src/components/PromptCard.tsx"), "export {};").unwrap();
    fs::write(root.join("src/api.ts"), "export {};").unwrap();
    fs::write(root.join("README.md"), "read me").unwrap();
    fs::write(root.join("node_modules/hidden/prompt.ts"), "hidden").unwrap();
    dir
}

fn git_init(root: &Path) {
    let status = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git init");
    assert!(status.success());
}

type StubResponseFn =
    Box<dyn Fn(&CommandSpec) -> Result<CommandOutput, CommandError> + Send + Sync>;

struct StubRunner {
    calls: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<CommandSpec>>>,
    response: Arc<Mutex<StubResponseFn>>,
}

impl StubRunner {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&CommandSpec) -> Result<CommandOutput, CommandError> + Send + Sync + 'static,
    {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            captured: Arc::new(Mutex::new(Vec::new())),
            response: Arc::new(Mutex::new(Box::new(f))),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl CommandRunner for StubRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.captured.lock().unwrap().push(spec.clone());
        (self.response.lock().unwrap())(spec)
    }
}

#[test]
fn walks_non_git_tree_skips_heavy_dirs_and_ranks_matches() {
    let dir = fixture();
    let mut store = FileInventoryStore::new();
    let runner = SystemCommandRunner;
    assert_eq!(
        store.pane_files_with(dir.path(), "prompt", 20, &runner, 1_000),
        vec!["src/components/PromptCard.tsx"]
    );
    assert!(
        store
            .pane_files_with(dir.path(), "sat", 20, &runner, 1_000)
            .contains(&"src/api.ts".to_owned())
    );
    assert_eq!(
        store
            .pane_files_with(dir.path(), "", 2, &runner, 1_000)
            .len(),
        2
    );
    assert!(
        !walk_files(dir.path())
            .iter()
            .any(|p| p.contains("node_modules"))
    );
}

#[test]
fn uses_tracked_and_untracked_non_ignored_files_in_git_repo() {
    let dir = fixture();
    git_init(dir.path());
    fs::write(dir.path().join(".gitignore"), "README.md\n").unwrap();
    let mut store = FileInventoryStore::new();
    let files = store.pane_files_with(dir.path(), "", 100, &SystemCommandRunner, 1_000);
    assert!(files.contains(&"src/api.ts".to_owned()));
    assert!(!files.contains(&"README.md".to_owned()));
}

#[test]
fn clamps_result_limit_to_one_through_one_hundred() {
    let dir = fixture();
    let mut store = FileInventoryStore::new();
    assert_eq!(
        store
            .pane_files_with(dir.path(), "", 0, &SystemCommandRunner, 1_000)
            .len(),
        3
    );
    assert_eq!(
        store
            .pane_files_with(dir.path(), "", 1, &SystemCommandRunner, 1_000)
            .len(),
        1
    );
}

#[test]
fn preserves_unicode_and_newline_filenames_returned_by_git() {
    let dir = fixture();
    git_init(dir.path());
    for name in ["설계 문서.md", "line\nbreak.txt"] {
        fs::write(dir.path().join(name), "fixture").unwrap();
    }
    let mut store = FileInventoryStore::new();
    let files = store.pane_files_with(dir.path(), "", 100, &SystemCommandRunner, 1_000);
    assert!(files.contains(&"설계 문서.md".to_owned()));
    assert!(files.contains(&"line\nbreak.txt".to_owned()));
}

#[test]
fn matches_unicode_query_across_normalization_forms() {
    let dir = fixture();
    // NFD for "문서.md": ᄆ ᅮ ᆫ ᄉ ᅥ . m d
    let nfd_name = "\u{1106}\u{116E}\u{11AB}\u{1109}\u{1165}.md";
    fs::write(dir.path().join(nfd_name), "fixture").unwrap();
    let mut store = FileInventoryStore::new();
    let found = store.pane_files_with(dir.path(), "문서", 20, &SystemCommandRunner, 1_000);
    assert!(found.contains(&nfd_name.to_owned()));
}

#[test]
fn preserves_existing_ascii_matches_and_scores_for_decomposed_names() {
    let dir = tempfile::tempdir().unwrap();
    let cafe_nfd = "cafe\u{0301}.txt";
    let ee_nfd = "e\u{0301}e\u{0301}/x.md";
    let munseo_nfd = "\u{1106}\u{116E}\u{11AB}\u{1109}\u{1165}.md";
    let names = [
        "abc/x.md",
        cafe_nfd,
        "docs/readme.md",
        "ée/x.md",
        ee_nfd,
        "src/main.ts",
        "x.md",
        "메모.md",
        munseo_nfd,
    ];
    for name in names {
        let p = dir.path().join(name);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, "fixture").unwrap();
    }
    let mut store = FileInventoryStore::new();
    assert!(
        store
            .pane_files_with(dir.path(), "cafe", 100, &SystemCommandRunner, 1_000)
            .contains(&cafe_nfd.to_owned())
    );
    assert_eq!(
        store.pane_files_with(dir.path(), "x", 100, &SystemCommandRunner, 1_000),
        vec!["x.md", "ée/x.md", "abc/x.md", ee_nfd, cafe_nfd]
    );
    assert_eq!(
        store.pane_files_with(dir.path(), "md", 100, &SystemCommandRunner, 1_000),
        vec![
            "x.md",
            "메모.md",
            "ée/x.md",
            "abc/x.md",
            munseo_nfd,
            ee_nfd,
            "docs/readme.md",
        ]
    );
}

#[test]
fn honors_git_ignores_from_nested_working_directory() {
    let dir = fixture();
    git_init(dir.path());
    fs::write(dir.path().join(".gitignore"), "src/secret.txt\n").unwrap();
    fs::write(dir.path().join("src/secret.txt"), "private").unwrap();
    let mut store = FileInventoryStore::new();
    assert_eq!(
        store.pane_files_with(
            &dir.path().join("src"),
            "",
            100,
            &SystemCommandRunner,
            1_000
        ),
        vec!["api.ts", "components/PromptCard.tsx"]
    );
}

#[test]
fn pane_documents_lists_markdown_newest_first_and_skips_ignored() {
    let dir = fixture();
    fs::create_dir_all(dir.path().join("docs")).unwrap();
    fs::write(dir.path().join("docs/plan.markdown"), "# Plan\n").unwrap();
    fs::write(dir.path().join("NOTES.MD"), "n").unwrap();
    fs::write(dir.path().join("node_modules/hidden/skipped.md"), "x").unwrap();

    let store = FileInventoryStore::new();
    let res = store.pane_documents_with(dir.path(), &SystemCommandRunner, MARKDOWN_READ_MS, 1_000);
    assert!(!res.truncated);
    let paths: Vec<&str> = res.documents.iter().map(|d| d.path.as_str()).collect();
    assert!(paths.contains(&"README.md"));
    assert!(paths.contains(&"docs/plan.markdown"));
    assert!(paths.contains(&"NOTES.MD"));
    assert!(!paths.iter().any(|p| p.contains("node_modules")));
    assert_eq!(res.documents.len(), 3);
}

#[test]
fn pane_documents_leaves_out_git_ignored() {
    let dir = fixture();
    git_init(dir.path());
    fs::create_dir_all(dir.path().join("out")).unwrap();
    fs::write(dir.path().join("out/report.md"), "built").unwrap();
    fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
    let res = pane_documents(dir.path());
    let paths: Vec<&str> = res.documents.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, vec!["README.md"]);
}

#[test]
fn pane_documents_caps_at_max_and_marks_truncated() {
    let dir = fixture();
    fs::remove_file(dir.path().join("README.md")).unwrap();
    for i in 0..=MAX_MARKDOWN_DOCUMENTS {
        fs::write(dir.path().join(format!("n{i}.md")), "").unwrap();
    }
    let res = pane_documents(dir.path());
    assert!(res.truncated);
    assert_eq!(res.documents.len(), MAX_MARKDOWN_DOCUMENTS);
}

#[test]
fn pane_documents_outside_repo_finds_md_in_crowded_folder() {
    let dir = fixture();
    fs::remove_file(dir.path().join("README.md")).unwrap();
    for i in 0..1_000 {
        fs::write(dir.path().join(format!("a{i:04}.txt")), "").unwrap();
    }
    fs::write(dir.path().join("z-note.md"), "note").unwrap();
    let res = pane_documents(dir.path());
    assert!(!res.truncated);
    assert_eq!(res.documents.len(), 1);
    assert_eq!(res.documents[0].path, "z-note.md");
}

#[test]
fn read_markdown_documents_stops_at_zero_budget() {
    let dir = fixture();
    let r1 = read_markdown_documents(dir.path(), None, 0);
    assert!(r1.documents.is_empty());
    assert!(r1.cut);
    let list = vec!["README.md".to_owned()];
    let r2 = read_markdown_documents(dir.path(), Some(&list), 0);
    assert!(r2.documents.is_empty());
    assert!(r2.cut);
    let r3 = read_markdown_documents(dir.path(), Some(&list), MARKDOWN_READ_MS);
    assert!(!r3.cut);
    assert_eq!(r3.documents.len(), 1);
    assert_eq!(r3.documents[0].path, "README.md");
}

#[test]
fn git_inventory_uses_inert_argv_and_env() {
    let dir = fixture();
    let runner = StubRunner::new(|_| {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: b"src/api.ts\0".to_vec(),
            stderr: Vec::new(),
            stdout_overflow: false,
        })
    });
    let mut store = FileInventoryStore::new();
    let listed = store.pane_files_with(dir.path(), "", 100, &runner, 1_000);
    assert_eq!(listed, vec!["src/api.ts"]);
    assert_eq!(runner.call_count(), 1);
    let specs = runner.captured.lock().unwrap();
    let spec = &specs[0];
    let canon = fs::canonicalize(dir.path()).unwrap();
    let expected = git_list_argv("git", &canon.to_string_lossy());
    assert_eq!(spec.program, expected[0]);
    assert_eq!(spec.args, expected[1..]);
    assert!(spec.env_remove.iter().any(|k| k == "GIT_DIR"));
    assert!(
        spec.env_set
            .iter()
            .any(|(k, v)| k == "GIT_TERMINAL_PROMPT" && v == "0")
    );
    assert!(
        spec.env_set
            .iter()
            .any(|(k, v)| k == "GIT_OPTIONAL_LOCKS" && v == "0")
    );
    assert!(spec.env_set.iter().any(|(k, v)| k == "LC_ALL" && v == "C"));
    assert_eq!(GIT_LIST_MAX_BYTES, 16 * 1024 * 1024);
    assert_eq!(GIT_LIST_DEADLINE_MS, 3_000);
}

#[test]
fn falls_back_on_overflowing_or_unterminated_git_listing() {
    let dir = fixture();
    assert_eq!(listed_names(b"ghost-partial"), None);
    assert_eq!(listed_names(b"ghost-whole\0ghost-partial"), None);
    assert_eq!(
        listed_names(b"a.ts\0b.ts\0"),
        Some(vec!["a.ts".to_owned(), "b.ts".to_owned()])
    );

    let overflow_runner = StubRunner::new(|_| {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: b"ghost-first\0".to_vec(),
            stderr: Vec::new(),
            stdout_overflow: true,
        })
    });
    let mut store = FileInventoryStore::new();
    let listed = store.pane_files_with(dir.path(), "", 100, &overflow_runner, 1_000);
    assert_eq!(
        listed,
        vec!["README.md", "src/api.ts", "src/components/PromptCard.tsx"]
    );
    assert!(
        store
            .files_named_with(
                dir.path(),
                "ghost-first",
                10,
                false,
                &overflow_runner,
                1_000
            )
            .is_empty()
    );
    assert_eq!(
        store.files_named_with(dir.path(), "api.ts", 10, false, &overflow_runner, 2_000),
        vec!["src/api.ts"]
    );
}

#[test]
fn evicts_expired_inventories_before_fresh_ones_at_cache_capacity() {
    let base = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = (0..65)
        .map(|i| {
            let d = base.path().join(format!("d{i}"));
            fs::create_dir_all(&d).unwrap();
            d
        })
        .collect();
    let runner = StubRunner::new(|_| {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: b"only.txt\0".to_vec(),
            stderr: Vec::new(),
            stdout_overflow: false,
        })
    });
    let mut store = FileInventoryStore::new();
    store.pane_files_with(&dirs[0], "", 10, &runner, 1_000_000); // expires 1_005_000
    for d in &dirs[1..64] {
        store.pane_files_with(d, "", 10, &runner, 1_002_000); // expire 1_007_000
    }
    // Promote dirs[0] to MRU without extending expiry
    store.pane_files_with(&dirs[0], "", 10, &runner, 1_004_900);
    // Now dirs[0] is expired, dirs[1..63] still fresh
    store.pane_files_with(&dirs[64], "", 10, &runner, 1_005_100);
    let scans_before = runner.call_count();
    assert_eq!(
        store.pane_files_with(&dirs[1], "", 10, &runner, 1_005_100),
        vec!["only.txt"]
    );
    assert_eq!(runner.call_count(), scans_before);
}

#[test]
fn top_k_prefix_equivalence_and_global_cache_api() {
    let dir = fixture();
    let corpus = [
        "a/item.ts",
        "b/item.ts",
        "c/item.ts",
        "d/item.ts",
        "item.ts",
        "src/item-extra.ts",
        "cafe\u{0301}.txt",
        "Straße.txt",
        "😀XXb.txt",
        "\u{1106}\u{116E}\u{11AB}\u{1109}\u{1165}/item.ts",
    ];
    let payload = format!("{}\0", corpus.join("\0")).into_bytes();
    let runner = StubRunner::new(move |_| {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: payload.clone(),
            stderr: Vec::new(),
            stdout_overflow: false,
        })
    });
    let mut store = FileInventoryStore::new();
    for q in ["", "item", "it", "😀b", "cafe"] {
        let full = store.pane_files_with(dir.path(), q, 100, &runner, 1_000);
        for limit in [1, 2, 3, 5] {
            let sub = store.pane_files_with(dir.path(), q, limit, &runner, 1_000);
            assert_eq!(sub, full[..full.len().min(limit as usize)]);
        }
    }
    assert_eq!(
        store.pane_files_with(dir.path(), "😀b", 10, &runner, 1_000),
        vec!["😀XXb.txt"]
    );

    // Exercise global convenience APIs
    set_git_list_options(GitListOptionsPatch::default());
    clear_file_cache();
    assert!(pane_files(dir.path(), "api", 10).contains(&"src/api.ts".to_owned()));
    assert_eq!(
        files_named(dir.path(), "./api.ts", 10, false),
        vec!["src/api.ts"]
    );
}
