//! 1:1 port of Ovis `server/file-view.test.ts` —
//! `describe("locateFile")` (19 tests) and `describe("Claude scratch fallback...")` (13 tests).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ovis_file_view_edit::file_view::{
    FileRequest, LocatedFile, PageFileHooks, PageMediaStore, ResponseBody, STREAM_CHUNK_BYTES,
    body_limits, describe_within_with_hooks, file_response_with_hooks, files_named, find_file,
    locate_file, locate_file_in_folder, locate_file_in_folder_with_hooks,
    open_authorized_with_hooks,
};
use ovis_file_view_edit::unicode_norm::{to_nfc, to_nfd};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    fn str_path(&self) -> &str {
        self.path.to_str().expect("utf8 path")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn big_folder(root: &Path) {
    let dir = root.join("a-data");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..5_100 {
        fs::write(dir.join(format!("page-{i}.txt")), b"").unwrap();
    }
}

// --- locateFile (19 tests) ---

// 1. Original: "(a) opens an NFD name from absolute and relative NFC paths"
#[test]
fn locate_a_opens_nfd_name_from_absolute_and_relative_nfc_paths() {
    let tmp = TempDir::new("herdr-locate-a");
    let nfd_path = tmp.join(&to_nfd("문서.md"));
    fs::write(&nfd_path, "# nfd").unwrap();
    let distinguishes = !tmp.join("문서.md").exists();

    let nfc_abs = tmp.join(&to_nfc("문서.md")).to_string_lossy().into_owned();
    for found in [
        locate_file(&nfc_abs, None, true),
        locate_file("문서.md", Some(tmp.str_path()), true),
        find_file("문서.md", Some(tmp.str_path()), || None, |_| false),
    ] {
        let Some(LocatedFile::Info { info, .. }) = found else {
            panic!("expected one file");
        };
        assert_eq!(to_nfc(&info.name), "문서.md");
        assert_eq!(fs::read_to_string(&info.path).unwrap(), "# nfd");
        if distinguishes {
            assert_eq!(info.path, nfd_path.to_string_lossy());
        }
    }
    if distinguishes {
        assert!(locate_file("문서.md", Some(tmp.str_path()), false).is_none());
    }
}

// 2. Original: "(b) opens a path whose folder and filename use different forms"
#[test]
fn locate_b_opens_path_whose_folder_and_filename_use_different_forms() {
    let tmp = TempDir::new("herdr-locate-b");
    let folder = tmp.join(&to_nfd("회의자료"));
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("메모.md");
    fs::write(&path, "mixed").unwrap();
    let requested = tmp.join("회의자료").join("메모.md");
    let req_str = requested.to_string_lossy().into_owned();

    for found in [
        locate_file(&req_str, None, true),
        find_file(&req_str, None, || None, |_| false),
    ] {
        let Some(LocatedFile::Info { info, .. }) = found else {
            panic!("expected one file");
        };
        assert_eq!(to_nfc(&info.name), "메모.md");
        assert_eq!(fs::read_to_string(&info.path).unwrap(), "mixed");
        if !requested.exists() {
            assert_eq!(info.path, path.to_string_lossy());
        }
    }
}

// 3. Original: "(c) opens a decomposed accented Latin name"
#[test]
fn locate_c_opens_decomposed_accented_latin_name() {
    let tmp = TempDir::new("herdr-locate-c");
    fs::write(tmp.join(&to_nfd("café.txt")), "cafe").unwrap();
    let req = tmp.join("café.txt").to_string_lossy().into_owned();
    let Some(LocatedFile::Info { info, .. }) = find_file(&req, None, || None, |_| false) else {
        panic!("expected one file");
    };
    assert_eq!(to_nfc(&info.name), "café.txt");
    assert_eq!(fs::read_to_string(&info.path).unwrap(), "cafe");
}

// 4. Original: "(d) lists sorted candidates when several forms match without an exact hit"
#[test]
fn locate_d_lists_sorted_candidates_when_several_forms_match() {
    let tmp = TempDir::new("herdr-locate-d");
    let first = tmp.join(&format!("{}{}.md", to_nfd("가"), to_nfd("나")));
    let second = tmp.join(&format!("{}나.md", to_nfd("가")));
    fs::write(&first, "first").unwrap();
    let distinguishes = !second.exists();
    if distinguishes {
        fs::write(&second, "second").unwrap();
    }
    let req = tmp.join("가나.md").to_string_lossy().into_owned();
    let found = find_file(&req, None, || None, |_| false);
    if distinguishes {
        let mut expected = vec![
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(
            found,
            Some(LocatedFile::Candidates {
                candidates: expected
            })
        );
    } else {
        let Some(LocatedFile::Info { info, .. }) = found else {
            panic!("expected one file");
        };
        assert_eq!(to_nfc(&info.name), "가나.md");
    }
}

// 5. Original: "(e) keeps exact files and directories ahead of form variants"
#[test]
fn locate_e_keeps_exact_files_and_directories_ahead_of_form_variants() {
    let tmp = TempDir::new("herdr-locate-e");
    let path = tmp.join("문서.md");
    fs::write(&path, "exact").unwrap();
    let variant = tmp.join(&to_nfd("문서.md"));
    if !variant.exists() {
        fs::write(&variant, "variant").unwrap();
    }
    let p_str = path.to_string_lossy().into_owned();
    let Some(LocatedFile::Info { info, .. }) = find_file(&p_str, None, || None, |_| false) else {
        panic!("expected exact file");
    };
    assert_eq!(info.path, p_str);

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(find_file(&p_str, None, || None, |_| false).is_none());
    assert!(locate_file(&p_str, None, true).is_none());
}

// 6. Original: "(f) resolves scratch names across forms without allowing symlink escapes"
#[test]
fn locate_f_resolves_scratch_names_across_forms_without_symlink_escapes() {
    let tmp = TempDir::new("herdr-locate-f");
    let folder = tmp.join("scratch");
    fs::create_dir_all(&folder).unwrap();
    let outside = tmp.join("outside.txt");
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, folder.join(to_nfd("링크.txt"))).unwrap();
    assert!(locate_file_in_folder("링크.txt", folder.to_str().unwrap(), true, true).is_none());

    let path = folder.join(to_nfd("문서.md"));
    fs::write(&path, "inside").unwrap();
    let Some(LocatedFile::Info { info, .. }) =
        locate_file_in_folder("문서.md", folder.to_str().unwrap(), true, true)
    else {
        panic!("expected scratch file");
    };
    assert_eq!(to_nfc(&info.name), "문서.md");
    assert_eq!(fs::read_to_string(&info.path).unwrap(), "inside");
    if !folder.join("문서.md").exists() {
        assert!(locate_file_in_folder("문서.md", folder.to_str().unwrap(), false, true).is_none());
    }
}

// 7. Original: "(g) returns null for missing ASCII names even beneath a non-ASCII folder"
#[test]
fn locate_g_returns_none_for_missing_ascii_names_beneath_non_ascii_folder() {
    let tmp = TempDir::new("herdr-locate-g");
    fs::create_dir_all(tmp.join(&to_nfd("자료"))).unwrap();
    for p in [
        tmp.join("missing.txt"),
        tmp.join("자료").join("missing.txt"),
    ] {
        let s = p.to_string_lossy().into_owned();
        assert!(locate_file(&s, None, true).is_none());
        assert!(find_file(&s, None, || None, |_| false).is_none());
    }
}

// 8. Original: "(h) opens an exact suffix before a form variant at the pane root"
#[test]
fn locate_h_opens_exact_suffix_before_form_variant_at_pane_root() {
    let tmp = TempDir::new("herdr-locate-h");
    fs::create_dir_all(tmp.join("docs")).unwrap();
    let path = tmp.join("docs/문서.md");
    fs::write(&path, "exact suffix").unwrap();
    fs::write(tmp.join(&to_nfd("문서.md")), "variant").unwrap();
    let distinguishes = !tmp.join("문서.md").exists();
    let Some(LocatedFile::Info { info, .. }) =
        find_file("문서.md", Some(tmp.str_path()), || None, |_| false)
    else {
        panic!("expected file");
    };
    let expected = if distinguishes {
        path
    } else {
        tmp.join("문서.md")
    };
    assert_eq!(info.path, expected.to_string_lossy());
}

// 9. Original: "(i) keeps a unique exact suffix unambiguous while any-form suffixes include both"
#[test]
fn locate_i_keeps_unique_exact_suffix_unambiguous_while_any_form_includes_both() {
    let tmp = TempDir::new("herdr-locate-i");
    fs::create_dir_all(tmp.join("a")).unwrap();
    fs::create_dir_all(tmp.join("b")).unwrap();
    let exact = tmp.join("a/메모.md");
    let variant = to_nfd("메모.md");
    fs::write(&exact, "exact").unwrap();
    fs::write(tmp.join("b").join(&variant), "variant").unwrap();
    let distinguishes = !tmp.join("b/메모.md").exists();
    let found = find_file("메모.md", Some(tmp.str_path()), || None, |_| false);
    if distinguishes {
        let Some(LocatedFile::Info { info, .. }) = found else {
            panic!("expected exact");
        };
        assert_eq!(info.path, exact.to_string_lossy());
        assert_eq!(
            files_named(tmp.str_path(), "메모.md", 10, false),
            vec!["a/메모.md"]
        );
    } else {
        assert!(found.is_some());
    }
    let mut matches = files_named(tmp.str_path(), "메모.md", 10, true);
    matches.sort();
    if distinguishes {
        let mut expected = vec!["a/메모.md".to_owned(), format!("b/{variant}")];
        expected.sort();
        assert_eq!(matches, expected);
    } else {
        let norm: Vec<String> = matches.iter().map(|m| to_nfc(m)).collect();
        assert_eq!(norm, vec!["a/메모.md", "b/메모.md"]);
    }
}

// 10. Original: "(j) tries exact scratch files before any-form pane files and reuses the scratch lookup"
#[test]
fn locate_j_tries_exact_scratch_before_any_form_pane_and_reuses_lookup() {
    let tmp = TempDir::new("herdr-locate-j");
    let cwd = tmp.join("pane");
    let scratch = tmp.join("scratch");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    let pane_path = cwd.join(to_nfd("메모.md"));
    let scratch_path = scratch.join("메모.md");
    fs::write(&pane_path, "pane").unwrap();
    fs::write(&scratch_path, "scratch").unwrap();
    let distinguishes = !cwd.join("메모.md").exists();

    let calls = AtomicUsize::new(0);
    let found = find_file(
        "메모.md",
        Some(cwd.to_str().unwrap()),
        || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(scratch.to_string_lossy().into_owned())
        },
        |_| false,
    );
    let Some(LocatedFile::Info { info, .. }) = found else {
        panic!("expected file");
    };
    let expected = if distinguishes {
        scratch_path.clone()
    } else {
        cwd.join("메모.md")
    };
    assert_eq!(info.path, expected.to_string_lossy());
    assert_eq!(calls.load(Ordering::SeqCst), usize::from(distinguishes));

    fs::remove_file(&scratch_path).unwrap();
    calls.store(0, Ordering::SeqCst);
    let found2 = find_file(
        "메모.md",
        Some(cwd.to_str().unwrap()),
        || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(scratch.to_string_lossy().into_owned())
        },
        |_| false,
    );
    let Some(LocatedFile::Info { info: info2, .. }) = found2.clone() else {
        panic!("expected pane file");
    };
    let expected2 = if distinguishes {
        pane_path
    } else {
        cwd.join("메모.md")
    };
    assert_eq!(info2.path, expected2.to_string_lossy());
    assert_eq!(calls.load(Ordering::SeqCst), usize::from(distinguishes));
    assert_eq!(
        find_file("메모.md", Some(cwd.to_str().unwrap()), || None, |_| false),
        found2
    );
}

// 11. Original: "refuses parent traversal outside the Claude scratch fallback folder"
#[test]
fn refuses_parent_traversal_outside_scratch_fallback_folder() {
    let tmp = TempDir::new("herdr-locate-parent");
    let folder = tmp.join("session");
    fs::create_dir_all(&folder).unwrap();
    fs::write(tmp.join("outside.txt"), "outside").unwrap();
    assert!(
        locate_file_in_folder("../outside.txt", folder.to_str().unwrap(), false, true).is_none()
    );
}

// 12. Original: "resolves an in-folder Claude scratch fallback link"
#[test]
fn resolves_in_folder_scratch_fallback_link() {
    let tmp = TempDir::new("herdr-locate-infolder");
    fs::create_dir_all(tmp.join("scratchpad")).unwrap();
    let path = tmp.join("scratchpad/notes.txt");
    fs::write(&path, "notes").unwrap();
    let Some(LocatedFile::Info { info, .. }) =
        locate_file_in_folder("scratchpad/notes.txt", tmp.str_path(), false, true)
    else {
        panic!("expected scratch file");
    };
    assert_eq!(info.path, path.to_string_lossy());
}

// 13. Original: "refuses absolute paths and symlink escapes from the scratch fallback"
#[test]
fn refuses_absolute_paths_and_symlink_escapes_from_scratch_fallback() {
    let tmp = TempDir::new("herdr-locate-abs");
    let folder = tmp.join("session");
    fs::create_dir_all(&folder).unwrap();
    let outside = tmp.join("outside.txt");
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, folder.join("linked.txt")).unwrap();
    assert!(
        locate_file_in_folder(
            outside.to_str().unwrap(),
            folder.to_str().unwrap(),
            false,
            true
        )
        .is_none()
    );
    assert!(locate_file_in_folder("linked.txt", folder.to_str().unwrap(), false, true).is_none());
}

// 14. Original: "finds a bare name deeper in the pane's folder, and lists several of that name"
#[test]
fn finds_bare_name_deeper_in_pane_folder_and_lists_several() {
    let tmp = TempDir::new("herdr-locate-bare");
    fs::create_dir_all(tmp.join("docs/screenshots")).unwrap();
    fs::create_dir_all(tmp.join("a")).unwrap();
    fs::create_dir_all(tmp.join("b")).unwrap();
    fs::write(tmp.join("docs/screenshots/demo.mp4"), "x").unwrap();
    fs::write(tmp.join("a/notes.md"), "a").unwrap();
    fs::write(tmp.join("b/notes.md"), "b").unwrap();

    let Some(LocatedFile::Info { info, .. }) = locate_file("demo.mp4", Some(tmp.str_path()), false)
    else {
        panic!("expected demo.mp4");
    };
    assert_eq!(
        info.path,
        tmp.join("docs/screenshots/demo.mp4").to_string_lossy()
    );

    let Some(LocatedFile::Info { info: info2, .. }) =
        locate_file("screenshots/demo.mp4", Some(tmp.str_path()), false)
    else {
        panic!("expected screenshots/demo.mp4");
    };
    assert_eq!(info2.name, "demo.mp4");

    assert_eq!(
        locate_file("notes.md", Some(tmp.str_path()), false),
        Some(LocatedFile::Candidates {
            candidates: vec![
                tmp.join("a/notes.md").to_string_lossy().into_owned(),
                tmp.join("b/notes.md").to_string_lossy().into_owned(),
            ]
        })
    );
    assert!(locate_file("missing.txt", Some(tmp.str_path()), false).is_none());
    assert!(locate_file("/nowhere/demo.mp4", Some(tmp.str_path()), false).is_none());
}

// 15. Original: "finds a tracked file past an ignored folder too large to walk"
#[test]
fn finds_tracked_file_past_ignored_folder_too_large_to_walk() {
    let tmp = TempDir::new("herdr-locate-git-tracked");
    big_folder(&tmp.path);
    fs::create_dir_all(tmp.join("docs/design")).unwrap();
    fs::write(tmp.join("docs/design/11_two-version-design.md"), "# design").unwrap();
    fs::write(tmp.join(".gitignore"), "a-data/\n").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q", tmp.str_path()])
            .status()
            .unwrap()
            .success()
    );

    let Some(LocatedFile::Info { info, .. }) =
        locate_file("11_two-version-design.md", Some(tmp.str_path()), false)
    else {
        panic!("expected tracked file");
    };
    assert_eq!(
        info.path,
        tmp.join("docs/design/11_two-version-design.md")
            .to_string_lossy()
    );
}

// 16. Original: "finds an ignored file past an ignored folder too large to walk"
#[test]
fn finds_ignored_file_past_ignored_folder_too_large_to_walk() {
    let tmp = TempDir::new("herdr-locate-git-ignored");
    big_folder(&tmp.path);
    fs::create_dir_all(tmp.join("recordings")).unwrap();
    fs::write(tmp.join("recordings/demo.mp4"), "x").unwrap();
    fs::write(tmp.join(".gitignore"), "a-data/\nrecordings/\n").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q", tmp.str_path()])
            .status()
            .unwrap()
            .success()
    );

    let Some(LocatedFile::Info { info, .. }) = locate_file("demo.mp4", Some(tmp.str_path()), false)
    else {
        panic!("expected ignored file");
    };
    assert_eq!(info.path, tmp.join("recordings/demo.mp4").to_string_lossy());
}

// 17. Original: "opens an explicitly named ignored paste"
#[test]
fn opens_explicitly_named_ignored_paste() {
    let tmp = TempDir::new("herdr-locate-paste");
    assert!(
        Command::new("git")
            .args(["init", "-q", tmp.str_path()])
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir_all(tmp.join(".ovis")).unwrap();
    fs::write(tmp.join(".ovis/.gitignore"), "*\n").unwrap();
    let path = tmp.join(".ovis/notes-20261021-120000-0123abcd.json");
    fs::write(&path, r#"{"a":1}"#).unwrap();
    let p_str = path.to_string_lossy().into_owned();
    assert!(
        Command::new("git")
            .args(["-C", tmp.str_path(), "check-ignore", "-q", &p_str])
            .status()
            .unwrap()
            .success()
    );

    let Some(LocatedFile::Info { info: i1, .. }) = locate_file(&p_str, Some(tmp.str_path()), false)
    else {
        panic!("expected abs paste");
    };
    assert_eq!(i1.path, p_str);
    let Some(LocatedFile::Info { info: i2, .. }) = locate_file(
        ".ovis/notes-20261021-120000-0123abcd.json",
        Some(tmp.str_path()),
        false,
    ) else {
        panic!("expected rel paste");
    };
    assert_eq!(i2.path, p_str);
}

// 18. Original: "walks the subfolders of a folder holding thousands of files outside a repository"
#[test]
fn walks_subfolders_of_folder_holding_thousands_of_files_outside_repo() {
    let tmp = TempDir::new("herdr-locate-walk-1500");
    for i in 0..1_500 {
        fs::write(tmp.join(&format!("page-{i}.txt")), b"").unwrap();
    }
    fs::create_dir_all(tmp.join("docs")).unwrap();
    fs::write(tmp.join("docs/notes.md"), "notes").unwrap();
    let Some(LocatedFile::Info { info, .. }) = locate_file("notes.md", Some(tmp.str_path()), false)
    else {
        panic!("expected notes.md");
    };
    assert_eq!(info.path, tmp.join("docs/notes.md").to_string_lossy());
}

// 19. Original: "finds a file past a folder too large to walk outside a repository"
#[test]
fn finds_file_past_folder_too_large_to_walk_outside_repo() {
    let tmp = TempDir::new("herdr-locate-walk-5100");
    big_folder(&tmp.path);
    fs::create_dir_all(tmp.join("docs")).unwrap();
    fs::write(tmp.join("docs/notes.md"), "notes").unwrap();
    let Some(LocatedFile::Info { info, .. }) = locate_file("notes.md", Some(tmp.str_path()), false)
    else {
        panic!("expected notes.md");
    };
    assert_eq!(info.path, tmp.join("docs/notes.md").to_string_lossy());
}

// --- Claude scratch fallback served from what it opened in its folder (#2259) (13 tests) ---

struct ScratchFixture {
    _tmp: TempDir,
    root: PathBuf,
    cwd: PathBuf,
    scratch: PathBuf,
    name: String,
}

impl ScratchFixture {
    fn new(name: &str, inside: &str, outside: &str) -> Self {
        let tmp = TempDir::new("herdr-scratch-open");
        let root = tmp.path.clone();
        let cwd = root.join("pane");
        let scratch = root.join("scratch");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join(name), inside).unwrap();
        fs::write(root.join(name), outside).unwrap();
        Self {
            _tmp: tmp,
            root,
            cwd,
            scratch,
            name: name.to_owned(),
        }
    }

    fn swap(&self) {
        let target = self.scratch.join(&self.name);
        fs::remove_file(&target).unwrap();
        symlink(self.root.join(&self.name), &target).unwrap();
    }

    fn locate_from_scratch(&self) -> (ovis_file_view_edit::FileInfo, Option<String>) {
        let scratch_str = self.scratch.to_string_lossy().into_owned();
        let found = find_file(
            &self.name,
            Some(self.cwd.to_str().unwrap()),
            || Some(scratch_str.clone()),
            |_| false,
        );
        match found {
            Some(LocatedFile::Info { info, within }) => (info, within),
            _ => panic!("expected scratch file"),
        }
    }
}

// 20. Original: "refuses a link swapped in after the file was found"
#[test]
fn scratch_refuses_link_swapped_in_after_file_found() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let (info, within) = f.locate_from_scratch();
    f.swap();
    let store = PageMediaStore::new();
    let swapped = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &PageFileHooks::default(),
    );
    assert_eq!(swapped.status, 404);
    assert!(!swapped.body.into_text().unwrap().contains("OUTSIDE-SECRET"));
}

// 21. Original: "refuses a link swapped in between the open's check and the open itself"
#[test]
fn scratch_refuses_link_swapped_between_check_and_open() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let (info, within) = f.locate_from_scratch();
    let fired = Arc::new(AtomicUsize::new(0));
    let fired_c = Arc::clone(&fired);
    let scratch_file = f.scratch.join(&f.name);
    let outside_file = f.root.join(&f.name);
    let hooks = PageFileHooks {
        after_resolve: Some(Arc::new(move |_| {
            if fired_c.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = fs::remove_file(&scratch_file);
                let _ = symlink(&outside_file, &scratch_file);
            }
        })),
        ..PageFileHooks::default()
    };
    let store = PageMediaStore::new();
    let swapped = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    assert_eq!(swapped.status, 404);
    assert!(!swapped.body.into_text().unwrap().contains("OUTSIDE-SECRET"));
}

// 22. Original: "describes the file only from what it opened in the folder"
#[test]
fn scratch_describes_file_only_from_what_it_opened_in_folder() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let fired = Arc::new(AtomicUsize::new(0));
    let fired_c = Arc::clone(&fired);
    let scratch_file = f.scratch.join(&f.name);
    let outside_file = f.root.join(&f.name);
    let hooks = PageFileHooks {
        after_resolve: Some(Arc::new(move |_| {
            if fired_c.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = fs::remove_file(&scratch_file);
                let _ = symlink(&outside_file, &scratch_file);
            }
        })),
        ..PageFileHooks::default()
    };
    assert!(
        locate_file_in_folder_with_hooks(
            "note.txt",
            f.scratch.to_str().unwrap(),
            false,
            true,
            &hooks
        )
        .is_none()
    );
    assert_eq!(fired.load(Ordering::SeqCst), 1);
}

// 23. Original: "renders a page only from what it opened in the folder"
#[test]
fn scratch_renders_page_only_from_what_it_opened_in_folder() {
    let f = ScratchFixture::new("page.html", "<p>INSIDE</p>", "<p>OUTSIDE-SECRET</p>");
    let (info, within) = f.locate_from_scratch();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();
    let ok = file_response_with_hooks(
        &info,
        false,
        true,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert!(ok.body.into_text().unwrap().contains("INSIDE"));
    f.swap();
    let swapped = file_response_with_hooks(
        &info,
        false,
        true,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(swapped.status, 404);
    assert!(!swapped.body.into_text().unwrap().contains("OUTSIDE-SECRET"));
}

// 24. Original: "refuses a link swapped in before the viewer opens, by the path it was given, what it found"
#[test]
fn scratch_refuses_link_swapped_before_viewer_opens_by_given_path() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let scratch_str = f.scratch.to_string_lossy().into_owned();
    let may_be_scratch = |p: &str| p.starts_with(&scratch_str);
    let (stat_info, _) = f.locate_from_scratch();

    let by_path = find_file(
        &stat_info.path,
        Some(f.cwd.to_str().unwrap()),
        || Some(scratch_str.clone()),
        may_be_scratch,
    );
    let Some(LocatedFile::Info { info, within }) = by_path else {
        panic!("expected scratch file");
    };
    assert_eq!(info.path, stat_info.path);
    assert_eq!(
        within,
        Some(
            fs::canonicalize(&f.scratch)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        )
    );

    let store = PageMediaStore::new();
    let resp = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &PageFileHooks::default(),
    );
    assert_eq!(resp.body.into_text().unwrap(), "INSIDE");

    f.swap();
    assert!(
        find_file(
            &stat_info.path,
            Some(f.cwd.to_str().unwrap()),
            || Some(scratch_str.clone()),
            may_be_scratch
        )
        .is_none()
    );
    let outside = f.root.join("note.txt").to_string_lossy().into_owned();
    let Some(LocatedFile::Info { info: out_info, .. }) = find_file(
        &outside,
        Some(f.cwd.to_str().unwrap()),
        || Some(scratch_str.clone()),
        |_| true,
    ) else {
        panic!("expected outside file");
    };
    assert_eq!(out_info.path, outside);
}

// 25. Original: "finds a path in the folder only there, in any name form, never past it"
#[test]
fn scratch_finds_path_in_folder_only_there_in_any_form() {
    for (stored_nfd, swapped_nfd) in [(true, false), (false, true)] {
        let name = if stored_nfd {
            to_nfd("é.txt")
        } else {
            to_nfc("é.txt")
        };
        let swapped_name = if swapped_nfd {
            to_nfd("é.txt")
        } else {
            to_nfc("é.txt")
        };
        let f = ScratchFixture::new(&name, "INSIDE", "OUTSIDE-SECRET");
        if f.scratch.join(&swapped_name).exists() {
            continue;
        }
        let scratch_str = f.scratch.to_string_lossy().into_owned();
        let (stat_info, _) = f.locate_from_scratch();
        fs::remove_file(f.scratch.join(&name)).unwrap();
        symlink(f.root.join(&name), f.scratch.join(&swapped_name)).unwrap();
        let by_path = find_file(
            &stat_info.path,
            Some(f.cwd.to_str().unwrap()),
            || Some(scratch_str.clone()),
            |p| p.starts_with(&scratch_str),
        );
        assert!(by_path.is_none());
    }
}

// 26. Original: "finds a path given in full in the folder only where it points, never a file deeper whose path ends in it"
#[test]
fn scratch_finds_full_path_only_where_it_points_never_deeper() {
    let f = ScratchFixture::new("other.txt", "INSIDE", "OUTSIDE-SECRET");
    fs::create_dir_all(f.scratch.join("sub")).unwrap();
    fs::write(f.scratch.join("sub/a.txt"), "DEEPER").unwrap();
    let scratch_str = f.scratch.to_string_lossy().into_owned();
    let may_be = |p: &str| p.starts_with(&scratch_str);

    assert!(
        find_file(
            f.scratch.join("a.txt").to_str().unwrap(),
            Some(f.cwd.to_str().unwrap()),
            || Some(scratch_str.clone()),
            may_be,
        )
        .is_none()
    );

    let Some(LocatedFile::Info { info, .. }) = find_file(
        "a.txt",
        Some(f.cwd.to_str().unwrap()),
        || Some(scratch_str.clone()),
        may_be,
    ) else {
        panic!("expected deeper file for bare name");
    };
    assert_eq!(info.path, f.scratch.join("sub/a.txt").to_string_lossy());
}

// 27. Original: "keeps sending the file it opened when a link is swapped in while it is sent"
#[test]
fn scratch_keeps_sending_opened_file_when_link_swapped_during_send() {
    for inside in ["INSIDE".to_owned(), "I".repeat(STREAM_CHUNK_BYTES + 1)] {
        let f = ScratchFixture::new("note.txt", &inside, "OUTSIDE-SECRET");
        let (info, within) = f.locate_from_scratch();
        let store = PageMediaStore::new();
        let hooks = PageFileHooks::default();
        let r1 = file_response_with_hooks(
            &info,
            false,
            false,
            None,
            None,
            None,
            within.as_deref(),
            false,
            &store,
            &hooks,
        );
        let r2 = file_response_with_hooks(
            &info,
            true,
            false,
            None,
            None,
            None,
            within.as_deref(),
            false,
            &store,
            &hooks,
        );
        assert_eq!(r1.status, 200);
        assert_eq!(r2.status, 200);
        f.swap();
        assert_eq!(r1.body.into_text().unwrap(), inside);
        assert_eq!(r2.body.into_text().unwrap(), inside);
    }
}

// 28. Original: "sends a file larger than one read with its exact length, whole and by range"
#[test]
fn scratch_sends_large_file_with_exact_length_whole_and_by_range() {
    let size = 2 * STREAM_CHUNK_BYTES + 4096;
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let f = ScratchFixture::new("big.bin", "", "OUTSIDE-SECRET");
    fs::write(f.scratch.join("big.bin"), &bytes).unwrap();
    let (info, within) = f.locate_from_scratch();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks {
        fast_disk_ms: Some(60_000),
        ..PageFileHooks::default()
    };

    let whole = file_response_with_hooks(
        &info,
        true,
        false,
        None,
        Some(&FileRequest::get()),
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(
        whole.header("content-length"),
        Some(size.to_string().as_str())
    );
    assert_eq!(whole.body.into_bytes().unwrap(), bytes);

    let (first, last) = (10usize, STREAM_CHUNK_BYTES + 5000);
    let req = FileRequest::get().with_range(format!("bytes={first}-{last}"));
    let part = file_response_with_hooks(
        &info,
        true,
        false,
        None,
        Some(&req),
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(part.status, 206);
    assert_eq!(
        part.header("content-range"),
        Some(format!("bytes {first}-{last}/{size}").as_str())
    );
    assert_eq!(
        part.header("content-length"),
        Some((last - first + 1).to_string().as_str())
    );
    assert_eq!(part.body.into_bytes().unwrap(), bytes[first..=last]);
}

// 29. Original: "keeps a large file's exact length while many answers let go of wait to be collected (#2286)"
#[test]
fn scratch_keeps_large_file_exact_length_across_many_responses() {
    let size = STREAM_CHUNK_BYTES + 4096;
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let f = ScratchFixture::new("big.bin", "", "OUTSIDE-SECRET");
    fs::write(f.scratch.join("big.bin"), &bytes).unwrap();
    let (info, within) = f.locate_from_scratch();
    let store = PageMediaStore::new();
    let live = Arc::new(Mutex::new(HashSet::new()));
    let l_o = Arc::clone(&live);
    let l_c = Arc::clone(&live);
    let hooks = PageFileHooks {
        fast_disk_ms: Some(60_000),
        open_files: Some(Some(524_288)),
        opened: Some(Arc::new(move |fd| {
            l_o.lock().unwrap().insert(fd);
        })),
        closed: Some(Arc::new(move |fd| {
            l_c.lock().unwrap().remove(&fd);
        })),
        ..PageFileHooks::default()
    };
    for _ in 0..64 {
        let r = file_response_with_hooks(
            &info,
            true,
            false,
            None,
            None,
            None,
            within.as_deref(),
            false,
            &store,
            &hooks,
        );
        r.body.cancel();
    }
    let next = file_response_with_hooks(
        &info,
        true,
        false,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(
        next.header("content-length"),
        Some(size.to_string().as_str())
    );
    assert_eq!(next.body.into_bytes().unwrap(), bytes);
    assert!(live.lock().unwrap().is_empty());
}

// 30. Original: "holds no more such bodies than a quarter of this process's open files (#2286)"
#[test]
fn scratch_body_limits_caps_at_quarter_of_open_files() {
    let (most, collect_past) = body_limits(Some(Some(1024)));
    assert_eq!(most, 256);
    assert_eq!(collect_past, 64);

    let (most_big, collect_big) = body_limits(Some(Some(524_288)));
    assert_eq!(most_big, 32_768);
    assert_eq!(collect_big, 256);

    let (most_none, collect_none) = body_limits(Some(None));
    assert_eq!(most_none, 256);
    assert_eq!(collect_none, 64);
}

// 31. Original: "answers a burst of ranges while many bodies are held without stopping the event loop (#2286)"
#[test]
fn scratch_answers_burst_of_ranges_cleanly() {
    let size = 4 * STREAM_CHUNK_BYTES;
    let f = ScratchFixture::new("video.mp4", "", "OUTSIDE-SECRET");
    fs::write(f.scratch.join("video.mp4"), vec![7u8; size]).unwrap();
    let (info, within) = f.locate_from_scratch();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();
    let mut held = Vec::new();
    for at in 0..64 {
        let first = (at * STREAM_CHUNK_BYTES) % (size - STREAM_CHUNK_BYTES - 1);
        let req =
            FileRequest::get().with_range(format!("bytes={first}-{}", first + STREAM_CHUNK_BYTES));
        let ans = file_response_with_hooks(
            &info,
            false,
            false,
            None,
            Some(&req),
            None,
            within.as_deref(),
            false,
            &store,
            &hooks,
        );
        assert_eq!(ans.status, 206);
        held.push(ans);
    }
    for ans in held {
        ans.body.cancel();
    }
}

// 32. Original: "names the descriptor a file thread opens in the folder in its cell, and takes back one it refuses"
#[test]
fn scratch_names_descriptor_in_cell_and_takes_back_refused() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let (info, within) = f.locate_from_scratch();
    let within_str = within.unwrap();

    let kept = Arc::new(AtomicI32::new(-1));
    let named = Arc::new(AtomicI32::new(-1));
    let k_c = Arc::clone(&kept);
    let n_c = Arc::clone(&named);
    let hooks = PageFileHooks {
        after_authorize: Some(Arc::new(move |_| {
            n_c.store(k_c.load(Ordering::SeqCst), Ordering::SeqCst);
        })),
        ..PageFileHooks::default()
    };
    let auth = open_authorized_with_hooks(
        &info.path,
        std::slice::from_ref(&within_str),
        true,
        Some(&kept),
        &hooks,
    )
    .unwrap();
    assert!(named.load(Ordering::SeqCst) >= 0);
    auth.close();

    let refused = AtomicI32::new(-1);
    let scratch_file = f.scratch.join(&f.name);
    let outside_file = f.root.join(&f.name);
    let fired = Arc::new(AtomicUsize::new(0));
    let f_c = Arc::clone(&fired);
    let hooks2 = PageFileHooks {
        after_open: Some(Arc::new(move |_| {
            if f_c.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = fs::remove_file(&scratch_file);
                let _ = symlink(&outside_file, &scratch_file);
            }
        })),
        ..PageFileHooks::default()
    };
    assert!(
        open_authorized_with_hooks(
            &info.path,
            std::slice::from_ref(&within_str),
            true,
            Some(&refused),
            &hooks2
        )
        .is_err()
    );
    assert_eq!(refused.load(Ordering::SeqCst), -1);
}

// 33. Original: "names the descriptor a file thread describes a file in the folder from in its cell, and takes it back"
#[test]
fn scratch_describe_within_names_descriptor_in_cell_and_takes_it_back() {
    let f = ScratchFixture::new("note.txt", "INSIDE", "OUTSIDE-SECRET");
    let described = Arc::new(AtomicI32::new(-1));
    let named = Arc::new(AtomicI32::new(-1));
    let d_c = Arc::clone(&described);
    let n_c = Arc::clone(&named);
    let hooks = PageFileHooks {
        after_authorize: Some(Arc::new(move |_| {
            n_c.store(d_c.load(Ordering::SeqCst), Ordering::SeqCst);
        })),
        ..PageFileHooks::default()
    };
    let (info, within) = describe_within_with_hooks(
        f.scratch.join("note.txt").to_str().unwrap(),
        f.scratch.to_str().unwrap(),
        Some(&described),
        &hooks,
    )
    .unwrap();
    assert_eq!(info.size, 6);
    assert_eq!(
        within,
        fs::canonicalize(&f.scratch).unwrap().to_string_lossy()
    );
    assert!(named.load(Ordering::SeqCst) >= 0);
    assert_eq!(described.load(Ordering::SeqCst), -1);
}

// 34. Original: "still serves the file in the folder whole, by range and to a HEAD"
#[test]
fn scratch_still_serves_file_whole_by_range_and_head() {
    let f = ScratchFixture::new("note.txt", "0123456789", "OUTSIDE-SECRET");
    let (info, within) = f.locate_from_scratch();
    let store = PageMediaStore::new();
    let hooks = PageFileHooks::default();

    let whole = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        None,
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(whole.status, 200);
    assert!(
        whole
            .header("content-type")
            .unwrap()
            .starts_with("text/plain")
    );
    assert_eq!(whole.body.into_text().unwrap(), "0123456789");

    let req = FileRequest::get().with_range("bytes=2-4");
    let range = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        Some(&req),
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(range.status, 206);
    assert_eq!(range.header("content-range"), Some("bytes 2-4/10"));
    assert_eq!(range.body.into_text().unwrap(), "234");

    let head = file_response_with_hooks(
        &info,
        false,
        false,
        None,
        Some(&FileRequest::head()),
        None,
        within.as_deref(),
        false,
        &store,
        &hooks,
    );
    assert_eq!(head.header("content-length"), Some("10"));
    assert!(matches!(head.body, ResponseBody::Empty));
}
