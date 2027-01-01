//! `m1b` tests: hc binary + NDJSON RPC, framed herdr paste/observe,
//! input-row recognition for all six engines, input actions over a fake
//! transport, pty-lock/deliver-lock/stash file behavior (0600), and the
//! screen/stash/lock/slash-probe steps. No host `hc`/socket is touched:
//! fake binaries and local Unix servers only.

use codinghub_mail::hc::{self, HcResult};
use codinghub_mail::input::herdr::{self, KeysOutcome, ReadScreenOutcome};
use codinghub_mail::input::lib::{self, InputTransport};
use codinghub_mail::input_row;
use codinghub_mail::pty_lock::{self, HcRunner, PasteOutcome};
use codinghub_mail::steps::lock as lock_step;
use codinghub_mail::steps::screen as screen_step;
use codinghub_mail::steps::slash_probe::{
    self, SlashDeps, SlashMember, SlashPasteOutcome, SlashProbeOpts, SlashReadOutcome,
};
use codinghub_mail::steps::stash as stash_step;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

fn fake_hc_script(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("hc");
    let script = r##"#!/bin/sh
case "$1" in
get) echo '{"address":"t1-addr","name":"t1","state":"live","pid":4242,"argv":["claude","--x"],"foreground":{"pid":4243,"argv":["claude"]},"status":{"state":"idle"},"status_ms":7,"labels":{"k":"v"},"cwd":"/work"}' ;;
read) echo '{"text":"screen-text","complete":true,"how":"herdr"}' ;;
keys) exit 0 ;;
ls) echo '{"terminals":[{"address":"t1-addr","name":"t1","state":"live","pid":4242}]}' ;;
*) echo '{}' ;;
esac
"##;
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn ok_result(out: &str) -> HcResult {
    HcResult {
        status: 0,
        out: out.to_string(),
        err: String::new(),
        error: None,
    }
}

#[derive(Default)]
struct FakeHc {
    results: Mutex<VecDeque<HcResult>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeHc {
    fn queue(&self, r: HcResult) {
        self.results.lock().unwrap().push_back(r);
    }
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl HcRunner for FakeHc {
    fn hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        self.calls.lock().unwrap().push(args.to_vec());
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ok_result(""))
    }
}

fn render_claude(payload: &str) -> String {
    let rule = "─".repeat(8);
    if payload.is_empty() {
        return format!("{rule}\n❯\n{rule}");
    }
    let mut lines: Vec<String> = payload.lines().map(str::to_string).collect();
    if lines.is_empty() {
        lines.push(String::new());
    }
    let first = lines.remove(0);
    let mut out = format!("{rule}\n❯ {first}");
    for line in lines {
        out.push_str(&format!("\n  {line}"));
    }
    out.push_str(&format!("\n{rule}"));
    out
}

struct FakeTransport {
    screen: Mutex<String>,
    turn: Mutex<i64>,
    now: Mutex<i64>,
    keys_log: Mutex<Vec<Vec<String>>>,
    paste_log: Mutex<Vec<String>>,
    /// Every call must address exactly this terminal (fails on wrong address).
    expected_term: String,
    /// When true, `send_keys` fails (submit key-send failure branch).
    keys_fail: bool,
    /// When false, Enter does not advance the turn (submit timeout branch).
    enter_increments_turn: bool,
    /// Status word reported by `get_terminal`.
    status_word: String,
    /// When set, paste renders this screen instead of the payload (fold /
    /// soft-wrap / truncation screen shapes).
    paste_screen: Option<String>,
}

impl FakeTransport {
    fn new(screen: &str) -> Self {
        Self {
            screen: Mutex::new(screen.to_string()),
            turn: Mutex::new(5),
            now: Mutex::new(1_700_000_000_000),
            keys_log: Mutex::new(Vec::new()),
            paste_log: Mutex::new(Vec::new()),
            expected_term: "t1".to_string(),
            keys_fail: false,
            enter_increments_turn: true,
            status_word: "idle".to_string(),
            paste_screen: None,
        }
    }
    fn assert_term(&self, term: &str) {
        assert_eq!(
            term,
            self.expected_term.as_str(),
            "fake terminal addressed wrong"
        );
    }
}

impl InputTransport for FakeTransport {
    fn get_terminal(&self, term: &str) -> Value {
        self.assert_term(term);
        json!({
            "state": "live",
            "status": { "state": self.status_word },
            "turn": *self.turn.lock().unwrap(),
        })
    }
    fn read_screen(&self, term: &str) -> ReadScreenOutcome {
        self.assert_term(term);
        ReadScreenOutcome {
            text: self.screen.lock().unwrap().clone(),
            complete: true,
            how: None,
            why: None,
            error: None,
        }
    }
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome {
        self.assert_term(term);
        self.keys_log.lock().unwrap().push(keys.to_vec());
        if self.keys_fail {
            return KeysOutcome {
                status: 1,
                error: Some("keys boom".to_string()),
            };
        }
        if keys.iter().any(|k| k == "enter") {
            if self.enter_increments_turn {
                *self.turn.lock().unwrap() += 1;
            }
        } else if keys.iter().any(|k| {
            matches!(
                k.as_str(),
                "ctrl+u" | "backspace" | "ctrl+a" | "delete" | "ctrl+k"
            )
        }) {
            *self.screen.lock().unwrap() = render_claude("");
        }
        KeysOutcome::ok()
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        self.assert_term(term);
        self.paste_log.lock().unwrap().push(text.to_string());
        let rendered = self
            .paste_screen
            .clone()
            .unwrap_or_else(|| render_claude(text));
        *self.screen.lock().unwrap() = rendered;
        PasteOutcome {
            ok: true,
            skipped: false,
            reason: None,
            error: None,
            bytes: text.len(),
            cols: 120,
            rows: 36,
        }
    }
    fn sleep_ms(&self, ms: u64) {
        *self.now.lock().unwrap() += ms as i64;
    }
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
}

struct FakeScreenTransport {
    screen: Mutex<String>,
    history: String,
    circuit: bool,
    /// Terminals whose breaker is open (in addition to the `circuit` bool).
    circuit_terms: Vec<String>,
    /// Terminal name `hc get` must be addressed with.
    expected_get_term: String,
    /// Resolved address that read/keys/paste must be addressed with.
    expected_target_term: String,
    /// Address returned by `hc get`.
    address: String,
    /// `status.state` returned by `hc get`.
    status_state: String,
    /// `state` returned by `hc get`.
    get_state: String,
    /// When true, `hc read` fails (read_failed branch).
    read_fails: bool,
    /// When false, clear keys do not empty the box (manual_clear branch).
    clear_works: bool,
    keys_log: Mutex<Vec<Vec<String>>>,
    sleeps: Mutex<u64>,
}

impl FakeScreenTransport {
    fn new(screen: &str) -> Self {
        Self {
            screen: Mutex::new(screen.to_string()),
            history: String::new(),
            circuit: false,
            circuit_terms: Vec::new(),
            expected_get_term: "t1".to_string(),
            expected_target_term: "t1".to_string(),
            address: "t1".to_string(),
            status_state: "idle".to_string(),
            get_state: "live".to_string(),
            read_fails: false,
            clear_works: true,
            keys_log: Mutex::new(Vec::new()),
            sleeps: Mutex::new(0),
        }
    }
    fn set_screen(&self, s: &str) {
        *self.screen.lock().unwrap() = s.to_string();
    }
    fn assert_get_term(&self, term: Option<&String>) {
        assert_eq!(
            term.map(String::as_str),
            Some(self.expected_get_term.as_str()),
            "fake terminal: hc get addressed wrong"
        );
    }
    fn assert_target_term(&self, term: Option<&String>) {
        assert_eq!(
            term.map(String::as_str),
            Some(self.expected_target_term.as_str()),
            "fake terminal: target address wrong"
        );
    }
}

impl screen_step::ScreenTransport for FakeScreenTransport {
    fn run_hc(&self, args: &[String], _timeout_ms: u64) -> HcResult {
        match args.first().map(String::as_str) {
            Some("get") => {
                self.assert_get_term(args.get(1));
                ok_result(
                    &json!({
                        "address": self.address, "name": self.expected_get_term,
                        "state": self.get_state,
                        "status": { "state": self.status_state }, "labels": {},
                    })
                    .to_string(),
                )
            }
            Some("read") => {
                self.assert_target_term(args.get(1));
                if self.read_fails {
                    return HcResult {
                        status: 1,
                        out: String::new(),
                        err: "read boom".to_string(),
                        error: Some("read boom".to_string()),
                    };
                }
                let text = if args.iter().any(|a| a == "--lines") {
                    self.history.clone()
                } else {
                    self.screen.lock().unwrap().clone()
                };
                ok_result(&json!({ "text": text, "complete": true }).to_string())
            }
            Some("keys") => {
                self.assert_target_term(args.get(1));
                self.keys_log.lock().unwrap().push(args.to_vec());
                let keys = &args[2.min(args.len())..];
                if self.clear_works
                    && keys
                        .iter()
                        .any(|k| matches!(k.as_str(), "ctrl+u" | "backspace"))
                    && !keys.iter().any(|k| k == "enter")
                {
                    self.set_screen(&render_claude(""));
                }
                ok_result("")
            }
            _ => ok_result("{}"),
        }
    }
    fn is_circuit_open(&self, term: &str) -> bool {
        self.circuit || self.circuit_terms.iter().any(|t| t == term)
    }
    fn sleep_ms(&self, ms: u64) {
        *self.sleeps.lock().unwrap() += ms;
    }
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        self.assert_target_term(Some(&term.to_string()));
        self.set_screen(&render_claude(text));
        PasteOutcome {
            ok: true,
            skipped: false,
            reason: None,
            error: None,
            bytes: text.len(),
            cols: 120,
            rows: 36,
        }
    }
}

struct FakeSlashDeps {
    screens: Mutex<VecDeque<SlashReadOutcome>>,
    paste_ok: bool,
    paste_texts: Mutex<Vec<String>>,
    keys_log: Mutex<Vec<Vec<String>>>,
    keys_error: Option<String>,
    sleeps: Mutex<u64>,
}

impl SlashDeps for FakeSlashDeps {
    fn sleep_ms(&self, ms: u64) {
        *self.sleeps.lock().unwrap() += ms;
    }
    fn paste_no_enter(&self, _term: &str, text: &str) -> SlashPasteOutcome {
        self.paste_texts.lock().unwrap().push(text.to_string());
        SlashPasteOutcome {
            ok: self.paste_ok,
            code: None,
            error: Some("boom".into()),
        }
    }
    fn read_screen(&self, _term: &str) -> SlashReadOutcome {
        self.screens
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SlashReadOutcome {
                text: String::new(),
                error: None,
            })
    }
    fn send_keys(&self, _term: &str, keys: &[String]) -> KeysOutcome {
        self.keys_log.lock().unwrap().push(keys.to_vec());
        match &self.keys_error {
            Some(e) => KeysOutcome {
                status: 1,
                error: Some(e.clone()),
            },
            None => KeysOutcome::ok(),
        }
    }
}

// ---------------------------------------------------------------------------
// hc
// ---------------------------------------------------------------------------

#[test]
fn hc_strip_ansi_and_parse_terminal() {
    assert_eq!(
        hc::strip_ansi("\u{1b}[31mred\u{1b}[0m plain\r\n"),
        "red plain\n"
    );
    assert_eq!(hc::strip_ansi("\u{1b}]0;title\u{7}hi"), "hi");
    let t = hc::parse_hc_terminal(&json!({
        "address": "a1", "name": "t1", "state": "live", "pid": 42,
        "argv": ["claude", "--x"], "foreground": { "pid": 43, "argv": ["claude"] },
        "status": { "state": "idle" }, "status_ms": 7,
        "labels": { "k": "v" }, "cwd": "/work",
    }));
    assert_eq!(t.address.as_deref(), Some("a1"));
    assert_eq!(t.argv, "claude --x");
    assert_eq!(t.fg_pid, Some(43));
    assert_eq!(t.fg_argv, "claude");
    assert_eq!(t.status_ms, Some(7));
    assert_eq!(t.labels.get("k").and_then(Value::as_str), Some("v"));
}

#[test]
fn hc_binary_missing_and_fake_binary() {
    let missing = hc::hc_with_bin(None, &["ls".to_string()], 1_000);
    assert_eq!(missing.status, 127);
    assert!(missing.error.is_some());

    let dir = tempfile::tempdir().unwrap();
    let bin = fake_hc_script(dir.path());
    let got = hc::hc_get_with(Some(&bin), "t1");
    assert!(got.error.is_none(), "{got:?}");
    assert_eq!(got.terminal.unwrap().name.as_deref(), Some("t1"));
    assert!(hc::hc_core_reachable_with(Some(&bin), 5_000));
    let term = herdr::get_terminal_with(Some(&bin), "t1");
    assert_eq!(term.get("address").and_then(Value::as_str), Some("t1-addr"));
    let read = herdr::read_screen_with(Some(&bin), "t1");
    assert_eq!(read.text, "screen-text");
    assert!(read.complete);
    let keys = herdr::send_keys_with(Some(&bin), "t1", &["enter".to_string()]);
    assert!(keys.is_ok());
    // Empty key list never spawns (no binary needed).
    assert!(herdr::send_keys_with(None, "t1", &[]).is_ok());
}

#[test]
fn hc_ancestor_pids_and_proc_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let proc = dir.path();
    for (pid, ppid) in [(100, 50), (50, 1)] {
        let d = proc.join(pid.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("stat"), format!("{pid} (comm) S {ppid} 0 0")).unwrap();
    }
    let ancestors = hc::collect_ancestor_pids(100, proc);
    assert!(ancestors.contains(&100) && ancestors.contains(&50));
    assert!(!ancestors.contains(&1));

    let members = vec![hc::RosterMemberRef {
        role: "leader".into(),
        hc_term: Some("t1".into()),
    }];
    let ls = json!({ "terminals": [{ "name": "t1", "pid": 50, "foreground": { "pid": 999 } }] });
    let resolved = hc::resolve_from_proc_ls(&members, proc, 100, &ls).unwrap();
    assert_eq!(resolved.role, "leader");
    assert_eq!(resolved.via, "proc");
    assert!(!resolved.unmapped);
    let miss = json!({ "terminals": [{ "name": "other", "pid": 424242 }] });
    assert!(hc::resolve_from_proc_ls(&members, proc, 100, &miss).is_none());
}

// ---------------------------------------------------------------------------
// Fake Unix servers (NDJSON + framed)
// ---------------------------------------------------------------------------

fn spawn_ndjson_server(sock: PathBuf) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let result = if method == "terminal.list" {
                        json!({ "terminals": [{ "name": "t1", "pid": 4242 }] })
                    } else {
                        json!({ "echo": method })
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    if writer.write_all(format!("{resp}\n").as_bytes()).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            }
        }
    })
}

#[test]
fn hc_rpc_against_fake_ndjson_server() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("core.sock");
    let server = spawn_ndjson_server(sock.clone());
    let results = hc::hc_rpc_with_sock(
        &sock,
        &[
            hc::HcRpcCall {
                method: "terminal.list".into(),
                params: json!({}),
            },
            hc::HcRpcCall {
                method: "core.health".into(),
                params: json!({}),
            },
        ],
        5_000,
    )
    .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0]
            .pointer("/terminals/0/name")
            .and_then(Value::as_str),
        Some("t1")
    );
    assert_eq!(
        results[1].get("echo").and_then(Value::as_str),
        Some("core.health")
    );
    drop(server);
}

fn read_frame<R: Read>(r: &mut R) -> Option<(u32, u8, Vec<u8>)> {
    let mut hdr = [0u8; 9];
    r.read_exact(&mut hdr).ok()?;
    let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).ok()?;
    Some((
        u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]),
        hdr[4],
        payload,
    ))
}

fn spawn_framed_server(
    sock: PathBuf,
    paste_rec: Arc<Mutex<Vec<u8>>>,
    observe_flag: Arc<Mutex<bool>>,
) -> std::thread::JoinHandle<()> {
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let _ = writer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"framed\":true}}\n");
        let _ = writer.flush();
        let mut observe;
        loop {
            let Some((ch, kind, payload)) = read_frame(&mut reader) else {
                break;
            };
            if ch == 0 && kind == herdr::KIND_DATA {
                let Ok(msg) =
                    serde_json::from_str::<Value>(String::from_utf8_lossy(&payload).as_ref())
                else {
                    continue;
                };
                match msg.get("method").and_then(Value::as_str) {
                    Some("terminal.get") => {
                        let resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "cols": 100, "rows": 30 } });
                        let _ = writer.write_all(&herdr::encode_frame(
                            0,
                            herdr::KIND_DATA,
                            resp.to_string().as_bytes(),
                        ));
                        let _ = writer.flush();
                    }
                    Some("terminal.attach") => {
                        observe = msg
                            .pointer("/params/observe")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        *observe_flag.lock().unwrap() = observe;
                        let resp = json!({ "jsonrpc": "2.0", "id": 2, "result": { "channel": 7 } });
                        let _ = writer.write_all(&herdr::encode_frame(
                            0,
                            herdr::KIND_DATA,
                            resp.to_string().as_bytes(),
                        ));
                        let _ = writer.flush();
                        if observe {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            let _ =
                                writer.write_all(&herdr::encode_frame(7, herdr::KIND_DATA, b"hel"));
                            let _ = writer.write_all(&herdr::encode_frame(
                                7,
                                herdr::KIND_DATA,
                                "lo\u{1b}[3;5H".as_bytes(),
                            ));
                            let _ = writer.flush();
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if ch == 7 && kind == herdr::KIND_DATA {
                *paste_rec.lock().unwrap() = payload;
                continue;
            }
            if ch == 7 && kind == herdr::KIND_CLOSE {
                break;
            }
        }
    })
}

#[test]
fn herdr_paste_and_observe_against_framed_server() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("framed.sock");
    let paste_rec = Arc::new(Mutex::new(Vec::new()));
    let observe_flag = Arc::new(Mutex::new(false));
    let server = spawn_framed_server(sock.clone(), paste_rec.clone(), observe_flag.clone());
    let outcome = pty_lock::paste_text_no_enter_sync(
        "t1",
        "hello paste",
        &pty_lock::PasteOpts {
            socket_path: Some(&sock),
            timeout_ms: 5_000,
            settle_ms: 30,
            paste_fn: None,
        },
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.cols, 100);
    assert_eq!(outcome.rows, 30);
    let recorded = String::from_utf8_lossy(&paste_rec.lock().unwrap()).into_owned();
    assert!(recorded.starts_with("\u{1b}[200~"), "{recorded:?}");
    assert!(recorded.ends_with("\u{1b}[201~"));
    assert!(recorded.contains("hello paste"));
    assert!(!*observe_flag.lock().unwrap());
    let _ = server.join();

    let dir2 = tempfile::tempdir().unwrap();
    let sock2 = dir2.path().join("framed2.sock");
    let paste_rec2 = Arc::new(Mutex::new(Vec::new()));
    let observe_flag2 = Arc::new(Mutex::new(false));
    let server2 = spawn_framed_server(sock2.clone(), paste_rec2, observe_flag2.clone());
    let observed = herdr::observe_raw_sync("t1", 200, Some(&sock2));
    assert!(observed.error.is_none(), "{observed:?}");
    assert!(*observe_flag2.lock().unwrap());
    let joined = observed.frames.concat();
    assert!(joined.contains("hello"), "{joined:?}");
    let scan = herdr::scan_cursor(&observed.frames);
    assert!(scan.has_cup);
    assert_eq!(scan.cup_row, Some(3));
    assert_eq!(scan.cup_col, Some(5));
    let escaped = herdr::escape_bytes(&observed.frames);
    assert!(escaped.contains("\\x1b[3;5H"));
    let _ = server2.join();
}

#[test]
fn herdr_scan_cursor_units() {
    let frames = vec!["a\u{1b}[1;2H".to_string(), "b\u{1b}[?25l".to_string()];
    let scan = herdr::scan_cursor(&frames);
    assert_eq!(scan.cup_count, 1);
    assert_eq!(scan.dec25.as_deref(), Some("l"));
    assert_eq!(scan.first_frame_bytes, frames[0].len());
}

// ---------------------------------------------------------------------------
// input::lib pure logic
// ---------------------------------------------------------------------------

#[test]
fn lib_strip_sgr_noise_boundaries() {
    // Full ESC form anywhere.
    assert_eq!(lib::strip_sgr_mouse_noise("a\u{1b}[<0;10;5Mb"), "ab");
    // Out-of-range full form kept verbatim.
    let kept = "a\u{1b}[<999;1;1Mb";
    assert_eq!(lib::strip_sgr_mouse_noise(kept), kept);
    // Residue at a blank boundary removed; words not glued beyond the keep.
    assert_eq!(lib::strip_sgr_mouse_noise("x [<0;1;2M y"), "x  y");
    // Code/comparison text untouched.
    assert_eq!(
        lib::strip_sgr_mouse_noise("if (a < 3;4) {}"),
        "if (a < 3;4) {}"
    );
    assert!(!lib::input_region_has_sgr_noise(
        &["plain".to_string()],
        0,
        -1
    ));
    assert!(lib::input_region_has_sgr_noise(
        &["\u{1b}[<0;1;1M".to_string()],
        0,
        -1
    ));
}

#[test]
fn lib_decide_status_fail_safe() {
    let spec = lib::get_input_spec("claude");
    let absent = lib::decide_status(&Value::Null, &spec);
    assert_eq!(absent.state, "hold");
    assert_eq!(absent.reason.as_deref(), Some("terminal_absent"));
    let not_live = lib::decide_status(&json!({ "state": "dead" }), &spec);
    assert_eq!(not_live.reason.as_deref(), Some("terminal_absent"));
    let unknown = lib::decide_status(&json!({ "state": "live", "status": {} }), &spec);
    assert_eq!(unknown.reason.as_deref(), Some("status_unknown"));
    let blocked = lib::decide_status(
        &json!({ "state": "live", "status": { "state": "blocked" } }),
        &spec,
    );
    assert_eq!(blocked.reason.as_deref(), Some("blocked"));
    let ready = lib::decide_status(
        &json!({ "state": "live", "status": { "state": "working" } }),
        &spec,
    );
    assert_eq!(ready.state, "ready");
    // omp allows unreported status.
    let omp = lib::get_input_spec("omp");
    assert_eq!(
        lib::decide_status(&json!({ "state": "live", "status": {} }), &omp).state,
        "ready"
    );
}

#[test]
fn lib_locate_input_claude_and_placeholder() {
    let spec = lib::get_input_spec("claude");
    let screen = "─".repeat(8) + "\n❯ hello draft\n  second line\n" + &"─".repeat(8);
    let loc = lib::locate_input(&screen, &spec);
    assert_eq!(loc.state, "draft", "{loc:?}");
    assert_eq!(loc.text, "hello draft\nsecond line");
    let empty = lib::locate_input(&render_claude(""), &spec);
    assert_eq!(empty.state, "ready");
    let ph_screen = "─".repeat(8) + "\n❯ Type your message\n" + &"─".repeat(8);
    let ph = lib::locate_input(&ph_screen, &spec);
    assert_eq!(ph.state, "placeholder", "{ph:?}");
    let menu_screen = "─".repeat(8) + "\n❯ 1. option\n" + &"─".repeat(8);
    assert_eq!(lib::locate_input(&menu_screen, &spec).state, "ambiguous");
    assert_eq!(
        lib::locate_input("no prompt here", &spec).reason.as_deref(),
        Some("no_prompt")
    );
}

#[test]
fn lib_courier_residue_and_anchors() {
    assert!(lib::is_courier_notify_residue(
        "[邮局] 你有新信 〔通知 n123〕"
    ));
    assert!(lib::is_courier_notify_residue("[邮局] 你有 3 封新信"));
    assert!(!lib::is_courier_notify_residue("[邮局] 你好"));
    assert!(!lib::is_courier_notify_residue("hello"));
    assert_eq!(
        lib::extract_submit_anchor(Some("x 〔通知 abc-1〕 y")).as_deref(),
        Some("abc-1")
    );
    assert_eq!(
        lib::extract_submit_anchor(Some("first line here")).as_deref(),
        Some("first line here")
    );
    assert_eq!(lib::extract_submit_anchor(Some("ab")), None);
    assert_eq!(lib::extract_submit_anchor(None), None);
}

#[test]
fn lib_actions_over_fake_transport() {
    let spec = lib::get_input_spec("claude");
    let transport = FakeTransport::new(&render_claude("hello draft"));
    let status = lib::action_status(&transport, "t1", "claude", &spec);
    assert!(status.ok);
    assert_eq!(status.turn, Some(5));
    let loc = lib::action_locate(&transport, "t1", "claude", &spec);
    assert!(loc.ok);
    assert_eq!(loc.state.as_deref(), Some("draft"));
    assert_eq!(loc.text, "hello draft");
    let copy = lib::action_copy(&transport, "t1", "claude", &spec);
    assert!(copy.ok);
    assert_eq!(copy.text, "hello draft");

    let cleared = lib::action_clear(&transport, "t1", "claude", &spec, false);
    assert!(cleared.ok, "{cleared:?}");
    assert!(cleared.cleared);
    assert_eq!(cleared.was.as_deref(), Some("draft"));

    // Paste into the now-empty box verifies via locate.
    let pasted = lib::action_paste(&transport, "t1", "claude", &spec, "verified payload");
    assert!(pasted.ok, "{pasted:?}");
    assert_eq!(pasted.verified_via.as_deref(), Some("locate"));
    // Success carries the pre-paste anchor for anchored submit verification.
    assert_eq!(
        pasted.anchor,
        Some(lib::PasteAnchor {
            prompt_row: 1,
            body_end_row: 2,
        })
    );

    // Paste refuses a human draft in precheck (zero paste calls).
    let busy = FakeTransport::new(&render_claude("human words"));
    let refused = lib::action_paste(&busy, "t1", "claude", &spec, "payload");
    assert!(!refused.ok);
    assert_eq!(refused.reason.as_deref(), Some("not_ready"));
    assert_eq!(refused.phase.as_deref(), Some("precheck"));
    assert!(busy.paste_log.lock().unwrap().is_empty());

    // Submit: turn increment proves acceptance; mismatched expect sends nothing.
    let submitter = FakeTransport::new(&render_claude("send me"));
    let submitted = lib::action_submit(
        &submitter,
        "t1",
        "claude",
        &spec,
        Some("send me"),
        Some(&lib::PasteAnchor {
            prompt_row: 1,
            body_end_row: 2,
        }),
    );
    assert!(submitted.ok, "{submitted:?}");
    assert!(submitted.submitted);
    let mismatch = FakeTransport::new(&render_claude("other text here"));
    let blocked = lib::action_submit(
        &mismatch,
        "t1",
        "claude",
        &spec,
        Some("expected text"),
        None,
    );
    assert!(!blocked.ok);
    assert_eq!(blocked.reason.as_deref(), Some("not_ready"));
    assert!(mismatch.keys_log.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// input_row: all six engines
// ---------------------------------------------------------------------------

fn styled(engine: &str, ansi: &str) -> input_row::InputRowResult {
    input_row::recognize_input_row(engine, Some(ansi), "")
}

#[test]
fn input_row_six_engines_styled() {
    let rule8 = "─".repeat(8);
    let rule14 = "─".repeat(14);
    // claude: draft + dim-tip ready
    let c = styled("claude", &format!("{rule8}\n❯ hello claude\n{rule8}"));
    assert_eq!(c.state, "draft");
    assert_eq!(c.draft_text, "hello claude");
    assert!(!c.typed);
    let c_ready = styled(
        "claude",
        &format!("{rule8}\n❯ \u{1b}[2mTry \"hi\"\u{1b}[0m\n{rule8}"),
    );
    assert_eq!(c_ready.state, "ready", "{c_ready:?}");

    // codex: draft is typed evidence; `? for shortcuts` proves ready
    let x = styled("codex", "› hello codex\ngpt-5 · /tmp");
    assert_eq!(x.state, "draft", "{x:?}");
    assert_eq!(x.draft_text, "hello codex");
    assert!(x.typed);
    assert_eq!(styled("codex", "› \n? for shortcuts").state, "ready");
    assert_eq!(styled("codex", "› hello\nesc cancel").state, "gone");

    // pi (+ omp alias): stock footer layout
    let p = styled("pi", &format!("{rule14}\nhello pi\n{rule14}\nctx 10%"));
    assert_eq!(p.state, "draft", "{p:?}");
    assert_eq!(p.draft_text, "hello pi");
    assert!(p.typed);
    assert_eq!(
        styled("omp", &format!("{rule14}\nhello pi\n{rule14}\nctx 10%")).state,
        "draft"
    );
    assert_eq!(
        styled("pi", &format!("{rule14}\n\n{rule14}\nctx 10%")).state,
        "ready"
    );

    // agy: draft, placeholder-ready via ?for, covered otherwise
    let a = styled("agy", &format!("{rule14}\n> hello agy\n{rule14}"));
    assert_eq!(a.state, "draft", "{a:?}");
    assert_eq!(a.draft_text, "hello agy");
    assert!(!a.typed);
    assert_eq!(
        styled("agy", &format!("{rule14}\n>\n{rule14}\n? for shortcuts")).state,
        "ready"
    );
    assert_eq!(
        styled("agy", &format!("{rule14}\n>\n{rule14}\nsomething else")).state,
        "covered"
    );

    // kimi: rounded box
    let k = styled("kimi", "╭────╮\n│ > hello kimi │\n╰────╯");
    assert_eq!(k.state, "draft", "{k:?}");
    assert_eq!(k.draft_text, "hello kimi");
    assert!(k.typed);
    assert_eq!(styled("kimi", "╭────╮\n│ > │\n╰────╯").state, "ready");

    // opencode: left bar; dim placeholder is ready, never typed
    let o = styled("opencode", "┃ hello oc");
    assert_eq!(o.state, "draft", "{o:?}");
    assert_eq!(o.draft_text, "hello oc");
    assert!(!o.typed);
    assert_eq!(
        styled("opencode", "┃ \u{1b}[2mType a message\u{1b}[0m").state,
        "ready"
    );
}

#[test]
fn input_row_plain_fallback_and_fold_markers() {
    let d = input_row::recognize_input_row("claude", None, "❯ hello plain\n────────");
    assert_eq!(d.state, "draft");
    assert_eq!(d.draft_text, "hello plain");
    assert_eq!(d.mode, "plain");
    assert!(!d.typed);
    assert_eq!(
        input_row::recognize_input_row("claude", None, "❯\nfoo bar").state,
        "ready"
    );
    assert_eq!(
        input_row::recognize_input_row("codex", None, "› Ask Codex to do anything").state,
        "ready"
    );
    assert_eq!(
        input_row::recognize_input_row("nosuchengine", None, "hello\nworld").state,
        "gone"
    );
    assert!(input_row::matches_fold_markers(
        &["[Pasted text #".to_string()],
        "[Pasted text #3 + 2 lines]"
    ));
    assert!(!input_row::matches_fold_markers(&[], "anything"));
    assert!(!input_row::matches_fold_markers(
        &["[Pasted text #".to_string()],
        "plain draft"
    ));
}

// ---------------------------------------------------------------------------
// pty_lock
// ---------------------------------------------------------------------------

#[test]
fn pty_lock_labels_ttl_and_sanitize() {
    assert_eq!(pty_lock::sanitize_lock_value("a\n\u{1}b  c", 200), "a b c");
    let mut labels = Map::new();
    labels.insert("codinghub.pty_lock".into(), Value::String("reason".into()));
    labels.insert("codinghub.pty_lock_at".into(), Value::String("1000".into()));
    let info = pty_lock::parse_pty_lock_from_labels(&labels, 2_000).unwrap();
    assert_eq!(info.reason, "reason");
    assert_eq!(info.ttl_ms, pty_lock::PTY_LOCK_DEFAULT_TTL_MS);
    labels.insert("codinghub.pty_lock_ttl".into(), Value::String("500".into()));
    assert!(pty_lock::parse_pty_lock_from_labels(&labels, 2_000).is_none());
    let empty: Map<String, Value> = Map::new();
    assert!(pty_lock::parse_pty_lock_from_labels(&empty, 2_000).is_none());
}

#[test]
fn pty_lock_acquire_release_send_combo() {
    let runner = FakeHc::default();
    let acquired = pty_lock::acquire_pty_lock(&runner, "t1", "why", "msg", Some(120_000), 42);
    assert!(acquired.ok);
    assert_eq!(acquired.locked_at, 42);
    let calls = runner.calls();
    assert_eq!(calls[0][0], "label");
    assert!(
        calls[0]
            .iter()
            .any(|a| a == "codinghub.pty_lock_ttl=120000")
    );

    let released = pty_lock::release_pty_lock(&runner, "t1");
    assert!(released.ok);
    assert!(
        runner
            .calls()
            .last()
            .unwrap()
            .iter()
            .any(|a| a == "codinghub.pty_lock=")
    );

    let combo = FakeHc::default();
    let sent = pty_lock::send_with_pty_lock(
        &combo,
        "t1",
        "payload",
        &pty_lock::SendWithLockOpts {
            mode: "tui",
            now_ms: 7,
            ..Default::default()
        },
    );
    assert!(sent.sent.is_ok());
    assert!(!sent.lock_kept);
    // label(lock) + keys(ctrl+u) + send + label(unlock)
    assert_eq!(combo.calls().len(), 4);
    assert!(combo.calls()[1].iter().any(|a| a == "ctrl+u"));
    assert!(combo.calls()[2].iter().any(|a| a == "payload"));
}

#[test]
fn pty_lock_stash_files_0600_no_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join("sub")
        .join(pty_lock::STASHED_DRAFT_FILENAME);
    assert!(!pty_lock::write_stashed_draft(&path, "   "));
    assert!(pty_lock::write_stashed_draft(&path, "draft body"));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(!pty_lock::write_stashed_draft(&path, "overwrite attempt"));
    assert_eq!(pty_lock::read_stashed_draft(&path), "draft body");
    assert!(pty_lock::clear_stashed_draft(&path));
    assert_eq!(pty_lock::read_stashed_draft(&path), "");
    assert!(!pty_lock::clear_stashed_draft(&path));
}

#[test]
fn pty_lock_inspect_extract_and_capture() {
    let screen = render_claude("captured draft");
    let inspected = pty_lock::inspect_prompt_draft_from_screen(&screen, "claude");
    assert_eq!(inspected.state, "draft", "{inspected:?}");
    assert_eq!(inspected.draft, "captured draft");
    assert_eq!(
        pty_lock::extract_prompt_draft_from_screen(&screen, "claude"),
        "captured draft"
    );
    let ph = render_claude("Type your message");
    let ph_inspected = pty_lock::inspect_prompt_draft_from_screen(&ph, "claude");
    assert_eq!(ph_inspected.state, "placeholder", "{ph_inspected:?}");
    assert_eq!(
        pty_lock::extract_prompt_draft_from_screen(&ph, "claude"),
        ""
    );

    let dir = tempfile::tempdir().unwrap();
    let stash = dir.path().join("draft.txt");
    let runner = FakeHc::default();
    runner.queue(ok_result(
        &json!({
            "state": "live", "status": { "state": "idle" },
        })
        .to_string(),
    ));
    runner.queue(ok_result(&screen));
    let captured = pty_lock::capture_and_clear_terminal_draft(
        &runner,
        "t1",
        &pty_lock::CaptureOpts {
            engine: "claude",
            stash_path: Some(&stash),
            mode: "tui",
            ..Default::default()
        },
    );
    assert_eq!(captured.draft, "captured draft", "{captured:?}");
    assert!(captured.stashed);
    assert!(captured.cleared.is_some());
    assert_eq!(pty_lock::read_stashed_draft(&stash), "captured draft");

    // Status decision failure shapes.
    let failed = HcResult {
        status: 1,
        out: String::new(),
        err: "x".into(),
        error: None,
    };
    assert_eq!(
        pty_lock::parse_terminal_status_decision(&failed, "claude")
            .reason
            .as_deref(),
        Some("hc_get_failed")
    );
    let bad_json = ok_result("not json");
    assert_eq!(
        pty_lock::parse_terminal_status_decision(&bad_json, "claude")
            .reason
            .as_deref(),
        Some("hc_get_bad_json")
    );
}

// ---------------------------------------------------------------------------
// steps/screen
// ---------------------------------------------------------------------------

#[test]
fn screen_pair_history_and_text_oracles() {
    let mut transport = FakeScreenTransport::new(&render_claude("hello screen"));
    let pair = screen_step::read_screen_pair(&transport, "t1", "claude");
    assert!(pair.error.is_none(), "{pair:?}");
    assert_eq!(pair.rec.state, "draft");
    assert_eq!(pair.rec.draft_text, "hello screen");
    assert!(pair.rec.typed);
    assert_eq!(pair.plain, "hello screen");

    let circuit = FakeScreenTransport {
        circuit: true,
        ..FakeScreenTransport::new("")
    };
    let blocked = screen_step::read_screen_pair(&circuit, "t1", "claude");
    assert_eq!(blocked.error.as_deref(), Some("circuit_open"));

    transport.history = "history text".to_string();
    assert_eq!(
        screen_step::read_history(&transport, "t1").as_deref(),
        Some("history text")
    );

    assert_eq!(screen_step::normalize_text("a  b\n c \n\n d"), "a b c d");
    assert_eq!(screen_step::stable_text("a  b \n c\t"), "a  b\n c");

    let history = "› sent marker line\n› ";
    assert!(screen_step::history_marker_above_composer(
        history,
        "codex",
        "sent marker"
    ));
    let in_box = "old line\n› current marker";
    assert!(!screen_step::history_marker_above_composer(
        in_box,
        "codex",
        "current marker"
    ));
    assert!(!screen_step::history_marker_outside_screen(
        history,
        Some("› sent marker"),
        "codex",
        "sent marker"
    ));
    assert!(screen_step::history_marker_outside_screen(
        history,
        Some("› clean"),
        "codex",
        "sent marker"
    ));

    let sent = "› hello world\n\n› ";
    assert!(screen_step::history_has_complete_user_block(
        sent,
        "codex",
        "hello world"
    ));
    let assistant = "● hello world\n\n› ";
    assert!(!screen_step::history_has_complete_user_block(
        assistant,
        "codex",
        "hello world"
    ));
}

#[test]
fn screen_clear_and_paste_verified() {
    let spec = lib::get_input_spec("claude");
    let transport = FakeScreenTransport::new(&render_claude("to clear"));
    let renewals = Arc::new(AtomicU32::new(0));
    let renewals2 = renewals.clone();
    let cleared = screen_step::clear_input(&transport, "t1", "claude", &spec, &move || {
        renewals2.fetch_add(1, Ordering::Relaxed);
    });
    assert_eq!(cleared, Ok("cleared".to_string()));
    assert!(renewals.load(Ordering::Relaxed) >= 1);

    let pasted =
        screen_step::paste_draft_verified(&transport, "t1", "claude", &spec, "verified draft");
    assert!(pasted.ok, "{pasted:?}");
    assert_eq!(pasted.verified_via.as_deref(), Some("exact"));
}

// ---------------------------------------------------------------------------
// steps/lock
// ---------------------------------------------------------------------------

#[test]
fn deliver_lock_lifecycle_and_steal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t0 = 1_700_000_000_000i64;
    let live_pid = std::process::id();
    let got = lock_step::acquire_deliver_lock(root, "leader", t0, live_pid, &Default::default());
    assert!(got.ok, "{got:?}");
    assert!(!got.stole);
    let token = got.token.clone().unwrap();
    assert!(lock_step::has_fresh_deliver_lock(
        root,
        "leader",
        t0 + 1_000
    ));
    assert!(!lock_step::has_fresh_deliver_lock(
        root,
        "leader",
        t0 + 130_000
    ));

    let busy =
        lock_step::acquire_deliver_lock(root, "leader", t0 + 1_000, 222, &Default::default());
    assert_eq!(busy.error.as_deref(), Some("lock_busy"));

    let wrong = lock_step::release_deliver_lock(root, "leader", 999, Some(&token), 150);
    assert!(!wrong.released);
    assert!(wrong.mismatch);

    // Stale steal after TTL expiry.
    let stolen =
        lock_step::acquire_deliver_lock(root, "leader", t0 + 120_001, 222, &Default::default());
    assert!(stolen.ok, "{stolen:?}");
    assert!(stolen.stole);

    let released =
        lock_step::release_deliver_lock(root, "leader", 222, stolen.token.as_deref(), 150);
    assert!(released.released);

    // Owner-alive: this process lives; an impossible pid does not.
    let me = lock_step::DeliverLockRecord {
        pid: std::process::id(),
        owner: "courier".into(),
        at: t0,
        token: None,
        proc_start: None,
    };
    assert!(lock_step::deliver_lock_owner_alive(&me, t0 + 1));
    let ghost = lock_step::DeliverLockRecord {
        pid: 2_000_000_000,
        owner: "courier".into(),
        at: t0,
        token: None,
        proc_start: None,
    };
    assert!(!lock_step::deliver_lock_owner_alive(&ghost, t0 + 1));
}

#[test]
fn deliver_lock_renew_and_phase_labels() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t0 = 1_700_000_000_000i64;
    let got = lock_step::acquire_deliver_lock(root, "leader", t0, 4242, &Default::default());
    assert!(got.ok);
    let runner = FakeHc::default();
    let mut state = lock_step::RenewState {
        last_renew_ms: t0,
        token: got.token.clone(),
    };
    // Not due yet.
    assert!(!lock_step::renew_locks(
        &runner,
        root,
        "leader",
        &mut state,
        None,
        None,
        t0 + 1_000,
        4242
    ));
    assert!(lock_step::renew_locks(
        &runner,
        root,
        "leader",
        &mut state,
        None,
        None,
        t0 + 30_000,
        4242
    ));
    let rec = lock_step::read_deliver_lock(root, "leader").unwrap();
    assert_eq!(rec.at, t0 + 30_000);
    assert_eq!(rec.token, got.token);

    let phase = lock_step::set_mail_phase_labels(&runner, "t1", "locked", t0 + 10_000);
    assert!(phase.is_ok());
    assert!(
        runner
            .calls()
            .last()
            .unwrap()
            .iter()
            .any(|a| a == "codinghub.mail_phase=locked")
    );
    let cleared = lock_step::set_mail_phase_labels(&runner, "t1", "", 0);
    assert!(cleared.is_ok());
    assert!(
        runner
            .calls()
            .last()
            .unwrap()
            .iter()
            .any(|a| a == "codinghub.mail_until=")
    );
}

// ---------------------------------------------------------------------------
// steps/stash
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeStashDeps {
    now: i64,
    state: String,
    draft_text: String,
    history: Option<String>,
    paste_ok: bool,
    paste_via: Option<String>,
    /// Failure reason reported when `paste_ok` is false (default paste_failed).
    paste_reason: Option<String>,
    roster: Option<(Option<String>, String)>,
    /// Gate typed-input evidence returned by `saw_typed_input`.
    saw_typed: bool,
    /// Circuit-breaker state returned by `is_circuit_open`.
    circuit_open: bool,
    /// Rotate state returned by `rotating_state`.
    rotating: Option<String>,
    /// `status.state` returned by `safe_get` (empty means `idle`).
    get_status_state: String,
    /// Terminal every screen/paste call must address (fails on wrong address).
    expected_term: String,
    paste_terms: Mutex<Vec<String>>,
    saw_terms: Mutex<Vec<String>>,
    logs: Mutex<Vec<(String, String, String, String)>>,
}

impl FakeStashDeps {
    fn new(now: i64) -> Self {
        Self {
            now,
            state: "draft".into(),
            draft_text: String::new(),
            history: None,
            paste_ok: true,
            paste_via: Some("exact".into()),
            paste_reason: None,
            roster: None,
            saw_typed: false,
            circuit_open: false,
            rotating: None,
            get_status_state: String::new(),
            expected_term: "t1".to_string(),
            paste_terms: Mutex::new(Vec::new()),
            saw_terms: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        }
    }
    fn assert_term(&self, term: &str) {
        assert_eq!(
            term,
            self.expected_term.as_str(),
            "fake stash terminal addressed wrong"
        );
    }
    fn log_has(&self, event: &str, reason: &str) -> bool {
        self.logs
            .lock()
            .unwrap()
            .iter()
            .any(|(_, ev, _, rs)| ev == event && rs == reason)
    }
}

impl stash_step::StashDeps for FakeStashDeps {
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn is_circuit_open(&self, _term: &str) -> bool {
        self.circuit_open
    }
    fn safe_get(&self, term: &str) -> Value {
        self.assert_term(term);
        let word = if self.get_status_state.is_empty() {
            "idle"
        } else {
            self.get_status_state.as_str()
        };
        json!({
            "address": term, "name": term, "state": "live",
            "status": { "state": word }, "labels": {},
        })
    }
    fn read_screen_pair(&self, term: &str, _engine: &str) -> stash_step::StashScreenPair {
        self.assert_term(term);
        stash_step::StashScreenPair {
            error: None,
            state: self.state.clone(),
            draft_text: self.draft_text.clone(),
        }
    }
    fn read_history(&self, term: &str) -> Option<String> {
        self.assert_term(term);
        self.history.clone()
    }
    fn paste_draft_verified(
        &self,
        term: &str,
        _engine: &str,
        _text: &str,
    ) -> screen_step::PasteDraftVerified {
        self.assert_term(term);
        self.paste_terms.lock().unwrap().push(term.to_string());
        screen_step::PasteDraftVerified {
            ok: self.paste_ok,
            reason: if self.paste_ok {
                None
            } else {
                Some(
                    self.paste_reason
                        .clone()
                        .unwrap_or_else(|| "paste_failed".to_string()),
                )
            },
            phase: None,
            verified_via: self.paste_via.clone(),
        }
    }
    fn append_mail_log(
        &self,
        _root: &Path,
        role: &str,
        event: &str,
        fields: &stash_step::StashLogFields,
    ) {
        self.logs.lock().unwrap().push((
            role.to_string(),
            event.to_string(),
            fields.id.clone(),
            fields.reason.clone(),
        ));
    }
    fn roster_term_engine(&self, _root: &Path, _role: &str) -> Option<(Option<String>, String)> {
        self.roster.clone()
    }
    fn saw_typed_input(&self, term: &str, _since_ms: i64) -> bool {
        self.assert_term(term);
        self.saw_terms.lock().unwrap().push(term.to_string());
        self.saw_typed
    }
    fn rotating_state(
        &self,
        _root: &Path,
        _role: &str,
        _labels: &Map<String, Value>,
    ) -> Option<String> {
        self.rotating.clone()
    }
}

#[test]
fn stash_create_read_update_mark_copied() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = 1_700_000_000_000i64;
    let id = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "draft body",
        "stashed",
        Some("n1"),
        Some("claude"),
        now,
        Some(true),
    )
    .unwrap();
    let record = stash_step::read_stash(root, "leader", &id).unwrap();
    assert_eq!(record.text, "draft body");
    assert_eq!(record.meta.state, "stashed");
    assert_eq!(record.meta.mail_id.as_deref(), Some("n1"));
    for p in [&record.md_path, &record.json_path] {
        let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", p.display());
    }
    assert_eq!(stash_step::list_stashes(root, "leader").len(), 1);

    let deps = FakeStashDeps::new(now + 5_000);
    let marked = stash_step::mark_copied(&deps, root, &id);
    assert!(marked.ok, "{marked:?}");
    let after = stash_step::read_stash(root, "leader", &id).unwrap();
    assert_eq!(after.meta.copied_at, Some(now + 5_000));
    assert_eq!(
        stash_step::mark_copied(&deps, root, "missing-id")
            .error
            .as_deref(),
        Some("not_found")
    );
}

#[test]
fn stash_sweep_age_screen_match_and_manual_clear_skip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = 1_700_000_000_000i64;
    // 25h-old stash sweeps by age even with no roster/screen.
    let old = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "old draft",
        "stashed",
        None,
        Some("claude"),
        now - 25 * 60 * 60 * 1000,
        Some(true),
    )
    .unwrap();
    let fresh = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "hello draft",
        "stashed",
        None,
        Some("claude"),
        now,
        Some(true),
    )
    .unwrap();
    let manual = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "manual draft",
        "manual_clear",
        None,
        Some("claude"),
        now - 25 * 60 * 60 * 1000,
        Some(true),
    )
    .unwrap();

    let mut deps = FakeStashDeps::new(now);
    deps.draft_text = "hello draft".into();
    deps.roster = Some((Some("t1".into()), "claude".into()));
    let swept = stash_step::sweep_stashes(&deps, root);
    assert!(swept.skipped.is_none());
    let reasons: Vec<String> = swept.deleted.iter().map(|d| d.reason.clone()).collect();
    assert!(reasons.contains(&"age_24h".to_string()), "{reasons:?}");
    assert!(reasons.contains(&"screen_match".to_string()), "{reasons:?}");
    assert!(stash_step::read_stash(root, "leader", &old).is_none());
    assert!(stash_step::read_stash(root, "leader", &fresh).is_none());
    // manual_clear never participates in sweep deletions.
    assert!(stash_step::read_stash(root, "leader", &manual).is_some());
}

#[test]
fn stash_restore_manual_clear_residue_deletes_without_paste() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = 1_700_000_000_000i64;
    let id = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "[邮局] 你有新信 〔通知 n9〕",
        "manual_clear",
        None,
        Some("claude"),
        now,
        Some(true),
    )
    .unwrap();
    let deps = FakeStashDeps::new(now);
    let restored =
        stash_step::restore_manual_clear_stash(&deps, root, "leader", "t1", "claude", Some("t1"));
    assert!(restored.is_empty());
    assert!(stash_step::read_stash(root, "leader", &id).is_none());
    assert!(
        deps.logs
            .lock()
            .unwrap()
            .iter()
            .any(|(_, ev, _, reason)| ev == "stash_deleted" && reason == "courier_notify_residue")
    );
}

// ---------------------------------------------------------------------------
// steps/slash_probe
// ---------------------------------------------------------------------------

#[test]
fn slash_probe_disabled_zero_keystrokes() {
    let deps = FakeSlashDeps {
        screens: Mutex::new(VecDeque::new()),
        paste_ok: true,
        paste_texts: Mutex::new(Vec::new()),
        keys_log: Mutex::new(Vec::new()),
        keys_error: None,
        sleeps: Mutex::new(0),
    };
    let member = SlashMember {
        engine: "codex".into(),
        hc_term: Some("t1".into()),
        term: None,
    };
    let spec = lib::get_input_spec("codex");
    let opts = SlashProbeOpts {
        slash_enabled: Some(false),
        ..Default::default()
    };
    let result = slash_probe::probe_slash_empty_box(&deps, &member, &spec, &opts);
    assert!(result.skipped);
    assert!(result.ok);
    assert!(deps.paste_texts.lock().unwrap().is_empty());
    assert!(deps.keys_log.lock().unwrap().is_empty());
}

#[test]
fn slash_probe_enabled_menu_and_backspace() {
    let mut screens = VecDeque::new();
    screens.push_back(SlashReadOutcome {
        text: "› 1. gpt-5\n? for shortcuts".into(),
        error: None,
    });
    screens.push_back(SlashReadOutcome {
        text: "› \n? for shortcuts".into(),
        error: None,
    });
    let deps = FakeSlashDeps {
        screens: Mutex::new(screens),
        paste_ok: true,
        paste_texts: Mutex::new(Vec::new()),
        keys_log: Mutex::new(Vec::new()),
        keys_error: None,
        sleeps: Mutex::new(0),
    };
    let member = SlashMember {
        engine: "codex".into(),
        hc_term: Some("t1".into()),
        term: None,
    };
    let spec = lib::get_input_spec("codex");
    let opts = SlashProbeOpts {
        slash_enabled: Some(true),
        ..Default::default()
    };
    let result = slash_probe::probe_slash_empty_box(&deps, &member, &spec, &opts);
    assert!(result.ok, "{result:?}");
    assert!(result.menu_detected);
    assert!(result.restored);
    assert_eq!(
        deps.paste_texts.lock().unwrap().clone(),
        vec!["/".to_string()]
    );
    assert_eq!(
        deps.keys_log.lock().unwrap().clone(),
        vec![vec!["backspace".to_string()]]
    );

    // Backspace failure surfaces its reason without faking a restore.
    let mut screens2 = VecDeque::new();
    screens2.push_back(SlashReadOutcome {
        text: "› 1. gpt-5".into(),
        error: None,
    });
    let failing = FakeSlashDeps {
        screens: Mutex::new(screens2),
        paste_ok: true,
        paste_texts: Mutex::new(Vec::new()),
        keys_log: Mutex::new(Vec::new()),
        keys_error: Some("boom".into()),
        sleeps: Mutex::new(0),
    };
    let failed = slash_probe::probe_slash_empty_box(&failing, &member, &spec, &opts);
    assert!(!failed.ok);
    assert_eq!(failed.reason.as_deref(), Some("backspace_failed_boom"));
}

// ---------------------------------------------------------------------------
// C1434/C1435 hardening: hc, config, stash guard, ANSI, paste anchor
// ---------------------------------------------------------------------------

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn hc_with_bin_large_output_no_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let bin = write_exec_script(
        dir.path(),
        "hc-big",
        "#!/bin/sh\nhead -c 200000 /dev/zero | tr '\\0' 'x'\nhead -c 150000 /dev/zero | tr '\\0' 'y' >&2\nexit 0\n",
    );
    let r = hc::hc_with_bin(Some(&bin), &["ls".to_string()], 15_000);
    assert_eq!(r.status, 0);
    assert!(r.error.is_none(), "{:?}", r.err.len());
    assert_eq!(r.out.len(), 200_000);
    assert_eq!(r.err.len(), 150_000);
    assert!(r.out.bytes().all(|b| b == b'x'));
    assert!(r.err.bytes().all(|b| b == b'y'));
}

#[test]
fn hc_get_not_found_contiguous_only() {
    let outcome = |err: &str| {
        hc::parse_hc_get_result(HcResult {
            status: 1,
            out: String::new(),
            err: err.to_string(),
            error: None,
        })
    };
    assert!(!outcome("not ok, found x").not_found);
    for text in ["not\tfound", "not_found", "not found"] {
        let o = outcome(text);
        assert!(o.not_found, "{text}");
        assert_eq!(o.error.as_deref(), Some("not_found"), "{text}");
    }
}

#[test]
fn hc_system_home_dir_no_fake_fallback() {
    let home = hc::system_home_dir();
    assert_ne!(home, "/tmp");
    assert_ne!(home, "/home/bogus");
    assert!(!home.starts_with("/home/bogus"), "{home}");
    // The passwd home for this uid is the ground truth (when discoverable).
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|first| first.parse::<u32>().ok())
        });
    if let (Some(uid), Ok(passwd)) = (uid, std::fs::read_to_string("/etc/passwd")) {
        let expected = passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 6 && fields[2].parse::<u32>().ok() == Some(uid) {
                Some(fields[5].trim().to_string())
            } else {
                None
            }
        });
        match expected.filter(|s| !s.is_empty()) {
            Some(expected) => {
                assert!(
                    !home.is_empty(),
                    "passwd home exists but lookup returned empty"
                );
                assert_eq!(home, expected);
            }
            None => assert_eq!(home, ""),
        }
    }
}

#[test]
fn hc_strip_ansi_unterminated_and_empty_sgr() {
    // Unterminated OSC/CSI stay literal; terminated sequences still strip.
    assert_eq!(
        hc::strip_ansi("\u{1b}]0;title draft"),
        "\u{1b}]0;title draft"
    );
    assert_eq!(hc::strip_ansi("\u{1b}[31"), "\u{1b}[31");
    assert_eq!(hc::strip_ansi("a\u{1b}]0;t\u{7}b"), "ab");
    assert_eq!(hc::strip_ansi("x\u{1b}[31my"), "xy");
    // Empty SGR parameter sequence is still a complete CSI and is stripped.
    assert_eq!(hc::strip_ansi("\u{1b}[;31mred"), "red");
}

#[test]
fn screen_from_ansi_empty_sgr_and_unterminated() {
    // `ESC[;31m`: the empty first parameter is 0 (reset), then 31 (red fg).
    let scr = input_row::screen_from_ansi("\u{1b}[2m\u{1b}[;31mX");
    let cell = &scr.rows[0].cells[0];
    assert_eq!(cell.ch, 'X');
    assert!(!cell.dim, "empty SGR param must reset dim: {cell:?}");
    assert!(!cell.fg_default);
    assert_eq!(cell.fg.as_deref(), Some("31"));
    // `ESC[m` alone is a full reset.
    let scr2 = input_row::screen_from_ansi("\u{1b}[2m\u{1b}[mY");
    let cell2 = &scr2.rows[0].cells[0];
    assert_eq!(cell2.ch, 'Y');
    assert!(!cell2.dim);
    assert!(cell2.fg_default);
    // Unterminated OSC/CSI remain literal text (nothing swallowed).
    let osc = input_row::screen_from_ansi("\u{1b}]0;title draft");
    assert_eq!(osc.rows[0].text, "\u{1b}]0;title draft");
    let csi = input_row::screen_from_ansi("\u{1b}[31");
    assert_eq!(csi.rows[0].text, "\u{1b}[31");
    // Terminated OSC still strips.
    let ok = input_row::screen_from_ansi("a\u{1b}]0;t\u{7}b");
    assert_eq!(ok.rows[0].text, "ab");
}

#[test]
fn input_row_recognizers_pi_powerline_claude_ide_agy_dim() {
    // pi powerline box.
    let upper = format!(" ↑{}", "─".repeat(10));
    let lower = format!(" ↓{}", "─".repeat(10));
    let p = styled("pi", &format!("{upper}\n > hello pi powerline\n{lower}"));
    assert_eq!(p.state, "draft", "{p:?}");
    assert_eq!(p.draft_text, "hello pi powerline");
    assert!(p.typed);

    // claude IDE pill after the prompt is not input text.
    let rule8 = "─".repeat(8);
    let tagged = styled(
        "claude",
        &format!("{rule8}\n❯ [⧉ my-tag] hello ide\n{rule8}"),
    );
    assert_eq!(tagged.state, "draft", "{tagged:?}");
    assert_eq!(tagged.draft_text, "hello ide");
    let only_tag = styled("claude", &format!("{rule8}\n❯ [⧉ my-tag]\n{rule8}"));
    assert_eq!(only_tag.state, "ready", "{only_tag:?}");

    // agy dim placeholder box is ready, never a draft.
    let rule14 = "─".repeat(14);
    let dim = styled(
        "agy",
        &format!("{rule14}\n> \u{1b}[2mSomething custom hint\u{1b}[0m\n{rule14}"),
    );
    assert_eq!(dim.state, "ready", "{dim:?}");
}

#[test]
fn config_bad_engine_does_not_break_others() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engines.json");
    let body = json!({
        "engines": {
            "valid": { "mail": {
                "adapter": "pty", "clear": ["ctrl+u"], "foldChars": 123,
                "foldMarkers": ["[X"], "channels": ["watch", "pty"],
                "retryWaitMs": 111, "maxFailRounds": 2, "unreadAlertMs": 222,
                "slashProbe": true, "channel": { "pty": { "enabled": true } }
            } },
            "broken": { "mail": {
                "adapter": 123, "clear": "nope", "foldChars": "nope",
                "channels": [123], "slashProbe": "yes"
            } },
            "nomail": { "input": {} }
        }
    });
    std::fs::write(&path, body.to_string()).unwrap();

    let map = codinghub_mail::config::load_raw_engines_mail_map(Some(&path))
        .expect("one broken engine must not fail the whole map");
    let valid = &map["valid"];
    assert_eq!(valid.adapter, "pty");
    assert_eq!(valid.clear, vec!["ctrl+u".to_string()]);
    assert_eq!(valid.fold_chars, 123);
    assert_eq!(valid.channels, vec!["watch".to_string(), "pty".to_string()]);
    assert_eq!(valid.retry_wait_ms, 111);
    assert_eq!(valid.max_fail_rounds, 2);
    assert_eq!(valid.unread_alert_ms, 222);
    assert!(valid.slash_probe);

    let broken = &map["broken"];
    assert_eq!(broken.adapter, "pty");
    assert_eq!(broken.clear, vec!["ctrl+u".to_string(); 5]);
    assert_eq!(broken.fold_chars, 2000);
    assert!(broken.channels.is_empty());
    assert!(!broken.slash_probe);

    // Engine present without a mail section gets the PTY default.
    let missing = codinghub_mail::config::load_engine_mail_config("nomail", Some(&path))
        .expect("engine without mail returns the PTY default");
    assert_eq!(missing.adapter, "pty");
    assert_eq!(missing.fold_chars, 2000);
    assert_eq!(missing.clear, vec!["ctrl+u".to_string(); 5]);
    assert!(missing.fold_markers.is_empty());

    let broken_one = codinghub_mail::config::load_engine_mail_config("broken", Some(&path))
        .expect("broken engine falls back per-field");
    assert!(!broken_one.slash_probe);
    assert_eq!(broken_one.fold_chars, 2000);

    // A wholly absent engine is still an error.
    assert!(codinghub_mail::config::load_engine_mail_config("absent-engine", Some(&path)).is_err());
}

static TEST_GUARD_ENV_LOCK: Mutex<()> = Mutex::new(());

/// Runs `f` with test-guard env pointing at a fake registry that registers
/// one temp root as a real project. The previous env values are restored
/// afterwards (even on panic); other parallel tests use disjoint temp roots
/// that the fake registry does not register, so the guard stays inert there.
fn with_real_registry_env<F: FnOnce()>(registry: &Path, f: F) {
    let _lock = TEST_GUARD_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let keys = [
        "CODINGHUB_TEST",
        "CODINGHUB_TEST_GUARD_DISABLE",
        "CODINGHUB_TEST_REAL_REGISTRY",
    ];
    let saved: Vec<(&str, Option<String>)> =
        keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    // SAFETY: env mutation is serialized by TEST_GUARD_ENV_LOCK for the whole
    // closure window and every touched key is restored before returning.
    unsafe {
        std::env::set_var("CODINGHUB_TEST", "1");
        std::env::remove_var("CODINGHUB_TEST_GUARD_DISABLE");
        std::env::set_var("CODINGHUB_TEST_REAL_REGISTRY", registry);
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    // SAFETY: same serialized window as above; restores the exact prior values.
    unsafe {
        for (key, value) in saved {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

fn write_fake_registry(path: &Path, real_root: &Path) {
    let body = json!({ "projects": [{ "dir": real_root.to_string_lossy() }] }).to_string();
    std::fs::write(path, body).unwrap();
}

fn make_stash_record(
    root: &Path,
    now: i64,
    text: &str,
    state: &str,
    confirmed: Option<bool>,
) -> stash_step::StashRecord {
    let id = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        text,
        state,
        Some(&format!("mail{now}")),
        Some("claude"),
        now,
        confirmed,
    )
    .expect("create stash");
    stash_step::read_stash(root, "leader", &id).expect("read stash")
}

fn stash_meta_state(root: &Path, id: &str) -> Option<String> {
    stash_step::read_stash(root, "leader", id).map(|r| r.meta.state)
}

#[test]
fn stash_utf16_chars_and_test_guard() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = 1_700_000_100_000i64;
    assert_eq!("😀".encode_utf16().count(), 2);
    let id = stash_step::create_stash(
        root,
        "leader",
        Some("t1"),
        "😀😀a",
        "stashed",
        Some("n1"),
        Some("claude"),
        now,
        Some(true),
    )
    .unwrap();
    let record = stash_step::read_stash(root, "leader", &id).unwrap();
    assert_eq!(record.meta.chars, 5, "chars must be the UTF-16 count");
    let raw = std::fs::read_to_string(&record.json_path).unwrap();
    assert!(raw.contains("\"chars\": 5"), "{raw}");

    // Test-guard: writes/deletes against a registered real root are refused.
    let real_dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("projects.json");
    write_fake_registry(&registry, real_dir.path());
    let guarded_id = stash_step::create_stash(
        real_dir.path(),
        "leader",
        Some("t1"),
        "guarded draft",
        "stashed",
        None,
        Some("claude"),
        now,
        Some(true),
    )
    .unwrap();
    with_real_registry_env(&registry, || {
        assert!(
            stash_step::create_stash(
                real_dir.path(),
                "leader",
                Some("t1"),
                "blocked draft",
                "stashed",
                None,
                Some("claude"),
                now + 999,
                Some(true),
            )
            .is_none(),
            "create_stash must abort on a guarded root"
        );
        assert_eq!(stash_step::list_stashes(real_dir.path(), "leader").len(), 1);
        let mut patch = Map::new();
        patch.insert("state".to_string(), Value::String("card".to_string()));
        assert!(
            !stash_step::update_stash_meta(real_dir.path(), "leader", &guarded_id, &patch),
            "update_stash_meta must abort on a guarded root"
        );
        stash_step::delete_stash_files(real_dir.path(), "leader", &guarded_id);
        assert!(
            stash_step::read_stash(real_dir.path(), "leader", &guarded_id).is_some(),
            "delete_stash_files must not delete on a guarded root"
        );
    });
}

#[test]
fn deliver_lock_test_guard_blocks_writes() {
    let dir = tempfile::tempdir().unwrap();
    let real_dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("projects.json");
    write_fake_registry(&registry, real_dir.path());
    let t0 = 1_700_000_200_000i64;
    let got =
        lock_step::acquire_deliver_lock(real_dir.path(), "leader", t0, 4242, &Default::default());
    assert!(got.ok, "{got:?}");
    let token = got.token.clone().unwrap();
    let mut state = lock_step::RenewState {
        last_renew_ms: t0,
        token: got.token.clone(),
    };
    with_real_registry_env(&registry, || {
        let acquired = lock_step::acquire_deliver_lock(
            real_dir.path(),
            "leader",
            t0 + 1_000,
            9999,
            &Default::default(),
        );
        assert!(!acquired.ok, "acquire must abort on a guarded root");
        assert!(acquired.error.is_some());
        assert!(
            !lock_step::renew_locks(
                &FakeHc::default(),
                real_dir.path(),
                "leader",
                &mut state,
                None,
                None,
                t0 + 60_000,
                4242,
            ),
            "renew must abort on a guarded root"
        );
        let released =
            lock_step::release_deliver_lock(real_dir.path(), "leader", 4242, Some(&token), 150);
        assert!(!released.ok, "release must abort on a guarded root");
        assert!(!released.released);
    });
    // Guard lifted: the lock is still ours and release works again.
    let released =
        lock_step::release_deliver_lock(real_dir.path(), "leader", 4242, Some(&token), 150);
    assert!(released.released, "{released:?}");
}

#[test]
fn lib_utf16_anchor_and_placeholder_thresholds() {
    // Two astral chars are 4 UTF-16 units: a valid anchor (chars count is 2).
    assert_eq!(
        lib::extract_submit_anchor(Some("😀😀")).as_deref(),
        Some("😀😀")
    );
    // JS `slice(0, 24)` cuts by UTF-16 units: 13 emoji become 12.
    let thirteen = "😀".repeat(13);
    assert_eq!(
        lib::extract_submit_anchor(Some(&thirteen)).as_deref(),
        Some("😀".repeat(12).as_str())
    );
    assert_eq!(lib::extract_submit_anchor(Some("😀a")), None);

    let cand = "😀".repeat(10);
    let truncated_spec = lib::normalize_input_spec(Some(&json!({
        "placeholder": {
            "truncatedCandidates": [cand.clone()],
            "minTruncatedChars": 18, "minTruncatedRatio": 0.5
        }
    })));
    assert!(lib::is_placeholder(&format!("{cand}..."), &truncated_spec));

    let unsafe_spec = lib::normalize_input_spec(Some(&json!({
        "placeholder": {
            "unsafeCandidates": [cand.clone()],
            "minTruncatedChars": 18, "minTruncatedRatio": 0.5
        }
    })));
    assert!(lib::is_unsafe_placeholder(
        &format!("{cand}…"),
        &unsafe_spec
    ));
}

#[test]
fn lib_sgr_residue_chain_keeps_entire_chain_and_region_clamp() {
    // One out-of-bounds token poisons the whole contiguous chain.
    let bad_then_good = "x [<999;1;1M [<0;1;2M y";
    assert_eq!(lib::strip_sgr_mouse_noise(bad_then_good), bad_then_good);
    let good_then_bad = "[<0;1;2M [<999;1;1M";
    assert_eq!(lib::strip_sgr_mouse_noise(good_then_bad), good_then_bad);
    // A fully valid chain still strips as one piece.
    assert_eq!(lib::strip_sgr_mouse_noise("x [<0;1;2M [<0;3;4M y"), "x  y");
    // end_row < prompt_row clamps to prompt_row (JS), not the screen end.
    let rows = vec![
        "row0 [<0;1;1M".to_string(),
        "row1 clean".to_string(),
        "row2 [<0;1;1M".to_string(),
    ];
    assert!(!lib::input_region_has_sgr_noise(&rows, 1, 0));
    assert!(lib::input_region_has_sgr_noise(&rows, 1, 2));
    assert!(lib::input_region_has_sgr_noise(&rows, 1, -1));
}

#[test]
fn lib_ascii_regex_and_box_trim() {
    let spec = lib::get_input_spec("claude");
    // A non-ASCII digit is not `\d` in JS: this row is a draft, not a menu.
    let screen = format!("{}\n❯ ٣. option\n{}", "─".repeat(8), "─".repeat(8));
    let loc = lib::locate_input(&screen, &spec);
    assert_eq!(loc.state, "draft", "{loc:?}");
    assert_eq!(loc.text, "٣. option");

    // `\w`/`\b` are ASCII: `é` is not a word char, so the custom prompt
    // prefix cannot match at `é>`, while `a>` still matches.
    let custom_val = json!({ "prompt": { "prefix": r"^\w+\b", "glyphs": [">"] } });
    let custom = lib::normalize_input_spec(Some(&custom_val));
    let re = lib::build_prompt_regex(&custom).expect("custom prompt regex");
    assert!(re.is_match("a> hi"));
    assert!(!re.is_match("é> hi"));

    // NBSP + FEFF between the box char and the status word are whitespace:
    // the status row is skipped/limits the body like a plain-space row.
    let oc_spec = lib::get_input_spec("opencode");
    let screen = "┃ hello draft\n┃\u{a0}\u{feff}Build auto · model";
    let loc = lib::locate_input(screen, &oc_spec);
    assert_eq!(loc.state, "draft", "{loc:?}");
    assert_eq!(loc.text, "hello draft");
}

#[test]
fn lib_paste_fold_softwrap_truncation_and_anchor() {
    let spec = lib::get_input_spec("claude");

    // Fold: the screen shows the engine's folded placeholder for 3 lines.
    let mut fold_transport = FakeTransport::new(&render_claude(""));
    fold_transport.paste_screen = Some(render_claude("[Pasted text #1 +2 lines]"));
    let folded = lib::action_paste(
        &fold_transport,
        "t1",
        "claude",
        &spec,
        "line one\nline two\nline three",
    );
    assert!(folded.ok, "{folded:?}");
    assert_eq!(folded.verified_via.as_deref(), Some("collapsed"));
    assert_eq!(
        folded.anchor,
        Some(lib::PasteAnchor {
            prompt_row: 1,
            body_end_row: 2,
        })
    );

    // Soft-wrap: one payload line wrapped across two screen rows.
    let mut soft_transport = FakeTransport::new(&render_claude(""));
    soft_transport.paste_screen = Some(render_claude("alpha beta\ngamma delta"));
    let wrapped = lib::action_paste(
        &soft_transport,
        "t1",
        "claude",
        &spec,
        "alpha beta gamma delta",
    );
    assert!(wrapped.ok, "{wrapped:?}");
    assert_eq!(wrapped.verified_via.as_deref(), Some("soft_wrap"));

    // Horizontal truncation: a true prefix ending in `…`, unverifiable.
    let mut trunc_transport = FakeTransport::new(&render_claude(""));
    trunc_transport.paste_screen = Some(render_claude("alpha beta ga…"));
    let truncated = lib::action_paste(
        &trunc_transport,
        "t1",
        "claude",
        &spec,
        "alpha beta gamma delta epsilon",
    );
    assert!(!truncated.ok, "{truncated:?}");
    assert_eq!(truncated.reason.as_deref(), Some("paste_mismatch"));
    assert_eq!(truncated.why.as_deref(), Some("verify_truncated"));
    assert!(truncated.truncated && truncated.unverifiable);
    let verify = truncated.verify.expect("verify detail preserved");
    assert_eq!(verify.prompt_row, Some(1));
    assert_eq!(
        verify.expected.as_deref(),
        Some("alpha beta gamma delta epsilon")
    );
    assert_eq!(verify.actual.as_deref(), Some("alpha beta ga…"));

    // Anchored body: an internal blank defeats locate, but the pre-paste
    // anchor collected via collectPastedInput verifies exactly; the returned
    // anchor then drives action_submit's own anchored verification.
    let anchor_transport = FakeTransport::new(&render_claude(""));
    let payload = "first line\n\nsecond line";
    let pasted = lib::action_paste(&anchor_transport, "t1", "claude", &spec, payload);
    assert!(pasted.ok, "{pasted:?}");
    assert_eq!(pasted.verified_via.as_deref(), Some("anchored_body"));
    assert_eq!(
        pasted.anchor,
        Some(lib::PasteAnchor {
            prompt_row: 1,
            body_end_row: 2,
        })
    );
    let submitted = lib::action_submit(
        &anchor_transport,
        "t1",
        "claude",
        &spec,
        Some(payload),
        pasted.anchor.as_ref(),
    );
    assert!(submitted.ok, "{submitted:?}");
    assert!(submitted.submitted);
}

#[test]
fn lib_submit_timeout_and_key_send_failure() {
    let spec = lib::get_input_spec("claude");

    let mut timeout_transport = FakeTransport::new(&render_claude("send me"));
    timeout_transport.enter_increments_turn = false;
    let timed = lib::action_submit(
        &timeout_transport,
        "t1",
        "claude",
        &spec,
        Some("send me"),
        None,
    );
    assert!(!timed.ok, "{timed:?}");
    assert_eq!(timed.reason.as_deref(), Some("submit_timeout"));
    assert!(timed.uncertain && timed.side_effect_possible);

    let mut failing = FakeTransport::new(&render_claude("send me"));
    failing.keys_fail = true;
    let failed = lib::action_submit(&failing, "t1", "claude", &spec, Some("send me"), None);
    assert!(!failed.ok, "{failed:?}");
    assert_eq!(failed.reason.as_deref(), Some("submit_transport"));
    assert!(failed.uncertain && failed.side_effect_possible);
    assert_eq!(failed.detail.as_deref(), Some("keys boom"));
    assert!(
        failing
            .keys_log
            .lock()
            .unwrap()
            .iter()
            .any(|keys| keys.iter().any(|k| k == "enter"))
    );
}

#[test]
fn lib_submit_verify_failure_preserves_detail_and_noise_why() {
    let spec = lib::get_input_spec("claude");
    let transport = FakeTransport::new(&render_claude("actual text [<0;1;2M"));
    let blocked = lib::action_submit(
        &transport,
        "t1",
        "claude",
        &spec,
        Some("different payload long"),
        None,
    );
    assert!(!blocked.ok, "{blocked:?}");
    assert_eq!(blocked.reason.as_deref(), Some("not_ready"));
    assert_eq!(blocked.why.as_deref(), Some("sgr_noise"));
    assert!(blocked.noise);
    let verify = blocked.verify.expect("verify detail preserved");
    assert_eq!(verify.prompt_row, Some(1));
    assert_eq!(verify.expected.as_deref(), Some("different payload long"));
    assert_eq!(verify.actual.as_deref(), Some("actual text"));
    assert!(verify.noise);
    // Zero keys on a failed pre-submit verification.
    assert!(transport.keys_log.lock().unwrap().is_empty());
}

#[test]
fn screen_clear_input_all_abort_reasons() {
    let spec = lib::get_input_spec("claude");

    // circuit_open
    let circuit = FakeScreenTransport {
        circuit: true,
        ..FakeScreenTransport::new("")
    };
    assert_eq!(
        screen_step::clear_input(&circuit, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_CIRCUIT_OPEN.to_string())
    );

    // terminal_absent (read failure, then dead terminal)
    let mut read_fail = FakeScreenTransport::new(&render_claude("draft text"));
    read_fail.read_fails = true;
    assert_eq!(
        screen_step::clear_input(&read_fail, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_TERMINAL_ABSENT.to_string())
    );
    let mut dead = FakeScreenTransport::new(&render_claude("draft text"));
    dead.get_state = "dead".to_string();
    assert_eq!(
        screen_step::clear_input(&dead, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_TERMINAL_ABSENT.to_string())
    );

    // manual_clear (clear keys never empty the box)
    let mut stubborn = FakeScreenTransport::new(&render_claude("draft text"));
    stubborn.clear_works = false;
    assert_eq!(
        screen_step::clear_input(&stubborn, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_MANUAL_CLEAR.to_string())
    );

    // blocked (hold-state word from the status gate)
    let mut blocked = FakeScreenTransport::new(&render_claude("draft text"));
    blocked.status_state = "blocked".to_string();
    assert_eq!(
        screen_step::clear_input(&blocked, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_BLOCKED.to_string())
    );

    // no_input_box (no recognizable prompt)
    let garbage = FakeScreenTransport::new("nothing here\nno prompt at all");
    assert_eq!(
        screen_step::clear_input(&garbage, "t1", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_NO_INPUT_BOX.to_string())
    );

    // placeholder_dropped success path (placeholder survives clear keys).
    let mut placeholder = FakeScreenTransport::new(&render_claude("Type your message"));
    placeholder.clear_works = false;
    assert_eq!(
        screen_step::clear_input(&placeholder, "t1", "claude", &spec, &|| {}),
        Ok("placeholder_dropped".to_string())
    );
}

#[test]
fn screen_fake_terminal_asserts_resolved_address() {
    let spec = lib::get_input_spec("claude");
    let mut transport = FakeScreenTransport::new(&render_claude("hello resolved"));
    transport.expected_get_term = "t1-name".to_string();
    transport.address = "t1-addr".to_string();
    transport.expected_target_term = "t1-addr".to_string();

    // Read, paste, and clear are addressed with the resolved address; the
    // fake panics if any call arrives at the unresolved name (or elsewhere).
    let pair = screen_step::read_screen_pair(&transport, "t1-name", "claude");
    assert!(pair.error.is_none(), "{pair:?}");
    assert_eq!(pair.rec.draft_text, "hello resolved");
    transport.set_screen(&render_claude(""));
    let pasted =
        screen_step::paste_draft_verified(&transport, "t1-name", "claude", &spec, "resolved draft");
    assert!(pasted.ok, "{pasted:?}");
    assert_eq!(
        screen_step::clear_input(&transport, "t1-name", "claude", &spec, &|| {}),
        Ok("cleared".to_string())
    );

    // A wrong target address is a hard failure inside the fake.
    let wrong = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = <FakeScreenTransport as screen_step::ScreenTransport>::paste_no_enter(
            &transport,
            "wrong-addr",
            "x",
        );
    }));
    assert!(wrong.is_err(), "fake must reject a wrong terminal address");

    // Breaker open only for the resolved address aborts clear as circuit_open.
    let mut circuit = FakeScreenTransport::new(&render_claude("draft text"));
    circuit.expected_get_term = "t1-name".to_string();
    circuit.address = "t1-addr".to_string();
    circuit.expected_target_term = "t1-addr".to_string();
    circuit.circuit_terms = vec!["t1-addr".to_string()];
    assert_eq!(
        screen_step::clear_input(&circuit, "t1-name", "claude", &spec, &|| {}),
        Err(screen_step::ABORT_CIRCUIT_OPEN.to_string())
    );
}

#[test]
fn stash_restore_exact_fold_pastefail_pending_and_card() {
    let now = 1_700_000_300_000i64;

    // Exact match deletes the stash.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "hello restore", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.saw_typed = true;
    let res = stash_step::restore_stashes(
        &deps,
        dir.path(),
        "leader",
        "t1",
        "claude",
        &[rec],
        now,
        None,
    );
    assert_eq!(res.restorable, vec![id.clone()]);
    assert!(stash_step::read_stash(dir.path(), "leader", &id).is_none());
    assert!(deps.log_has("stash_deleted", "restored"));
    assert_eq!(*deps.paste_terms.lock().unwrap(), vec!["t1".to_string()]);
    assert_eq!(*deps.saw_terms.lock().unwrap(), vec!["t1".to_string()]);

    // Fold (collapsed) preserves the stash for the delete-signal sweep.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "fold restore", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.saw_typed = true;
    deps.paste_via = Some("collapsed".to_string());
    let res = stash_step::restore_stashes(
        &deps,
        dir.path(),
        "leader",
        "t1",
        "claude",
        &[rec],
        now,
        None,
    );
    assert_eq!(res.restorable, vec![id.clone()]);
    assert!(stash_step::read_stash(dir.path(), "leader", &id).is_some());
    assert!(deps.log_has("restore_ok", "fold_keep"));

    // Paste failure keeps the stash as pending_restore.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "paste fail draft", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.saw_typed = true;
    deps.paste_ok = false;
    let res = stash_step::restore_stashes(
        &deps,
        dir.path(),
        "leader",
        "t1",
        "claude",
        &[rec],
        now,
        None,
    );
    assert_eq!(res.restorable, vec![id.clone()]);
    assert_eq!(
        stash_meta_state(dir.path(), &id).as_deref(),
        Some("pending_restore")
    );
    assert!(deps.log_has("restore_fail", "paste_failed"));

    // Active round on verify failure degrades to pending_verify.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "pending draft", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.saw_typed = true;
    deps.paste_ok = false;
    deps.paste_reason = Some("verify_mismatch".to_string());
    deps.get_status_state = "working".to_string();
    let res = stash_step::restore_stashes(
        &deps,
        dir.path(),
        "leader",
        "t1",
        "claude",
        &[rec],
        now,
        None,
    );
    assert_eq!(res.restorable, vec![id.clone()]);
    let kept = stash_step::read_stash(dir.path(), "leader", &id).unwrap();
    assert_eq!(kept.meta.state, stash_step::STASH_STATE_PENDING_VERIFY);
    assert_eq!(kept.meta.restore_verify_until, Some(now + 1_000 + 600_000));
    assert_eq!(
        kept.meta.restore_verify_text.as_deref(),
        Some("pending draft")
    );
    assert!(deps.log_has("restore_ok", "pending_verify"));

    // Confirmed-idle mismatch cards the stash (read_failed and generic).
    for (reason, expected_log) in [("read_failed", "verify_read_failed"), ("other", "mismatch")] {
        let dir = tempfile::tempdir().unwrap();
        let rec = make_stash_record(dir.path(), now, "card draft", "stashed", Some(true));
        let id = rec.stash_id.clone();
        let mut deps = FakeStashDeps::new(now + 1_000);
        deps.saw_typed = true;
        deps.paste_ok = false;
        deps.paste_reason = Some(reason.to_string());
        deps.get_status_state = "idle".to_string();
        let _res = stash_step::restore_stashes(
            &deps,
            dir.path(),
            "leader",
            "t1",
            "claude",
            &[rec],
            now,
            None,
        );
        assert_eq!(stash_meta_state(dir.path(), &id).as_deref(), Some("card"));
        assert!(deps.log_has("card", expected_log), "{reason}");
    }
}

#[test]
fn stash_restore_no_evidence_and_unconfirmed_placeholder() {
    let now = 1_700_000_400_000i64;

    // No typed-input evidence for a plain ghost-prone engine: never paste.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "ghost draft", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let deps = FakeStashDeps::new(now + 1_000);
    assert!(!deps.saw_typed);
    let res = stash_step::restore_stashes(
        &deps,
        dir.path(),
        "leader",
        "t1",
        "claude",
        &[rec],
        now,
        None,
    );
    assert_eq!(res.restorable, vec![id.clone()]);
    assert!(deps.paste_terms.lock().unwrap().is_empty());
    assert_eq!(stash_meta_state(dir.path(), &id).as_deref(), Some("card"));
    assert!(deps.log_has("card", "claude_plain_no_evidence"));

    // Preserve: confirmed placeholders and non-placeholders restore; an
    // unconfirmed placeholder is carded and never pasted or deleted.
    let dir = tempfile::tempdir().unwrap();
    let confirmed_ph =
        make_stash_record(dir.path(), now, "Type your message", "stashed", Some(true));
    let unconfirmed_ph =
        make_stash_record(dir.path(), now + 1, "Type your message", "stashed", None);
    let real_draft = make_stash_record(dir.path(), now + 2, "real human draft", "stashed", None);
    let (id_confirmed, id_unconfirmed, id_real) = (
        confirmed_ph.stash_id.clone(),
        unconfirmed_ph.stash_id.clone(),
        real_draft.stash_id.clone(),
    );
    let deps = FakeStashDeps::new(now + 1_000);
    let preserved = stash_step::preserve_unconfirmed_placeholder_stashes(
        &deps,
        dir.path(),
        "leader",
        "claude",
        &[confirmed_ph, unconfirmed_ph, real_draft],
    );
    let restorable_ids: Vec<String> = preserved
        .restorable
        .iter()
        .map(|s| s.stash_id.clone())
        .collect();
    assert_eq!(restorable_ids, vec![id_confirmed, id_real]);
    assert_eq!(preserved.carded, vec![id_unconfirmed.clone()]);
    assert_eq!(
        stash_meta_state(dir.path(), &id_unconfirmed).as_deref(),
        Some("card")
    );
    assert!(deps.log_has("card", "unconfirmed_placeholder"));
    assert!(stash_step::read_stash(dir.path(), "leader", &id_unconfirmed).is_some());
}

#[test]
fn emergency_restore_exact_fold_fail_and_unconfirmed() {
    let now = 1_700_000_500_000i64;

    // Exact: deletes with abort_restored.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "emergency exact", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let deps = FakeStashDeps::new(now + 1_000);
    stash_step::emergency_restore(&deps, dir.path(), "leader", "t1", "claude", &[rec]);
    assert!(stash_step::read_stash(dir.path(), "leader", &id).is_none());
    assert!(deps.log_has("stash_deleted", "abort_restored"));

    // Fold: keeps with abort_fold_keep.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "emergency fold", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.paste_via = Some("collapsed".to_string());
    stash_step::emergency_restore(&deps, dir.path(), "leader", "t1", "claude", &[rec]);
    assert!(stash_step::read_stash(dir.path(), "leader", &id).is_some());
    assert!(deps.log_has("restore_ok", "abort_fold_keep"));

    // Paste failure: pending_restore, never deleted.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "emergency fail", "stashed", Some(true));
    let id = rec.stash_id.clone();
    let mut deps = FakeStashDeps::new(now + 1_000);
    deps.paste_ok = false;
    stash_step::emergency_restore(&deps, dir.path(), "leader", "t1", "claude", &[rec]);
    assert_eq!(
        stash_meta_state(dir.path(), &id).as_deref(),
        Some("pending_restore")
    );

    // Unconfirmed placeholder only: carded, paste never attempted.
    let dir = tempfile::tempdir().unwrap();
    let rec = make_stash_record(dir.path(), now, "Type your message", "stashed", None);
    let id = rec.stash_id.clone();
    let deps = FakeStashDeps::new(now + 1_000);
    stash_step::emergency_restore(&deps, dir.path(), "leader", "t1", "claude", &[rec]);
    assert!(deps.paste_terms.lock().unwrap().is_empty());
    assert_eq!(stash_meta_state(dir.path(), &id).as_deref(), Some("card"));
    assert!(deps.log_has("card", "unconfirmed_placeholder"));
}

#[test]
fn stash_list_corrupted_meta_keeps_draft() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now = 1_700_000_600_000i64;
    let rec = make_stash_record(root, now, "surviving draft", "stashed", Some(true));
    std::fs::write(&rec.json_path, "not json {").unwrap();
    let listed = stash_step::list_stashes(root, "leader");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].stash_id, rec.stash_id);
    assert_eq!(listed[0].text, "surviving draft");

    // Corrupted draft bytes with valid meta decode lossily, not as missing.
    let rec2 = make_stash_record(root, now + 1, "placeholder text", "stashed", Some(true));
    std::fs::write(&rec2.md_path, [0xff_u8, b'a']).unwrap();
    let listed2 = stash_step::list_stashes(root, "leader");
    let found = listed2
        .iter()
        .find(|s| s.stash_id == rec2.stash_id)
        .expect("corrupted-bytes stash still listed");
    assert_eq!(found.text, "\u{fffd}a");
}

#[test]
fn pty_lock_read_stashed_draft_lossy_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("draft.txt");
    std::fs::write(&path, [0xff_u8, 0xfe, b'a']).unwrap();
    assert_eq!(pty_lock::read_stashed_draft(&path), "\u{fffd}\u{fffd}a");
    assert_eq!(
        pty_lock::read_stashed_draft(&dir.path().join("missing")),
        ""
    );
}

#[test]
fn i522_agy_rating_bar_temporarily_busy_and_boundaries() {
    let rating = "Done.\n\n\u{1b}[2mHow's the CLI experience? 1-5\u{1b}[0m\n";
    let t_agy = FakeScreenTransport::new(rating);
    let p_agy = screen_step::read_screen_pair(&t_agy, "t1", "agy");
    assert_eq!((p_agy.rec.state.as_str(), p_agy.why.as_deref()), ("busy", Some("temporarily_busy")));
    let p_alias = screen_step::read_screen_pair(&FakeScreenTransport::new("How\u{2019}s the CLI experience?"), "t1", "antigravity");
    assert_eq!((p_alias.rec.state.as_str(), p_alias.why.as_deref()), ("busy", Some("temporarily_busy")));
    assert_eq!(screen_step::clear_input(&t_agy, "t1", "agy", &lib::get_input_spec("agy"), &|| {}), Err("temporarily_busy".into()));
    let rule = "─".repeat(14);
    let p_ready = screen_step::read_screen_pair(&FakeScreenTransport::new(&format!("How's the CLI experience?\n{rule}\n>\n{rule}\n")), "t1", "agy");
    assert_eq!(p_ready.rec.state, "ready");
    let p_claude = screen_step::read_screen_pair(&FakeScreenTransport::new(rating), "t1", "claude");
    assert_eq!(p_claude.rec.state, "unknown");
    assert_ne!(p_claude.why.as_deref(), Some("temporarily_busy"));
}
