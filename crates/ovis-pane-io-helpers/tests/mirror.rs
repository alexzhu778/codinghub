//! Comprehensive boundary and state-machine tests for `src/mirror.rs` (port of `server/mirror.ts`).

use ovis_pane_io_helpers::mirror::{
    MIRROR_ACTIVE_MS, MIRROR_ECHO_MS, MIRROR_FAILURES, MIRROR_IDLE_MS, MIRROR_QUIET_MS,
    MIRROR_SIZE_MS, MIRROR_WHOLE_MS, MirrorAction, MirrorConfig, MirrorReadError, MirrorSession,
    mirror_frame, mirror_rows, rows_of,
};
use ovis_pane_io_helpers::types::HerdrError;

#[test]
fn rows_of_strips_trailing_newlines_and_preserves_bare_cr() {
    assert_eq!(rows_of(""), vec![""]);
    assert_eq!(rows_of("\n\r\n\n"), vec![""]);
    assert_eq!(rows_of("a\r\nb\nc\r\n\n"), vec!["a", "b", "c"]);
    assert_eq!(rows_of("a\rb\nc\r"), vec!["a\rb", "c\r"]);
}

#[test]
fn mirror_frame_truncates_to_last_grid_rows_and_handles_zero_and_none() {
    let screen = "r1\nr2\nr3\nr4\n";
    let all = mirror_frame(screen, None);
    assert_eq!(
        all,
        "\x1b[?25l\x1b[0m\x1b[H\x1b[2J\x1b[?7lr1\r\nr2\r\nr3\r\nr4\x1b[0m\x1b[?7h"
    );
    // JS slice(-0) === slice(0) returns all rows
    assert_eq!(mirror_frame(screen, Some(0)), all);
    // Last 2 rows
    assert_eq!(
        mirror_frame(screen, Some(2)),
        "\x1b[?25l\x1b[0m\x1b[H\x1b[2J\x1b[?7lr3\r\nr4\x1b[0m\x1b[?7h"
    );
}

#[test]
fn mirror_rows_draws_only_changed_rows_and_always_draws_last_row_last() {
    let before = "line1\nline2\nline3\nprompt$";
    let after = "line1\nCHANGED\nline3\nprompt$";
    let patch = mirror_rows(before, after, 10);
    assert_eq!(
        patch,
        "\x1b[?25l\x1b[?7l\x1b[2;1H\x1b[0m\x1b[2KCHANGED\x1b[4;1H\x1b[0m\x1b[2Kprompt$\x1b[0m\x1b[?7h"
    );

    // When screen shrinks in row count, removed rows are cleared with empty string
    let shorter = mirror_rows("a\nb\nc", "a", 10);
    assert_eq!(
        shorter,
        "\x1b[?25l\x1b[?7l\x1b[2;1H\x1b[0m\x1b[2K\x1b[3;1H\x1b[0m\x1b[2K\x1b[1;1H\x1b[0m\x1b[2Ka\x1b[0m\x1b[?7h"
    );
}

#[test]
fn mirror_session_initial_whole_frame_then_row_patch_then_quiet_settle() {
    let cfg = MirrorConfig::new(80, 10);
    let (mut s, init) = MirrorSession::new(cfg, 1000);
    assert_eq!(init, vec![MirrorAction::RequestRead { generation: 0 }]);
    assert_eq!(s.current(), None);

    // First read sends whole frame
    let screen1 = "row1\nrow2\nrow3\nrow4\nrow5\nprompt$";
    let a1 = s.on_read_ok(0, screen1.to_string(), 1010);
    assert_eq!(
        a1,
        vec![
            MirrorAction::Data(mirror_frame(screen1, Some(10))),
            MirrorAction::ScheduleTick {
                delay_ms: MIRROR_ACTIVE_MS
            },
        ]
    );
    assert!(!s.is_patched());
    assert_eq!(s.current(), Some(mirror_frame(screen1, Some(10))));

    // Second read changes only 1 row -> shorter patch frame
    let screen2 = "row1\nSPINNER\nrow3\nrow4\nrow5\nprompt$";
    let _ = s.on_timer(1090);
    let a2 = s.on_read_ok(0, screen2.to_string(), 1100);
    assert_eq!(
        a2,
        vec![
            MirrorAction::Data(mirror_rows(screen1, screen2, 10)),
            MirrorAction::ScheduleTick {
                delay_ms: MIRROR_ACTIVE_MS
            },
        ]
    );
    assert!(s.is_patched());

    // Unchanged read before quietMs does NOT settle, backs off delay by ceil(delay * 1.5)
    let _ = s.on_timer(1180);
    let a3 = s.on_read_ok(0, screen2.to_string(), 1100 + MIRROR_QUIET_MS - 1);
    assert_eq!(
        a3,
        vec![MirrorAction::ScheduleTick {
            delay_ms: 120 // ceil(80 * 1.5)
        }]
    );
    assert!(s.is_patched());

    // Unchanged read at quietMs triggers settle (whole frame)
    let _ = s.on_timer(2100);
    let a4 = s.on_read_ok(0, screen2.to_string(), 1100 + MIRROR_QUIET_MS);
    assert_eq!(
        a4,
        vec![
            MirrorAction::Data(mirror_frame(screen2, Some(10))),
            MirrorAction::ScheduleTick {
                delay_ms: 180 // ceil(120 * 1.5)
            },
        ]
    );
    assert!(!s.is_patched());
}

#[test]
fn mirror_session_backoff_caps_at_idle_and_whole_ms_forces_full_frame() {
    let cfg = MirrorConfig::new(80, 10);
    let (mut s, _) = MirrorSession::new(cfg, 0);
    let _ = s.on_read_ok(0, "a\nb\nc\nd".to_string(), 0);
    let mut delays = Vec::new();
    for step in 1..=6 {
        let _ = s.on_timer(step * 10);
        let actions = s.on_read_ok(0, "a\nb\nc\nd".to_string(), step * 10);
        if let Some(MirrorAction::ScheduleTick { delay_ms }) = actions.last() {
            delays.push(*delay_ms);
        }
    }
    // 80 -> 120 -> 180 -> 270 -> 400 -> 400 -> 400
    assert_eq!(
        delays,
        vec![
            120,
            180,
            270,
            MIRROR_IDLE_MS,
            MIRROR_IDLE_MS,
            MIRROR_IDLE_MS
        ]
    );

    // After MIRROR_WHOLE_MS elapsed, even a 1-row change sends a whole frame
    let _ = s.on_timer(MIRROR_WHOLE_MS);
    let whole_actions = s.on_read_ok(0, "a\nB\nc\nd".to_string(), MIRROR_WHOLE_MS);
    assert_eq!(
        whole_actions,
        vec![
            MirrorAction::Data(mirror_frame("a\nB\nc\nd", Some(10))),
            MirrorAction::ScheduleTick {
                delay_ms: MIRROR_ACTIVE_MS
            },
        ]
    );
    assert!(!s.is_patched());
}

#[test]
fn mirror_session_falls_back_to_whole_frame_when_patch_is_not_shorter() {
    let cfg = MirrorConfig::new(80, 2);
    let (mut s, _) = MirrorSession::new(cfg, 0);
    let _ = s.on_read_ok(0, "a\nb".to_string(), 0);
    // Changing both rows on a 2-row screen makes mirrorRows longer than mirrorFrame
    let _ = s.on_timer(100);
    let actions = s.on_read_ok(0, "x\ny".to_string(), 100);
    assert_eq!(
        actions[0],
        MirrorAction::Data(mirror_frame("x\ny", Some(2)))
    );
    assert!(!s.is_patched());
}

#[test]
fn mirror_session_poke_and_write_coalesce_echo_reads() {
    let cfg = MirrorConfig::new(80, 10);
    let (mut s, _) = MirrorSession::new(cfg, 0);
    // Poke while initial read is in flight sets poked flag, no immediate timer
    assert_eq!(s.poke(), vec![]);
    let a1 = s.on_read_ok(0, "hi".to_string(), 10);
    assert_eq!(
        a1,
        vec![
            MirrorAction::Data(mirror_frame("hi", Some(10))),
            MirrorAction::ScheduleTick {
                delay_ms: MIRROR_ECHO_MS
            },
        ]
    );
    // Second poke while already echoing is a no-op
    assert_eq!(s.poke(), vec![]);

    // Timer clears echoing, read finishes normally
    let _ = s.on_timer(25);
    let _ = s.on_read_ok(0, "hi".to_string(), 30);

    // write emits Write action, on_write_ok calls poke -> cancels timer and schedules echoMs
    assert_eq!(
        s.write("ls\n".to_string()),
        vec![MirrorAction::Write("ls\n".to_string())]
    );
    assert_eq!(
        s.on_write_ok(),
        vec![
            MirrorAction::CancelTimer,
            MirrorAction::ScheduleTick {
                delay_ms: MIRROR_ECHO_MS
            },
        ]
    );
    assert_eq!(s.delay(), MIRROR_ACTIVE_MS);
}

#[test]
fn mirror_session_size_probe_emits_resize_and_resets_screen() {
    let mut cfg = MirrorConfig::new(80, 24);
    cfg.has_size_probe = true;
    let (mut s, init) = MirrorSession::new(cfg, 1000);
    assert_eq!(init, vec![MirrorAction::RequestRead { generation: 0 }]);
    let _ = s.on_read_ok(0, "hello".to_string(), 1010);

    // Before sizeMs -> normal read
    assert_eq!(
        s.on_timer(1000 + MIRROR_SIZE_MS - 1),
        vec![MirrorAction::RequestRead { generation: 0 }]
    );
    let _ = s.on_read_ok(0, "hello".to_string(), 1000 + MIRROR_SIZE_MS - 1);

    // At sizeMs -> probes size first
    assert_eq!(
        s.on_timer(1000 + MIRROR_SIZE_MS),
        vec![MirrorAction::RequestSize { generation: 0 }]
    );
    let after_size = s.on_size_result(0, Some((100, 30)));
    assert_eq!(
        after_size,
        vec![
            MirrorAction::Resize {
                cols: 100,
                rows: 30
            },
            MirrorAction::RequestRead { generation: 0 },
        ]
    );
    assert_eq!(s.cols(), 100);
    assert_eq!(s.rows(), 30);
    assert_eq!(s.current(), None);
}

#[test]
fn mirror_session_suspend_screen_invalidates_inflight_reads_and_announces_size_on_resume() {
    let mut cfg = MirrorConfig::new(80, 24);
    cfg.has_size_probe = true;
    let (mut s, _) = MirrorSession::new(cfg, 1000);
    let _ = s.on_read_ok(0, "before".to_string(), 1010);

    // Suspend bumps generation and clears state
    assert_eq!(
        s.suspend_screen(true, 1050),
        vec![MirrorAction::CancelTimer]
    );
    assert_eq!(s.generation(), 1);
    assert_eq!(s.current(), None);
    // Idempotent suspend
    assert_eq!(s.suspend_screen(true, 1060), vec![]);
    // Stale read from generation 0 is ignored
    assert_eq!(s.on_read_ok(0, "stale".to_string(), 1070), vec![]);
    // Poke while suspended is ignored
    assert_eq!(s.poke(), vec![]);

    // Unsuspend forces size probe with announceSize even if dimensions unchanged
    let resumed = s.suspend_screen(false, 2000);
    assert_eq!(
        resumed,
        vec![
            MirrorAction::CancelTimer,
            MirrorAction::RequestSize { generation: 2 },
        ]
    );
    let size_actions = s.on_size_result(2, Some((80, 24)));
    assert_eq!(
        size_actions,
        vec![
            MirrorAction::Resize { cols: 80, rows: 24 },
            MirrorAction::RequestRead { generation: 2 },
        ]
    );
}

#[test]
fn mirror_session_error_handling_gone_vs_transient_vs_retry_read() {
    // Non-transient HerdrError (e.g. pane_not_found) exits immediately
    let (mut s1, _) = MirrorSession::new(MirrorConfig::new(80, 24), 0);
    let err_gone = MirrorReadError::Herdr(HerdrError::new("pane_not_found", "gone"));
    let a = s1.on_read_err(0, &err_gone, false);
    assert_eq!(a, vec![MirrorAction::Exit(None)]);
    assert!(s1.is_closed());
    assert!(s1.is_exited());

    // When retry_read is true, even pane_not_found retries on idleMs
    let (mut s2, _) = MirrorSession::new(MirrorConfig::new(80, 24), 0);
    for _ in 0..15 {
        let a = s2.on_read_err(0, &err_gone, true);
        assert_eq!(
            a,
            vec![MirrorAction::ScheduleTick {
                delay_ms: MIRROR_IDLE_MS
            }]
        );
    }
    assert!(!s2.is_closed());

    // Transient errors (connect_failed / timeout / Other) exit on MIRROR_FAILURES-th consecutive failure
    let (mut s3, _) = MirrorSession::new(MirrorConfig::new(80, 24), 0);
    let err_timeout = MirrorReadError::Herdr(HerdrError::new("timeout", "slow"));
    for i in 1..MIRROR_FAILURES {
        let a = s3.on_read_err(0, &err_timeout, false);
        assert_eq!(
            a,
            vec![MirrorAction::ScheduleTick {
                delay_ms: MIRROR_IDLE_MS
            }]
        );
        assert_eq!(s3.failures(), i);
    }
    // 10th failure triggers exit
    let final_a = s3.on_read_err(0, &err_timeout, false);
    assert_eq!(final_a, vec![MirrorAction::Exit(None)]);
    assert!(s3.is_closed());
}

#[test]
fn mirror_session_pause_resume_and_kill() {
    let (mut s, _) = MirrorSession::new(MirrorConfig::new(80, 24), 0);
    s.pause();
    let a = s.on_read_ok(0, "buffered".to_string(), 10);
    // Paused: no Data emitted yet
    assert_eq!(a, vec![MirrorAction::ScheduleTick { delay_ms: 120 }]);
    assert_eq!(s.current(), None);

    // Resume flushes buffered screen immediately
    let resumed = s.resume(20);
    assert_eq!(
        resumed,
        vec![MirrorAction::Data(mirror_frame("buffered", Some(24)))]
    );
    assert_eq!(s.current(), Some(mirror_frame("buffered", Some(24))));
    // Double resume is a no-op
    assert_eq!(s.resume(30), vec![]);

    // Kill marks closed + exited, cancels timer, subsequent calls are no-ops
    assert_eq!(s.kill(), vec![MirrorAction::CancelTimer]);
    assert!(s.is_closed());
    assert!(s.is_exited());
    assert_eq!(s.kill(), vec![]);
    assert_eq!(s.write("x".to_string()), vec![]);
    assert_eq!(s.on_timer(40), vec![]);
}
