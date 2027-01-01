//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/machine-files.test.ts` (all 7 tests + edge cases).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use regex::Regex;

use ovis_herdr_env::env_traits::{EnvMap, FixedClock, SystemCommandRunner, current_env};
use ovis_herdr_env::error::{HcError, HcErrorKind};
use ovis_herdr_env::machine_files::{
    HcHello, LocalCommandMachineHc, MACHINE_FILE_BYTES, MachineExecParams, MachineExecResult,
    MachineHc, MachineHttpRequest, TerminalPutParams, TerminalPutResult,
    handle_machine_file_request,
};

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

const PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x01, 0x54, 0xa2, 0x4f, 0x5d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct Fixture {
    dir: PathBuf,
    folder: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from("/tmp").join(format!("ovis-mf-{}-{id}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = dir.join("project");
        fs::create_dir_all(folder.join("sub")).expect("mkdir sub");
        fs::create_dir_all(folder.join(".hidden")).expect("mkdir .hidden");
        fs::write(folder.join("a.txt"), b"hello").expect("write a.txt");
        fs::write(folder.join("with space.png"), PNG_BYTES).expect("write png");
        fs::write(folder.join(".env"), b"secret").expect("write .env");
        fs::write(folder.join("big.bin"), vec![0_u8; 8_000_001]).expect("write big.bin");
        fs::write(folder.join("zeros.bin"), vec![0_u8; 3_000_000]).expect("write zeros.bin");
        fs::write(folder.join("long.txt"), "x".repeat(20_000)).expect("write long.txt");
        symlink("a.txt", folder.join("link.txt")).expect("symlink link.txt");
        symlink("nowhere", folder.join("broken")).expect("symlink broken");
        Self { dir, folder }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct RecordingHc<'a> {
    inner: LocalCommandMachineHc<'a>,
    puts: Mutex<Vec<TerminalPutParams>>,
}

impl<'a> RecordingHc<'a> {
    fn new(env: EnvMap, runner: &'a SystemCommandRunner) -> Self {
        Self {
            inner: LocalCommandMachineHc::new(env, runner),
            puts: Mutex::new(Vec::new()),
        }
    }
}

impl MachineHc for RecordingHc<'_> {
    fn hello(&self) -> Result<HcHello, HcError> {
        self.inner.hello()
    }

    fn machine_exec(
        &self,
        params: &MachineExecParams,
        call_timeout_ms: u64,
    ) -> Result<MachineExecResult, HcError> {
        self.inner.machine_exec(params, call_timeout_ms)
    }

    fn terminal_put(
        &self,
        params: &TerminalPutParams,
        call_timeout_ms: u64,
    ) -> Result<TerminalPutResult, HcError> {
        self.puts.lock().expect("lock").push(params.clone());
        self.inner.terminal_put(params, call_timeout_ms)
    }
}

fn req(method: &str, pathname: &str, query: &[(&str, &str)]) -> MachineHttpRequest {
    MachineHttpRequest {
        method: method.to_owned(),
        pathname: pathname.to_owned(),
        query: query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        headers: BTreeMap::new(),
        body: Vec::new(),
    }
}

fn error_pair(resp: &ovis_herdr_env::machine_files::MachineHttpResponse) -> (u16, String) {
    let json = resp.json_body().expect("json");
    let code = json["error"]["code"].as_str().unwrap_or("").to_owned();
    (resp.status, code)
}

// 1. "lists a folder there, with its files and without hidden names unless asked, with GNU find or without it (macOS)"
#[test]
fn t01_lists_folder_with_and_without_gnu_find() {
    let f = Fixture::new("t01");
    let runner = SystemCommandRunner::new();
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();

    let shims = f.dir.join("bsd-find");
    fs::create_dir_all(&shims).expect("mkdir shims");
    let fake_find = shims.join("find");
    fs::write(&fake_find, "#!/bin/sh\nexit 1\n").expect("write find");
    fs::set_permissions(&fake_find, fs::Permissions::from_mode(0o755)).expect("chmod");

    let env_gnu = current_env();
    let mut env_bsd = env_gnu.clone();
    let orig_path = env_gnu.get("PATH").cloned().unwrap_or_default();
    env_bsd.insert(
        "PATH".to_owned(),
        format!("{}:{orig_path}", shims.display()),
    );

    let home_val = env_gnu.get("HOME").cloned().unwrap_or_default();
    let folder_str = f.folder.to_string_lossy().into_owned();
    let dir_str = f.dir.to_string_lossy().into_owned();
    let dotdot = f.folder.join("sub/..").to_string_lossy().into_owned();

    for env in [&env_gnu, &env_bsd] {
        let hc = RecordingHc::new(env.clone(), &runner);
        let resp = handle_machine_file_request(
            &req(
                "GET",
                "/api/workspace/directories",
                &[("path", &dotdot), ("files", "1")],
            ),
            &hc,
            &|_| None,
            &clock,
            &rand_hex,
        )
        .expect("handled");
        assert_eq!(resp.status, 200);
        let body = resp.json_body().expect("json");
        assert_eq!(
            body,
            serde_json::json!({
                "path": folder_str,
                "parent": dir_str,
                "home": home_val,
                "directories": ["sub"],
                "truncated": false,
                "files": [
                    { "name": "a.txt", "size": 5 },
                    { "name": "big.bin", "size": 8_000_001 },
                    { "name": "link.txt", "size": 5 },
                    { "name": "long.txt", "size": 20_000 },
                    { "name": "with space.png", "size": PNG_BYTES.len() },
                    { "name": "zeros.bin", "size": 3_000_000 },
                ]
            })
        );
    }

    let hc_bsd = RecordingHc::new(env_bsd, &runner);
    let bsd_hidden = handle_machine_file_request(
        &req(
            "GET",
            "/api/workspace/directories",
            &[("path", &folder_str), ("hidden", "1")],
        ),
        &hc_bsd,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(
        bsd_hidden.json_body().expect("json")["directories"],
        serde_json::json!([".hidden", "sub"])
    );

    let hc_gnu = RecordingHc::new(env_gnu, &runner);
    let hidden = handle_machine_file_request(
        &req(
            "GET",
            "/api/workspace/directories",
            &[("path", &folder_str), ("hidden", "1")],
        ),
        &hc_gnu,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(hidden["directories"], serde_json::json!([".hidden", "sub"]));
    assert!(hidden.get("files").is_none());

    let file_as_dir = handle_machine_file_request(
        &req(
            "GET",
            "/api/workspace/directories",
            &[("path", &f.folder.join("a.txt").to_string_lossy())],
        ),
        &hc_gnu,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&file_as_dir), (400, "invalid_cwd".to_owned()));

    let rel_err = handle_machine_file_request(
        &req("GET", "/api/workspace/directories", &[("path", "relative")]),
        &hc_gnu,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&rel_err), (400, "invalid_cwd".to_owned()));
}

// 2. "describes and sends a file there, as this PC's own are sent"
#[test]
fn t02_describes_and_sends_file_with_ranges_and_head() {
    let f = Fixture::new("t02");
    let runner = SystemCommandRunner::new();
    let hc = RecordingHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();
    let file = f.folder.join("a.txt").to_string_lossy().into_owned();

    let stat_a = handle_machine_file_request(
        &req("GET", "/api/fs/stat", &[("path", &file)]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(stat_a["path"], file);
    assert_eq!(stat_a["name"], "a.txt");
    assert_eq!(stat_a["size"], 5);
    assert_eq!(stat_a["kind"], "text");
    assert_eq!(stat_a["mime"], "text/plain");

    let stat_png = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/stat",
            &[("path", &f.folder.join("with space.png").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(stat_png["name"], "with space.png");
    assert_eq!(stat_png["kind"], "image");
    assert_eq!(stat_png["mime"], "image/png");

    let stat_link = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/stat",
            &[("path", &f.folder.join("link.txt").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(stat_link["name"], "link.txt");
    assert_eq!(stat_link["size"], 5);

    let sent = handle_machine_file_request(
        &req("GET", "/api/fs/file", &[("path", &file)]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(sent.body, b"hello");
    assert_eq!(
        sent.headers.get("content-type").map(String::as_str),
        Some("text/plain; charset=utf-8")
    );
    assert!(
        sent.headers
            .get("content-security-policy")
            .is_some_and(|v| v.starts_with("sandbox"))
    );
    assert!(
        sent.headers
            .get("content-disposition")
            .is_some_and(|v| v.starts_with("inline;"))
    );

    let dl = handle_machine_file_request(
        &req("GET", "/api/fs/file", &[("path", &file), ("download", "1")]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert!(
        dl.headers
            .get("content-disposition")
            .is_some_and(|v| v.starts_with("attachment;"))
    );

    let mut range_req = req("GET", "/api/fs/file", &[("path", &file)]);
    range_req
        .headers
        .insert("range".to_owned(), "bytes=1-2".to_owned());
    let range = handle_machine_file_request(&range_req, &hc, &|_| None, &clock, &rand_hex)
        .expect("handled");
    assert_eq!(range.status, 206);
    assert_eq!(
        range.headers.get("content-range").map(String::as_str),
        Some("bytes 1-2/5")
    );
    assert_eq!(range.body, b"el");

    let head = handle_machine_file_request(
        &req("HEAD", "/api/fs/file", &[("path", &file)]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(head.status, 200);
    assert_eq!(
        head.headers.get("content-length").map(String::as_str),
        Some("5")
    );
    assert!(head.body.is_empty());

    let image = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/file",
            &[("path", &f.folder.join("with space.png").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(image.body, PNG_BYTES);

    let zeros = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/file",
            &[("path", &f.folder.join("zeros.bin").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(zeros.body.len(), 3_000_000);
    assert!(zeros.body.iter().all(|&b| b == 0));

    let long_head = handle_machine_file_request(
        &req(
            "HEAD",
            "/api/fs/file",
            &[("path", &f.folder.join("long.txt").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(long_head.status, 200);
    assert_eq!(
        long_head.headers.get("content-length").map(String::as_str),
        Some("20000")
    );

    let big_head = handle_machine_file_request(
        &req(
            "HEAD",
            "/api/fs/file",
            &[("path", &f.folder.join("big.bin").to_string_lossy())],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(big_head.status, 413);
}

// 3. "reads a relative path from the folder of the pane it belongs to there"
#[test]
fn t03_reads_relative_path_from_pane_cwd() {
    let f = Fixture::new("t03");
    let runner = SystemCommandRunner::new();
    let hc = RecordingHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();
    let folder_str = f.folder.to_string_lossy().into_owned();

    let stat = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/stat",
            &[("pane_id", "t3"), ("path", "sub/../a.txt")],
        ),
        &hc,
        &|_| Some(folder_str.clone()),
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(
        stat["path"],
        f.folder.join("a.txt").to_string_lossy().as_ref()
    );
    assert_eq!(stat["size"], 5);

    let dir = handle_machine_file_request(
        &req(
            "GET",
            "/api/workspace/directories",
            &[("pane_id", "t3"), ("path", "sub")],
        ),
        &hc,
        &|_| Some(folder_str.clone()),
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(dir["path"], f.folder.join("sub").to_string_lossy().as_ref());
    assert_eq!(dir["parent"], folder_str);

    // Pane gone -> pane_unknown (stat) / invalid_cwd (directories)
    let stat_gone = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/stat",
            &[("pane_id", "t3"), ("path", "a.txt")],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&stat_gone), (404, "pane_unknown".to_owned()));

    let dir_gone = handle_machine_file_request(
        &req(
            "GET",
            "/api/workspace/directories",
            &[("pane_id", "t3"), ("path", "sub")],
        ),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&dir_gone), (400, "invalid_cwd".to_owned()));
}

// 4. "says when there is no readable file, and sends none past the core's limit"
#[test]
fn t04_missing_files_and_oversized_file_limit() {
    let f = Fixture::new("t04");
    let runner = SystemCommandRunner::new();
    let hc = RecordingHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();

    let missing_paths = [
        f.folder.join("missing.txt").to_string_lossy().into_owned(),
        f.folder.join("sub").to_string_lossy().into_owned(),
        f.folder.join("broken").to_string_lossy().into_owned(),
        "relative.txt".to_owned(),
        String::new(),
    ];
    for p in &missing_paths {
        let resp = handle_machine_file_request(
            &req("GET", "/api/fs/stat", &[("path", p)]),
            &hc,
            &|_| None,
            &clock,
            &rand_hex,
        )
        .expect("handled");
        assert_eq!(error_pair(&resp), (404, "not_found".to_owned()), "path={p}");
    }

    let big_path = f.folder.join("big.bin").to_string_lossy().into_owned();
    let big_stat = handle_machine_file_request(
        &req("GET", "/api/fs/stat", &[("path", &big_path)]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled")
    .json_body()
    .expect("json");
    assert_eq!(big_stat["size"], 8_000_001);
    assert!(big_stat["size"].as_u64().expect("size") > MACHINE_FILE_BYTES as u64);

    let big_get = handle_machine_file_request(
        &req("GET", "/api/fs/file", &[("path", &big_path)]),
        &hc,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&big_get), (413, "file_too_large".to_owned()));
}

// 5. "puts a pasted image beside the terminal there and answers where it landed"
#[test]
fn t05_puts_pasted_image_and_validates_inputs() {
    let runner = SystemCommandRunner::new();
    let hc = RecordingHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "1a2b3c4d".to_owned();
    let png_b64 = BASE64_STANDARD.encode(PNG_BYTES);

    let paste = |body: serde_json::Value| {
        let mut r = req("POST", "/api/pane/image", &[]);
        r.body = serde_json::to_vec(&body).expect("json");
        handle_machine_file_request(&r, &hc, &|_| None, &clock, &rand_hex).expect("handled")
    };

    let ok = paste(serde_json::json!({
        "pane_id": "t3",
        "content_type": "image/png",
        "data_base64": png_b64,
    }));
    assert_eq!(ok.status, 200);
    let ok_json = ok.json_body().expect("json");
    let puts = hc.puts.lock().expect("lock").clone();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].terminal, "t3");
    assert_eq!(puts[0].data, png_b64);
    let name_re = Regex::new(r"^paste-\d{8}-\d{6}-[0-9a-f]{8}\.png$").expect("re");
    assert!(name_re.is_match(&puts[0].name));
    assert_eq!(
        ok_json["path"].as_str(),
        Some(
            format!(
                "/home/lab/.local/state/herdr-core/files/t3/{}",
                puts[0].name
            )
            .as_str()
        )
    );

    let other = paste(serde_json::json!({
        "pane_id": "other/t3",
        "content_type": "image/png",
        "data_base64": png_b64,
    }));
    assert_eq!(error_pair(&other), (404, "pane_not_found".to_owned()));

    let bad_img = paste(serde_json::json!({
        "pane_id": "t3",
        "content_type": "image/png",
        "data_base64": BASE64_STANDARD.encode(b"no image"),
    }));
    assert_eq!(error_pair(&bad_img), (400, "invalid_image".to_owned()));

    let too_big = paste(serde_json::json!({
        "pane_id": "t3",
        "content_type": "image/png",
        "data_base64": png_b64,
        "name": "x".repeat(12_000_000),
    }));
    assert_eq!(error_pair(&too_big), (413, "image_too_large".to_owned()));
    assert_eq!(hc.puts.lock().expect("lock").len(), 1);
}

// 6. "answers hc's refusals in the app's words"
#[test]
fn t06_maps_hc_refusals_to_app_error_codes() {
    let f = Fixture::new("t06");
    let runner = SystemCommandRunner::new();
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();
    let body = serde_json::to_vec(&serde_json::json!({
        "pane_id": "t3",
        "content_type": "image/png",
        "data_base64": BASE64_STANDARD.encode(PNG_BYTES),
    }))
    .expect("json");

    let paste_with = |hc: &dyn MachineHc| {
        let mut r = req("POST", "/api/pane/image", &[]);
        r.body = body.clone();
        handle_machine_file_request(&r, hc, &|_| None, &clock, &rand_hex).expect("handled")
    };

    for (kind, expected) in [
        (HcErrorKind::NotFound, (404, "pane_not_found")),
        (HcErrorKind::Finished, (409, "pane_finished")),
        (HcErrorKind::MachineUnknown, (503, "machine_unavailable")),
    ] {
        let mut hc = LocalCommandMachineHc::new(current_env(), &runner);
        hc.refuse_put = Some(HcError::new(kind, "err"));
        let resp = paste_with(&hc);
        assert_eq!(error_pair(&resp), (expected.0, expected.1.to_owned()));
    }

    let mut old = LocalCommandMachineHc::new(current_env(), &runner);
    old.methods = vec!["machine.list".to_owned()];
    assert_eq!(
        error_pair(&paste_with(&old)),
        (501, "unsupported".to_owned())
    );
    let stat_old = handle_machine_file_request(
        &req(
            "GET",
            "/api/fs/stat",
            &[("path", &f.folder.join("a.txt").to_string_lossy())],
        ),
        &old,
        &|_| None,
        &clock,
        &rand_hex,
    )
    .expect("handled");
    assert_eq!(error_pair(&stat_old), (501, "unsupported".to_owned()));
}

// 7. "still refuses what is not read there yet: diffs, git, Markdown lists, searches, new folders and edits"
#[test]
fn t07_returns_none_for_unhandled_routes() {
    let runner = SystemCommandRunner::new();
    let hc = LocalCommandMachineHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();

    let unhandled = [
        ("GET", "/api/workspace/diff/files"),
        ("GET", "/api/workspace/git/log"),
        ("GET", "/api/workspace/pr"),
        ("GET", "/api/pane/files"),
        ("GET", "/api/pane/docs"),
        ("GET", "/api/fs/text"),
        ("POST", "/api/workspace/directories"),
    ];
    for (method, path) in unhandled {
        let resp = handle_machine_file_request(
            &req(method, path, &[("pane_id", "t1")]),
            &hc,
            &|_| None,
            &clock,
            &rand_hex,
        );
        assert!(resp.is_none(), "expected None for {method} {path}");
    }
}

// 8. Cross-site Fetch Metadata guard & unsatisfiable byte ranges
#[test]
fn t08_cross_site_guard_and_unsatisfiable_range() {
    let f = Fixture::new("t08");
    let runner = SystemCommandRunner::new();
    let hc = LocalCommandMachineHc::new(current_env(), &runner);
    let clock = FixedClock::new(1_700_000_000_000);
    let rand_hex = || "abcdef12".to_owned();
    let file = f.folder.join("a.txt").to_string_lossy().into_owned();

    let mut xs = req("GET", "/api/fs/file", &[("path", &file)]);
    xs.headers
        .insert("sec-fetch-site".to_owned(), "cross-site".to_owned());
    xs.headers
        .insert("sec-fetch-mode".to_owned(), "no-cors".to_owned());
    let resp =
        handle_machine_file_request(&xs, &hc, &|_| None, &clock, &rand_hex).expect("handled");
    assert_eq!(error_pair(&resp), (403, "cross_site".to_owned()));

    let mut bad_range = req("GET", "/api/fs/file", &[("path", &file)]);
    bad_range
        .headers
        .insert("range".to_owned(), "bytes=999-1000".to_owned());
    let r416 = handle_machine_file_request(&bad_range, &hc, &|_| None, &clock, &rand_hex)
        .expect("handled");
    assert_eq!(r416.status, 416);
    assert_eq!(
        r416.headers.get("content-range").map(String::as_str),
        Some("bytes */5")
    );
}
