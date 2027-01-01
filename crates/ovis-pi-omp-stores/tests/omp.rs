//! 1:1 port of `ovis/server/omp.test.ts` (60 tests).

use std::cell::Cell;

type LsofCallback = Box<dyn FnMut(&[u64]) -> LsofOutcome>;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

use ovis_pi_omp_stores::common::{
    HeldTranscriptProbe, ProcessTerminal, StoreRoots, held_transcript, terminal_breadcrumb,
    transcript_header,
};
use ovis_pi_omp_stores::omp::{
    DarwinLsofBackend, DarwinOpenFilesCache, LSOF_MAX_BYTES, LsofOutcome, OmpForegroundProcess,
    OmpPaneProvider, OmpPaneRouteResult, OmpRoute, WindowsProcessRow, is_omp_helper,
    is_omp_process, lsof_name, omp_agent_dir, omp_blob_store, omp_config_dir, omp_launch,
    omp_launch_dir, omp_loads_integration, omp_pane_route, omp_route_owns, omp_route_store,
    omp_route_transcript, omp_session_version, omp_store_layout, parse_lsof_output,
    supervised_omp_starts, windows_argv,
};
use ovis_pi_omp_stores::omp_process::ProcessMemory;
use serde_json::{Value, json};
use tempfile::TempDir;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn transcript_body(cwd: &str, answer: &str, version: u32) -> String {
    [
        json!({ "type": "title", "v": 1, "title": "t" }).to_string(),
        json!({ "type": "session", "version": version, "id": "s1", "cwd": cwd }).to_string(),
        json!({ "type": "message", "timestamp": "2026-10-01T00:00:00.000Z", "message": { "role": "user", "content": [{ "type": "text", "text": "synthetic question" }] } }).to_string(),
        json!({ "type": "message", "timestamp": "2026-10-01T00:00:01.000Z", "message": { "role": "assistant", "content": [{ "type": "text", "text": answer }] } }).to_string(),
    ]
    .join("\n")
        + "\n"
}

fn write_transcript(path: &Path, cwd: &str, answer: &str, version: u32) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, transcript_body(cwd, answer, version)).unwrap();
    path.to_path_buf()
}

fn slug(cwd: &str) -> String {
    cwd.replace('/', "-")
}

fn lsof_listing(pid: u64, cwd: &str, files: &[String]) -> Vec<u8> {
    let mut out = format!("p{pid}\nfcwd\nn{cwd}\n");
    for (idx, file) in files.iter().enumerate() {
        out.push_str(&format!("f{}\n", 23 + idx));
        if let Ok(meta) = fs::metadata(file) {
            out.push_str(&format!("D0x{:x}\ni{}\n", meta.dev(), meta.ino()));
        }
        out.push_str(&format!("n{file}\n"));
    }
    out.into_bytes()
}

struct MockDarwinBackend {
    now: Cell<f64>,
    starts: HashMap<u64, Vec<Option<u64>>>,
    start_calls: std::cell::RefCell<HashMap<u64, usize>>,
    lsof_calls: Vec<Vec<u64>>,
    lsof_outcome: LsofCallback,
    file_ids: HashMap<String, String>,
}

impl MockDarwinBackend {
    fn new(
        starts: HashMap<u64, Vec<Option<u64>>>,
        outcome: impl FnMut(&[u64]) -> LsofOutcome + 'static,
    ) -> Self {
        Self {
            now: Cell::new(10_000.0),
            starts,
            start_calls: std::cell::RefCell::new(HashMap::new()),
            lsof_calls: Vec::new(),
            lsof_outcome: Box::new(outcome),
            file_ids: HashMap::new(),
        }
    }
}

impl DarwinLsofBackend for MockDarwinBackend {
    fn now_ms(&self) -> f64 {
        self.now.get()
    }

    fn process_start_identity(&self, pid: u64) -> Option<u64> {
        let mut counts = self.start_calls.borrow_mut();
        let idx = *counts.get(&pid).unwrap_or(&0);
        counts.insert(pid, idx + 1);
        let seq = self.starts.get(&pid)?;
        if seq.is_empty() {
            return None;
        }
        seq[idx.min(seq.len() - 1)]
    }

    fn file_id(&self, path: &str) -> Option<String> {
        if let Some(v) = self.file_ids.get(path) {
            return Some(v.clone());
        }
        ovis_pi_omp_stores::common::file_id(Path::new(path))
    }

    fn run_lsof(&mut self, pids: &[u64]) -> LsofOutcome {
        self.lsof_calls.push(pids.to_vec());
        (self.lsof_outcome)(pids)
    }
}

struct MockHeldProbe {
    open_files: HashMap<u64, Option<Vec<String>>>,
    terminals: HashMap<u64, ProcessTerminal>,
}

impl HeldTranscriptProbe for MockHeldProbe {
    fn open_files_of(&self, pid: u64) -> Option<Option<Vec<String>>> {
        self.open_files.get(&pid).cloned()
    }

    fn terminal_of(&self, pid: u64) -> Option<ProcessTerminal> {
        self.terminals.get(&pid).cloned()
    }
}

struct MockOmpPaneProvider {
    platform: String,
    home: String,
    now: u64,
    held_files_on: bool,
    processes: Option<Vec<OmpForegroundProcess>>,
    memories: HashMap<u64, Option<ProcessMemory>>,
    probe_calls: Vec<(u64, bool)>,
    start_ticks: HashMap<u64, String>,
    darwin_starts: HashMap<u64, u64>,
    darwin_envs: HashMap<u64, Vec<String>>,
}

impl MockOmpPaneProvider {
    fn new(home: &Path) -> Self {
        Self {
            platform: "linux".to_string(),
            home: home.to_string_lossy().to_string(),
            now: 1_000_000,
            held_files_on: false,
            processes: None,
            memories: HashMap::new(),
            probe_calls: Vec::new(),
            start_ticks: HashMap::new(),
            darwin_starts: HashMap::new(),
            darwin_envs: HashMap::new(),
        }
    }
}

impl OmpPaneProvider for MockOmpPaneProvider {
    fn platform(&self) -> &str {
        &self.platform
    }

    fn user_home(&self) -> String {
        self.home.clone()
    }

    fn now_ms(&self) -> u64 {
        self.now
    }

    fn held_files_on(&self) -> bool {
        self.held_files_on
    }

    fn foreground_processes(&self, _pane_id: &str) -> Option<Vec<OmpForegroundProcess>> {
        self.processes.clone()
    }

    fn omp_process_memory(&mut self, pid: u64, include_argv: bool) -> Option<ProcessMemory> {
        self.probe_calls.push((pid, include_argv));
        self.memories.get(&pid).cloned().flatten()
    }

    fn process_start_ticks(&self, pid: u64) -> Option<String> {
        self.start_ticks.get(&pid).cloned()
    }

    fn darwin_start_time_us(&self, pid: u64) -> Option<u64> {
        self.darwin_starts.get(&pid).copied()
    }

    fn darwin_routing_environ(&self, pid: u64) -> Option<Vec<String>> {
        self.darwin_envs.get(&pid).cloned()
    }
}

// ============================================================================
// Group 1: Process recognition, CLI parsing, agent dir, integration, layouts (18 tests)
// ============================================================================

#[test]
fn t01_recognizes_native_and_interpreter_launched_omp_not_lookalikes() {
    assert!(is_omp_process(&s(&[
        "omp",
        "--profile",
        "personal",
        "--resume"
    ])));
    assert!(is_omp_process(&s(&["/home/u/.local/bin/omp"])));
    assert!(is_omp_process(&s(&["bun", "/opt/omp/dist/omp.js"])));
    assert!(is_omp_process(&s(&["C:\\Users\\u\\bin\\omp.exe"])));
    assert!(!is_omp_process(&s(&["omo"])));
    assert!(!is_omp_process(&s(&["omp-helper"])));
    assert!(!is_omp_process(&s(&["node", "/tmp/omp/server.js"])));
    assert!(!is_omp_process(&[]));
}

#[test]
fn t02_keeps_process_sessions_where_profile_puts_them_and_nowhere_unproved() {
    let home = "/home/u";
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--continue"]), None, home).as_deref(),
        Some("/home/u/.omp/agent")
    );
    assert_eq!(
        omp_agent_dir(
            &s(&["omp", "--profile", "personal", "--resume"]),
            None,
            home
        )
        .as_deref(),
        Some("/home/u/.omp/profiles/personal/agent")
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--profile=work"]), None, home).as_deref(),
        Some("/home/u/.omp/profiles/work/agent")
    );
    assert_eq!(
        omp_agent_dir(
            &s(&["omp"]),
            Some(&s(&["PATH=/bin", "OMP_PROFILE=personal"])),
            home
        )
        .as_deref(),
        Some("/home/u/.omp/profiles/personal/agent")
    );
    assert_eq!(
        omp_agent_dir(
            &s(&["omp", "--profile", "work"]),
            Some(&s(&["OMP_PROFILE=personal"])),
            home
        )
        .as_deref(),
        Some("/home/u/.omp/profiles/work/agent")
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp"]), Some(&s(&["OMP_PROFILE="])), home).as_deref(),
        Some("/home/u/.omp/agent")
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--session-dir", "/tmp/s"]), None, home),
        None
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--session-dir=/tmp/s"]), None, home),
        None
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--profile", ".."]), None, home),
        None
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--profile", "a/../../x"]), None, home),
        None
    );
    assert_eq!(omp_agent_dir(&s(&["omp", "--profile"]), None, home), None);
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--cwd"]), None, home).as_deref(),
        Some("/home/u/.omp/agent")
    );
    assert_eq!(
        omp_agent_dir(&s(&["omp", "--cwd", "--profile", "work"]), None, home).as_deref(),
        Some("/home/u/.omp/agent")
    );
}

#[test]
fn t03_sees_herdr_omp_integration_wherever_omp_loads_extensions() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().to_string_lossy().to_string();
    let project = dir.path().join("project");
    let proj_s = project.to_string_lossy().to_string();
    let install = |parts: &[&str]| {
        let mut p = dir.path().to_path_buf();
        for seg in parts {
            p = p.join(seg);
        }
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("herdr-omp-agent-state.ts"),
            "// installed by herdr\n",
        )
        .unwrap();
    };

    assert!(!omp_loads_integration(
        &s(&["omp"]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(omp_loads_integration(
        &s(&["omp", "-e", "/opt/herdr/herdr-omp-agent-state.ts"]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(omp_loads_integration(
        &s(&[
            "omp",
            "--no-extensions",
            "--extension=/opt/herdr/herdr-omp-agent-state.ts"
        ]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(omp_loads_integration(
        &s(&["omp", "--hook", "herdr-omp-agent-state.ts"]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp", "-e", "/opt/other.ts"]),
        None,
        &home,
        Some(&proj_s)
    ));

    install(&["project", ".omp", "extensions"]);
    assert!(omp_loads_integration(
        &s(&["omp"]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp", "--no-extensions"]),
        None,
        &home,
        Some(&proj_s)
    ));
    assert!(!omp_loads_integration(&s(&["omp"]), None, &home, None));

    install(&[".omp", "extensions"]);
    assert!(!omp_loads_integration(
        &s(&["omp"]),
        None,
        &home,
        Some(&home)
    ));

    install(&["custom", "extensions"]);
    let custom_env = vec![format!(
        "PI_CODING_AGENT_DIR={}",
        dir.path().join("custom").display()
    )];
    assert!(omp_loads_integration(
        &s(&["omp"]),
        Some(&custom_env),
        &home,
        Some(&home)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp", "--profile", "work"]),
        Some(&custom_env),
        &home,
        Some(&home)
    ));

    install(&[".omp", "profiles", "work", "agent", "extensions"]);
    assert!(omp_loads_integration(
        &s(&["omp"]),
        Some(&s(&["PI_PROFILE=work"])),
        &home,
        Some(&home)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp"]),
        Some(&s(&["OMP_PROFILE=", "PI_PROFILE=work"])),
        &home,
        Some(&home)
    ));

    install(&[".omp-custom", "agent", "extensions"]);
    assert!(omp_loads_integration(
        &s(&["omp"]),
        Some(&s(&["PI_CONFIG_DIR=.omp-custom"])),
        &home,
        Some(&home)
    ));

    install(&[".omp", "agent", "extensions"]);
    assert!(omp_loads_integration(
        &s(&["omp"]),
        None,
        &home,
        Some(&home)
    ));
    assert!(omp_loads_integration(
        &s(&["omp", "--session-dir", "/tmp/s"]),
        None,
        &home,
        Some(&home)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp", "--no-extensions"]),
        None,
        &home,
        Some(&home)
    ));
    assert!(!omp_loads_integration(
        &s(&["omp", "--trusted-extension", "/opt/other.ts"]),
        None,
        &home,
        Some(&home)
    ));
    assert!(omp_loads_integration(
        &s(&["omp", "--trusted-extension=/opt/herdr-omp-agent-state.ts"]),
        None,
        &home,
        Some(&home)
    ));
}

#[test]
fn t04_reads_extension_files_and_no_extensions_from_omp_argv() {
    let l1 = omp_launch(&s(&["omp"])).unwrap();
    assert_eq!(l1.extensions, Vec::<String>::new());
    assert!(!l1.no_extensions);

    let l2 = omp_launch(&s(&[
        "omp",
        "-e",
        "a.ts",
        "--extension=b.ts",
        "--hook",
        "c.ts",
        "--no-extensions",
    ]))
    .unwrap();
    assert_eq!(l2.extensions, s(&["a.ts", "b.ts", "c.ts"]));
    assert!(l2.no_extensions);

    let l3 = omp_launch(&s(&["omp", "--trusted-extension", "d.ts"])).unwrap();
    assert_eq!(l3.extensions, s(&["d.ts"]));
    assert!(l3.no_extensions);

    let l4 = omp_launch(&s(&[
        "omp",
        "--model",
        "--no-extensions",
        "--",
        "-e",
        "x.ts",
    ]))
    .unwrap();
    assert!(l4.extensions.is_empty());
    assert!(!l4.no_extensions);
}

#[test]
fn t05_reads_omp_cwd_and_store_options_from_argv_all_30_cases() {
    type LaunchCase<'a> = (
        &'a [&'a str],
        Option<(Option<&'a str>, bool, Option<&'a str>, Option<&'a str>)>,
    );
    let cases: &[LaunchCase<'_>] = &[
        (&["omp"], Some((None, false, None, None))),
        (
            &["omp", "--cwd", "/a", "--cwd=/b"],
            Some((None, false, Some("/b"), None)),
        ),
        (
            &["omp", "--cwd=/b", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &[
                "omp",
                "--cwd",
                "/a",
                "--profile=work",
                "--cwd",
                "rel/dir",
                "--profile",
                "home",
            ],
            Some((Some("home"), false, Some("rel/dir"), None)),
        ),
        (
            &["omp", "--cwd", "/a", "--", "--cwd", "/b"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &[
                "omp",
                "--",
                "--cwd=/b",
                "--session-dir",
                "/s",
                "--profile",
                "work",
            ],
            Some((None, false, None, None)),
        ),
        (
            &["omp", "--cwd", "/p/with space/$(rm -rf x);*|`y`"],
            Some((None, false, Some("/p/with space/$(rm -rf x);*|`y`"), None)),
        ),
        (
            &["omp", "--cwd=/a=b c"],
            Some((None, false, Some("/a=b c"), None)),
        ),
        (
            &["omp", "--cwd", "--profile", "work"],
            Some((None, false, Some("--profile"), None)),
        ),
        (
            &["omp", "--model", "--cwd", "/a"],
            Some((None, false, None, None)),
        ),
        (
            &["omp", "--system-prompt", "--cwd=/a", "--cwd", "/b"],
            Some((None, false, Some("/b"), None)),
        ),
        (
            &["omp", "--cwd", "--", "--cwd", "/b"],
            Some((None, false, Some("/b"), None)),
        ),
        (
            &["omp", "--plan", "--cwd", "/a"],
            Some((None, false, None, None)),
        ),
        (
            &["omp", "--plan", "--profile", "work", "--cwd", "/a"],
            Some((Some("work"), false, None, None)),
        ),
        (
            &["omp", "--plan", "--", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &["omp", "--resume", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &["omp", "-r", "abc", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &["omp", "fix --cwd /x", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &["bun", "/opt/omp/dist/omp.js", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (
            &["omp", "--session-dir=/s", "--cwd", "/a"],
            Some((None, true, Some("/a"), Some("/s"))),
        ),
        (&["omp", "--cwd"], Some((None, false, None, None))),
        (
            &["omp", "--cwd", "/a", "--cwd"],
            Some((None, false, Some("/a"), None)),
        ),
        (&["omp", "--cwd="], Some((None, false, None, None))),
        (&["omp", "--cwd", ""], Some((None, false, None, None))),
        (
            &["omp", "--cwd", "/a", "--cwd="],
            Some((None, false, None, None)),
        ),
        (
            &["omp", "--cwd=", "--cwd", "/a"],
            Some((None, false, Some("/a"), None)),
        ),
        (&["omp", "--cwd", "", "/b"], Some((None, false, None, None))),
        (&["omp", "--profile="], None),
        (&["omp", "--profile"], None),
        (&["omp", "--profile", "--cwd", "/a"], None),
    ];
    for (argv, expected) in cases {
        let got =
            omp_launch(&s(argv)).map(|l| (l.profile, l.session_dir, l.cwd, l.session_dir_value));
        let exp = expected.map(|(p, sd, c, sdv)| {
            (
                p.map(str::to_string),
                sd,
                c.map(str::to_string),
                sdv.map(str::to_string),
            )
        });
        assert_eq!(got, exp, "argv={argv:?}");
    }
}

#[test]
fn t06_names_launch_directory_only_for_absolute_cwd() {
    assert_eq!(
        omp_launch_dir(&s(&["omp", "--cwd", "/a/b/../c/"]), "linux").as_deref(),
        Some("/a/c")
    );
    assert_eq!(
        omp_launch_dir(&s(&["omp", "--cwd=/a", "--cwd", "rel"]), "linux"),
        None
    );
    assert_eq!(omp_launch_dir(&s(&["omp", "--cwd", "../a"]), "linux"), None);
    assert_eq!(omp_launch_dir(&s(&["omp", "--cwd", ""]), "linux"), None);
    assert_eq!(omp_launch_dir(&s(&["omp"]), "linux"), None);
}

#[test]
fn t07_tells_omp_own_package_installs_from_omp_session() {
    assert!(is_omp_helper(&s(&[
        "/home/u/.bun/bin/omp",
        "add",
        "--cwd",
        "/home/u/.omp/cache/eval-js/environments/e1",
        "--ignore-scripts",
        "lodash"
    ])));
    assert!(is_omp_helper(&s(&[
        "/home/u/.bun/bin/omp",
        "install",
        "--cwd",
        "/home/u/.omp/runtimes/tts",
        "--production"
    ])));
    assert!(is_omp_helper(&s(&[
        "/home/u/.bun/bin/omp",
        "__omp_worker_tts"
    ])));
    assert!(is_omp_helper(&s(&[
        "bun",
        "/opt/omp/dist/omp.js",
        "__omp_worker_stt"
    ])));
    assert!(!is_omp_helper(&s(&["omp", "add", "tests"])));
    assert!(!is_omp_helper(&s(&["omp", "--cwd", "/a", "add"])));
    assert!(!is_omp_helper(&s(&["bun", "add", "--cwd", "/a"])));
    assert!(!is_omp_helper(&s(&[
        "omp",
        "--cwd",
        "/a",
        "__omp_worker_tts"
    ])));
    assert!(!is_omp_helper(&s(&["bun", "__omp_worker_tts"])));
}

#[test]
fn t08_reads_omp_breadcrumb_whose_transcript_starts_with_title_before_header() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let home_s = home.to_string_lossy().to_string();
    let agent = home.join(".omp/profiles/personal/agent");
    let store = agent.join("sessions/-project");
    let markers = agent.join("terminal-sessions");
    fs::create_dir_all(store.join("2026-10-04_session")).unwrap();
    fs::create_dir_all(&markers).unwrap();

    let session = store.join("2026-10-04_session.jsonl");
    let advisor = store.join("2026-10-04_session/__advisor.scribe.jsonl");
    let records = format!(
        "{}\n{}\n",
        json!({ "type": "title", "v": 1, "title": "Fix the metrics", "pad": " ".repeat(120) }),
        json!({ "type": "session", "version": 3, "cwd": home_s }),
    );
    fs::write(&session, &records).unwrap();
    fs::write(&advisor, &records).unwrap();

    let roots = StoreRoots {
        sessions: agent.join("sessions").to_string_lossy().to_string(),
        terminal_sessions: markers.to_string_lossy().to_string(),
        depth: 2,
    };

    fs::write(
        markers.join("pts-7"),
        format!("{home_s}\n{}\nfresh\ncwdstat 1 2\n", session.display()),
    )
    .unwrap();
    assert_eq!(
        terminal_breadcrumb(&roots, &home_s, "pts-7", 0.0).as_deref(),
        Some(session.to_string_lossy().as_ref())
    );

    fs::write(
        markers.join("pts-7"),
        format!("{home_s}\n{}\n", advisor.display()),
    )
    .unwrap();
    assert_eq!(
        terminal_breadcrumb(&roots, &home_s, "pts-7", 0.0).as_deref(),
        Some(session.to_string_lossy().as_ref())
    );

    // Missing session header -> rejected.
    fs::write(
        &session,
        format!(
            "{}\n",
            json!({ "type": "title", "v": 1, "title": "Only title" })
        ),
    )
    .unwrap();
    fs::write(
        markers.join("pts-7"),
        format!("{home_s}\n{}\n", session.display()),
    )
    .unwrap();
    assert_eq!(terminal_breadcrumb(&roots, &home_s, "pts-7", 0.0), None);
}

#[test]
fn t09_keeps_each_process_store_where_native_omp_18_8_7_put_it() {
    let fixture_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp-18.8.7-store-layouts.json");
    let layouts: Value = serde_json::from_str(&fs::read_to_string(&fixture_path).unwrap()).unwrap();
    assert_eq!(layouts["provenance"]["omp"].as_str(), Some("omp/18.8.7"));

    let unsupported: std::collections::HashSet<&str> = layouts["provenance"]["unsupported"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();

    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();

    for (index, entry) in layouts["cases"].as_array().unwrap().iter().enumerate() {
        let at = root.join(index.to_string());
        let at_s = at.to_string_lossy().to_string();
        let fill = |val: &str| val.replace("$CASE", &at_s);

        for mk in entry["mkdirs"].as_array().unwrap() {
            fs::create_dir_all(fill(mk.as_str().unwrap())).unwrap();
        }
        let mut env_map: HashMap<String, String> = HashMap::new();
        env_map.insert(
            "HOME".to_string(),
            at.join("home").to_string_lossy().to_string(),
        );
        if let Some(obj) = entry["env"].as_object() {
            for (k, v) in obj {
                env_map.insert(k.clone(), fill(v.as_str().unwrap()));
            }
        }
        let environ: Vec<String> = env_map
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let mut argv = vec!["omp".to_string()];
        for a in entry["args"].as_array().unwrap() {
            argv.push(fill(a.as_str().unwrap()));
        }

        let name = entry["name"].as_str().unwrap();
        let got = omp_store_layout(
            &argv,
            Some(&environ),
            "linux",
            Some(&at.join("home").to_string_lossy()),
        );
        let expected = if unsupported.contains(name) {
            None
        } else {
            let obs = &entry["observed"];
            Some(StoreRoots {
                sessions: fill(obs["sessions"].as_str().unwrap()),
                terminal_sessions: fill(obs["terminalSessions"].as_str().unwrap()),
                depth: obs["depth"].as_u64().unwrap() as u8,
            })
        };
        assert_eq!(got, expected, "fixture case={name}");
    }
}

#[test]
fn t10_reads_process_store_from_argv_and_env_and_nothing_unproved() {
    let home = "/home/u";
    let fallback = "/fallback/home";
    let managed = |agent: &str| StoreRoots {
        sessions: format!("{agent}/sessions"),
        terminal_sessions: format!("{agent}/terminal-sessions"),
        depth: 2,
    };
    let own = |agent: &str, sessions: &str| StoreRoots {
        sessions: sessions.to_string(),
        terminal_sessions: format!("{agent}/terminal-sessions"),
        depth: 1,
    };
    let env = |extra: &[&str]| {
        let mut v = vec![format!("HOME={home}")];
        v.extend(extra.iter().map(|x| x.to_string()));
        v
    };

    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&env(&[])), "linux", Some(fallback)),
        Some(managed("/home/u/.omp/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["PI_CONFIG_DIR=.alt"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.alt/agent"))
    );
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&[]), "linux", Some(fallback)),
        Some(managed("/fallback/home/.omp/agent"))
    );
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&s(&["HOME="])), "linux", Some(fallback)),
        Some(managed("/fallback/home/.omp/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&s(&["HOME=rel"])),
            "linux",
            Some(fallback)
        ),
        None
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["HOME=/other"])),
            "linux",
            Some(fallback)
        ),
        None
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--profile", "default"]),
            Some(&env(&["OMP_PROFILE=work"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--profile", " work "]),
            Some(&env(&[])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/profiles/work/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--profile", "work"]),
            Some(&env(&["OMP_PROFILE=Bad!"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/profiles/work/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["OMP_PROFILE=", "PI_PROFILE=work"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/agent"))
    );
    for bad in ["Bad!", "..", "con", "a."] {
        assert_eq!(
            omp_store_layout(
                &s(&["omp"]),
                Some(&env(&[&format!("OMP_PROFILE={bad}")])),
                "linux",
                Some(fallback)
            ),
            None
        );
    }
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["PI_CODING_AGENT_DIR=/a/../agent/"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--profile", "work"]),
            Some(&env(&["PI_CODING_AGENT_DIR=/agent"])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/profiles/work/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["PI_CODING_AGENT_DIR=rel"])),
            "linux",
            Some(fallback)
        ),
        None
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--session-dir=/a", "--session-dir", "/b/"]),
            Some(&env(&["PI_CODING_AGENT_SESSION_DIR=/c"])),
            "linux",
            Some(fallback)
        ),
        Some(own("/home/u/.omp/agent", "/b"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&[
                "PI_CODING_AGENT_SESSION_DIR=/c",
                "PI_CODING_AGENT_DIR=/agent"
            ])),
            "linux",
            Some(fallback)
        ),
        Some(own("/agent", "/c"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp", "--", "--session-dir", "/s"]),
            Some(&env(&["PI_CODING_AGENT_SESSION_DIR="])),
            "linux",
            Some(fallback)
        ),
        Some(managed("/home/u/.omp/agent"))
    );
    for bad_argv in [
        s(&["omp", "--session-dir="]),
        s(&["omp", "--session-dir"]),
        s(&["omp", "--session-dir", "rel"]),
        s(&["omp", "--profile"]),
    ] {
        assert_eq!(
            omp_store_layout(&bad_argv, Some(&env(&[])), "linux", Some(fallback)),
            None
        );
    }
    for plat in ["linux", "darwin", "win32"] {
        assert_eq!(
            omp_store_layout(
                &s(&["omp", "--profile", "work"]),
                None,
                plat,
                Some(fallback)
            ),
            None
        );
    }

    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("data/omp")).unwrap();
    let xdg = env(&[
        &format!("XDG_DATA_HOME={}", root.join("data").display()),
        &format!("XDG_STATE_HOME={}", root.join("state").display()),
    ]);
    let expected_xdg = StoreRoots {
        sessions: root.join("data/omp/sessions").to_string_lossy().to_string(),
        terminal_sessions: "/home/u/.omp/agent/terminal-sessions".to_string(),
        depth: 2,
    };
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&xdg), "linux", Some(fallback)),
        Some(expected_xdg.clone())
    );
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&xdg), "darwin", Some(fallback)),
        Some(expected_xdg)
    );
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&xdg), "win32", Some(fallback)),
        None
    );
    assert_eq!(
        omp_store_layout(&s(&["omp"]), Some(&env(&[])), "darwin", Some(fallback)),
        Some(managed("/home/u/.omp/agent"))
    );
    assert_eq!(
        omp_store_layout(
            &s(&["omp"]),
            Some(&env(&["XDG_DATA_HOME=rel"])),
            "linux",
            Some(fallback)
        ),
        None
    );
}

#[test]
fn t11_omp_config_dir_rejects_traversal_and_defaults_to_dot_omp() {
    let argv = s(&["omp"]);
    assert_eq!(
        omp_config_dir(&argv, None, "/home/u").as_deref(),
        Some("/home/u/.omp/agent")
    );
    assert_eq!(
        omp_config_dir(&argv, Some(&s(&["PI_CONFIG_DIR=.alt"])), "/home/u").as_deref(),
        Some("/home/u/.alt/agent")
    );
    assert_eq!(
        omp_config_dir(&argv, Some(&s(&["OMP_PROFILE=../escape"])), "/home/u"),
        None
    );
    assert_eq!(
        omp_config_dir(
            &argv,
            Some(&s(&["PI_CODING_AGENT_DIR=relative/dir"])),
            "/home/u"
        ),
        None
    );
}

#[test]
fn t12_omp_blob_store_derives_sibling_blobs_directory() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let p1 = write_transcript(
        &root.join(".omp/agent/sessions/-proj/2026-10-01_s1.jsonl"),
        "/work",
        "ok",
        3,
    );
    let p2 = write_transcript(
        &root.join(".omp/agent/sessions/-proj/sub/task.jsonl"),
        "/work",
        "ok",
        3,
    );
    let expected = root.join(".omp/agent/blobs").to_string_lossy().to_string();
    assert_eq!(
        omp_blob_store(&p1.to_string_lossy()).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        omp_blob_store(&p2.to_string_lossy()).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn t13_omp_session_version_accepts_le_3_and_rejects_future_versions() {
    let dir = TempDir::new().unwrap();
    let v3 = write_transcript(&dir.path().join("v3.jsonl"), "/work", "ok", 3);
    let v4 = write_transcript(&dir.path().join("v4.jsonl"), "/work", "ok", 4);
    assert!(omp_session_version(
        transcript_header(&v3).unwrap().version.as_ref()
    ));
    assert!(!omp_session_version(
        transcript_header(&v4).unwrap().version.as_ref()
    ));
}

#[test]
fn t14_windows_argv_splits_quoted_and_doubled_quotes() {
    assert_eq!(
        windows_argv(
            r#""C:\Program Files\omp.exe" --profile "my work" __omp_supervised "C:\Program Files\omp.exe""#
        ),
        s(&[
            "C:\\Program Files\\omp.exe",
            "--profile",
            "my work",
            "__omp_supervised",
            "C:\\Program Files\\omp.exe",
        ])
    );
    assert_eq!(windows_argv(r#"omp.exe "a""b""#), s(&["omp.exe", "a\"b"]));
}

#[test]
fn t15_supervised_omp_starts_matches_valid_children_and_rejects_unverified() {
    let mut launchers = HashMap::new();
    launchers.insert(100, r"C:\Users\u\bin\omp.exe".to_string());
    let rows = vec![
        WindowsProcessRow {
            pid: 100,
            parent: 50,
            started: Some(1000),
            path: Some(r"C:\Users\u\bin\omp.exe".into()),
            command_line: Some(r#""C:\Users\u\bin\omp.exe""#.into()),
        },
        WindowsProcessRow {
            pid: 200,
            parent: 100,
            started: Some(1050),
            path: Some(r"C:\Users\u\bin\omp.exe".into()),
            command_line: Some(
                r#""C:\Users\u\bin\omp.exe" __omp_supervised "C:\Users\u\bin\omp.exe""#.into(),
            ),
        },
        // Started at/after asked_at_ms -> excluded.
        WindowsProcessRow {
            pid: 201,
            parent: 100,
            started: Some(2000),
            path: Some(r"C:\Users\u\bin\omp.exe".into()),
            command_line: Some(
                r#""C:\Users\u\bin\omp.exe" __omp_supervised "C:\Users\u\bin\omp.exe""#.into(),
            ),
        },
        // Different executable -> excluded.
        WindowsProcessRow {
            pid: 202,
            parent: 100,
            started: Some(1060),
            path: Some(r"C:\other\omp.exe".into()),
            command_line: Some(
                r#""C:\other\omp.exe" __omp_supervised "C:\Users\u\bin\omp.exe""#.into(),
            ),
        },
    ];
    let got = supervised_omp_starts(&launchers, &rows, 2000);
    assert_eq!(got.len(), 1);
    assert_eq!(got.get(&200), Some(&1050));
}

#[test]
fn t16_lsof_name_decodes_escapes_and_rejects_unknown_or_truncated() {
    assert_eq!(lsof_name(b"/a/b c").as_deref(), Some("/a/b c"));
    assert_eq!(
        lsof_name(b"/a/\\x61\\n\\t\\r\\\\").as_deref(),
        Some("/a/a\n\t\r\\")
    );
    assert_eq!(lsof_name(b"/a/\\101"), None);
    assert_eq!(lsof_name(b"/a/\\qb"), None);
    assert_eq!(lsof_name(b"/a/\\x1"), None);
    assert_eq!(lsof_name(b"/a/\\"), None);
}

#[test]
fn t17_parse_lsof_output_parses_device_inode_and_fails_closed_on_control_chars() {
    let raw = b"p42\nfcwd\nn/work\nf23\nD0x10\ni9007199254740993\nn/work/a.jsonl\n";
    let parsed = parse_lsof_output(raw);
    let files = parsed.get(&42).unwrap().as_ref().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[1].name, "/work/a.jsonl");
    assert_eq!(files[1].id.as_deref(), Some("16:9007199254740993"));

    let bad = b"p42\nf23\nn/work/a\\x01b.jsonl\n";
    let parsed_bad = parse_lsof_output(bad);
    assert!(parsed_bad.get(&42).unwrap().is_none());
}

#[test]
fn t18_omp_route_owns_checks_store_containment_and_session_version() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let store = home.join(".omp/agent/sessions");
    let valid = write_transcript(
        &store.join(slug(&cwd_s)).join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let future = write_transcript(
        &store.join(slug(&cwd_s)).join("2026-10-02_s2.jsonl"),
        &cwd_s,
        "ok",
        4,
    );
    let outside = write_transcript(&home.join("elsewhere.jsonl"), &cwd_s, "ok", 3);

    let route = OmpRoute {
        layout: StoreRoots {
            sessions: store.to_string_lossy().to_string(),
            terminal_sessions: home
                .join(".omp/agent/terminal-sessions")
                .to_string_lossy()
                .to_string(),
            depth: 2,
        },
        pids: vec![10],
        environs: HashMap::new(),
        launch_dir: None,
        starts_of: HashMap::new(),
        asked_at: None,
        pane_id: None,
        supervised_starts: None,
        supervised_transcript: None,
        open_files: None,
    };

    assert!(omp_route_owns(&route, &valid.to_string_lossy(), &cwd_s));
    assert!(!omp_route_owns(&route, &future.to_string_lossy(), &cwd_s));
    assert!(!omp_route_owns(&route, &outside.to_string_lossy(), &cwd_s));
}

// ============================================================================
// Group 2: macOS herdr-core lsof & DarwinOpenFilesCache (22 tests)
// ============================================================================

fn darwin_fixture() -> (TempDir, PathBuf, PathBuf, StoreRoots) {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let store = home.join(".omp/agent/sessions");
    fs::create_dir_all(&store).unwrap();
    let roots = StoreRoots {
        sessions: store.to_string_lossy().to_string(),
        terminal_sessions: home
            .join(".omp/agent/terminal-sessions")
            .to_string_lossy()
            .to_string(),
        depth: 2,
    };
    (dir, home, cwd, roots)
}

#[test]
fn t19_darwin_proves_omp_c_by_held_session_never_stale_breadcrumb() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let own = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-02_own.jsonl"),
        &cwd_s,
        "ok",
        3,
    );

    let pid = 99_999_999u64;
    let mut cache = DarwinOpenFilesCache::new();
    let mut sampled = HashMap::new();
    sampled.insert(pid, 1_000_000u64);

    let c_s = continued.to_string_lossy().to_string();
    let cwd_c = cwd_s.clone();
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_c, std::slice::from_ref(&c_s)),
            }
        });
    let open = cache.open_files(&[pid], &sampled, &mut backend);
    let probe = MockHeldProbe {
        open_files: open,
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[pid], &probe)
            .path
            .as_deref(),
        Some(continued.to_string_lossy().as_ref())
    );

    // Empty listing -> None.
    cache.clear();
    let cwd_c2 = cwd_s.clone();
    let mut backend2 =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_c2, &[]),
            }
        });
    let open2 = cache.open_files(&[pid], &sampled, &mut backend2);
    let probe2 = MockHeldProbe {
        open_files: open2,
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[pid], &probe2).path, None);

    // Different held session -> resolves own.
    cache.clear();
    let own_s = own.to_string_lossy().to_string();
    let cwd_c3 = cwd_s.clone();
    let mut backend3 =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_c3, std::slice::from_ref(&own_s)),
            }
        });
    let open3 = cache.open_files(&[pid], &sampled, &mut backend3);
    let probe3 = MockHeldProbe {
        open_files: open3,
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[pid], &probe3)
            .path
            .as_deref(),
        Some(own.to_string_lossy().as_ref())
    );
}

#[test]
fn t20_darwin_places_held_session_under_configured_or_canonical_store_and_refuses_elsewhere() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let elsewhere = write_transcript(&home.join("elsewhere/2026-10-02_s2.jsonl"), &cwd_s, "ok", 3);

    let pid = 1001u64;
    let probe = MockHeldProbe {
        open_files: HashMap::from([(
            pid,
            Some(vec![
                elsewhere.to_string_lossy().to_string(),
                continued.to_string_lossy().to_string(),
            ]),
        )]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[pid], &probe).path, None);
}

#[test]
fn t21_darwin_binds_nothing_when_pid_reused_before_first_start_read() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let c_s = continued.to_string_lossy().to_string();
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(2_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_s, std::slice::from_ref(&c_s)),
            }
        });
    let open = cache.open_files(&[pid], &sampled, &mut backend);
    assert!(open.is_empty());
    assert!(backend.lsof_calls.is_empty());
}

#[test]
fn t22_darwin_drops_listing_when_pid_start_differs_after_lsof() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let c_s = continued.to_string_lossy().to_string();
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend = MockDarwinBackend::new(
        HashMap::from([(pid, vec![Some(1_000_000), Some(2_000_000)])]),
        move |_| LsofOutcome::Complete {
            exit_code: 0,
            stdout: lsof_listing(pid, &cwd_s, std::slice::from_ref(&c_s)),
        },
    );
    let open = cache.open_files(&[pid], &sampled, &mut backend);
    assert!(open.is_empty());
}

#[test]
fn t23_darwin_binds_nothing_when_lsof_fails() {
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend = MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), |_| {
        LsofOutcome::Failed
    });
    let open = cache.open_files(&[pid], &sampled, &mut backend);
    assert!(open.is_empty());
}

#[test]
fn t24_darwin_refuses_held_name_with_control_chars_and_reads_plain_one() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let plain = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s 1 é.jsonl"),
        &cwd_s,
        "ok",
        3,
    );

    let bad_raw = format!(
        "p42\nf23\nn{}/2026-10-01_s\\n1\\t\\x7f.jsonl\n",
        home.display()
    );
    assert!(
        parse_lsof_output(bad_raw.as_bytes())
            .get(&42)
            .unwrap()
            .is_none()
    );

    let pid = 42u64;
    let probe = MockHeldProbe {
        open_files: HashMap::from([(pid, Some(vec![plain.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[pid], &probe)
            .path
            .as_deref(),
        Some(plain.to_string_lossy().as_ref())
    );
}

#[test]
fn t25_darwin_binds_nothing_when_another_pid_has_no_listing() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let probe = MockHeldProbe {
        open_files: HashMap::from([
            (42, Some(vec![continued.to_string_lossy().to_string()])),
            (43, None),
        ]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[42, 43], &probe).path,
        None
    );
}

#[test]
fn t26_darwin_maps_subagent_file_to_parent_and_rejects_linked_subagent_dir() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let dir_s = home.join(".omp/agent/sessions").join(slug(&cwd_s));
    let parent_a = write_transcript(&dir_s.join("2026-10-01_A.jsonl"), &cwd_s, "ok", 3);
    let parent_b = write_transcript(&dir_s.join("2026-10-01_B.jsonl"), &cwd_s, "ok", 3);
    let sub_b = dir_s.join("2026-10-01_B");
    fs::create_dir_all(&sub_b).unwrap();
    let task_b = sub_b.join("task.jsonl");
    fs::write(&task_b, "").unwrap();
    let sub_a = dir_s.join("2026-10-01_A");
    symlink(&sub_b, &sub_a).unwrap();
    let task_a = sub_a.join("task.jsonl");

    let p_bad = MockHeldProbe {
        open_files: HashMap::from([(42, Some(vec![task_a.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[42], &p_bad).path, None);

    let p_ok = MockHeldProbe {
        open_files: HashMap::from([(42, Some(vec![task_b.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[42], &p_ok)
            .path
            .as_deref(),
        Some(parent_b.to_string_lossy().as_ref())
    );
    let _ = parent_a;
}

#[test]
fn t27_darwin_compares_held_session_cwd_by_resolved_directories() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let alias = home.join("alias");
    symlink(&cwd, &alias).unwrap();
    let aliased = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&alias.to_string_lossy()))
            .join("2026-10-01_s1.jsonl"),
        &alias.to_string_lossy(),
        "ok",
        3,
    );
    let plain = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-02_plain.jsonl"),
        &cwd_s,
        "ok",
        3,
    );

    let p1 = MockHeldProbe {
        open_files: HashMap::from([(42, Some(vec![aliased.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        held_transcript(&roots, &cwd_s, &[42], &p1).path.as_deref(),
        Some(aliased.to_string_lossy().as_ref())
    );

    // Two distinct sessions for same resolved cwd -> ambiguous -> None.
    let p2 = MockHeldProbe {
        open_files: HashMap::from([(
            42,
            Some(vec![
                aliased.to_string_lossy().to_string(),
                plain.to_string_lossy().to_string(),
            ]),
        )]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[42], &p2).path, None);
}

#[test]
fn t28_darwin_drops_reused_listing_when_file_inode_replaced() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let c_s = continued.to_string_lossy().to_string();

    let mut cache = DarwinOpenFilesCache::new();
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_s, std::slice::from_ref(&c_s)),
            }
        });
    assert!(
        cache
            .open_files(&[pid], &sampled, &mut backend)
            .contains_key(&pid)
    );
    assert_eq!(backend.lsof_calls.len(), 1);

    // Replace the file atomically (new inode) within freshness window -> cache drops it.
    let repl = continued.with_extension("new");
    fs::write(&repl, transcript_body(&cwd.to_string_lossy(), "ok", 3)).unwrap();
    fs::rename(&repl, &continued).unwrap();
    let open2 = cache.open_files(&[pid], &sampled, &mut backend);
    assert_eq!(open2.get(&pid), Some(&None));
    assert_eq!(backend.lsof_calls.len(), 1);

    // Next call re-runs lsof and picks up the new inode.
    let open3 = cache.open_files(&[pid], &sampled, &mut backend);
    assert!(open3.get(&pid).and_then(|v| v.as_ref()).is_some());
    assert_eq!(backend.lsof_calls.len(), 2);
}

#[test]
fn t29_darwin_rejects_pid_started_at_or_after_asked_at() {
    let (_dir, home, _cwd, _roots) = darwin_fixture();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.platform = "darwin".to_string();
    provider.held_files_on = true;
    provider.now = 1_000_000;
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(42),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "-c"])),
    }]);
    provider
        .darwin_envs
        .insert(42, vec![format!("HOME={}", home.display())]);

    // Started at exact asked_at instant (1_000_000 ms * 1000 us) -> excluded from starts_of.
    provider.darwin_starts.insert(42, 1_000_000 * 1000);
    match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => assert!(!r.starts_of.contains_key(&42)),
        other => panic!("expected Route with empty starts_of, got {other:?}"),
    }

    // Started 1 microsecond before asked_at -> included in starts_of.
    provider.darwin_starts.insert(42, 1_000_000 * 1000 - 1);
    match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => assert!(r.starts_of.contains_key(&42)),
        other => panic!("expected Route with start recorded, got {other:?}"),
    }
}

#[test]
fn t30_darwin_binds_nothing_when_subagent_parent_transcript_is_symlink() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let dir_s = home.join(".omp/agent/sessions").join(slug(&cwd_s));
    let parent_b = write_transcript(&dir_s.join("2026-10-01_B.jsonl"), &cwd_s, "ok", 3);
    let parent_a = dir_s.join("2026-10-01_A.jsonl");
    symlink(&parent_b, &parent_a).unwrap();
    let sub_a = dir_s.join("2026-10-01_A");
    fs::create_dir_all(&sub_a).unwrap();
    let task = sub_a.join("task.jsonl");
    fs::write(&task, "").unwrap();

    let probe = MockHeldProbe {
        open_files: HashMap::from([(42, Some(vec![task.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[42], &probe).path, None);
}

#[test]
fn t31_darwin_binds_nothing_when_removed_cwd_directory_is_gone() {
    let (_dir, home, _cwd, roots) = darwin_fixture();
    let removed = home.join("removed");
    let rem_s = removed.to_string_lossy().to_string();
    let session = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&rem_s))
            .join("2026-10-01_s1.jsonl"),
        &rem_s,
        "ok",
        3,
    );
    let probe = MockHeldProbe {
        open_files: HashMap::from([(42, Some(vec![session.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &rem_s, &[42], &probe).path, None);
}

#[test]
fn t32_darwin_checks_held_file_inode_past_2_pow_53() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let c_s = continued.to_string_lossy().to_string();
    let big_ino = "9007199254740993";
    let raw = format!("p42\nfcwd\nn{cwd_s}\nf23\nD0x1\ni{big_ino}\nn{c_s}\n").into_bytes();

    let mut cache = DarwinOpenFilesCache::new();
    let sampled = HashMap::from([(42u64, 1_000_000u64)]);
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(42, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: raw.clone(),
            }
        });
    backend.file_ids.insert(c_s.clone(), format!("1:{big_ino}"));
    let open = cache.open_files(&[42], &sampled, &mut backend);
    assert!(open.get(&42).unwrap().as_ref().unwrap().contains(&c_s));
}

#[test]
fn t33_darwin_binds_nothing_when_held_session_header_is_malformed() {
    let (_dir, home, cwd, roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let bad = home
        .join(".omp/agent/sessions")
        .join(slug(&cwd_s))
        .join("2026-10-02_bad.jsonl");
    fs::write(&bad, "not a session header\n").unwrap();

    let probe = MockHeldProbe {
        open_files: HashMap::from([(
            42,
            Some(vec![
                bad.to_string_lossy().to_string(),
                continued.to_string_lossy().to_string(),
            ]),
        )]),
        terminals: HashMap::new(),
    };
    assert_eq!(held_transcript(&roots, &cwd_s, &[42], &probe).path, None);
}

#[test]
fn t34_darwin_lists_again_only_when_stale_or_start_differs() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let c_s = continued.to_string_lossy().to_string();
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: lsof_listing(pid, &cwd_s, std::slice::from_ref(&c_s)),
            }
        });

    assert!(
        cache
            .open_files(&[pid], &sampled, &mut backend)
            .contains_key(&pid)
    );
    assert_eq!(backend.lsof_calls.len(), 1);
    // Within 2000ms freshness window -> reused without calling lsof.
    backend.now.set(11_000.0);
    assert!(
        cache
            .open_files(&[pid], &sampled, &mut backend)
            .contains_key(&pid)
    );
    assert_eq!(backend.lsof_calls.len(), 1);
    // Past 2000ms freshness window -> re-queried.
    backend.now.set(13_000.0);
    assert!(
        cache
            .open_files(&[pid], &sampled, &mut backend)
            .contains_key(&pid)
    );
    assert_eq!(backend.lsof_calls.len(), 2);
}

#[test]
fn t35_darwin_rejects_lsof_output_exceeding_byte_cap() {
    let pid = 42u64;
    let sampled = HashMap::from([(pid, 1_000_000u64)]);
    let mut cache = DarwinOpenFilesCache::new();
    let oversized = vec![b'n'; LSOF_MAX_BYTES + 1];
    let mut backend =
        MockDarwinBackend::new(HashMap::from([(pid, vec![Some(1_000_000)])]), move |_| {
            LsofOutcome::Complete {
                exit_code: 0,
                stdout: oversized.clone(),
            }
        });
    assert!(cache.open_files(&[pid], &sampled, &mut backend).is_empty());
}

#[test]
fn t36_darwin_handles_reused_listing_when_second_pid_added_and_first_reused() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let c_s = continued.to_string_lossy().to_string();
    let p1 = 42u64;
    let p2 = 43u64;
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend = MockDarwinBackend::new(
        HashMap::from([(p1, vec![Some(1_000_000)]), (p2, vec![Some(7_000_000)])]),
        move |pids| {
            if pids == [p1] {
                LsofOutcome::Complete {
                    exit_code: 0,
                    stdout: lsof_listing(p1, &cwd_s, std::slice::from_ref(&c_s)),
                }
            } else {
                LsofOutcome::Complete {
                    exit_code: 0,
                    stdout: format!("p{p2}\nfcwd\nn{cwd_s}\n").into_bytes(),
                }
            }
        },
    );
    let s1 = HashMap::from([(p1, 1_000_000)]);
    assert!(cache.open_files(&[p1], &s1, &mut backend).contains_key(&p1));

    // Now p1's start changes on the post-check while p2 is queried.
    backend
        .starts
        .insert(p1, vec![Some(1_000_000), Some(2_000_000)]);
    backend.start_calls.borrow_mut().clear();
    let s2 = HashMap::from([(p1, 1_000_000), (p2, 7_000_000)]);
    let open = cache.open_files(&[p1, p2], &s2, &mut backend);
    assert!(!open.contains_key(&p1));
    assert!(open.contains_key(&p2));
}

#[test]
fn t37_darwin_binds_nothing_when_any_held_name_is_refused() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    for refused in [format!("{cwd_s}/a\\x01b"), format!("{cwd_s}/a\\qb")] {
        let raw = format!("p42\nf23\nn{refused}\nf24\nn{}\n", continued.display());
        assert!(
            parse_lsof_output(raw.as_bytes())
                .get(&42)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn t38_darwin_rechecks_reused_start_even_when_lsof_fails_for_new_pid() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let c_s = continued.to_string_lossy().to_string();
    let p1 = 42u64;
    let p2 = 43u64;
    let mut cache = DarwinOpenFilesCache::new();
    let mut call_n = 0;
    let mut backend = MockDarwinBackend::new(
        HashMap::from([(p1, vec![Some(1_000_000)]), (p2, vec![Some(7_000_000)])]),
        move |_| {
            call_n += 1;
            if call_n == 1 {
                LsofOutcome::Complete {
                    exit_code: 0,
                    stdout: lsof_listing(p1, &cwd_s, std::slice::from_ref(&c_s)),
                }
            } else {
                LsofOutcome::Failed
            }
        },
    );
    assert!(
        cache
            .open_files(&[p1], &HashMap::from([(p1, 1_000_000)]), &mut backend)
            .contains_key(&p1)
    );
    backend
        .starts
        .insert(p1, vec![Some(1_000_000), Some(2_000_000)]);
    backend.start_calls.borrow_mut().clear();
    let open = cache.open_files(
        &[p1, p2],
        &HashMap::from([(p1, 1_000_000), (p2, 7_000_000)]),
        &mut backend,
    );
    assert!(!open.contains_key(&p1));
    assert!(!open.contains_key(&p2));
}

#[test]
fn t39_darwin_exit_code_1_with_missing_second_pid_fails_closed_for_missing_pid() {
    let (_dir, home, cwd, _roots) = darwin_fixture();
    let cwd_s = cwd.to_string_lossy().to_string();
    let continued = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let c_s = continued.to_string_lossy().to_string();
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend = MockDarwinBackend::new(
        HashMap::from([(42, vec![Some(1_000_000)]), (43, vec![Some(5_000_000)])]),
        move |_| LsofOutcome::Complete {
            exit_code: 1,
            stdout: lsof_listing(42, &cwd_s, std::slice::from_ref(&c_s)),
        },
    );
    let open = cache.open_files(
        &[42, 43],
        &HashMap::from([(42, 1_000_000), (43, 5_000_000)]),
        &mut backend,
    );
    assert!(open.contains_key(&42));
    assert!(!open.contains_key(&43));
}

#[test]
fn t40_darwin_lsof_exit_code_2_is_rejected() {
    let mut cache = DarwinOpenFilesCache::new();
    let mut backend = MockDarwinBackend::new(HashMap::from([(42, vec![Some(1_000_000)])]), |_| {
        LsofOutcome::Complete {
            exit_code: 2,
            stdout: b"p42\nfcwd\nn/work\n".to_vec(),
        }
    });
    assert!(
        cache
            .open_files(&[42], &HashMap::from([(42, 1_000_000)]), &mut backend)
            .is_empty()
    );
}

// ============================================================================
// Group 3: omp_pane_route & omp_route_transcript end-to-end scenarios (20 tests)
// ============================================================================

#[test]
fn t41_relative_cwd_finds_session_in_directory_omp_moved_into() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let a = home.join("A");
    let rel = a.join("rel");
    fs::create_dir_all(&rel).unwrap();
    let rel_s = rel.to_string_lossy().to_string();
    let path = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&rel_s))
            .join("2026-10-01_s1.jsonl"),
        &rel_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(100),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--cwd", "rel"])),
    }]);
    provider.memories.insert(
        100,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.launch_dir, None); // relative --cwd is not an absolute launch dir
    let probe = MockHeldProbe {
        open_files: HashMap::from([(100, Some(vec![path.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        omp_route_transcript(&route, &rel_s, &probe).as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
}

#[test]
fn t42_absolute_cwd_follows_omp_into_resumed_project_via_held_and_breadcrumb() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let x = home.join("X");
    let y = home.join("Y");
    fs::create_dir_all(&x).unwrap();
    fs::create_dir_all(&y).unwrap();
    let x_s = x.to_string_lossy().to_string();
    let y_s = y.to_string_lossy().to_string();
    let _p_x = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&x_s))
            .join("2026-10-01_first.jsonl"),
        &x_s,
        "ok",
        3,
    );
    let p_y = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&y_s))
            .join("2026-10-01_s1.jsonl"),
        &y_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(101),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--cwd", &x_s])),
    }]);
    provider.memories.insert(
        101,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![
                format!("HOME={}", home.display()),
                "TMUX=/tmp/tmux-1/default,1,0".into(),
                "TMUX_PANE=%4244".into(),
            ],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.launch_dir.as_deref(), Some(x_s.as_str()));

    let probe = MockHeldProbe {
        open_files: HashMap::from([(101, Some(vec![p_y.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        omp_route_transcript(&route, &y_s, &probe).as_deref(),
        Some(p_y.to_string_lossy().as_ref())
    );

    // Via tmux breadcrumb when nothing held open.
    fs::create_dir_all(home.join(".omp/agent/terminal-sessions")).unwrap();
    fs::write(
        home.join(".omp/agent/terminal-sessions/tmux-%4244"),
        format!("{y_s}\n{}\n", p_y.display()),
    )
    .unwrap();
    let probe_empty = MockHeldProbe {
        open_files: HashMap::new(),
        terminals: HashMap::new(),
    };
    assert_eq!(
        omp_route_transcript(&route, &y_s, &probe_empty).as_deref(),
        Some(p_y.to_string_lossy().as_ref())
    );
}

#[test]
fn t43_absolute_cwd_finds_session_when_herdr_cwd_differs_from_omp_cwd() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let target = home.join("B");
    let pane_cwd = home.join("project");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&pane_cwd).unwrap();
    let target_s = target.to_string_lossy().to_string();
    let pane_s = pane_cwd.to_string_lossy().to_string();
    let p_target = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&target_s))
            .join("2026-10-01_s1.jsonl"),
        &target_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(102),
        name: Some("omp".into()),
        argv: Some(s(&[
            "omp",
            "--cwd",
            "/elsewhere",
            &format!("--cwd={target_s}"),
        ])),
    }]);
    provider.memories.insert(
        102,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    let probe = MockHeldProbe {
        open_files: HashMap::from([(102, Some(vec![p_target.to_string_lossy().to_string()]))]),
        terminals: HashMap::new(),
    };
    assert_eq!(
        omp_route_transcript(&route, &pane_s, &probe).as_deref(),
        Some(p_target.to_string_lossy().as_ref())
    );
}

#[test]
fn t44_empty_or_trailing_cwd_leaves_omp_where_it_started() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let pane_cwd = home.join("project");
    fs::create_dir_all(&pane_cwd).unwrap();
    let pane_s = pane_cwd.to_string_lossy().to_string();
    let p = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&pane_s))
            .join("2026-10-01_s1.jsonl"),
        &pane_s,
        "ok",
        3,
    );

    for opts in [
        s(&["omp", "--cwd"]),
        s(&["omp", "--cwd="]),
        s(&["omp", "--cwd", ""]),
    ] {
        let mut provider = MockOmpPaneProvider::new(&home);
        provider.processes = Some(vec![OmpForegroundProcess {
            pid: Some(103),
            name: Some("omp".into()),
            argv: Some(opts),
        }]);
        provider.memories.insert(
            103,
            Some(ProcessMemory {
                argv: vec![],
                environ: vec![format!("HOME={}", home.display())],
            }),
        );
        let route = match omp_pane_route("p1", None, &mut provider) {
            OmpPaneRouteResult::Route(r) => r,
            other => panic!("expected Route, got {other:?}"),
        };
        assert_eq!(route.launch_dir, None);
        let probe = MockHeldProbe {
            open_files: HashMap::from([(103, Some(vec![p.to_string_lossy().to_string()]))]),
            terminals: HashMap::new(),
        };
        assert_eq!(
            omp_route_transcript(&route, &pane_s, &probe).as_deref(),
            Some(p.to_string_lossy().as_ref())
        );
    }
}

#[test]
fn t45_omp_processes_with_different_launch_dirs_return_unproved() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let b = home.join("B").to_string_lossy().to_string();
    let c = home.join("C").to_string_lossy().to_string();

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![
        OmpForegroundProcess {
            pid: Some(1),
            name: Some("omp".into()),
            argv: Some(s(&["omp", "--cwd", &b])),
        },
        OmpForegroundProcess {
            pid: Some(2),
            name: Some("omp".into()),
            argv: Some(s(&["omp", &format!("--cwd={c}")])),
        },
    ]);
    provider.memories.insert(
        1,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    provider.memories.insert(
        2,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => assert_eq!(r.launch_dir, None),
        other => panic!("expected Route with launch_dir=None, got {other:?}"),
    }
}

#[test]
fn t46_omp_own_package_installs_and_workers_are_ignored_beside_real_omp() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![
        OmpForegroundProcess {
            pid: Some(10),
            name: Some("omp".into()),
            argv: Some(s(&["/usr/bin/omp"])),
        },
        OmpForegroundProcess {
            pid: Some(11),
            name: Some("omp".into()),
            argv: Some(s(&["/usr/bin/omp", "add", "--cwd", "/tmp/e1", "lodash"])),
        },
        OmpForegroundProcess {
            pid: Some(12),
            name: Some("omp".into()),
            argv: Some(s(&["/usr/bin/omp", "__omp_worker_tts"])),
        },
    ]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.pids, vec![10]);
}

#[test]
fn t47_wsl_helper_whose_argv_only_probe_has_is_ignored() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![
        OmpForegroundProcess {
            pid: Some(11),
            name: Some("omp".into()),
            argv: None,
        },
        OmpForegroundProcess {
            pid: Some(10),
            name: Some("omp".into()),
            argv: Some(s(&["/usr/bin/omp"])),
        },
    ]);
    provider.memories.insert(
        11,
        Some(ProcessMemory {
            argv: s(&["/usr/bin/omp", "__omp_worker_tts"]),
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.pids, vec![10]);
    assert!(provider.probe_calls.contains(&(11, true)));
}

#[test]
fn t48_two_sessions_in_herdr_cwd_show_no_chat_even_with_one_under_launch_dir() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let pane_cwd = home.join("project");
    let target = home.join("B");
    fs::create_dir_all(&pane_cwd).unwrap();
    fs::create_dir_all(&target).unwrap();
    let pane_s = pane_cwd.to_string_lossy().to_string();
    let target_s = target.to_string_lossy().to_string();
    let p1 = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&pane_s))
            .join("2026-10-01_s1.jsonl"),
        &pane_s,
        "ok",
        3,
    );
    let p2 = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&pane_s))
            .join("2026-10-02_s2.jsonl"),
        &pane_s,
        "ok",
        3,
    );
    let p3 = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&target_s))
            .join("2026-10-03_s3.jsonl"),
        &target_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(10),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--cwd", &target_s])),
    }]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    let probe = MockHeldProbe {
        open_files: HashMap::from([(
            10,
            Some(vec![
                p1.to_string_lossy().to_string(),
                p2.to_string_lossy().to_string(),
                p3.to_string_lossy().to_string(),
            ]),
        )]),
        terminals: HashMap::new(),
    };
    assert_eq!(omp_route_transcript(&route, &pane_s, &probe), None);
}

#[test]
fn t49_reads_transcript_in_omp_profile_store() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let path = write_transcript(
        &home
            .join(".omp/profiles/personal/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(10),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--profile", "personal"])),
    }]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert!(omp_route_owns(&route, &path.to_string_lossy(), &cwd_s));
}

#[test]
fn t50_refuses_transcript_in_profile_store_that_links_outside_it() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let store = home
        .join(".omp/profiles/personal/agent/sessions")
        .join(slug(&cwd_s));
    fs::create_dir_all(&store).unwrap();
    let outside = write_transcript(&home.join("elsewhere.jsonl"), &cwd_s, "ok", 3);
    let link = store.join("2026-10-01_s1.jsonl");
    symlink(&outside, &link).unwrap();

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(10),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--profile", "personal"])),
    }]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert!(!omp_route_owns(&route, &link.to_string_lossy(), &cwd_s));
}

#[test]
fn t51_does_not_trust_omp_name_when_argv_inaccessible_or_belongs_to_other_exec() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(999_999),
        name: Some("omp".into()),
        argv: None,
    }]);
    // Probe returns None and process is still live -> Unproved.
    provider.start_ticks.insert(999_999, "12345".into());
    assert_eq!(
        omp_pane_route("p1", None, &mut provider),
        OmpPaneRouteResult::Unproved
    );

    // Probe returns another executable -> None (not an omp).
    provider.memories.insert(
        999_999,
        Some(ProcessMemory {
            argv: s(&["/bin/sleep", "30"]),
            environ: vec![],
        }),
    );
    assert_eq!(
        omp_pane_route("p1", None, &mut provider),
        OmpPaneRouteResult::None
    );
}

#[test]
fn t52_failed_probe_with_supplied_argv_returns_unproved() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(42),
        name: Some("omp".into()),
        argv: Some(s(&["omp"])),
    }]);
    provider.memories.insert(42, None);
    assert_eq!(
        omp_pane_route("p1", None, &mut provider),
        OmpPaneRouteResult::Unproved
    );
    assert_eq!(provider.probe_calls, vec![(42, false)]);
}

#[test]
fn t53_probe_env_finds_tmux_breadcrumb_when_argv_omitted() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let path = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    fs::create_dir_all(home.join(".omp/agent/terminal-sessions")).unwrap();
    fs::write(
        home.join(".omp/agent/terminal-sessions/tmux-%4242"),
        format!("{cwd_s}\n{}\n", path.display()),
    )
    .unwrap();

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(42),
        name: Some("omp".into()),
        argv: None,
    }]);
    provider.memories.insert(
        42,
        Some(ProcessMemory {
            argv: s(&["omp"]),
            environ: vec![
                format!("HOME={}", home.display()),
                "TMUX=/tmp/tmux-1/default,1,0".into(),
                "TMUX_PANE=%4242".into(),
            ],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(provider.probe_calls, vec![(42, true)]);
    let probe = MockHeldProbe {
        open_files: HashMap::new(),
        terminals: HashMap::new(),
    };
    assert_eq!(
        omp_route_transcript(&route, &cwd_s, &probe).as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
}

#[test]
fn t54_finds_moved_store_session_via_held_file_and_xdg_state_breadcrumb() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    let own = home.join("own-sessions");
    let data = home.join("xdg-data");
    let state = home.join("xdg-state");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(data.join("omp")).unwrap();
    fs::create_dir_all(state.join("omp/terminal-sessions")).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let path = write_transcript(&own.join("2026-10-01_s1.jsonl"), &cwd_s, "ok", 3);

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(50),
        name: Some("omp".into()),
        argv: Some(s(&["omp"])),
    }]);
    provider.memories.insert(
        50,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![
                format!("HOME={}", home.display()),
                format!("PI_CODING_AGENT_SESSION_DIR={}", own.display()),
                format!("XDG_DATA_HOME={}", data.display()),
                format!("XDG_STATE_HOME={}", state.display()),
                "TMUX=/tmp/tmux-1/default,1,0".into(),
                "TMUX_PANE=%4260".into(),
            ],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.layout.depth, 1);

    // Breadcrumb in default ~/.omp/agent/terminal-sessions is ignored because XDG_STATE_HOME is active.
    fs::create_dir_all(home.join(".omp/agent/terminal-sessions")).unwrap();
    fs::write(
        home.join(".omp/agent/terminal-sessions/tmux-%4260"),
        format!("{cwd_s}\n{}\n", path.display()),
    )
    .unwrap();
    let probe = MockHeldProbe {
        open_files: HashMap::new(),
        terminals: HashMap::new(),
    };
    assert_eq!(omp_route_transcript(&route, &cwd_s, &probe), None);

    fs::write(
        state.join("omp/terminal-sessions/tmux-%4260"),
        format!("{cwd_s}\n{}\n", path.display()),
    )
    .unwrap();
    assert_eq!(
        omp_route_transcript(&route, &cwd_s, &probe).as_deref(),
        Some(path.to_string_lossy().as_ref())
    );
}

#[test]
fn t55_holds_herdr_path_to_store_panes_omp_process_writes_to() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    let own = home.join("own-sessions");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let mine = write_transcript(&own.join("2026-10-01_s1.jsonl"), &cwd_s, "ok", 3);
    let decoy = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-02_decoy.jsonl"),
        &cwd_s,
        "decoy",
        3,
    );
    let elsewhere = write_transcript(
        &own.join("2026-10-03_s3.jsonl"),
        &home.join("elsewhere").to_string_lossy(),
        "decoy",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(60),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--session-dir", &own.to_string_lossy()])),
    }]);
    provider.memories.insert(
        60,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert!(omp_route_owns(&route, &mine.to_string_lossy(), &cwd_s));
    assert!(!omp_route_owns(&route, &decoy.to_string_lossy(), &cwd_s));
    assert!(!omp_route_owns(
        &route,
        &elsewhere.to_string_lossy(),
        &cwd_s
    ));
}

#[test]
fn t56_refuses_links_out_of_nested_flat_store_and_future_session_versions() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let outside = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&cwd_s))
            .join("2026-10-01_s1.jsonl"),
        &cwd_s,
        "ok",
        3,
    );
    let nested = home.join(".omp/agent/sessions/private");
    fs::create_dir_all(&nested).unwrap();
    let linked = nested.join("2026-10-01_s1.jsonl");
    symlink(&outside, &linked).unwrap();

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(70),
        name: Some("omp".into()),
        argv: Some(s(&["omp", "--session-dir", &nested.to_string_lossy()])),
    }]);
    provider.memories.insert(
        70,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert!(!omp_route_owns(&route, &linked.to_string_lossy(), &cwd_s));
    assert!(!omp_route_owns(&route, &outside.to_string_lossy(), &cwd_s));
}

#[test]
fn t57_reads_herdr_path_in_managed_store_whose_session_names_deleted_folder() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let cwd = home.join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().to_string();
    let gone = home.join("gone");
    let gone_s = gone.to_string_lossy().to_string();
    let path = write_transcript(
        &home
            .join(".omp/agent/sessions")
            .join(slug(&gone_s))
            .join("2026-10-01_s1.jsonl"),
        &gone_s,
        "ok",
        3,
    );

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(71),
        name: Some("omp".into()),
        argv: Some(s(&["omp"])),
    }]);
    provider.memories.insert(
        71,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    // Managed store (depth == 2) allows resumed session whose recorded cwd was deleted.
    assert!(omp_route_owns(&route, &path.to_string_lossy(), &cwd_s));
}

#[test]
fn t58_launch_directory_session_never_outranks_live_directory_session() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let a = home.join("A");
    let b = home.join("B");
    let own = home.join("own-sessions");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let a_s = a.to_string_lossy().to_string();
    let b_s = b.to_string_lossy().to_string();
    let old = write_transcript(&own.join("2026-10-01_old.jsonl"), &a_s, "decoy", 3);
    let named = write_transcript(&own.join("2026-10-03_named.jsonl"), &b_s, "named", 3);

    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(72),
        name: Some("omp".into()),
        argv: Some(s(&[
            "omp",
            "--cwd",
            &a_s,
            "--session-dir",
            &own.to_string_lossy(),
        ])),
    }]);
    provider.memories.insert(
        72,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    // Live foreground_cwd is B, so `old` (recorded in A) is rejected while `named` (recorded in B) is owned.
    assert!(!omp_route_owns(&route, &old.to_string_lossy(), &b_s));
    assert!(omp_route_owns(&route, &named.to_string_lossy(), &b_s));
}

#[test]
fn t59_agent_process_with_unreadable_argv_beside_readable_omp_returns_unproved() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![
        OmpForegroundProcess {
            pid: Some(10),
            name: Some("omp".into()),
            argv: Some(s(&["omp"])),
        },
        OmpForegroundProcess {
            pid: Some(11),
            name: Some("omp".into()),
            argv: None,
        },
    ]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![format!("HOME={}", home.display())],
        }),
    );
    provider.memories.insert(11, None);
    provider.start_ticks.insert(11, "55555".into());
    assert_eq!(
        omp_pane_route("p1", None, &mut provider),
        OmpPaneRouteResult::Unproved
    );

    // Once pid 11 exits (start_ticks returns None), route succeeds with pid 10.
    provider.start_ticks.remove(&11);
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(route.pids, vec![10]);
}

#[test]
fn t60_omp_processes_keeping_different_stores_return_unproved() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let a = home.join("a");
    let b = home.join("b");
    let mut provider = MockOmpPaneProvider::new(&home);
    provider.processes = Some(vec![
        OmpForegroundProcess {
            pid: Some(10),
            name: Some("omp".into()),
            argv: Some(s(&["omp"])),
        },
        OmpForegroundProcess {
            pid: Some(11),
            name: Some("omp".into()),
            argv: Some(s(&["omp"])),
        },
    ]);
    provider.memories.insert(
        10,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![
                format!("HOME={}", home.display()),
                format!("PI_CODING_AGENT_SESSION_DIR={}", a.display()),
            ],
        }),
    );
    provider.memories.insert(
        11,
        Some(ProcessMemory {
            argv: vec![],
            environ: vec![
                format!("HOME={}", home.display()),
                format!("PI_CODING_AGENT_SESSION_DIR={}", b.display()),
            ],
        }),
    );
    assert_eq!(
        omp_pane_route("p1", None, &mut provider),
        OmpPaneRouteResult::Unproved
    );

    // Single process -> Route with omp_route_store == a.
    provider.processes = Some(vec![OmpForegroundProcess {
        pid: Some(10),
        name: Some("omp".into()),
        argv: Some(s(&["omp"])),
    }]);
    let route = match omp_pane_route("p1", None, &mut provider) {
        OmpPaneRouteResult::Route(r) => r,
        other => panic!("expected Route, got {other:?}"),
    };
    assert_eq!(
        omp_route_store(&route, &a.join("2026-10-01_s1.jsonl").to_string_lossy()).as_deref(),
        Some(a.to_string_lossy().as_ref())
    );
}
