use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use tempfile::TempDir;

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_codinghub")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn codex_fa_flags_reads_real_engines_json() {
    let engines_json = repo_root().join("scripts/engines.json");
    let out = Command::new(cli_bin())
        .args(["codex-fa-flags", engines_json.to_str().unwrap()])
        .output()
        .expect("run codex-fa-flags");
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), "--dangerously-bypass-approvals-and-sandbox");
}

#[test]
fn codex_fa_flags_missing_file_returns_empty_and_zero() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("nope.json");
    let out = Command::new(cli_bin())
        .args(["codex-fa-flags", missing.to_str().unwrap()])
        .output()
        .expect("run codex-fa-flags missing");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
}

fn read_ws_client_text_frame(stream: &mut impl Read) -> String {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).unwrap();
    let masked = (hdr[1] & 0x80) != 0;
    assert!(masked, "client WS frame must be masked per RFC 6455");
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).unwrap();
        len = u16::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    stream.read_exact(&mut mask).unwrap();
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    String::from_utf8(payload).unwrap()
}

fn write_ws_server_text_frame(stream: &mut impl Write, text: &str) {
    let bytes = text.as_bytes();
    let mut frame = vec![0x81u8];
    if bytes.len() < 126 {
        frame.push(bytes.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(bytes);
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

#[test]
fn codex_pre_resume_sends_initialize_and_thread_resume_over_uds_ws() {
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("codex.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        assert!(req_line.starts_with("GET / HTTP/1.1"), "req_line={req_line}");
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();

        let msg1: serde_json::Value = serde_json::from_str(&read_ws_client_text_frame(&mut reader)).unwrap();
        assert_eq!(msg1["method"], "initialize");
        assert_eq!(msg1["id"], 1);
        write_ws_server_text_frame(&mut stream, r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#);

        let msg2: serde_json::Value = serde_json::from_str(&read_ws_client_text_frame(&mut reader)).unwrap();
        assert_eq!(msg2["method"], "initialized");

        let msg3: serde_json::Value = serde_json::from_str(&read_ws_client_text_frame(&mut reader)).unwrap();
        assert_eq!(msg3["method"], "thread/resume");
        assert_eq!(msg3["id"], 2);
        assert_eq!(msg3["params"]["threadId"], "thr-123");
        assert_eq!(msg3["params"]["approvalPolicy"], "never");
        assert_eq!(msg3["params"]["sandbox"], "danger-full-access");
        write_ws_server_text_frame(&mut stream, r#"{"jsonrpc":"2.0","id":2,"result":{"resumed":true}}"#);
    });

    let out = Command::new(cli_bin())
        .args([
            "codex-pre-resume",
            sock_path.to_str().unwrap(),
            "thr-123",
            "never",
            "danger-full-access",
        ])
        .output()
        .expect("run codex-pre-resume");
    server.join().unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn gen_engines_check_matches_real_config_agents_and_detects_drift() {
    let root = repo_root();
    // G-070 default-config test: no path env vars, run directly from repo root
    let out = Command::new(cli_bin())
        .current_dir(&root)
        .args(["gen-engines", "--check"])
        .output()
        .expect("run gen-engines --check");
    assert!(
        out.status.success(),
        "gen-engines --check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("一致"));

    // Write to a temp file and verify byte-exact equality with scripts/engines.json, then mutate to test drift
    let tmp = TempDir::new().unwrap();
    let out_file = tmp.path().join("engines.json");
    let gen_out = Command::new(cli_bin())
        .current_dir(&root)
        .args(["gen-engines", "--out", out_file.to_str().unwrap()])
        .output()
        .expect("run gen-engines --out");
    assert!(gen_out.status.success(), "stderr={}", String::from_utf8_lossy(&gen_out.stderr));

    let real_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("scripts/engines.json")).unwrap()).unwrap();
    let generated_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(generated_json, real_json, "generated engines.json must equal real scripts/engines.json");

    std::fs::write(&out_file, "{\"schemaVersion\":1,\"engines\":{}}\n").unwrap();
    let drift = Command::new(cli_bin())
        .current_dir(&root)
        .args(["gen-engines", "--check", "--out", out_file.to_str().unwrap()])
        .output()
        .expect("run gen-engines --check drift");
    assert!(!drift.status.success(), "drift check must fail");
    assert!(String::from_utf8_lossy(&drift.stderr).contains("不一致"));
}

#[test]
fn plugin_rejects_mjs_entrypoint_without_spawning_node() {
    let tmp = TempDir::new().unwrap();
    let plugins_root = tmp.path().join("codinghub/plugins");
    let plugin_dir = plugins_root.join("demo");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugins_root.join("plugins.conf"), "plugin_demo=1\n").unwrap();
    std::fs::write(plugin_dir.join("cli.mjs"), "console.log('should not run');\n").unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"demo","switchKey":"plugin_demo","commands":{"demo-cmd":"cli.mjs"}}"#,
    )
    .unwrap();

    let out = Command::new(cli_bin())
        .env("XDG_CONFIG_HOME", tmp.path())
        .env_remove("CODINGHUB_PLUGINS_DIR")
        .arg("demo-cmd")
        .output()
        .expect("run mjs plugin");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("不支持") || stderr.contains("Node"),
        "expected fail-closed message, got: {stderr}"
    );
}
