//! 1:1 Rust port of Ovis `server/watch.contract.test.ts` plus parser edge-case tests.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ovis_git_pr_watch::command::{CommandError, CommandOutput, CommandRunner, CommandSpec};
use ovis_git_pr_watch::watch::{
    PaneWatchOptions, WatchEvent, WatchServerMessage, WatchSessionRegistry, WatchStreamParser,
    build_pane_watch_spec, run_pane_watch, validate_watch_geometry,
};
use serde_json::json;

fn frame_line(text: &str) -> String {
    let b64 = BASE64_STANDARD.encode(text.as_bytes());
    format!(
        "{}\n",
        json!({ "type": "terminal.frame", "encoding": "ansi", "bytes": b64 })
    )
}

fn screen_frame_line(text: &str, width: u32, height: u32, full: bool) -> String {
    let b64 = BASE64_STANDARD.encode(text.as_bytes());
    format!(
        "{}\n",
        json!({
            "type": "terminal.frame",
            "encoding": "ansi",
            "bytes": b64,
            "width": width,
            "height": height,
            "full": full
        })
    )
}

struct MockObserveRunner {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

impl CommandRunner for MockObserveRunner {
    fn run(&self, _spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        Ok(CommandOutput {
            exit_code: Some(self.exit_code),
            stdout: self.stdout.as_bytes().to_vec(),
            stderr: self.stderr.as_bytes().to_vec(),
            stdout_overflow: false,
        })
    }
}

// Original contract test 1: "advertises watch in the initial snapshot"
#[test]
fn advertises_watch_spec_and_socket_env() {
    let spec = build_pane_watch_spec(&PaneWatchOptions {
        pane_id: "pane-1".to_string(),
        cols: 100,
        rows: 30,
        socket_path: "/tmp/herdr.sock".to_string(),
        herdr_bin: Some("/usr/local/bin/herdr".to_string()),
        kill_grace_ms: None,
        deadline_ms: None,
    });
    assert_eq!(spec.program, "/usr/local/bin/herdr");
    assert_eq!(
        spec.args,
        vec![
            "terminal", "session", "observe", "pane-1", "--cols", "100", "--rows", "30"
        ]
    );
    assert_eq!(
        spec.env_set,
        vec![(
            "HERDR_SOCKET_PATH".to_string(),
            "/tmp/herdr.sock".to_string()
        )]
    );
}

// Original contract test 2: "streams an unattached pane for an observe-role client without an attach process"
#[test]
fn streams_unattached_pane_for_observe_client_without_attach_process() {
    let mut registry = WatchSessionRegistry::new();
    let spec = registry
        .start_watch("pane-1", &json!(100), &json!(30))
        .expect("start_watch");
    assert_eq!(
        spec.args[0..4],
        ["terminal", "session", "observe", "pane-1"]
    );
    assert_eq!(registry.active_count(), 1);

    let initial = registry.feed_chunk("pane-1", &frame_line("initial screen\n"));
    assert_eq!(
        initial,
        vec![WatchServerMessage::WatchData {
            pane_id: "pane-1".to_string(),
            data: "initial screen\n".to_string(),
        }]
    );

    let marker = "watch-abcdef0123456789";
    let live = registry.feed_chunk("pane-1", &frame_line(&format!("{marker}\n")));
    assert_eq!(
        live,
        vec![WatchServerMessage::WatchData {
            pane_id: "pane-1".to_string(),
            data: format!("{marker}\n"),
        }]
    );
}

// Original contract test 3: "unwatch stops the observe process without sending watch-end"
#[test]
fn unwatch_stops_observe_process_without_sending_watch_end() {
    let mut registry = WatchSessionRegistry::new();
    registry
        .start_watch("pane-1", &json!(100), &json!(30))
        .expect("start_watch");
    assert_eq!(registry.active_count(), 1);
    assert!(registry.unwatch("pane-1"));
    assert_eq!(registry.active_count(), 0);
    // Subsequent exit or chunks produce no watch-end
    assert!(registry.on_process_exit("pane-1").is_empty());
    assert!(
        registry
            .feed_chunk("pane-1", &frame_line("late"))
            .is_empty()
    );
}

// Original contract test 4: "draws a watched pane again at another grid with one observe process, and tells the page of no end"
#[test]
fn rewatches_pane_at_new_grid_with_single_observer_and_no_watch_end() {
    let mut registry = WatchSessionRegistry::new();
    registry
        .start_watch("pane-1", &json!(100), &json!(30))
        .expect("first watch");
    let _ = registry.feed_chunk("pane-1", &frame_line("first"));

    let new_spec = registry
        .start_watch("pane-1", &json!(90), &json!(28))
        .expect("second watch");
    assert_eq!(registry.active_count(), 1);
    assert_eq!(
        new_spec.args,
        vec![
            "terminal", "session", "observe", "pane-1", "--cols", "90", "--rows", "28"
        ]
    );
    let active = registry.get("pane-1").expect("active watch");
    assert_eq!((active.cols, active.rows), (90, 28));

    let msgs = registry.feed_chunk("pane-1", &frame_line("again-12345\n"));
    assert_eq!(
        msgs,
        vec![WatchServerMessage::WatchData {
            pane_id: "pane-1".to_string(),
            data: "again-12345\n".to_string(),
        }]
    );
}

// Original contract test 5: "closing the WebSocket stops its observe process"
#[test]
fn closing_websocket_stops_all_observe_processes_without_watch_end() {
    let mut registry = WatchSessionRegistry::new();
    registry
        .start_watch("pane-1", &json!(100), &json!(30))
        .expect("watch 1");
    registry
        .start_watch("pane-2", &json!(80), &json!(24))
        .expect("watch 2");
    assert_eq!(registry.active_count(), 2);
    let closed = registry.close_all();
    assert_eq!(closed, 2);
    assert_eq!(registry.active_count(), 0);
    assert!(registry.on_process_exit("pane-1").is_empty());
}

// Original contract test 6: "ends a watch for a pane that does not exist"
#[test]
fn ends_watch_for_pane_that_does_not_exist() {
    let mut registry = WatchSessionRegistry::new();
    registry
        .start_watch("missing-watch-1", &json!(100), &json!(30))
        .expect("start missing");
    let msgs = registry.on_process_exit("missing-watch-1");
    assert_eq!(
        msgs,
        vec![WatchServerMessage::WatchEnd {
            pane_id: "missing-watch-1".to_string(),
        }]
    );
    assert_eq!(registry.active_count(), 0);
}

// Original contract test 7: "rejects invalid watch geometry in-band"
#[test]
fn rejects_invalid_watch_geometry_in_band() {
    let mut registry = WatchSessionRegistry::new();
    for (cols, rows) in [
        (json!(0), json!(30)),
        (json!(100), json!(1001)),
        (json!(1.5), json!(30)),
        (json!("100"), json!(30)),
    ] {
        let err = registry.start_watch("pane-1", &cols, &rows).unwrap_err();
        assert_eq!(
            err,
            WatchServerMessage::Error {
                code: "invalid_geometry".to_string(),
                message: "cols and rows must be integers in 1..1000".to_string(),
            }
        );
        assert!(validate_watch_geometry(&cols, &rows).is_err());
    }
    assert_eq!(registry.active_count(), 0);
}

#[test]
fn parser_handles_split_utf8_across_frames_screen_events_and_terminal_closed() {
    let mut parser = WatchStreamParser::new();
    // "한" in UTF-8 is [0xED, 0x95, 0x9C] — split across two base64 frames
    let b1 = BASE64_STANDARD.encode([0xED, 0x95]);
    let b2 = BASE64_STANDARD.encode([0x9C]);
    let line1 = format!(
        "{}\n",
        json!({ "type": "terminal.frame", "encoding": "ansi", "bytes": b1 })
    );
    let line2 = format!(
        "{}\n",
        json!({ "type": "terminal.frame", "encoding": "ansi", "bytes": b2, "width": 80, "height": 24, "full": true })
    );
    let close = format!(
        "{}\n",
        json!({ "type": "terminal.closed", "reason": "eof" })
    );

    assert!(parser.push(&line1).is_empty());
    let ev2 = parser.push(&line2);
    assert_eq!(
        ev2,
        vec![
            WatchEvent::Screen {
                data: "한".to_string(),
                cols: 80,
                rows: 24,
                full: true,
            },
            WatchEvent::Frame {
                data: "한".to_string(),
            },
        ]
    );
    let ev3 = parser.push(&close);
    assert_eq!(
        ev3,
        vec![WatchEvent::End {
            reason: Some("eof".to_string()),
        }]
    );
    assert!(parser.is_ended());
    // Events after terminal.closed are ignored
    assert!(
        parser
            .push(&screen_frame_line("ignored", 80, 24, false))
            .is_empty()
    );
    assert!(parser.finish().is_empty());
}

#[test]
fn run_pane_watch_parses_frames_and_caps_stderr_tail() {
    let runner = MockObserveRunner {
        stdout: format!("{}{}", frame_line("hello "), frame_line("world")),
        stderr: "e".repeat(5_000),
        exit_code: 0,
    };
    let result = run_pane_watch(
        &PaneWatchOptions {
            pane_id: "p1".to_string(),
            cols: 80,
            rows: 24,
            socket_path: "/tmp/s.sock".to_string(),
            herdr_bin: None,
            kill_grace_ms: None,
            deadline_ms: None,
        },
        &runner,
    )
    .expect("run_pane_watch");
    assert_eq!(result.frames, vec!["hello ", "world"]);
    assert_eq!(result.stderr_tail.len(), 4_096);
    assert!(result.ended);
}
