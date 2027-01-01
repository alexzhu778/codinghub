//! 1:1 port of `work/ovis/server/claude-settings-file.test.ts`.
//! All filesystem tests run strictly inside `tempfile::tempdir()`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

use ovis_config_readers::{
    DefaultFsOps, SettingsFsOps, agent_start_args, agent_start_args_with_ops, claude_settings_dir,
    settings_file, settings_file_args, settings_file_with_ops, sha256_hex,
};

const ULTRACODE: &str = r#"{"ultracode":true}"#;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_string()).collect()
}

fn temp_root() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("tempdir");
    // Canonicalize root so macOS /var symlink does not trigger RedirectedDirectory.
    let root = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
    (dir, root)
}

fn sorted_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

// Original: settingsFileArgs > swaps an inline JSON --settings for a file's path in both spellings
#[test]
fn settings_file_args_swaps_inline_json_in_both_spellings() {
    let mut written = Vec::new();
    let mut write = |json: &str| {
        written.push(json.to_string());
        format!("C:\\settings\\{}.json", written.len())
    };
    assert_eq!(
        settings_file_args(
            &s(&["--effort", "high", "--settings", ULTRACODE]),
            &mut write
        ),
        s(&["--effort", "high", "--settings", "C:\\settings\\1.json"])
    );
    assert_eq!(
        settings_file_args(&s(&[&format!("--settings={ULTRACODE}")]), &mut write),
        s(&["--settings=C:\\settings\\2.json"])
    );
    assert_eq!(written, s(&[ULTRACODE, ULTRACODE]));
}

// Original: settingsFileArgs > reads JSON as Claude Code does, trimmed, and writes the text as it was given
#[test]
fn settings_file_args_reads_trimmed_json_and_writes_original_text() {
    let mut written = Vec::new();
    let mut write = |json: &str| {
        written.push(json.to_string());
        format!("C:\\settings\\{}.json", written.len())
    };
    let padded = format!(" {ULTRACODE}\t");
    assert_eq!(
        settings_file_args(&s(&["--settings", &padded]), &mut write),
        s(&["--settings", "C:\\settings\\1.json"])
    );
    assert_eq!(written, vec![padded]);
}

// Original: settingsFileArgs > leaves a settings file's path, every other flag and a --settings with no value alone
#[test]
fn settings_file_args_leaves_file_paths_other_flags_and_trailing_flag_alone() {
    let mut written = Vec::new();
    let mut write = |json: &str| {
        written.push(json.to_string());
        format!("C:\\settings\\{}.json", written.len())
    };
    let args = s(&[
        "--permission-mode",
        "plan",
        "--model",
        "opus[1m]",
        "--settings",
        "C:\\Users\\a b\\settings.json",
        "--settings=/home/a/settings.json",
        ULTRACODE,
        "--settings",
    ]);
    assert_eq!(settings_file_args(&args, &mut write), args);
    assert!(written.is_empty());
}

// Original: settingsFileArgs > reads nothing after a bare -- as a flag, and takes a -- right after --settings for its value
#[test]
fn settings_file_args_stops_at_bare_double_dash_and_takes_double_dash_as_settings_value() {
    let mut written = Vec::new();
    let mut write = |json: &str| {
        written.push(json.to_string());
        format!("C:\\settings\\{}.json", written.len())
    };
    assert_eq!(
        settings_file_args(&s(&["--", "--settings", ULTRACODE]), &mut write),
        s(&["--", "--settings", ULTRACODE])
    );
    assert_eq!(
        settings_file_args(
            &s(&["--settings", "--", "--settings", ULTRACODE]),
            &mut write
        ),
        s(&["--settings", "--", "--settings", "C:\\settings\\1.json"])
    );
    assert_eq!(written, s(&[ULTRACODE]));
}

// Original: claudeSettingsDir > is a folder of this Windows user's %LOCALAPPDATA%, not of a %TEMP% other accounts may share
#[test]
fn claude_settings_dir_uses_localappdata_not_temp() {
    let home = r"C:\Users\a b";
    let local = format!(r"{home}\AppData\Local");
    let env = HashMap::from([
        ("LOCALAPPDATA".to_string(), local.clone()),
        ("TEMP".to_string(), r"C:\Temp".to_string()),
        ("TMP".to_string(), r"C:\Temp".to_string()),
    ]);
    assert_eq!(
        claude_settings_dir(&env, home),
        Path::new(&local)
            .join("ovis")
            .join("claude settings")
            .to_string_lossy()
    );
    for env in [
        HashMap::new(),
        HashMap::from([("LOCALAPPDATA".to_string(), String::new())]),
    ] {
        assert_eq!(
            claude_settings_dir(&env, home),
            Path::new(home)
                .join("AppData")
                .join("Local")
                .join("ovis")
                .join("claude settings")
                .to_string_lossy()
        );
    }
}

// Original: claudeSettingsDir > gives a path herdr-core's PowerShell start takes from a profile folder cmd would read part of (#3084)
#[test]
fn claude_settings_dir_contains_space_for_powershell_cmd_quoting() {
    let env = HashMap::from([(
        "LOCALAPPDATA".to_string(),
        r"C:\Users\R&D\AppData\Local".to_string(),
    )]);
    let dir = claude_settings_dir(&env, r"C:\Users\R&D");
    let path = Path::new(&dir)
        .join(format!("{}.json", "0".repeat(64)))
        .to_string_lossy()
        .into_owned();
    // Matches shell-agent.ts cmdQuotedText: contains a space so PowerShell quotes it for .cmd,
    // and contains none of `%`, `^`, `"`, `!`.
    assert!(path.contains(' '));
    assert!(!path.chars().any(|c| matches!(c, '%' | '^' | '"' | '!')));
    assert!(!path.ends_with('\\'));
}

// Original: settingsFile > names a file by its text and writes the same text once
#[test]
fn settings_file_names_by_hash_and_writes_once() {
    let (_guard, root) = temp_root();
    let dir = root.join("claude-settings");
    let path = settings_file(ULTRACODE, &dir, ".json").expect("write");
    assert_eq!(path.parent(), Some(dir.as_path()));
    assert_eq!(fs::read_to_string(&path).expect("read"), ULTRACODE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    #[cfg(unix)]
    let first_ino = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&path).expect("meta").ino()
    };
    assert_eq!(
        settings_file(ULTRACODE, &dir, ".json").expect("reuse"),
        path
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&path).expect("meta").ino(), first_ino);
    }
    let other = settings_file(r#"{"ultracode":false}"#, &dir, ".json").expect("other");
    assert_ne!(other, path);
    assert_eq!(
        fs::read_to_string(&other).expect("read other"),
        r#"{"ultracode":false}"#
    );
    let mut expected = vec![
        path.file_name().unwrap().to_string_lossy().into_owned(),
        other.file_name().unwrap().to_string_lossy().into_owned(),
    ];
    expected.sort();
    assert_eq!(sorted_entries(&dir), expected);
}

struct RefuseRenamesOps {
    rename_calls: AtomicUsize,
    remove_calls: AtomicUsize,
    fail_remove: bool,
    meanwhile: Box<dyn Fn(&Path) + Send + Sync>,
}

impl SettingsFsOps for RefuseRenamesOps {
    fn rename(&self, _from: &Path, to: &Path) -> io::Result<()> {
        self.rename_calls.fetch_add(1, Ordering::SeqCst);
        (self.meanwhile)(to);
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "EPERM: operation not permitted, rename",
        ))
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.remove_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_remove {
            Err(io::Error::other("EBUSY: resource busy or locked, rm"))
        } else {
            fs::remove_file(path)
        }
    }
}

// Original: settingsFile > makes the file and finds it again with no rename, which Windows can refuse for a moment
#[test]
fn settings_file_creates_and_reuses_without_rename() {
    let (_guard, root) = temp_root();
    let ops = RefuseRenamesOps {
        rename_calls: AtomicUsize::new(0),
        remove_calls: AtomicUsize::new(0),
        fail_remove: false,
        meanwhile: Box::new(|_| {}),
    };
    let path = settings_file_with_ops(ULTRACODE, &root, ".json", &ops).expect("create");
    assert_eq!(fs::read_to_string(&path).expect("read"), ULTRACODE);
    assert_eq!(
        settings_file_with_ops(ULTRACODE, &root, ".json", &ops).expect("reuse"),
        path
    );
    assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 0);

    fs::write(&path, r#"{"ultracode":"#).expect("corrupt");
    let err = settings_file_with_ops(ULTRACODE, &root, ".json", &ops).unwrap_err();
    assert!(err.to_string().contains("EPERM"));
    assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        sorted_entries(&root),
        vec![path.file_name().unwrap().to_string_lossy().into_owned()]
    );
}

// Original: settingsFile > takes the file another launch put in place when Windows refuses the rename over it
#[test]
fn settings_file_accepts_concurrent_launch_when_rename_refused() {
    let (_guard, root) = temp_root();
    let path = settings_file(ULTRACODE, &root, ".json").expect("create");
    fs::write(&path, r#"{"ultracode":"#).expect("corrupt");

    let ops = RefuseRenamesOps {
        rename_calls: AtomicUsize::new(0),
        remove_calls: AtomicUsize::new(0),
        fail_remove: false,
        meanwhile: Box::new(|target| {
            fs::write(target, ULTRACODE).expect("another launch writes");
        }),
    };
    assert_eq!(
        settings_file_with_ops(ULTRACODE, &root, ".json", &ops).expect("accept concurrent"),
        path
    );
    assert_eq!(ops.rename_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read_to_string(&path).expect("read"), ULTRACODE);
    assert_eq!(
        sorted_entries(&root),
        vec![path.file_name().unwrap().to_string_lossy().into_owned()]
    );
}

// Original: settingsFile > still checks the file, and tells the rename's error, when the temporary file cannot be removed either
#[test]
fn settings_file_reports_rename_error_even_when_temp_remove_fails() {
    let (_guard, root) = temp_root();
    let path = settings_file(ULTRACODE, &root, ".json").expect("create");
    let concurrent = Arc::new(AtomicBool::new(true));
    let concurrent_clone = Arc::clone(&concurrent);

    let ops = RefuseRenamesOps {
        rename_calls: AtomicUsize::new(0),
        remove_calls: AtomicUsize::new(0),
        fail_remove: true,
        meanwhile: Box::new(move |target| {
            if concurrent_clone.load(Ordering::SeqCst) {
                fs::write(target, ULTRACODE).expect("another launch writes");
            }
        }),
    };

    fs::write(&path, r#"{"ultracode":"#).expect("corrupt");
    assert_eq!(
        settings_file_with_ops(ULTRACODE, &root, ".json", &ops).expect("accept concurrent"),
        path
    );
    assert_eq!(fs::read_to_string(&path).expect("read"), ULTRACODE);

    concurrent.store(false, Ordering::SeqCst);
    fs::write(&path, r#"{"ultracode":"#).expect("corrupt again");
    let err = settings_file_with_ops(ULTRACODE, &root, ".json", &ops).unwrap_err();
    assert!(err.to_string().contains("EPERM"));
    assert_eq!(ops.remove_calls.load(Ordering::SeqCst), 2);
}

// Original: settingsFile > writes again over a file under its name that holds other text
#[test]
fn settings_file_overwrites_corrupted_file_atomically() {
    let (_guard, root) = temp_root();
    let path = settings_file(ULTRACODE, &root, ".json").expect("create");
    fs::write(&path, r#"{"ultracode":"#).expect("corrupt");
    assert_eq!(
        settings_file(ULTRACODE, &root, ".json").expect("replace"),
        path
    );
    assert_eq!(fs::read_to_string(&path).expect("read"), ULTRACODE);
}

// Original: agentStartArgs > keeps inline JSON and writes nothing outside a redirected claude-settings directory
#[cfg(unix)]
#[test]
fn agent_start_args_rejects_redirected_claude_settings_directory() {
    use std::os::unix::fs::symlink;
    let (_guard, root) = temp_root();
    let outside = root.join("outside");
    fs::create_dir(&outside).expect("mkdir outside");
    let dir = root.join("ovis").join("claude-settings");
    fs::create_dir(dir.parent().unwrap()).expect("mkdir ovis");
    symlink(&outside, &dir).expect("symlink");

    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let logged_clone = Arc::clone(&logged);
    let out = agent_start_args_with_ops("claude", &args, "win32", &dir, &DefaultFsOps, move |m| {
        logged_clone.lock().unwrap().push(m);
    });
    assert_eq!(out, args);
    assert!(sorted_entries(&outside).is_empty());
    assert!(!logged.lock().unwrap().is_empty());
}

// Original: agentStartArgs > keeps inline JSON and writes nothing outside a redirected ovis directory
#[cfg(unix)]
#[test]
fn agent_start_args_rejects_redirected_ovis_directory() {
    use std::os::unix::fs::symlink;
    let (_guard, root) = temp_root();
    let outside = root.join("outside");
    fs::create_dir(&outside).expect("mkdir outside");
    let dir = root.join("ovis").join("claude-settings");
    symlink(&outside, dir.parent().unwrap()).expect("symlink");

    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let logged_clone = Arc::clone(&logged);
    let out = agent_start_args_with_ops("claude", &args, "win32", &dir, &DefaultFsOps, move |m| {
        logged_clone.lock().unwrap().push(m);
    });
    assert_eq!(out, args);
    assert!(sorted_entries(&outside).is_empty());
    assert!(!logged.lock().unwrap().is_empty());
}

// Original: agentStartArgs > keeps inline JSON instead of reusing a linked matching settings file
#[cfg(unix)]
#[test]
fn agent_start_args_rejects_linked_matching_settings_file() {
    use std::os::unix::fs::symlink;
    let (_guard, root) = temp_root();
    let dir = root.join("claude-settings");
    fs::create_dir(&dir).expect("mkdir");
    let outside = root.join("outside.json");
    fs::write(&outside, ULTRACODE).expect("write outside");
    let path = dir.join(format!("{}.json", sha256_hex(ULTRACODE)));
    symlink(&outside, &path).expect("symlink file");

    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let logged_clone = Arc::clone(&logged);
    let out = agent_start_args_with_ops("claude", &args, "win32", &dir, &DefaultFsOps, move |m| {
        logged_clone.lock().unwrap().push(m);
    });
    assert_eq!(out, args);
    assert_eq!(fs::read_to_string(&outside).expect("read"), ULTRACODE);
    assert!(!logged.lock().unwrap().is_empty());
}

#[cfg(unix)]
struct SymlinkSwapOnOpenOps {
    target_path: PathBuf,
    outside_path: PathBuf,
}

#[cfg(unix)]
impl SettingsFsOps for SymlinkSwapOnOpenOps {
    fn open_read(&self, path: &Path) -> io::Result<File> {
        use std::os::unix::fs::symlink;
        if path == self.target_path {
            fs::remove_file(path)?;
            symlink(&self.outside_path, path)?;
        }
        DefaultFsOps.open_read(path)
    }
}

// Original: agentStartArgs > refuses a matching entry replaced by a symlink during open
#[cfg(unix)]
#[test]
fn agent_start_args_refuses_entry_replaced_by_symlink_during_open() {
    let (_guard, root) = temp_root();
    let dir = root.join("claude-settings");
    let path = settings_file(ULTRACODE, &dir, ".json").expect("create");
    let outside = root.join("outside.json");
    fs::write(&outside, ULTRACODE).expect("write outside");

    let ops = SymlinkSwapOnOpenOps {
        target_path: path,
        outside_path: outside.clone(),
    };
    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let logged_clone = Arc::clone(&logged);
    let out = agent_start_args_with_ops("claude", &args, "win32", &dir, &ops, move |m| {
        logged_clone.lock().unwrap().push(m);
    });
    assert_eq!(out, args);
    assert_eq!(fs::read_to_string(&outside).expect("read"), ULTRACODE);
    assert!(!logged.lock().unwrap().is_empty());
}

// Original: agentStartArgs > hands Claude Code's args on unchanged off Windows, and other agents' on Windows
#[test]
fn agent_start_args_unchanged_off_windows_or_other_agents() {
    let (_guard, root) = temp_root();
    let dir = root.join("claude-settings");
    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    for platform in ["linux", "darwin"] {
        assert_eq!(agent_start_args("claude", &args, platform, &dir), args);
    }
    let codex = s(&["--config", r#"settings={"a":1}"#, "--settings", ULTRACODE]);
    assert_eq!(agent_start_args("codex", &codex, "win32", &dir), codex);
    assert!(!dir.exists());
}

// Original: agentStartArgs > gives Claude Code on Windows the path of a file holding its inline JSON
#[test]
fn agent_start_args_gives_claude_on_windows_file_path() {
    let (_guard, root) = temp_root();
    let dir = root.join("claude-settings");
    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let started = agent_start_args("claude", &args, "win32", &dir);
    assert_eq!(
        &started[0..3],
        &s(&["--effort", "medium", "--settings"])[..]
    );
    let file_path = Path::new(&started[3]);
    assert_eq!(file_path.parent(), Some(dir.as_path()));
    assert_eq!(fs::read_to_string(file_path).expect("read"), ULTRACODE);
    assert_eq!(agent_start_args("claude", &args, "win32", &dir), started);
    assert_eq!(args, s(&["--effort", "medium", "--settings", ULTRACODE]));
}

// Original: agentStartArgs > hands the JSON on as it is when the file cannot be written
#[test]
fn agent_start_args_falls_back_when_file_cannot_be_written() {
    let (_guard, root) = temp_root();
    let blocker = root.join("a-file");
    fs::write(&blocker, "").expect("write blocker");
    let dir = blocker.join("claude-settings");
    let args = s(&["--effort", "medium", "--settings", ULTRACODE]);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let logged_clone = Arc::clone(&logged);
    let out = agent_start_args_with_ops("claude", &args, "win32", &dir, &DefaultFsOps, move |m| {
        logged_clone.lock().unwrap().push(m);
    });
    assert_eq!(out, args);
    let msgs = logged.lock().unwrap();
    assert!(
        msgs.first()
            .is_some_and(|m| m.starts_with("claude --settings file: ")),
        "expected logged prefix, got {msgs:?}"
    );
}
