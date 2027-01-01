use std::fs;
use std::path::PathBuf;

use ovis_herdr_core_proto::core_socket::{
    CoreSocketOptions, UserRuntimeDir, core_socket, environment_home, is_user_core,
    live_sessions_refused, normalize_config_bom, parse_top_level_socket_toml, plain_session,
    read_configured_socket, same_socket_with_cwd, user_home,
};
use ovis_herdr_core_proto::errors::{AdapterError, HcError, HcReplyError};
use ovis_herdr_core_proto::pipe::{
    PIPE_PREFIX, Platform, adapter_address_with_cwd, is_core_adapter_socket, is_named_pipe,
    pipe_identity, pipe_identity_with_id, posix_basename, posix_join, posix_normalize,
    win32_normalize, win32_resolve,
};
use ovis_herdr_core_proto::restore_screen::{
    EnvMap, hc_config_path, restore_screen_supported, with_restore_screen, write_restore_screen,
};

fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ovis-core-proto-{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn error_types_semantics_and_conversions() {
    let ae = AdapterError::new("E_STATE", "adapter unavailable");
    assert_eq!(ae.code, "E_STATE");
    assert_eq!(ae.to_string(), "adapter unavailable");

    let local = HcError::new("timeout", "timed out");
    assert_eq!(local.kind, "timeout");
    assert!(!local.is_reply());
    assert_eq!(local.to_string(), "timed out");

    let reply = HcReplyError::new("not_found", "no such terminal");
    let converted: HcError = reply.into();
    assert_eq!(converted.kind, "not_found");
    assert_eq!(converted.message, "no such terminal");
    assert!(converted.is_reply());
}

#[test]
fn pipe_address_and_identity_edge_cases() {
    assert!(is_core_adapter_socket("/var/run/herdr-core.sock"));
    assert!(is_core_adapter_socket("/var/run/herdr-core.sock/"));
    assert!(is_core_adapter_socket("herdr-core.sock"));
    assert!(!is_core_adapter_socket("/var/run/other.sock"));
    assert!(!is_core_adapter_socket(r"C:\state\herdr-core.sock"));

    assert_eq!(
        adapter_address_with_cwd("/tmp/state/", Platform::Linux, "/"),
        "/tmp/state/herdr-core.sock"
    );
    assert_eq!(
        adapter_address_with_cwd("", Platform::Darwin, "/"),
        "herdr-core.sock"
    );

    // Windows named pipe is case-insensitive and deterministic
    let win_a = adapter_address_with_cwd(r"C:\Users\Alice\State\", Platform::Win32, r"C:\");
    let win_b = adapter_address_with_cwd(r"c:/users/alice/state", Platform::Win32, r"C:\");
    assert_eq!(win_a, win_b);
    assert!(is_named_pipe(&win_a));
    assert!(!is_named_pipe("/tmp/herdr-core.sock"));
    assert_eq!(
        win_a.len(),
        PIPE_PREFIX.len() + "ovis-herdr-core-".len() + 32
    );

    // pipe_identity stability and format
    let id1 = pipe_identity(r"\\.\pipe\test");
    let id2 = pipe_identity(r"\\.\pipe\test");
    assert_eq!(id1, id2);
    let suffix = id1.strip_prefix(r"\\.\pipe\test#").unwrap();
    assert_eq!(suffix.len(), 36);
    assert_eq!(&suffix[14..15], "4");
    assert_eq!(
        pipe_identity_with_id("/tmp/a.sock", "fixed-id"),
        "/tmp/a.sock#fixed-id"
    );

    // Path helpers
    assert_eq!(posix_basename("/"), "");
    assert_eq!(posix_basename(""), "");
    assert_eq!(posix_basename("/a/b/"), "b");
    assert_eq!(posix_join(&["/a/b", "../c", "d"]), "/a/c/d");
    assert_eq!(posix_normalize(""), ".");
    assert_eq!(posix_normalize("./a/../"), "./");
    assert_eq!(win32_normalize(r"C:\a\..\b\"), r"C:\b\");
    assert_eq!(win32_resolve(r"C:\a\..\b\", r"D:\cwd"), r"C:\b");
    assert_eq!(win32_resolve(r"sub\dir", r"C:\base"), r"C:\base\sub\dir");
}

#[test]
fn restore_screen_semver_config_and_atomic_write() {
    assert!(!restore_screen_supported("0.1.22"));
    assert!(restore_screen_supported("0.1.23"));
    assert!(restore_screen_supported("0.1.24"));
    assert!(restore_screen_supported("0.2.0"));
    assert!(restore_screen_supported("1.0.0"));
    assert!(!restore_screen_supported("0.1.23-alpha.1"));
    assert!(!restore_screen_supported("0.2.0-rc.1"));
    assert!(restore_screen_supported("0.1.23+build.1"));
    assert!(restore_screen_supported("v0.1.23"));
    assert!(restore_screen_supported("=0.1.23"));
    assert!(restore_screen_supported(" 0.1.23 "));
    assert!(!restore_screen_supported("\u{0085}0.1.23"));
    assert!(!restore_screen_supported("0.1"));
    assert!(!restore_screen_supported("invalid"));

    let mut env = EnvMap::new();
    assert_eq!(
        hc_config_path(&env, "/fallback"),
        "/fallback/.config/herdr-core/config.toml"
    );
    env.insert("HOME".to_owned(), "/home/u".to_owned());
    assert_eq!(
        hc_config_path(&env, "/fallback"),
        "/home/u/.config/herdr-core/config.toml"
    );
    env.insert("XDG_CONFIG_HOME".to_owned(), "/xdg".to_owned());
    assert_eq!(
        hc_config_path(&env, "/fallback"),
        "/xdg/herdr-core/config.toml"
    );

    // with_restore_screen edge cases
    assert_eq!(with_restore_screen("", false), "");
    assert_eq!(with_restore_screen("", true), "restore_screen = true\n");
    assert_eq!(
        with_restore_screen("restore_screen = false\n[sec]\nx = 1", true),
        "restore_screen = true\n[sec]\nx = 1"
    );
    assert_eq!(
        with_restore_screen("  \"restore_screen\" = true\n", false),
        "restore_screen = false\n"
    );
    assert_eq!(
        with_restore_screen("'restore_screen'=true", false),
        "restore_screen = false"
    );
    // Key under a [table] is NOT top-level!
    assert_eq!(
        with_restore_screen("[other]\nrestore_screen = false\n", true),
        "restore_screen = true\n[other]\nrestore_screen = false\n"
    );
    assert_eq!(
        with_restore_screen("[other]\nrestore_screen = true\n", false),
        "[other]\nrestore_screen = true\n"
    );
    // U+0085 is NOT JS whitespace, so `\u{0085}restore_screen = false` is NOT matched
    assert_eq!(
        with_restore_screen("\u{0085}restore_screen = false\n", true),
        "restore_screen = true\n\u{0085}restore_screen = false\n"
    );

    // Atomic file write in temp dir
    let dir = temp_dir("restore");
    let cfg = dir.join("nested").join("config.toml");
    // Off on missing file is a no-op (doesn't even create file)
    assert!(!write_restore_screen(&cfg, false).unwrap());
    assert!(!cfg.exists());

    assert!(write_restore_screen(&cfg, true).unwrap());
    assert_eq!(fs::read_to_string(&cfg).unwrap(), "restore_screen = true\n");
    // Second identical write is no-op
    assert!(!write_restore_screen(&cfg, true).unwrap());
    // Turning off updates in place
    assert!(write_restore_screen(&cfg, false).unwrap());
    assert_eq!(
        fs::read_to_string(&cfg).unwrap(),
        "restore_screen = false\n"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn core_socket_precedence_toml_session_and_user_core() {
    let dir = temp_dir("coresock");
    let xdg_cfg = dir.join("cfg");
    let xdg_state = dir.join("state");
    let xdg_run = dir.join("run");
    fs::create_dir_all(xdg_cfg.join("herdr-core")).unwrap();
    fs::create_dir_all(&xdg_state).unwrap();
    fs::create_dir_all(&xdg_run).unwrap();

    // 1. Default with XDG_RUNTIME_DIR
    let mut env = EnvMap::new();
    env.insert("HOME".to_owned(), dir.to_string_lossy().into_owned());
    env.insert(
        "XDG_CONFIG_HOME".to_owned(),
        xdg_cfg.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_STATE_HOME".to_owned(),
        xdg_state.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_RUNTIME_DIR".to_owned(),
        xdg_run.to_string_lossy().into_owned(),
    );
    let sock = core_socket(&CoreSocketOptions {
        env: env.clone(),
        platform: Some(Platform::Linux),
        user_runtime_dir: UserRuntimeDir::None,
        ..CoreSocketOptions::default()
    });
    assert_eq!(sock.session, "default");
    assert_eq!(
        sock.path,
        format!("{}/herdr-core/default.sock", xdg_run.display())
    );
    assert!(!sock.running);

    // 2. Fallback to XDG_STATE_HOME when no runtime dir
    let mut env_no_run = env.clone();
    env_no_run.remove("XDG_RUNTIME_DIR");
    env_no_run.insert("HC_SESSION".to_owned(), "  qa  ".to_owned());
    let sock_state = core_socket(&CoreSocketOptions {
        env: env_no_run,
        platform: Some(Platform::Darwin),
        user_runtime_dir: UserRuntimeDir::None,
        ..CoreSocketOptions::default()
    });
    assert_eq!(sock_state.session, "qa");
    assert_eq!(
        sock_state.path,
        format!("{}/herdr-core/qa/qa.sock", xdg_state.display())
    );

    // 3. config.toml `socket` overrides default, and `running` detects existing file
    let configured_path = dir.join("custom.sock");
    fs::write(&configured_path, b"").unwrap();
    fs::write(
        xdg_cfg.join("herdr-core/config.toml"),
        format!(
            "\u{FEFF}# comment\nsocket = \"{}\"\n[other]\nsocket = \"/ignored\"\n",
            configured_path.display()
        ),
    )
    .unwrap();
    let sock_cfg = core_socket(&CoreSocketOptions {
        env: env.clone(),
        platform: Some(Platform::Linux),
        user_runtime_dir: UserRuntimeDir::None,
        ..CoreSocketOptions::default()
    });
    assert_eq!(sock_cfg.path, configured_path.to_string_lossy());
    assert!(sock_cfg.running);

    // 4. HC_SOCKET overrides config.toml
    let mut env_hc = env.clone();
    env_hc.insert("HC_SOCKET".to_owned(), "/explicit/hc.sock".to_owned());
    let sock_hc = core_socket(&CoreSocketOptions {
        env: env_hc,
        platform: Some(Platform::Linux),
        user_runtime_dir: UserRuntimeDir::None,
        ..CoreSocketOptions::default()
    });
    assert_eq!(sock_hc.path, "/explicit/hc.sock");

    // 5. Windows default pipe sanitizes USERNAME
    let mut win_env = EnvMap::new();
    win_env.insert("USERNAME".to_owned(), "Alice.Bob-1!".to_owned());
    win_env.insert("HC_SESSION".to_owned(), "work".to_owned());
    let sock_win = core_socket(&CoreSocketOptions {
        env: win_env,
        platform: Some(Platform::Win32),
        user_runtime_dir: UserRuntimeDir::None,
        ..CoreSocketOptions::default()
    });
    assert_eq!(sock_win.path, r"\\.\pipe\herdr-core-AliceBob1-work.sock");

    // 6. user_home / environment_home
    let mut h_env = EnvMap::new();
    h_env.insert("USERPROFILE".to_owned(), r"C:\Users\Win".to_owned());
    assert_eq!(environment_home(&h_env, Platform::Linux), "");
    assert_eq!(user_home(&h_env, Platform::Linux, "/os"), "");
    assert_eq!(
        user_home(&h_env, Platform::Win32, r"C:\os"),
        r"C:\Users\Win"
    );
    assert_eq!(
        user_home(&EnvMap::new(), Platform::Win32, r"C:\os"),
        r"C:\os"
    );

    // 7. plain_session boundaries
    assert_eq!(plain_session("default"), Some("default"));
    assert_eq!(plain_session("a_b-c.0"), Some("a_b-c.0"));
    assert_eq!(plain_session(&"a".repeat(64)).map(str::len), Some(64));
    assert_eq!(plain_session(&"a".repeat(65)), None);
    assert_eq!(plain_session(""), None);
    assert_eq!(plain_session("."), None);
    assert_eq!(plain_session(".."), None);
    assert_eq!(plain_session("a/b"), None);
    assert_eq!(plain_session("a b"), None);

    // 8. live_sessions_refused
    let mut t_env = EnvMap::new();
    assert!(!live_sessions_refused(&t_env));
    t_env.insert("HERDR_TEST_SESSION".to_owned(), "1".to_owned());
    assert!(live_sessions_refused(&t_env));
    t_env.insert("OVIS_ALLOW_LIVE_HERDR".to_owned(), "1".to_owned());
    assert!(!live_sessions_refused(&t_env));
    t_env.remove("OVIS_ALLOW_LIVE_HERDR");
    t_env.insert("HERDR_TEST_LIVE".to_owned(), "1".to_owned());
    assert!(!live_sessions_refused(&t_env));

    // 9. same_socket_with_cwd + is_user_core
    assert_eq!(
        same_socket_with_cwd(r"\\.\PIPE\Foo\..\Bar", Platform::Win32, r"C:\"),
        "bar"
    );
    assert!(is_user_core(
        &env,
        &env,
        "/os-home",
        Platform::Linux,
        UserRuntimeDir::None,
        "/"
    ));
    let mut isolated = env.clone();
    isolated.insert("HC_SOCKET".to_owned(), "/tmp/isolated.sock".to_owned());
    assert!(!is_user_core(
        &isolated,
        &env,
        "/os-home",
        Platform::Linux,
        UserRuntimeDir::None,
        "/"
    ));

    // 10. TOML parser & BOM helper
    assert_eq!(
        normalize_config_bom("\u{FEFF}a = \"\"\"\n\u{FEFF}kept\n\"\"\""),
        "a = \"\"\"\n\u{FEFF}kept\n\"\"\""
    );
    assert_eq!(
        parse_top_level_socket_toml("socket = '/tmp/s.sock' # inline"),
        Some("/tmp/s.sock".to_owned())
    );
    assert_eq!(parse_top_level_socket_toml("socket = \"\""), None);
    assert_eq!(read_configured_socket(&dir), None); // directory, not file

    let _ = fs::remove_dir_all(&dir);
}
