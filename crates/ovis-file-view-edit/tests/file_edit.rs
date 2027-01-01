//! 1:1 port of Ovis `server/file-edit.test.ts` (all tests self-contained with RAII temp dirs).

use std::fs::{self, Permissions};
use std::io::Cursor;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_file_view_edit::file_edit::{
    Access, LineEndings, MAX_EDITABLE_TEXT_BYTES, MAX_TEXT_SAVE_BODY_BYTES, TextSaveHooks,
    has_lone_utf16_surrogate, read_capped_text, read_editable_text, save_editable_text,
    save_editable_text_with_hooks, sha256_hex, text_edit_allowed,
};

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

fn write_file(folder: &Path, relative: &str, content: &[u8], mode: Option<u32>) -> String {
    let path = folder.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(&path, content).expect("write file");
    if let Some(m) = mode {
        fs::set_permissions(&path, Permissions::from_mode(m)).expect("chmod");
    }
    path.to_string_lossy().into_owned()
}

// Original: "opens a file in the pane's folder and saves it in its place, with its mode and nothing left beside it"
#[test]
fn opens_a_file_in_the_panes_folder_and_saves_it_in_its_place() {
    let tmp = TempDir::new("ovis-file-edit");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let notes = write_file(&folder, "docs/notes.md", b"# Notes\n", Some(0o640));
    let opened = read_editable_text("docs/notes.md", cwd).expect("open");
    assert_eq!(opened.path, notes);
    assert_eq!(opened.text, "# Notes\n");
    assert_eq!(opened.revision, sha256_hex(b"# Notes\n"));
    assert_eq!(opened.line_endings, LineEndings::Lf);
    assert_eq!(opened.size, 8);

    let saved = save_editable_text(&opened.path, cwd, &opened.revision, "# Notes\n\nDone.\n")
        .expect("save");
    assert_eq!(saved.path, notes);
    assert_eq!(saved.revision, sha256_hex(b"# Notes\n\nDone.\n"));
    assert_eq!(saved.size, 15);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "# Notes\n\nDone.\n");
    assert_eq!(fs::metadata(&notes).unwrap().mode() & 0o777, 0o640);
    let entries: Vec<String> = fs::read_dir(folder.join("docs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["notes.md"]);
}

// Original: "reads on a file thread, and a long name saves too"
#[test]
fn reads_on_a_file_thread_and_a_long_name_saves_too() {
    let tmp = TempDir::new("ovis-file-edit-long");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let long_rel = format!("{}.md", "n".repeat(240));
    let long = write_file(&folder, &long_rel, b"long\n", None);
    let opened = read_editable_text(&long, cwd).expect("open long");
    save_editable_text(&long, cwd, &opened.revision, "longer\n").expect("save long");
    assert_eq!(fs::read_to_string(&long).unwrap(), "longer\n");
}

// Original: "keeps a set-id bit, which a write clears"
#[test]
fn keeps_a_set_id_bit_which_a_write_clears() {
    let tmp = TempDir::new("ovis-file-edit-setid");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let tool = write_file(&folder, "tool.sh", b"#!/bin/sh\n", Some(0o2755));
    let before_mode = fs::metadata(&tool).unwrap().mode() & 0o7777;
    save_editable_text(
        &tool,
        cwd,
        &sha256_hex(b"#!/bin/sh\n"),
        "#!/bin/sh\necho hi\n",
    )
    .expect("save setid");
    assert_eq!(fs::metadata(&tool).unwrap().mode() & 0o7777, before_mode);
}

// Original: "carries the file's extended attributes and access list over to the saved file"
#[test]
fn carries_the_files_extended_attributes_and_access_list_over_to_the_saved_file() {
    let tmp = TempDir::new("ovis-file-edit-xattr");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let tagged = write_file(&folder, "tagged.md", b"tagged\n", None);
    let copied = Arc::new(AtomicU64::new(0));
    let copied_clone = Arc::clone(&copied);
    let hooks = TextSaveHooks {
        copy_attributes: Some(Arc::new(move |_from, _to, platform| {
            assert_eq!(platform, "linux");
            copied_clone.fetch_add(1, Ordering::SeqCst);
            true
        })),
        ..TextSaveHooks::default()
    };
    save_editable_text_with_hooks(
        &tagged,
        cwd,
        &sha256_hex(b"tagged\n"),
        "still tagged\n",
        &hooks,
    )
    .expect("save with attr hook");
    assert_eq!(copied.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read_to_string(&tagged).unwrap(), "still tagged\n");
}

// Original: "does not take a failed attribute read for a file without any"
#[test]
fn does_not_take_a_failed_attribute_read_for_a_file_without_any() {
    let tmp = TempDir::new("ovis-file-edit-acl-fail");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let target = write_file(&folder, "target.md", b"t\n", None);
    let hooks = TextSaveHooks {
        copy_attributes: Some(Arc::new(|_from, _to, _platform| false)),
        ..TextSaveHooks::default()
    };
    let err = save_editable_text_with_hooks(&target, cwd, &sha256_hex(b"t\n"), "x\n", &hooks)
        .expect_err("must refuse when ACL copy fails");
    assert_eq!((err.status(), err.code()), (403, "access_list"));
    assert_eq!(fs::read_to_string(&target).unwrap(), "t\n");
}

// Original: "answers a save to a file removed since it was opened with a conflict"
#[test]
fn answers_a_save_to_a_file_removed_since_it_was_opened_with_a_conflict() {
    let tmp = TempDir::new("ovis-file-edit-removed");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let gone = write_file(&folder, "removed.md", b"removed\n", None);
    fs::remove_file(&gone).unwrap();
    let err = save_editable_text(&gone, cwd, &sha256_hex(b"removed\n"), "x\n")
        .expect_err("must conflict");
    assert_eq!((err.status(), err.code()), (409, "stale_revision"));
}

// Original: "gives a CRLF file back with LF and saves it with CRLF again, its BOM kept"
#[test]
fn gives_a_crlf_file_back_with_lf_and_saves_it_with_crlf_again_its_bom_kept() {
    let tmp = TempDir::new("ovis-file-edit-crlf");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let crlf = write_file(
        &folder,
        "windows.txt",
        "\u{FEFF}one\r\ntwo\r\n".as_bytes(),
        None,
    );
    let body = read_editable_text(&crlf, cwd).expect("open crlf");
    assert_eq!(body.text, "\u{FEFF}one\ntwo\n");
    assert_eq!(body.line_endings, LineEndings::Crlf);
    save_editable_text(&crlf, cwd, &body.revision, "\u{FEFF}one\ntwo\nthree\n").expect("save crlf");
    assert_eq!(
        fs::read_to_string(&crlf).unwrap(),
        "\u{FEFF}one\r\ntwo\r\nthree\r\n"
    );
}

// Original: "refuses a save to a file that changed since it was opened, and writes nothing"
#[test]
fn refuses_a_save_to_a_file_that_changed_since_it_was_opened_and_writes_nothing() {
    let tmp = TempDir::new("ovis-file-edit-stale");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let config = write_file(&folder, "config.json", b"{\"a\": 1}\n", None);
    let body = read_editable_text(&config, cwd).expect("open");
    fs::write(&config, b"{\"a\": 2}\n").unwrap();
    let err = save_editable_text(&config, cwd, &body.revision, "{\"a\": 3}\n")
        .expect_err("stale revision");
    assert_eq!((err.status(), err.code()), (409, "stale_revision"));
    assert_eq!(err.revision(), Some(sha256_hex(b"{\"a\": 2}\n").as_str()));
    assert_eq!(fs::read_to_string(&config).unwrap(), "{\"a\": 2}\n");
}

// Original: "refuses a file another program changes between the checks, and leaves that program's text"
#[test]
fn refuses_a_file_another_program_changes_between_the_checks() {
    let tmp = TempDir::new("ovis-file-edit-race");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let plan = write_file(&folder, "plan.md", b"v1\n", None);
    let plan_clone = plan.clone();
    let hooks = TextSaveHooks {
        before_rename: Some(Arc::new(move || {
            fs::write(&plan_clone, b"agent's v2\n").unwrap();
        })),
        ..TextSaveHooks::default()
    };
    let err = save_editable_text_with_hooks(&plan, cwd, &sha256_hex(b"v1\n"), "mine\n", &hooks)
        .expect_err("race conflict");
    assert_eq!((err.status(), err.code()), (409, "stale_revision"));
    assert_eq!(fs::read_to_string(&plan).unwrap(), "agent's v2\n");
    let leftovers: Vec<String> = fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".ovis-"))
        .collect();
    assert!(leftovers.is_empty());
}

// Original: "refuses every file that is not under the pane's folder, however it is named"
#[test]
fn refuses_every_file_that_is_not_under_the_panes_folder() {
    let tmp = TempDir::new("ovis-file-edit-outside");
    let folder = tmp.join("project");
    let outside = tmp.join("outside");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(outside.join("docs")).unwrap();
    let cwd = folder.to_str().unwrap();

    let secret = outside.join("secret.txt");
    fs::write(&secret, b"secret\n").unwrap();
    let outside_doc = outside.join("docs/x.md");
    fs::write(&outside_doc, b"x\n").unwrap();
    symlink(&secret, folder.join("link.txt")).unwrap();
    symlink(outside.join("docs"), folder.join("linked-docs")).unwrap();
    write_file(&folder, ".git/config", b"[core]\n", None);

    let secret_str = secret.to_string_lossy().into_owned();
    let git_cfg_abs = folder.join(".git/config").to_string_lossy().into_owned();

    for path in [
        "../outside/secret.txt",
        secret_str.as_str(),
        "link.txt",
        "linked-docs/x.md",
        ".git/config",
        git_cfg_abs.as_str(),
    ] {
        let e1 = read_editable_text(path, cwd).expect_err(path);
        assert_eq!(
            (e1.status(), e1.code()),
            (403, "outside_pane"),
            "open {path}"
        );
        let e2 =
            save_editable_text(path, cwd, &sha256_hex(b"secret\n"), "pwned\n").expect_err(path);
        assert_eq!(
            (e2.status(), e2.code()),
            (403, "outside_pane"),
            "save {path}"
        );
    }
    assert_eq!(fs::read_to_string(&secret).unwrap(), "secret\n");
    assert_eq!(fs::read_to_string(&outside_doc).unwrap(), "x\n");

    // A pane at a filesystem's root opens nothing for editing
    let e_root = read_editable_text(&secret_str[1..], "/").expect_err("root pane");
    assert_eq!((e_root.status(), e_root.code()), (403, "outside_pane"));

    let e_missing = read_editable_text("missing.md", cwd).expect_err("missing");
    assert_eq!((e_missing.status(), e_missing.code()), (404, "not_found"));
}

// Original: "sends the save nowhere else when a folder on the way is swapped for a link to another folder"
#[test]
fn sends_the_save_nowhere_else_when_a_folder_on_the_way_is_swapped() {
    let tmp = TempDir::new("ovis-file-edit-swap");
    let folder = tmp.join("project");
    let outside = tmp.join("outside");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let cwd = folder.to_str().unwrap();

    let note = write_file(&folder, "swap/note.md", b"before\n", None);
    let outside_note = outside.join("note.md");
    fs::write(&outside_note, b"outside\n").unwrap();

    let f_swap = folder.join("swap");
    let f_swap_moved = folder.join("swap-moved");
    let out_clone = outside.clone();
    let hooks = TextSaveHooks {
        before_rename: Some(Arc::new(move || {
            fs::rename(&f_swap, &f_swap_moved).unwrap();
            symlink(&out_clone, &f_swap).unwrap();
        })),
        ..TextSaveHooks::default()
    };
    save_editable_text_with_hooks(&note, cwd, &sha256_hex(b"before\n"), "after\n", &hooks)
        .expect("rename through opened folder fd succeeds inside pane");
    assert_eq!(
        fs::read_to_string(folder.join("swap-moved/note.md")).unwrap(),
        "after\n"
    );
    assert_eq!(fs::read_to_string(&outside_note).unwrap(), "outside\n");

    // Folder moved out of the pane's folder meanwhile is not written in at all
    let kept = write_file(&folder, "away/kept.md", b"kept\n", None);
    let f_away = folder.join("away");
    let out_away = outside.join("away");
    let hooks2 = TextSaveHooks {
        before_rename: Some(Arc::new(move || {
            fs::rename(&f_away, &out_away).unwrap();
        })),
        ..TextSaveHooks::default()
    };
    let err = save_editable_text_with_hooks(&kept, cwd, &sha256_hex(b"kept\n"), "after\n", &hooks2)
        .expect_err("moved out of pane");
    assert_eq!((err.status(), err.code()), (409, "stale_revision"));
    assert_eq!(
        fs::read_to_string(outside.join("away/kept.md")).unwrap(),
        "kept\n"
    );
    let entries: Vec<String> = fs::read_dir(outside.join("away"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["kept.md"]);

    // Folder removed before rename
    let gone = write_file(&folder, "gone/note.md", b"gone\n", None);
    let f_gone = folder.join("gone");
    let hooks3 = TextSaveHooks {
        before_rename: Some(Arc::new(move || {
            fs::remove_dir_all(&f_gone).unwrap();
        })),
        ..TextSaveHooks::default()
    };
    let err3 =
        save_editable_text_with_hooks(&gone, cwd, &sha256_hex(b"gone\n"), "after\n", &hooks3)
            .expect_err("deleted folder");
    assert_eq!((err3.status(), err3.code()), (409, "stale_revision"));
}

// Original: "refuses a binary, non-UTF-8, mixed-endings or oversized file, and a read-only or hard-linked one"
#[test]
fn refuses_binary_non_utf8_mixed_endings_oversized_readonly_or_hardlinked() {
    let tmp = TempDir::new("ovis-file-edit-refuse");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let mut late = vec![0x61u8; 9000];
    late[8999] = 0;
    let e = read_editable_text(&write_file(&folder, "late-nul.log", &late, None), cwd).unwrap_err();
    assert_eq!((e.status(), e.code()), (415, "not_text"));

    let e = read_editable_text(
        &write_file(&folder, "latin1.txt", &[0x63, 0x61, 0x66, 0xe9], None),
        cwd,
    )
    .unwrap_err();
    assert_eq!((e.status(), e.code()), (415, "not_text"));

    let e =
        read_editable_text(&write_file(&folder, "mixed.txt", b"a\r\nb\n", None), cwd).unwrap_err();
    assert_eq!((e.status(), e.code()), (415, "mixed_line_endings"));

    let e =
        read_editable_text(&write_file(&folder, "lone-cr.txt", b"a\rb", None), cwd).unwrap_err();
    assert_eq!((e.status(), e.code()), (415, "mixed_line_endings"));

    let big = vec![b'a'; MAX_EDITABLE_TEXT_BYTES + 1];
    let e = read_editable_text(&write_file(&folder, "big.txt", &big, None), cwd).unwrap_err();
    assert_eq!((e.status(), e.code()), (413, "too_large"));

    let exact_bytes = vec![b'a'; MAX_EDITABLE_TEXT_BYTES];
    let exact = write_file(&folder, "exact.txt", &exact_bytes, None);
    let over_text = "b".repeat(MAX_EDITABLE_TEXT_BYTES + 1);
    let e = save_editable_text(&exact, cwd, &sha256_hex(&exact_bytes), &over_text).unwrap_err();
    assert_eq!((e.status(), e.code()), (413, "too_large"));

    let locked = write_file(&folder, "locked.md", b"locked\n", Some(0o444));
    let e = save_editable_text(&locked, cwd, &sha256_hex(b"locked\n"), "x\n").unwrap_err();
    assert_eq!((e.status(), e.code()), (403, "not_writable"));

    let linked = write_file(&folder, "linked.md", b"linked\n", None);
    fs::hard_link(&linked, folder.join("other-name.md")).unwrap();
    let e = save_editable_text(&linked, cwd, &sha256_hex(b"linked\n"), "x\n").unwrap_err();
    assert_eq!((e.status(), e.code()), (403, "linked_file"));
    assert_eq!(
        fs::read_to_string(folder.join("other-name.md")).unwrap(),
        "linked\n"
    );
}

// Original: "takes only a JSON body from this app, within its limits"
#[test]
fn takes_only_valid_text_revision_and_capped_body_within_limits() {
    let tmp = TempDir::new("ovis-file-edit-body");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let plain = write_file(&folder, "plain.md", b"plain\n", None);
    let e = save_editable_text(&plain, cwd, &sha256_hex(b"plain\n"), "x\r\n").unwrap_err();
    assert_eq!((e.status(), e.code()), (400, "invalid_text"));

    assert!(has_lone_utf16_surrogate(&[0xD800]));
    assert!(!has_lone_utf16_surrogate(&[0xD83D, 0xDE00]));

    let e = save_editable_text(&plain, cwd, "not-a-hash", "x\n").unwrap_err();
    assert_eq!((e.status(), e.code()), (400, "invalid_revision"));

    let e = save_editable_text("   ", cwd, &sha256_hex(b"plain\n"), "x\n").unwrap_err();
    assert_eq!((e.status(), e.code()), (400, "missing_path"));

    let mut huge = Cursor::new(vec![b'a'; MAX_TEXT_SAVE_BODY_BYTES + 2]);
    let e = read_capped_text(&mut huge, None, MAX_TEXT_SAVE_BODY_BYTES).unwrap_err();
    assert_eq!((e.status(), e.code()), (413, "too_large"));

    let mut small = Cursor::new(b"ok".to_vec());
    let e = read_capped_text(
        &mut small,
        Some((MAX_TEXT_SAVE_BODY_BYTES + 1) as u64),
        MAX_TEXT_SAVE_BODY_BYTES,
    )
    .unwrap_err();
    assert_eq!((e.status(), e.code()), (413, "too_large"));

    assert_eq!(fs::read_to_string(&plain).unwrap(), "plain\n");
    let _ = tmp.str_path();
}

// Original: "saves nothing on a platform that cannot prove where the file lies"
#[test]
fn saves_nothing_on_a_platform_that_cannot_prove_where_the_file_lies() {
    let tmp = TempDir::new("ovis-file-edit-win32");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();

    let note = write_file(&folder, "win.md", b"win\n", None);
    let hooks = TextSaveHooks {
        platform: Some("win32".to_owned()),
        ..TextSaveHooks::default()
    };
    let err = save_editable_text_with_hooks(&note, cwd, &sha256_hex(b"win\n"), "x\n", &hooks)
        .expect_err("win32 unsupported");
    assert_eq!((err.status(), err.code()), (501, "unsupported_platform"));
    assert_eq!(fs::read_to_string(&note).unwrap(), "win\n");
}

// Original: "who may edit a file" (all 11 cases)
#[test]
fn who_may_edit_a_file_all_cases() {
    let full = |via: &str, role: &str| Access::Full {
        via: via.to_owned(),
        role: role.to_owned(),
    };
    let none = Access::None {
        reason: "token_required".to_owned(),
    };
    let cases = [
        (
            "a paired driving device",
            full("device", "drive"),
            false,
            false,
            true,
        ),
        (
            "the access token",
            full("token", "drive"),
            false,
            false,
            true,
        ),
        (
            "this PC's own browser",
            full("local", "drive"),
            false,
            false,
            true,
        ),
        (
            "a driving phone over the relay",
            full("relay", "drive"),
            false,
            false,
            true,
        ),
        (
            "a driving device, for another PC",
            full("device", "drive"),
            false,
            true,
            true,
        ),
        (
            "a watching device",
            full("device", "watch"),
            false,
            false,
            false,
        ),
        (
            "a Portal visitor given drive",
            full("portal", "drive"),
            false,
            false,
            false,
        ),
        (
            "an open LAN window",
            full("open", "drive"),
            false,
            false,
            false,
        ),
        (
            "the connection server's bridge token",
            none.clone(),
            true,
            false,
            true,
        ),
        (
            "the bridge token, for a PC behind this one",
            none.clone(),
            true,
            true,
            false,
        ),
        ("nobody", none, false, false, false),
    ];
    for (label, access, bridge, proxied, expected) in cases {
        assert_eq!(
            text_edit_allowed(&access, bridge, proxied),
            expected,
            "case: {label}"
        );
    }
}

// Original: "is for a driving device only, over the relay and on the LAN too"
#[test]
fn is_for_a_driving_device_only_over_relay_and_on_lan() {
    let tmp = TempDir::new("ovis-file-edit-role");
    let folder = tmp.join("project");
    fs::create_dir_all(&folder).unwrap();
    let cwd = folder.to_str().unwrap();
    let note = write_file(&folder, "note.md", b"before\n", None);
    let rev = sha256_hex(b"before\n");

    let driving_lan = Access::Full {
        via: "device".to_owned(),
        role: "drive".to_owned(),
    };
    let driving_relay = Access::Full {
        via: "relay".to_owned(),
        role: "drive".to_owned(),
    };
    let watching = Access::Full {
        via: "device".to_owned(),
        role: "watch".to_owned(),
    };
    let portal = Access::Full {
        via: "portal".to_owned(),
        role: "drive".to_owned(),
    };

    assert!(text_edit_allowed(&driving_lan, false, false));
    assert!(text_edit_allowed(&driving_relay, false, false));
    assert!(!text_edit_allowed(&watching, false, false));
    assert!(!text_edit_allowed(&portal, false, false));

    let saved = save_editable_text(&note, cwd, &rev, "after\n").unwrap();
    assert_eq!(saved.revision, sha256_hex(b"after\n"));
    assert_eq!(fs::read_to_string(&note).unwrap(), "after\n");
}
