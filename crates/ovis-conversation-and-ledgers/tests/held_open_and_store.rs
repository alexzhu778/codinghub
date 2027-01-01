use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use ovis_conversation_and_ledgers::held_open::{
    Held, HeldKind, WindowsPathParts, entry_name, held_open_platform, open_held_directory,
    windows_path_parts,
};
use ovis_conversation_and_ledgers::transcript_store::{
    authorized_transcript, flag_values, is_path_inside, lru_set, parse_proc_stat_fields,
    read_proc_stat_fields, read_proc_stat_fields_from, transcript_in_store, unwritten_session,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ======================= held_open tests (6 tests) =======================

#[test]
fn held_open_platform_matches_exact_supported_set() {
    assert!(held_open_platform("linux"));
    assert!(held_open_platform("darwin"));
    assert!(held_open_platform("win32"));
    assert!(!held_open_platform("freebsd"));
    assert!(!held_open_platform("sunos"));
    assert!(!held_open_platform(""));
    assert!(!held_open_platform("LINUX"));
}

#[test]
fn held_open_entry_name_rejects_traversal_separators_and_win32_streams() {
    assert_eq!(entry_name("blob.bin", "linux").ok(), Some("blob.bin"));
    assert_eq!(entry_name("a:b", "linux").ok(), Some("a:b"));
    assert_eq!(entry_name("a\\b", "linux").ok(), Some("a\\b"));
    assert!(entry_name("", "linux").is_err());
    assert!(entry_name(".", "linux").is_err());
    assert!(entry_name("..", "linux").is_err());
    assert!(entry_name("a/b", "linux").is_err());
    assert!(entry_name("a\0b", "linux").is_err());

    assert_eq!(entry_name("blob.bin", "win32").ok(), Some("blob.bin"));
    assert!(entry_name("a:stream", "win32").is_err());
    assert!(entry_name("a\\b", "win32").is_err());
    assert!(entry_name("a/b", "win32").is_err());
    assert!(entry_name("..", "win32").is_err());
}

#[test]
fn held_open_windows_path_parts_parses_drive_unc_and_extended_prefixes() {
    assert_eq!(
        windows_path_parts("C:\\Users\\dev\\file.txt"),
        Some(WindowsPathParts {
            root: "C:\\".into(),
            names: vec!["Users".into(), "dev".into(), "file.txt".into()],
        })
    );
    assert_eq!(
        windows_path_parts("\\\\?\\D:\\a\\\\b\\"),
        Some(WindowsPathParts {
            root: "D:\\".into(),
            names: vec!["a".into(), "b".into()],
        })
    );
    assert_eq!(
        windows_path_parts("\\\\?\\UNC\\srv\\share\\dir\\x"),
        Some(WindowsPathParts {
            root: "\\\\srv\\share\\".into(),
            names: vec!["dir".into(), "x".into()],
        })
    );
    assert_eq!(
        windows_path_parts("\\\\srv\\share"),
        Some(WindowsPathParts {
            root: "\\\\srv\\share\\".into(),
            names: vec![],
        })
    );
    // Rejected forms: relative, forward slash, NUL, device namespace \\.\, dot server
    assert_eq!(windows_path_parts("C:/Users/dev"), None);
    assert_eq!(windows_path_parts("relative\\path"), None);
    assert_eq!(windows_path_parts("\\\\.\\PhysicalDrive0"), None);
    assert_eq!(windows_path_parts("\\\\.server\\share"), None);
    assert_eq!(windows_path_parts("C:\\a\0b"), None);
}

#[test]
fn held_open_directory_reads_entries_and_reports_identity_and_path() {
    let root = make_temp_dir("held-open-dir-");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    fs::write(sub.join("data.txt"), b"hello world").expect("write");

    let held_root = open_held_directory(&root).expect("open root");
    assert!(held_root.is_at(&root));
    assert!(!held_root.is_at(&sub));
    let root_stat = held_root.stat().expect("stat root");
    assert!(!root_stat.file);
    assert!(root_stat.identity.contains(':'));

    let held_sub = held_root
        .open("sub", HeldKind::Directory)
        .expect("open sub");
    assert!(held_sub.is_at(&sub));

    let held_file = held_sub
        .open("data.txt", HeldKind::File)
        .expect("open file");
    let file_stat = held_file.stat().expect("stat file");
    assert!(file_stat.file);
    assert_eq!(file_stat.size, 11);

    let mut buf = [0u8; 5];
    let n = held_file.read_at(&mut buf, 6).expect("read_at");
    assert_eq!(n, 5);
    assert_eq!(&buf, b"world");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn held_open_refuses_symlinks_at_root_and_entries() {
    let root = make_temp_dir("held-open-sym-");
    let real_dir = root.join("real");
    fs::create_dir_all(&real_dir).expect("mkdir");
    let target = root.join("secret.txt");
    fs::write(&target, b"secret").expect("write");
    std::os::unix::fs::symlink(&target, real_dir.join("link.txt")).expect("symlink file");
    std::os::unix::fs::symlink(&real_dir, root.join("dirlink")).expect("symlink dir");

    assert!(open_held_directory(&root.join("dirlink")).is_err());

    let held = open_held_directory(&real_dir).expect("open real");
    assert!(held.open("link.txt", HeldKind::File).is_err());
    assert!(held.open("../secret.txt", HeldKind::File).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn held_open_tracks_directory_rename_via_is_at() {
    let root = make_temp_dir("held-open-rename-");
    let dir_a = root.join("a");
    let dir_b = root.join("b");
    fs::create_dir_all(&dir_a).expect("mkdir a");
    fs::write(dir_a.join("f.txt"), b"abc").expect("write");

    let held = open_held_directory(&dir_a).expect("open a");
    assert!(held.is_at(&dir_a));

    fs::rename(&dir_a, &dir_b).expect("rename a -> b");
    assert!(!held.is_at(&dir_a));
    assert!(held.is_at(&dir_b));

    let _ = fs::remove_dir_all(&root);
}

// ======================= transcript_store tests (6 tests) =======================

#[test]
fn is_path_inside_handles_equal_nested_sibling_and_traversal_boundaries() {
    let root = Path::new("/var/sessions");
    assert!(is_path_inside(
        root,
        Path::new("/var/sessions/a.jsonl"),
        false
    ));
    assert!(is_path_inside(
        root,
        Path::new("/var/sessions/sub/a.jsonl"),
        false
    ));
    assert!(!is_path_inside(root, Path::new("/var/sessions"), false));
    assert!(is_path_inside(root, Path::new("/var/sessions"), true));
    assert!(!is_path_inside(
        root,
        Path::new("/var/sessions2/a.jsonl"),
        false
    ));
    assert!(!is_path_inside(
        root,
        Path::new("/var/sessions/../other/a.jsonl"),
        false
    ));
    assert!(!is_path_inside(root, Path::new("/var"), false));
    assert!(is_path_inside(
        root,
        Path::new("/var/sessions/sub/../a.jsonl"),
        false
    ));
}

#[test]
fn parse_and_read_proc_stat_fields_handles_parentheses_in_comm() {
    // comm containing spaces and closing parens: rfind(") ") must match the last one
    let sample = "1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304";
    let fields = parse_proc_stat_fields(sample).expect("parse");
    assert_eq!(fields[0], "S");
    assert_eq!(fields[1], "1");
    assert_eq!(fields.len(), 7);
    assert!(parse_proc_stat_fields("malformed without close").is_none());

    let root = make_temp_dir("proc-stat-");
    fs::create_dir_all(root.join("42")).expect("mkdir");
    fs::write(root.join("42/stat"), sample).expect("write");
    assert_eq!(read_proc_stat_fields_from(&root, 42), Some(fields));
    assert_eq!(read_proc_stat_fields_from(&root, 999_999), None);
    // Live self pid on Linux should be readable
    assert!(read_proc_stat_fields(std::process::id()).is_some());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn lru_set_refreshes_key_and_evicts_oldest_past_max() {
    let mut map: IndexMap<String, i32> = IndexMap::new();
    lru_set(&mut map, "a".into(), 1, 2);
    lru_set(&mut map, "b".into(), 2, 2);
    // Refresh "a" so "b" becomes oldest
    lru_set(&mut map, "a".into(), 10, 2);
    lru_set(&mut map, "c".into(), 3, 2);
    assert_eq!(map.len(), 2);
    assert!(!map.contains_key("b"));
    assert_eq!(map.get("a"), Some(&10));
    assert_eq!(map.get("c"), Some(&3));
}

#[test]
fn flag_values_parses_split_equals_missing_tail_and_stops_at_double_dash() {
    let argv: Vec<String> = [
        "--port", // index 0 (argv[0]) must be skipped!
        "--port",
        "8080",
        "--port=9090",
        "--other",
        "x",
        "--",
        "--port",
        "7777",
        "--port=6666",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(flag_values(&argv, "--port"), vec!["8080", "9090"]);

    // Trailing flag with no following value pushes empty string
    let trailing: Vec<String> = ["bin", "--flag"].into_iter().map(String::from).collect();
    assert_eq!(flag_values(&trailing, "--flag"), vec![""]);
}

#[test]
fn authorized_transcript_and_transcript_in_store_enforce_store_jsonl_and_regular_file() {
    let root = make_temp_dir("transcript-store-");
    let store = root.join("store");
    let outside = root.join("outside");
    fs::create_dir_all(&store).expect("mkdir store");
    fs::create_dir_all(&outside).expect("mkdir outside");

    let valid = store.join("s1.jsonl");
    fs::write(&valid, "{}\n").expect("write");
    let auth = authorized_transcript(&valid, &store).expect("authorized");
    assert_eq!(auth.path, fs::canonicalize(&valid).expect("canon"));
    assert_eq!(auth.root, fs::canonicalize(&store).expect("canon"));
    assert!(auth.identity.contains(':'));
    assert_eq!(transcript_in_store(&valid, &store), Some(auth.path));

    // Non-.jsonl rejected
    let txt = store.join("s1.txt");
    fs::write(&txt, "hi").expect("write");
    assert!(authorized_transcript(&txt, &store).is_none());

    // Directory named .jsonl rejected
    let dir_jsonl = store.join("dir.jsonl");
    fs::create_dir_all(&dir_jsonl).expect("mkdir");
    assert!(authorized_transcript(&dir_jsonl, &store).is_none());

    // Symlink escaping store rejected
    let escaped = outside.join("secret.jsonl");
    fs::write(&escaped, "{}\n").expect("write");
    let link_out = store.join("escape.jsonl");
    std::os::unix::fs::symlink(&escaped, &link_out).expect("symlink");
    assert!(authorized_transcript(&link_out, &store).is_none());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unwritten_session_accepts_absent_nested_jsonl_and_rejects_existing_or_dangling_links() {
    let root = make_temp_dir("unwritten-session-");
    let store = root.join("store");
    fs::create_dir_all(&store).expect("mkdir store");
    let canon_store = fs::canonicalize(&store).expect("canon");

    // Absent file directly inside store
    let direct = store.join("abc-123.jsonl");
    let u1 = unwritten_session(&direct, &store).expect("direct unwritten");
    assert_eq!(u1.id, "abc-123");
    assert_eq!(u1.path, canon_store.join("abc-123.jsonl"));

    // Absent file inside not-yet-created subdirectories of store
    let nested = store.join("2026/12/session-9.jsonl");
    let u2 = unwritten_session(&nested, &store).expect("nested unwritten");
    assert_eq!(u2.id, "session-9");
    assert_eq!(u2.path, canon_store.join("2026/12/session-9.jsonl"));

    // Existing file returns None
    fs::write(&direct, "").expect("write");
    assert!(unwritten_session(&direct, &store).is_none());

    // Relative path or non-.jsonl returns None
    assert!(unwritten_session(Path::new("rel.jsonl"), &store).is_none());
    assert!(unwritten_session(&store.join("a.txt"), &store).is_none());

    // Dangling symlink at target or ancestor directory returns None
    let dangling_file = store.join("dangling.jsonl");
    std::os::unix::fs::symlink(root.join("nope.jsonl"), &dangling_file).expect("symlink");
    assert!(unwritten_session(&dangling_file, &store).is_none());

    let dangling_dir = store.join("dangling_dir");
    std::os::unix::fs::symlink(root.join("missing_dir"), &dangling_dir).expect("symlink");
    assert!(unwritten_session(&dangling_dir.join("s.jsonl"), &store).is_none());

    // Outside store returns None
    assert!(unwritten_session(&root.join("other/s.jsonl"), &store).is_none());

    let _ = fs::remove_dir_all(&root);
}
