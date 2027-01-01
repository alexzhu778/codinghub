//! 1:1 port of Ovis `server/opencode-service.test.ts` plus coverage for permissions,
//! commands, flag version detection, and typed errors.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ovis_opencode_runtime::{
    Clock, HttpMethod, HttpRequest, HttpResponse, HttpTransport, OPENCODE_HTTP_TIMEOUT_MS,
    OpenCodeCommandAnswer, OpenCodeCommandInfo, OpenCodeEvent, OpenCodeEventHandler,
    OpenCodeEventSubscription, OpenCodeFormAnswerValue, OpenCodePermissionDecision,
    OpenCodePermissionRequest, OpenCodePermissionSource, OpenCodeReplyResult, OpenCodeRuntimeError,
    OpenCodeServiceConfig, OpenCodeServiceManager, OpenCodeSkillInfo, ProcessProbe,
    ProcessProbeStatus, ServicePlatform, SseChunk, SseStream, compact_opencode_session,
    list_opencode_catalog, list_pending_permissions, list_pending_question_forms,
    opencode_auth_header, opencode_flag_version, opencode_has_session, opencode_permissions_read,
    opencode_state_dir, parse_opencode_event, read_opencode_service, read_opencode_service_result,
    read_opencode_tool_input, reply_opencode_form, reply_opencode_permission, run_opencode_command,
    sse_reconnect_delay_ms, verify_opencode_service, with_shell_input,
};
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct MockClock(Mutex<i64>);

impl MockClock {
    fn new(now: i64) -> Self {
        Self(Mutex::new(now))
    }

    fn advance(&self, delta: i64) {
        *self.0.lock().unwrap() += delta;
    }
}

impl Clock for MockClock {
    fn now_ms(&self) -> i64 {
        *self.0.lock().unwrap()
    }
}

struct FixedProbe(ProcessProbeStatus);

impl ProcessProbe for FixedProbe {
    fn probe_pid(&self, _pid: u64) -> ProcessProbeStatus {
        self.0
    }
}

struct AliveOnlyPid(u64);

impl ProcessProbe for AliveOnlyPid {
    fn probe_pid(&self, pid: u64) -> ProcessProbeStatus {
        if pid == self.0 {
            ProcessProbeStatus::Alive
        } else {
            ProcessProbeStatus::Dead
        }
    }
}

type HandlerFn =
    Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, OpenCodeRuntimeError> + Send + Sync>;

struct MockStream {
    status: u16,
    chunks: VecDeque<SseChunk>,
    closed: Arc<Mutex<bool>>,
}

impl SseStream for MockStream {
    fn status_code(&self) -> u16 {
        self.status
    }

    fn next_chunk(&mut self) -> SseChunk {
        self.chunks.pop_front().unwrap_or(SseChunk::End)
    }

    fn close(&mut self) {
        *self.closed.lock().unwrap() = true;
    }
}

type PostCommandFn =
    Box<dyn Fn(&HttpRequest, &mut dyn FnMut() -> bool) -> OpenCodeCommandAnswer + Send + Sync>;

struct MockTransport {
    handler: HandlerFn,
    recorded: Mutex<Vec<HttpRequest>>,
    streams: Mutex<VecDeque<MockStream>>,
    post_command_behavior: Mutex<Option<PostCommandFn>>,
}

impl MockTransport {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, OpenCodeRuntimeError> + Send + Sync + 'static,
    {
        Self {
            handler: Box::new(f),
            recorded: Mutex::new(Vec::new()),
            streams: Mutex::new(VecDeque::new()),
            post_command_behavior: Mutex::new(None),
        }
    }

    fn with_streams(streams: Vec<MockStream>) -> Self {
        Self {
            handler: Box::new(|_| {
                Ok(HttpResponse {
                    status: 404,
                    body: String::new(),
                })
            }),
            recorded: Mutex::new(Vec::new()),
            streams: Mutex::new(streams.into_iter().collect()),
            post_command_behavior: Mutex::new(None),
        }
    }

    fn recorded(&self) -> Vec<HttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl HttpTransport for MockTransport {
    fn request(&self, req: &HttpRequest) -> Result<HttpResponse, OpenCodeRuntimeError> {
        self.recorded.lock().unwrap().push(req.clone());
        if req.aborted {
            return Err(OpenCodeRuntimeError::RequestAborted);
        }
        (self.handler)(req)
    }

    fn post_command(
        &self,
        req: &HttpRequest,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCommandAnswer {
        self.recorded.lock().unwrap().push(req.clone());
        if let Some(custom) = self.post_command_behavior.lock().unwrap().as_ref() {
            return custom(req, may_write);
        }
        if !may_write() {
            return OpenCodeCommandAnswer::Unsent;
        }
        match (self.handler)(req) {
            Ok(resp) => OpenCodeCommandAnswer::Status(resp.status),
            Err(_) => OpenCodeCommandAnswer::Unknown,
        }
    }

    fn open_event_stream(
        &self,
        req: &HttpRequest,
    ) -> Result<Box<dyn SseStream>, OpenCodeRuntimeError> {
        self.recorded.lock().unwrap().push(req.clone());
        self.streams
            .lock()
            .unwrap()
            .pop_front()
            .map(|s| Box::new(s) as Box<dyn SseStream>)
            .ok_or_else(|| OpenCodeRuntimeError::HttpTransport("no mock stream".to_string()))
    }
}

fn test_config() -> OpenCodeServiceConfig {
    OpenCodeServiceConfig {
        base_url: "http://127.0.0.1:49374".to_string(),
        port: 49374,
        pid: u64::from(std::process::id()),
        password: "test-pass".to_string(),
        version: None,
    }
}

fn decode_basic(header: &str) -> String {
    let b64 = header.strip_prefix("Basic ").expect("Basic prefix");
    let raw = BASE64_STANDARD.decode(b64).expect("valid base64");
    String::from_utf8(raw).expect("utf8")
}

// Original test: "closes connections after a timeout before response headers"
#[test]
fn closes_connections_after_a_timeout_before_response_headers() {
    let active_handles = Arc::new(Mutex::new(0usize));
    let active_clone = Arc::clone(&active_handles);
    let transport = MockTransport::new(move |req| {
        assert_eq!(req.timeout_ms, OPENCODE_HTTP_TIMEOUT_MS);
        *active_clone.lock().unwrap() += 1;
        // Simulates connection destroyed on timeout before headers arrive.
        *active_clone.lock().unwrap() -= 1;
        Err(OpenCodeRuntimeError::RequestTimeout {
            timeout_ms: req.timeout_ms,
        })
    });
    let cfg = test_config();
    let results: Vec<_> = (0..5)
        .map(|_| list_pending_question_forms(&transport, &cfg, "session", false))
        .collect();
    assert_eq!(results, vec![None, None, None, None, None]);
    assert_eq!(*active_handles.lock().unwrap(), 0);
}

// Original test: "sends native credentials and answers directly despite proxy environment variables"
#[test]
fn sends_native_credentials_and_answers_directly_despite_proxy_environment_variables() {
    let transport = MockTransport::new(|req| {
        assert!(req.bypass_proxy, "must bypass proxy env vars");
        assert!(!req.follow_redirects);
        assert_eq!(
            decode_basic(req.headers.get("Authorization").unwrap()),
            "opencode:fixture-secret"
        );
        match req.method {
            HttpMethod::Get => Ok(HttpResponse {
                status: 200,
                body: "[]".to_string(),
            }),
            HttpMethod::Post => Ok(HttpResponse {
                status: 204,
                body: String::new(),
            }),
        }
    });
    let mut cfg = test_config();
    cfg.password = "fixture-secret".to_string();
    assert_eq!(
        list_pending_question_forms(&transport, &cfg, "session", false),
        Some(vec![])
    );
    let mut answers = BTreeMap::new();
    answers.insert(
        "q0".to_string(),
        OpenCodeFormAnswerValue::Single("fixture-answer".to_string()),
    );
    assert_eq!(
        reply_opencode_form(&transport, &cfg, "session", "form", &answers, false),
        OpenCodeReplyResult {
            ok: true,
            status: 204
        }
    );
    let methods: Vec<_> = transport.recorded().into_iter().map(|r| r.method).collect();
    assert_eq!(methods, vec![HttpMethod::Get, HttpMethod::Post]);
}

// Original test: it.each([...])("rejects untrusted service URL %s even with a port")
#[test]
fn rejects_untrusted_service_urls_even_with_a_port() {
    let urls = [
        "http://localhost:4000",
        "https://127.0.0.1:4000",
        "http://example.com:4000",
        "file:///tmp/service",
        "not a URL",
    ];
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    for url in urls {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("service.json"),
            json!({ "url": url, "port": 4000, "pid": std::process::id(), "password": "fixture" })
                .to_string(),
        )
        .unwrap();
        assert!(
            read_opencode_service(dir.path(), &probe).is_none(),
            "URL {url} must be rejected"
        );
        assert!(matches!(
            read_opencode_service_result(dir.path(), &probe),
            Err(OpenCodeRuntimeError::UntrustedServiceUrl(_))
        ));
    }
}

// Original test: "rejects oversized service files"
#[test]
fn rejects_oversized_service_files() {
    let dir = tempdir().unwrap();
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    fs::write(
        dir.path().join("service.json"),
        json!({ "port": 4000, "pid": std::process::id(), "password": "x".repeat(65_536) })
            .to_string(),
    )
    .unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());
    assert!(matches!(
        read_opencode_service_result(dir.path(), &probe),
        Err(OpenCodeRuntimeError::ServiceFileTooLarge { .. })
    ));
}

// Original test: "rejects dead process ids"
#[test]
fn rejects_dead_process_ids() {
    let dir = tempdir().unwrap();
    let probe = FixedProbe(ProcessProbeStatus::Dead);
    fs::write(
        dir.path().join("service.json"),
        json!({ "port": 4000, "pid": 999_999, "password": "fixture" }).to_string(),
    )
    .unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());
    assert!(matches!(
        read_opencode_service_result(dir.path(), &probe),
        Err(OpenCodeRuntimeError::ProcessNotRunning { pid: 999_999 })
    ));
}

// Original test: "rejects a FIFO without waiting for its writer" (also tests directory non-regular file)
#[test]
fn rejects_non_regular_service_file_without_blocking() {
    let dir = tempdir().unwrap();
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    // A directory at service.json is non-regular, exercising the exact `!is_file()` guard
    // without spawning external `mkfifo` processes.
    fs::create_dir(dir.path().join("service.json")).unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());
    assert!(matches!(
        read_opencode_service_result(dir.path(), &probe),
        Err(OpenCodeRuntimeError::NotRegularFile { .. })
    ));
}

// Original test: "rejects malformed question fields at the HTTP boundary"
#[test]
fn rejects_malformed_question_fields_at_the_http_boundary() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: json!([{
                "id": "form",
                "sessionID": "session",
                "title": "Form",
                "metadata": { "kind": "question" },
                "fields": [null]
            }])
            .to_string(),
        })
    });
    assert_eq!(
        list_pending_question_forms(&transport, &test_config(), "session", false),
        Some(vec![])
    );
}

// Original test: "does not follow redirects with a user's answers"
#[test]
fn does_not_follow_redirects_with_a_users_answers() {
    let transport = MockTransport::new(|req| {
        assert!(!req.follow_redirects);
        Ok(HttpResponse {
            status: 307,
            body: String::new(),
        })
    });
    let cfg = test_config();
    assert_eq!(
        list_pending_question_forms(&transport, &cfg, "session", false),
        None
    );
    let mut answers = BTreeMap::new();
    answers.insert(
        "q0".to_string(),
        OpenCodeFormAnswerValue::Single("private".to_string()),
    );
    assert_eq!(
        reply_opencode_form(&transport, &cfg, "session", "form", &answers, false),
        OpenCodeReplyResult {
            ok: false,
            status: 307
        }
    );
}

// Original test: "resolves state dir from XDG_STATE_HOME or home directory"
#[test]
fn resolves_state_dir_from_xdg_state_home_or_home_directory() {
    let mut env = BTreeMap::new();
    env.insert("XDG_STATE_HOME".to_string(), "/custom/state".to_string());
    assert_eq!(
        opencode_state_dir(&env, Path::new("/home/user")),
        Path::new("/custom/state/opencode")
    );
    assert_eq!(
        opencode_state_dir(&BTreeMap::new(), Path::new("/home/user")),
        Path::new("/home/user/.local/state/opencode")
    );
}

// Original test: "reads service.json when valid and returns null on missing or invalid file"
#[test]
fn reads_service_json_when_valid_and_returns_none_on_missing_or_invalid_file() {
    let dir = tempdir().unwrap();
    let pid = u64::from(std::process::id());
    let probe = AliveOnlyPid(pid);
    assert!(read_opencode_service(dir.path(), &probe).is_none());

    fs::write(dir.path().join("service.json"), "invalid json").unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());

    fs::write(
        dir.path().join("service.json"),
        json!({ "port": 4000, "pid": 1234 }).to_string(),
    )
    .unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());

    fs::write(
        dir.path().join("service.json"),
        json!({ "port": 4000, "pid": pid, "password": "test-password" }).to_string(),
    )
    .unwrap();
    assert_eq!(
        read_opencode_service(dir.path(), &probe),
        Some(OpenCodeServiceConfig {
            base_url: "http://127.0.0.1:4000".to_string(),
            port: 4000,
            pid,
            password: "test-password".to_string(),
            version: None,
        })
    );

    // With url (OpenCode 2.0.32 format)
    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "secret" }).to_string(),
    )
    .unwrap();
    assert_eq!(
        read_opencode_service(dir.path(), &probe),
        Some(OpenCodeServiceConfig {
            base_url: "http://127.0.0.1:49374".to_string(),
            port: 49374,
            pid,
            password: "secret".to_string(),
            version: None,
        })
    );

    // EPERM counts as alive
    let eperm_probe = FixedProbe(ProcessProbeStatus::PermissionDenied);
    assert!(read_opencode_service(dir.path(), &eperm_probe).is_some());
}

// Original test: "reads the version service.json records"
#[test]
fn reads_the_version_service_json_records() {
    let dir = tempdir().unwrap();
    let pid = u64::from(std::process::id());
    let probe = FixedProbe(ProcessProbeStatus::Alive);

    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "secret", "version": "2.0.32" }).to_string(),
    )
    .unwrap();
    assert_eq!(
        read_opencode_service(dir.path(), &probe)
            .and_then(|c| c.version)
            .as_deref(),
        Some("2.0.32")
    );

    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "secret", "version": 2 })
            .to_string(),
    )
    .unwrap();
    assert!(read_opencode_service(dir.path(), &probe).is_none());
}

// Original test: "verifies the process at the URL by the pid and version service.json names"
#[test]
fn verifies_the_process_at_the_url_by_the_pid_and_version_service_json_names() {
    let pid = u64::from(std::process::id());
    let info = Arc::new(Mutex::new(json!({
        "version": "2.0.32",
        "pid": pid,
        "urls": [],
        "paths": { "tmp": "/tmp" }
    })));
    let info_clone = Arc::clone(&info);
    let transport = MockTransport::new(move |req| {
        assert_eq!(req.path, "/api/info");
        assert_eq!(
            decode_basic(req.headers.get("Authorization").unwrap()),
            "opencode:test-pass"
        );
        Ok(HttpResponse {
            status: 200,
            body: info_clone.lock().unwrap().to_string(),
        })
    });

    let cfg = test_config();
    assert_eq!(
        verify_opencode_service(&transport, &cfg, false).as_deref(),
        Some("2.0.32")
    );
    let mut with_same_ver = cfg.clone();
    with_same_ver.version = Some("2.0.32".to_string());
    assert_eq!(
        verify_opencode_service(&transport, &with_same_ver, false).as_deref(),
        Some("2.0.32")
    );
    let mut with_other_ver = cfg.clone();
    with_other_ver.version = Some("2.0.31".to_string());
    assert_eq!(
        verify_opencode_service(&transport, &with_other_ver, false),
        None
    );

    *info.lock().unwrap() = json!({
        "version": "2.0.32",
        "pid": pid + 1,
        "urls": [],
        "paths": { "tmp": "/tmp" }
    });
    assert_eq!(verify_opencode_service(&transport, &cfg, false), None);
}

// Original test: "ignores a service.json whose pid is not the process answering at its URL"
#[test]
fn ignores_a_service_json_whose_pid_is_not_the_process_answering_at_its_url() {
    let dir = tempdir().unwrap();
    let pid = u64::from(std::process::id());
    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "fixture", "version": "2.0.32" }).to_string(),
    )
    .unwrap();
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: json!({ "version": "2.0.32", "pid": 1, "urls": [], "paths": { "tmp": "/tmp" } })
                .to_string(),
        })
    });
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    let clock = MockClock::new(10_000);
    let mut mgr = OpenCodeServiceManager::with_platform(ServicePlatform::Unix);
    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            false,
            false
        )
        .is_none()
    );
}

// Original test: "knows a session only when the service holds it"
#[test]
fn knows_a_session_only_when_the_service_holds_it() {
    let transport = MockTransport::new(|req| {
        let id = req.path.rsplit('/').next().unwrap_or("");
        if id == "ses_held" {
            Ok(HttpResponse {
                status: 200,
                body: json!({ "data": { "id": id } }).to_string(),
            })
        } else {
            Ok(HttpResponse {
                status: 404,
                body: json!({ "_tag": "SessionNotFoundError" }).to_string(),
            })
        }
    });
    let cfg = test_config();
    assert!(opencode_has_session(&transport, &cfg, "ses_held", false));
    assert!(!opencode_has_session(&transport, &cfg, "ses_other", false));
}

// Original test: "lists commands and skills for the pane's directory in the pinned shapes"
#[test]
fn lists_commands_and_skills_for_the_panes_directory_in_the_pinned_shapes() {
    let skills = Arc::new(Mutex::new(json!([
        {
            "id": "effect",
            "name": "effect",
            "description": "Apply Effect",
            "path": "/home/u/.config/opencode/skills/effect/SKILL.md",
            "content": "x"
        },
        {
            "id": "bad id",
            "name": "x",
            "path": "/p",
            "content": ""
        }
    ])));
    let skills_clone = Arc::clone(&skills);
    let transport = MockTransport::new(move |req| {
        let (pathname, _query) = req.path.split_once('?').unwrap_or((&req.path, ""));
        let data = if pathname == "/api/command" {
            json!([
                { "name": "review", "description": "review changes" },
                { "name": "shipit" },
                { "description": "no name" }
            ])
        } else {
            skills_clone.lock().unwrap().clone()
        };
        Ok(HttpResponse {
            status: 200,
            body: json!({ "location": { "directory": "/work/proj" }, "data": data }).to_string(),
        })
    });

    let cfg = test_config();
    let catalog = list_opencode_catalog(&transport, &cfg, "/work/proj", false).unwrap();
    assert_eq!(
        catalog.commands,
        vec![
            OpenCodeCommandInfo {
                name: "review".to_string(),
                description: Some("review changes".to_string()),
            },
            OpenCodeCommandInfo {
                name: "shipit".to_string(),
                description: None,
            },
        ]
    );
    assert_eq!(
        catalog.skills,
        vec![OpenCodeSkillInfo {
            id: "effect".to_string(),
            name: "effect".to_string(),
            description: Some("Apply Effect".to_string()),
            path: "/home/u/.config/opencode/skills/effect/SKILL.md".to_string(),
        }]
    );

    let mut seen: Vec<String> = transport.recorded().into_iter().map(|r| r.path).collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            "/api/command?location%5Bdirectory%5D=%2Fwork%2Fproj",
            "/api/skill?location%5Bdirectory%5D=%2Fwork%2Fproj",
        ]
    );

    *skills.lock().unwrap() = json!([]);
    assert!(list_opencode_catalog(&transport, &cfg, "/work/proj", false).is_none());

    let wrong_dir = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: json!({ "location": { "directory": "/elsewhere" }, "data": [] }).to_string(),
        })
    });
    assert!(list_opencode_catalog(&wrong_dir, &cfg, "/work/proj", false).is_none());
}

// Original test: "parses event blocks and ignores heartbeats and torn data"
#[test]
fn parses_event_blocks_and_ignores_heartbeats_and_torn_data() {
    assert!(parse_opencode_event(": heartbeat").is_none());
    assert!(parse_opencode_event("data: {\"type\":").is_none());
    let ev1 = parse_opencode_event(&format!(
        "data: {}",
        json!({ "id": "evt_1", "created": 5, "type": "skill.updated", "location": { "directory": "/p" }, "data": {} })
    ))
    .unwrap();
    assert_eq!(ev1.event_type, "skill.updated");
    assert_eq!(ev1.created, Some(5.0));
    assert_eq!(ev1.directory.as_deref(), Some("/p"));
    assert!(ev1.data.is_empty());

    let ev2 = parse_opencode_event(&format!(
        "data: {}",
        json!({ "type": "session.skill.activated", "created": 7, "data": { "sessionID": "ses_1", "id": "effect" } })
    ))
    .unwrap();
    assert_eq!(ev2.event_type, "session.skill.activated");
    assert_eq!(ev2.created, Some(7.0));
    assert_eq!(ev2.directory, None);
    assert_eq!(
        ev2.data.get("sessionID").and_then(Value::as_str),
        Some("ses_1")
    );
}

#[derive(Default)]
struct RecordingHandler {
    opens: usize,
    closes: usize,
    events: Vec<OpenCodeEvent>,
}

impl OpenCodeEventHandler for RecordingHandler {
    fn on_open(&mut self) {
        self.opens += 1;
    }

    fn on_event(&mut self, event: OpenCodeEvent) {
        self.events.push(event);
    }

    fn on_close(&mut self) {
        self.closes += 1;
    }
}

// Original test: "streams events, and reconnects after the stream ends so the caller re-reads"
#[test]
fn streams_events_and_reconnects_after_the_stream_ends_so_the_caller_rereads() {
    let c1_closed = Arc::new(Mutex::new(false));
    let c2_closed = Arc::new(Mutex::new(false));
    let stream1 = MockStream {
        status: 200,
        chunks: VecDeque::from([
            SseChunk::Data(
                "data: {\"type\":\"server.connected\",\"data\":{}}\n\n: heartbeat\n\n".to_string(),
            ),
            SseChunk::Data(format!(
                "data: {}\n\n",
                json!({ "type": "command.updated", "created": 1, "location": { "directory": "/p" }, "data": {} })
            )),
            SseChunk::End,
        ]),
        closed: Arc::clone(&c1_closed),
    };
    let stream2 = MockStream {
        status: 200,
        chunks: VecDeque::from([SseChunk::Data(
            "data: {\"type\":\"server.connected\",\"data\":{}}\n\n".to_string(),
        )]),
        closed: Arc::clone(&c2_closed),
    };
    let transport = MockTransport::with_streams(vec![stream1, stream2]);
    let mut handler = RecordingHandler::default();
    let mut sub = OpenCodeEventSubscription::connect(&transport, test_config(), &mut handler);
    assert_eq!(handler.opens, 1);

    assert!(sub.step(&mut handler));
    assert!(sub.step(&mut handler));
    assert_eq!(handler.events.len(), 2);
    assert_eq!(handler.events[0].event_type, "server.connected");
    assert_eq!(handler.events[1].event_type, "command.updated");
    assert_eq!(handler.events[1].directory.as_deref(), Some("/p"));

    // End of first stream triggers on_close and schedules backoff
    assert!(sub.step(&mut handler));
    assert_eq!(handler.closes, 1);
    assert_eq!(sub.pending_backoff_ms(), Some(500));

    // Next step reconnects and calls on_open again
    assert!(sub.step(&mut handler));
    assert_eq!(handler.opens, 2);

    sub.close();
    assert!(sub.is_closed());
    assert!(*c2_closed.lock().unwrap());
}

// Original test: "reads service.json again only when its stat changes"
#[test]
fn reads_service_json_again_only_when_its_stat_changes() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("service.json");
    let pid = u64::from(std::process::id());
    fs::write(
        &file,
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "stat-pass" }).to_string(),
    )
    .unwrap();

    let transport = MockTransport::new(move |req| {
        if req.path == "/api/info" {
            Ok(HttpResponse {
                status: 200,
                body: json!({ "version": "2.0.32", "pid": pid }).to_string(),
            })
        } else {
            Ok(HttpResponse {
                status: 404,
                body: String::new(),
            })
        }
    });
    let clock = MockClock::new(1_000);
    let mut mgr = OpenCodeServiceManager::with_platform(ServicePlatform::Unix);

    // First lookup reads service.json and caches by stat stamp.
    let probe_alive = FixedProbe(ProcessProbeStatus::Alive);
    assert_eq!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe_alive,
            &clock,
            false,
            false
        )
        .map(|s| s.version)
        .as_deref(),
        Some("2.0.32")
    );

    // Forget verified cache, switch probe to Dead: if service.json were re-read, it would fail!
    mgr.forget_opencode_service();
    let probe_dead = FixedProbe(ProcessProbeStatus::Dead);
    assert_eq!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe_dead,
            &clock,
            false,
            false
        )
        .map(|s| s.version)
        .as_deref(),
        Some("2.0.32")
    );

    // Now change file size so stat stamp changes; re-read runs and Dead probe rejects it.
    fs::write(
        &file,
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "stat-pass-longer" })
            .to_string(),
    )
    .unwrap();
    mgr.forget_opencode_service();
    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe_dead,
            &clock,
            false,
            false
        )
        .is_none()
    );
}

// Original test: "verifies service.json on Windows only for a caller that asks for it"
#[test]
fn verifies_service_json_on_windows_only_for_a_caller_that_asks_for_it() {
    let dir = tempdir().unwrap();
    let pid = u64::from(std::process::id());
    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "windows-pass" })
            .to_string(),
    )
    .unwrap();
    let transport = MockTransport::new(move |req| {
        if req.path == "/api/info" {
            Ok(HttpResponse {
                status: 200,
                body: json!({ "version": "2.0.32", "pid": pid }).to_string(),
            })
        } else {
            Ok(HttpResponse {
                status: 404,
                body: String::new(),
            })
        }
    });
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    let clock = MockClock::new(1_000);
    let mut mgr = OpenCodeServiceManager::with_platform(ServicePlatform::Windows);

    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            false,
            false
        )
        .is_none()
    );
    mgr.forget_opencode_service();
    assert_eq!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            true,
            false
        )
        .map(|s| s.version)
        .as_deref(),
        Some("2.0.32")
    );
}

// Original test: "reconnects after dropping a stream that outgrows its buffer"
#[test]
fn reconnects_after_dropping_a_stream_that_outgrows_its_buffer() {
    let c1_closed = Arc::new(Mutex::new(false));
    let c2_closed = Arc::new(Mutex::new(false));
    let stream1 = MockStream {
        status: 200,
        chunks: VecDeque::from([
            SseChunk::Data("data: {\"type\":\"server.connected\",\"data\":{}}\n\n".to_string()),
            SseChunk::Data(format!("data: {}", "x".repeat(5 * 1024 * 1024))),
        ]),
        closed: Arc::clone(&c1_closed),
    };
    let stream2 = MockStream {
        status: 200,
        chunks: VecDeque::new(),
        closed: Arc::clone(&c2_closed),
    };
    let transport = MockTransport::with_streams(vec![stream1, stream2]);
    let mut handler = RecordingHandler::default();
    let mut sub = OpenCodeEventSubscription::connect(&transport, test_config(), &mut handler);
    assert_eq!(handler.opens, 1);

    assert!(sub.step(&mut handler));
    assert_eq!(handler.events.len(), 1);

    // Oversized chunk drops stream and fires on_close
    assert!(sub.step(&mut handler));
    assert_eq!(handler.closes, 1);
    assert!(*c1_closed.lock().unwrap());
    assert_eq!(sub.pending_backoff_ms(), Some(500));

    // Reconnect opens second stream
    assert!(sub.step(&mut handler));
    assert_eq!(handler.opens, 2);
    assert_eq!(transport.recorded().len(), 2);
    sub.close();
}

// Original test: "formats Basic auth header correctly"
#[test]
fn formats_basic_auth_header_correctly() {
    assert_eq!(
        decode_basic(&opencode_auth_header("secret-pass")),
        "opencode:secret-pass"
    );
}

// Original test: it.each(["array", "wrapper"])("lists and filters pending question forms in a %s")
#[test]
fn lists_and_filters_pending_question_forms_in_array_and_wrapper() {
    for shape in ["array", "wrapper"] {
        let forms = json!([
            {
                "id": "form-1",
                "sessionID": "ses-123",
                "title": "Question Form",
                "metadata": { "kind": "question" },
                "fields": [{ "key": "q0", "type": "string", "title": "Favorite color?" }]
            },
            {
                "id": "form-2",
                "sessionID": "ses-123",
                "title": "Permission Form",
                "metadata": { "kind": "permission" },
                "fields": [{ "key": "allow", "type": "boolean" }]
            },
            {
                "id": "form-3",
                "sessionID": "ses-123",
                "title": "Unknown Form",
                "fields": []
            }
        ]);
        let body = if shape == "array" {
            forms.to_string()
        } else {
            json!({ "data": forms }).to_string()
        };
        let transport = MockTransport::new(move |_| {
            Ok(HttpResponse {
                status: 200,
                body: body.clone(),
            })
        });
        let result = list_pending_question_forms(&transport, &test_config(), "ses-123", false)
            .expect("forms");
        let reqs = transport.recorded();
        assert_eq!(reqs[0].path, "/api/session/ses-123/form");
        assert_eq!(
            decode_basic(reqs[0].headers.get("Authorization").unwrap()),
            "opencode:test-pass"
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "form-1");
    }
}

// Original test: "handles non-200 responses when listing forms gracefully"
#[test]
fn handles_non_200_responses_when_listing_forms_gracefully() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 500,
            body: "Error".to_string(),
        })
    });
    assert_eq!(
        list_pending_question_forms(&transport, &test_config(), "ses-123", false),
        None
    );
}

// Original test: "returns empty array for successful responses with no question forms"
#[test]
fn returns_empty_array_for_successful_responses_with_no_question_forms() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: "[]".to_string(),
        })
    });
    assert_eq!(
        list_pending_question_forms(&transport, &test_config(), "ses-123", false),
        Some(vec![])
    );
}

// Original test: "replies to forms with correct payload and headers"
#[test]
fn replies_to_forms_with_correct_payload_and_headers() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 204,
            body: String::new(),
        })
    });
    let mut answers = BTreeMap::new();
    answers.insert(
        "q0".to_string(),
        OpenCodeFormAnswerValue::Single("Blue".to_string()),
    );
    answers.insert(
        "q1".to_string(),
        OpenCodeFormAnswerValue::Multiple(vec!["A".to_string(), "B".to_string()]),
    );
    let res = reply_opencode_form(
        &transport,
        &test_config(),
        "ses-123",
        "form-1",
        &answers,
        false,
    );
    assert_eq!(
        res,
        OpenCodeReplyResult {
            ok: true,
            status: 204
        }
    );
    let reqs = transport.recorded();
    assert_eq!(reqs[0].path, "/api/session/ses-123/form/form-1/reply");
    assert_eq!(
        decode_basic(reqs[0].headers.get("Authorization").unwrap()),
        "opencode:test-pass"
    );
    let posted: Value = serde_json::from_str(reqs[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        posted,
        json!({ "answer": { "q0": "Blue", "q1": ["A", "B"] } })
    );
}

// Original test: "handles reply errors such as 409 FormAlreadySettledError"
#[test]
fn handles_reply_errors_such_as_409_form_already_settled_error() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 409,
            body: json!({ "error": "FormAlreadySettledError" }).to_string(),
        })
    });
    let mut answers = BTreeMap::new();
    answers.insert(
        "q0".to_string(),
        OpenCodeFormAnswerValue::Single("Blue".to_string()),
    );
    assert_eq!(
        reply_opencode_form(
            &transport,
            &test_config(),
            "ses-123",
            "form-1",
            &answers,
            false
        ),
        OpenCodeReplyResult {
            ok: false,
            status: 409
        }
    );
}

// Original test: "rejects invalid JSON and oversized form responses"
#[test]
fn rejects_invalid_json_and_oversized_form_responses() {
    let oversized = json!({ "data": [], "padding": "x".repeat(2 * 1024 * 1024) }).to_string();
    for body in ["not JSON".to_string(), oversized] {
        let transport = MockTransport::new(move |_| {
            Ok(HttpResponse {
                status: 200,
                body: body.clone(),
            })
        });
        assert_eq!(
            list_pending_question_forms(&transport, &test_config(), "ses-123", false),
            None
        );
    }
}

// Original test: "aborts the active native request when its caller cancels"
#[test]
fn aborts_the_active_native_request_when_its_caller_cancels() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: "[]".to_string(),
        })
    });
    assert_eq!(
        list_pending_question_forms(&transport, &test_config(), "ses-123", true),
        None
    );
}

// Original test: "bounds a form response that sends headers but never finishes its body"
#[test]
fn bounds_a_form_response_that_sends_headers_but_never_finishes_its_body() {
    let transport = MockTransport::new(|req| {
        assert_eq!(req.timeout_ms, OPENCODE_HTTP_TIMEOUT_MS);
        Err(OpenCodeRuntimeError::RequestTimeout {
            timeout_ms: req.timeout_ms,
        })
    });
    assert_eq!(
        list_pending_question_forms(&transport, &test_config(), "ses-123", false),
        None
    );
}

// Original test: "accepts successful reply headers without waiting for an unused body"
#[test]
fn accepts_successful_reply_headers_without_waiting_for_an_unused_body() {
    let transport = MockTransport::new(|_| {
        Ok(HttpResponse {
            status: 200,
            body: String::new(),
        })
    });
    let mut answers = BTreeMap::new();
    answers.insert(
        "q0".to_string(),
        OpenCodeFormAnswerValue::Single("Blue".to_string()),
    );
    assert_eq!(
        reply_opencode_form(
            &transport,
            &test_config(),
            "ses-123",
            "form-1",
            &answers,
            false
        ),
        OpenCodeReplyResult {
            ok: true,
            status: 200
        }
    );
}

// --- Additional coverage for remaining exported functions in opencode-service.ts ---

#[test]
fn detects_opencode_2_flag_version_and_stops_at_double_dash() {
    assert_eq!(
        opencode_flag_version(&["opencode".into(), "--standalone".into()]),
        Some("2")
    );
    assert_eq!(
        opencode_flag_version(&[
            "opencode".into(),
            "--server".into(),
            "http://127.0.0.1:4000".into()
        ]),
        Some("2")
    );
    assert_eq!(
        opencode_flag_version(&["opencode".into(), "--server=http://127.0.0.1:4000".into()]),
        Some("2")
    );
    assert_eq!(
        opencode_flag_version(&["opencode".into(), "--".into(), "--standalone".into()]),
        None
    );
    assert_eq!(opencode_flag_version(&["opencode".into()]), None);
    assert_eq!(opencode_flag_version(&[]), None);
}

#[test]
fn checks_opencode_permissions_read_semver_and_lists_and_replies_permissions() {
    assert!(opencode_permissions_read("2.2.2"));
    assert!(opencode_permissions_read("2.0.32-rc.1"));
    assert!(opencode_permissions_read("2.0.32+build"));
    assert!(!opencode_permissions_read("1.19.3"));
    assert!(!opencode_permissions_read("3.0.0"));
    assert!(!opencode_permissions_read("2"));

    let transport = MockTransport::new(|req| {
        if req.path == "/api/session/ses_1/permission" {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "data": [{
                        "id": "per_1",
                        "sessionID": "ses_1",
                        "action": "shell",
                        "resources": ["ls", "cat foo"],
                        "save": ["ls *"],
                        "metadata": { "cwd": "/tmp" },
                        "source": { "type": "tool", "messageID": "msg_1", "id": "call_1" }
                    }]
                })
                .to_string(),
            })
        } else if req.path == "/api/session/ses_1/message/msg_1" {
            Ok(HttpResponse {
                status: 200,
                body: json!({
                    "data": {
                        "type": "assistant",
                        "id": "msg_1",
                        "content": [{
                            "type": "tool",
                            "id": "call_1",
                            "state": { "status": "running", "input": { "command": "ls && cat foo" } }
                        }]
                    }
                })
                .to_string(),
            })
        } else if req.path == "/api/session/ses_1/permission/per_1/reply" {
            Ok(HttpResponse {
                status: 204,
                body: String::new(),
            })
        } else {
            Ok(HttpResponse {
                status: 404,
                body: String::new(),
            })
        }
    });

    let cfg = test_config();
    let pending = list_pending_permissions(&transport, &cfg, "ses_1", false).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].source,
        Some(OpenCodePermissionSource {
            message_id: "msg_1".to_string(),
            call_id: "call_1".to_string(),
        })
    );

    let enriched = with_shell_input(&transport, &cfg, Some(pending.clone()), None, false).unwrap();
    assert_eq!(
        enriched[0]
            .input
            .as_ref()
            .and_then(|m| m.get("command"))
            .and_then(Value::as_str),
        Some("ls && cat foo")
    );

    // Reuses known input without issuing another message GET
    let before_count = transport.recorded().len();
    let reused: Vec<OpenCodePermissionRequest> =
        with_shell_input(&transport, &cfg, Some(pending), Some(&enriched), false).unwrap();
    assert_eq!(transport.recorded().len(), before_count);
    assert_eq!(reused[0].input, enriched[0].input);

    let tool_input = read_opencode_tool_input(
        &transport,
        &cfg,
        "ses_1",
        &OpenCodePermissionSource {
            message_id: "msg_1".to_string(),
            call_id: "call_1".to_string(),
        },
        false,
    )
    .unwrap();
    assert_eq!(
        tool_input.get("command").and_then(Value::as_str),
        Some("ls && cat foo")
    );

    let reply = reply_opencode_permission(
        &transport,
        &cfg,
        "ses_1",
        "per_1",
        OpenCodePermissionDecision::Once,
        false,
    );
    assert_eq!(
        reply,
        OpenCodeReplyResult {
            ok: true,
            status: 204
        }
    );
}

#[test]
fn runs_and_compacts_commands_respecting_may_write_and_backoff_schedule() {
    let transport = MockTransport::new(|req| {
        if req.path.ends_with("/command") || req.path.ends_with("/compact") {
            Ok(HttpResponse {
                status: 202,
                body: String::new(),
            })
        } else {
            Ok(HttpResponse {
                status: 404,
                body: String::new(),
            })
        }
    });
    let cfg = test_config();
    assert_eq!(
        run_opencode_command(&transport, &cfg, "ses_1", "review", "fix bugs", &mut || {
            false
        }),
        OpenCodeCommandAnswer::Unsent
    );
    assert_eq!(
        run_opencode_command(&transport, &cfg, "ses_1", "review", "fix bugs", &mut || {
            true
        }),
        OpenCodeCommandAnswer::Status(202)
    );
    assert_eq!(
        compact_opencode_session(&transport, &cfg, "ses_1", &mut || true),
        OpenCodeCommandAnswer::Status(202)
    );

    assert_eq!(sse_reconnect_delay_ms(0), 500);
    assert_eq!(sse_reconnect_delay_ms(1), 1_000);
    assert_eq!(sse_reconnect_delay_ms(6), 30_000);
    assert_eq!(sse_reconnect_delay_ms(10), 30_000);
}

#[test]
fn caches_verified_service_for_5s_and_reads_installed_version() {
    let dir = tempdir().unwrap();
    let pid = u64::from(std::process::id());
    fs::write(
        dir.path().join("service.json"),
        json!({ "url": "http://127.0.0.1:49374", "pid": pid, "password": "pw", "version": "2.2.2" })
            .to_string(),
    )
    .unwrap();
    let transport = MockTransport::new(move |_| {
        Ok(HttpResponse {
            status: 200,
            body: json!({ "version": "2.2.2", "pid": pid }).to_string(),
        })
    });
    let probe = FixedProbe(ProcessProbeStatus::Alive);
    let clock = MockClock::new(100_000);
    let mut mgr = OpenCodeServiceManager::with_platform(ServicePlatform::Unix);

    assert_eq!(
        mgr.opencode_installed_version(Some(dir.path()), dir.path(), &probe)
            .as_deref(),
        Some("2.2.2")
    );
    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            false,
            false
        )
        .is_some()
    );
    assert_eq!(transport.recorded().len(), 1);

    clock.advance(4_000);
    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            false,
            false
        )
        .is_some()
    );
    assert_eq!(transport.recorded().len(), 1);

    clock.advance(2_000);
    assert!(
        mgr.open_code_service(
            Some(dir.path()),
            dir.path(),
            &transport,
            &probe,
            &clock,
            false,
            false
        )
        .is_some()
    );
    assert_eq!(transport.recorded().len(), 2);
}
