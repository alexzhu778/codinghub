use indexmap::IndexMap;
use ovis_terminal_flow::output_window::{
    crossing_ms, wire_bytes, OutputVerdict, OutputWindow, ReplayBuffer, OUTPUT_HARD_BYTES,
    OUTPUT_HIGH_BYTES, OUTPUT_JOIN_BYTES_PER_SECOND, OUTPUT_JOIN_MAX_MS, OUTPUT_LOW_BYTES,
    OUTPUT_PAUSE_ALONE_MAX_MS, OUTPUT_PAUSE_MAX_MS, OUTPUT_STALL_MS,
};

// 1. "holds high-water backpressure until the low watermark, without duplicate credit"
#[test]
fn holds_high_water_backpressure_until_low_watermark_without_duplicate_credit() {
    let mut window = OutputWindow::new("w1");
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert!(window.blocked());
    window.acknowledge("w1", OUTPUT_HIGH_BYTES - OUTPUT_LOW_BYTES - 1);
    assert!(window.blocked());
    window.acknowledge("w1", OUTPUT_HIGH_BYTES - OUTPUT_LOW_BYTES);
    assert!(!window.blocked());
    let pending = window.pending();
    window.acknowledge("w1", 0);
    window.acknowledge("w1", OUTPUT_HIGH_BYTES - OUTPUT_LOW_BYTES);
    assert_eq!(window.pending(), pending);
}

// 2. "rejects stale subscriptions, impossible offsets and non-integer credit"
#[test]
fn rejects_stale_subscriptions_impossible_offsets_and_non_integer_credit() {
    let old = OutputWindow::new("old-id");
    let mut current = OutputWindow::new("current-id");
    current.write(100, 0);
    assert!(!current.acknowledge(old.id(), 100));
    for value in [-1.0, 101.0, 0.5, f64::NAN, f64::INFINITY] {
        assert!(!current.acknowledge_f64("current-id", value));
    }
    assert_eq!(current.pending(), 100);
    assert!(current.acknowledge("current-id", 100));
    assert_eq!(current.pending(), 0);
}

// 3. "closes a blocked client only after OUTPUT_STALL_MS without ACK progress"
#[test]
fn closes_blocked_client_only_after_output_stall_ms_without_ack_progress() {
    let mut window = OutputWindow::new("w3");
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Pause);
    assert_eq!(
        window.check(0, OUTPUT_STALL_MS - 1, 0, false),
        OutputVerdict::Pause
    );
    assert_eq!(
        window.check(0, OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 4. "restarts the stall clock on every ACK that moves, never on a duplicate"
#[test]
fn restarts_stall_clock_on_every_ack_that_moves_never_on_duplicate() {
    let mut window = OutputWindow::new("w4");
    window.write(OUTPUT_HIGH_BYTES * 2, 0);
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Pause);
    assert!(window.acknowledge("w4", 64 * 1024));
    assert!(window.blocked());
    assert_eq!(window.check(0, 1500, 0, false), OutputVerdict::Pause);
    assert_eq!(window.check(0, 3000, 0, false), OutputVerdict::Pause);
    window.acknowledge("w4", 64 * 1024);
    assert_eq!(window.check(0, 3499, 0, false), OutputVerdict::Pause);
    assert_eq!(
        window.check(0, 1500 + OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 5. "lets a joiner on a slow link acknowledge a large replay after 3 s (moshi-3)"
#[test]
fn lets_joiner_on_slow_link_acknowledge_large_replay_after_3s_moshi_3() {
    let mut window = OutputWindow::new("w5");
    let replay = 200 * 1024;
    window.join(&"x".repeat(replay as usize), 0, 0, 0);
    window.write(replay, 0);
    window.write(OUTPUT_HIGH_BYTES - replay, 0);
    assert!(window.blocked());
    for at in [0, OUTPUT_STALL_MS, 3000] {
        assert_eq!(window.check(0, at, 0, false), OutputVerdict::Flow);
    }
    assert!(window.acknowledge("w5", replay));
    assert_eq!(window.join_until(), None);
    assert!(!window.blocked());
    assert_eq!(window.check(0, 3000, 0, false), OutputVerdict::Flow);
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 3100, 0, false), OutputVerdict::Pause);
    assert_eq!(
        window.check(0, 3100 + OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 6. "never pauses the shared pty for a joiner, and bounds the time it gets"
#[test]
fn never_pauses_shared_pty_for_joiner_and_bounds_time_it_gets() {
    let mut window = OutputWindow::new("w6");
    window.join(&"x".repeat(OUTPUT_HARD_BYTES as usize), 0, 0, 0);
    window.write(OUTPUT_HIGH_BYTES + 1024, 0);
    assert_eq!(
        window.check(OUTPUT_HIGH_BYTES, 1000, 0, false),
        OutputVerdict::Flow
    );
    assert_eq!(window.join_until(), Some(OUTPUT_JOIN_MAX_MS));
    assert_eq!(
        window.check(0, OUTPUT_JOIN_MAX_MS - 1, 0, false),
        OutputVerdict::Flow
    );
    assert_eq!(
        window.check(0, OUTPUT_JOIN_MAX_MS, 0, false),
        OutputVerdict::Stop
    );
    let mut full = OutputWindow::new("w6-full");
    full.join(&"x".repeat(1024), 0, 0, 0);
    assert_eq!(
        full.check(OUTPUT_HARD_BYTES, 0, 0, false),
        OutputVerdict::Stop
    );
}

// 7. "gives a joiner whose small replay is acknowledged nothing beyond the usual deadline"
#[test]
fn gives_joiner_whose_small_replay_is_acknowledged_nothing_beyond_usual_deadline() {
    let mut window = OutputWindow::new("w7");
    window.join(&"x".repeat(1024), 0, 0, 0);
    window.write(1024, 0);
    window.acknowledge("w7", 1024);
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 10_000, 0, false), OutputVerdict::Pause);
    assert_eq!(
        window.check(0, 10_000 + OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );

    let mut silent = OutputWindow::new("w7-silent");
    silent.join(&"x".repeat(1024), 0, 0, 0);
    silent.write(1024 + OUTPUT_HIGH_BYTES, 0);
    assert_eq!(silent.check(0, 0, 0, false), OutputVerdict::Flow);
    assert_eq!(
        silent.check(0, OUTPUT_STALL_MS + 32, 0, false),
        OutputVerdict::Stop
    );
}

// 8. "stops a client that holds the pty paused by acknowledging a byte at a time"
#[test]
fn stops_client_that_holds_pty_paused_by_acknowledging_a_byte_at_a_time() {
    let mut window = OutputWindow::new("w8");
    window.write(OUTPUT_HIGH_BYTES, 0);
    let mut at = 0;
    let mut acknowledged = 0;
    assert_eq!(window.check(0, at, 0, false), OutputVerdict::Pause);
    while at + OUTPUT_STALL_MS - 100 < OUTPUT_PAUSE_MAX_MS {
        at += OUTPUT_STALL_MS - 100;
        acknowledged += 1;
        window.acknowledge("w8", acknowledged);
        assert_eq!(window.check(0, at, 0, false), OutputVerdict::Pause);
    }
    assert_eq!(
        window.check(0, OUTPUT_PAUSE_MAX_MS, 0, false),
        OutputVerdict::Stop
    );

    let mut honest = OutputWindow::new("w8-honest");
    honest.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(honest.check(0, 0, 0, false), OutputVerdict::Pause);
    honest.acknowledge("w8-honest", OUTPUT_HIGH_BYTES - OUTPUT_LOW_BYTES);
    assert_eq!(
        honest.check(0, OUTPUT_PAUSE_MAX_MS - 1, 0, false),
        OutputVerdict::Flow
    );
    honest.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(
        honest.check(0, OUTPUT_PAUSE_MAX_MS, 0, false),
        OutputVerdict::Pause
    );
    assert_eq!(
        honest.check(0, OUTPUT_PAUSE_MAX_MS + 1, 0, false),
        OutputVerdict::Pause
    );
}

// 9. "lets the pane's only viewer hold its pty paused while it keeps acknowledging, up to a fixed bound"
#[test]
fn lets_panes_only_viewer_hold_pty_paused_while_acknowledging_up_to_fixed_bound() {
    let mut window = OutputWindow::new("w9");
    window.write(OUTPUT_HIGH_BYTES, 0);
    let mut at = 0;
    let mut acknowledged = 0;
    assert_eq!(window.check(0, at, 0, true), OutputVerdict::Pause);
    while at + OUTPUT_STALL_MS - 100 < OUTPUT_PAUSE_ALONE_MAX_MS {
        at += OUTPUT_STALL_MS - 100;
        acknowledged += 1;
        window.acknowledge("w9", acknowledged);
        assert_eq!(window.check(0, at, 0, true), OutputVerdict::Pause);
    }
    assert!(at > OUTPUT_PAUSE_MAX_MS);
    assert_eq!(
        window.check(0, OUTPUT_PAUSE_ALONE_MAX_MS, 0, true),
        OutputVerdict::Stop
    );
}

// 10. "holds the pane's only viewer through a stall of its ACKs, up to the same bound, and stops it once a peer shares the pty"
#[test]
fn holds_panes_only_viewer_through_stall_and_stops_when_peer_shares_pty() {
    let mut silent = OutputWindow::new("w10-silent");
    silent.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(silent.check(0, 0, 0, true), OutputVerdict::Pause);
    assert_eq!(
        silent.check(0, OUTPUT_STALL_MS, 0, true),
        OutputVerdict::Pause
    );
    assert_eq!(
        silent.check(0, OUTPUT_PAUSE_ALONE_MAX_MS - 1, 0, true),
        OutputVerdict::Pause
    );
    assert_eq!(
        silent.check(0, OUTPUT_PAUSE_ALONE_MAX_MS, 0, true),
        OutputVerdict::Stop
    );

    let mut back = OutputWindow::new("w10-back");
    back.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(back.check(0, 0, 0, true), OutputVerdict::Pause);
    assert_eq!(
        back.check(0, 5 * OUTPUT_STALL_MS, 0, true),
        OutputVerdict::Pause
    );
    back.acknowledge("w10-back", OUTPUT_HIGH_BYTES);
    assert_eq!(
        back.check(0, 5 * OUTPUT_STALL_MS, 0, true),
        OutputVerdict::Flow
    );

    let mut joined = OutputWindow::new("w10-joined");
    joined.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(joined.check(0, 0, 0, true), OutputVerdict::Pause);
    assert_eq!(
        joined.check(0, 5 * OUTPUT_STALL_MS, 0, true),
        OutputVerdict::Pause
    );
    assert_eq!(
        joined.check(0, 5 * OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 11. "still stops the pane's only viewer whose socket queue passes the transport budget"
#[test]
fn still_stops_panes_only_viewer_whose_socket_queue_passes_transport_budget() {
    let mut window = OutputWindow::new("w11");
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(
        window.check(OUTPUT_HARD_BYTES, 0, 0, true),
        OutputVerdict::Stop
    );
}

// 12. "sizes a joiner's budget by its serialized frame, where an ESC costs six bytes"
#[test]
fn sizes_joiners_budget_by_serialized_frame_where_esc_costs_six_bytes() {
    let replay = "\x1b[31mred\x1b[0m ".repeat((128 * 1024) / 13);
    assert!((wire_bytes(&replay) as f64) > (replay.len() as f64) * 1.5);
    let mut window = OutputWindow::new("w12");
    window.join(&replay, 0, 0, 0);
    window.write(replay.len() as u64, 0);
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Flow);
    let crossing = OUTPUT_STALL_MS + crossing_ms(wire_bytes(&replay) as u64) - 1;
    assert!(crossing < OUTPUT_JOIN_MAX_MS);
    assert_eq!(window.check(0, crossing, 0, false), OutputVerdict::Flow);
    assert!(window.acknowledge("w12", replay.len() as u64));
}

// 13. "gives a joiner that was never blocked during its budget the usual deadline later"
#[test]
fn gives_joiner_never_blocked_during_budget_usual_deadline_later() {
    let mut window = OutputWindow::new("w13");
    window.join(&"x".repeat(1024), 0, 0, 0);
    window.write(1024, 0);
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Flow);
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 20_000, 0, false), OutputVerdict::Pause);
    assert_eq!(
        window.check(0, 20_000 + OUTPUT_STALL_MS - 1, 0, false),
        OutputVerdict::Pause
    );
    assert_eq!(
        window.check(0, 20_000 + OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 14. "never pauses or stops an idle pane for another pane's backlog on the same socket"
#[test]
fn never_pauses_or_stops_idle_pane_for_another_panes_backlog_on_same_socket() {
    let mut idle = OutputWindow::new("w14-idle");
    idle.write(10_000, 0);
    idle.acknowledge("w14-idle", 10_000);
    assert_eq!(idle.check(300 * 1024, 0, 0, false), OutputVerdict::Flow);
    assert_eq!(
        idle.check(300 * 1024, OUTPUT_STALL_MS + 500, 0, false),
        OutputVerdict::Flow
    );
    assert_eq!(
        idle.check(300 * 1024, OUTPUT_PAUSE_MAX_MS + 500, 0, false),
        OutputVerdict::Flow
    );
    assert_eq!(
        idle.check(OUTPUT_HARD_BYTES, OUTPUT_PAUSE_MAX_MS + 600, 0, false),
        OutputVerdict::Stop
    );

    let mut busy = OutputWindow::new("w14-busy");
    busy.write(OUTPUT_LOW_BYTES + 1, 0);
    assert_eq!(busy.check(300 * 1024, 0, 0, false), OutputVerdict::Pause);
    assert_eq!(
        busy.check(300 * 1024, OUTPUT_STALL_MS, 0, false),
        OutputVerdict::Stop
    );
}

// 15. "gives a joiner time for what the socket has queued ahead of its replay"
#[test]
fn gives_joiner_time_for_what_socket_has_queued_ahead_of_replay() {
    let replay = "\x1b[31mred\x1b[0m ".repeat((128 * 1024) / 13);
    let ahead = 200 * 1024;
    let mut window = OutputWindow::new("w15");
    window.join(&replay, ahead, 0, 0);
    window.write(replay.len() as u64, 0);
    window.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Flow);
    let own_frame_only = OUTPUT_STALL_MS + crossing_ms(wire_bytes(&replay) as u64);
    let with_ahead =
        OUTPUT_JOIN_MAX_MS.min(OUTPUT_STALL_MS + crossing_ms(ahead + wire_bytes(&replay) as u64));
    assert_eq!(window.join_until(), Some(with_ahead));
    assert_eq!(
        window.check(0, own_frame_only + 500, 0, false),
        OutputVerdict::Flow
    );
    assert_eq!(window.check(0, with_ahead, 0, false), OutputVerdict::Stop);
}

// 16. "gives a joiner time beyond the cap for a large snapshot queued ahead of its replay (#2566)"
#[test]
fn gives_joiner_time_beyond_cap_for_large_snapshot_queued_ahead_2566() {
    let large = 2 * 1024 * 1024;
    let mut window = OutputWindow::new("w16");
    window.join("screen", 0, 0, large);
    window.write(OUTPUT_HIGH_BYTES, 0);
    let snapshot_crossing = crossing_ms(large);
    assert!(snapshot_crossing > OUTPUT_JOIN_MAX_MS);
    assert_eq!(
        window.check(0, snapshot_crossing, 0, false),
        OutputVerdict::Flow
    );
    let until = window.join_until().unwrap();
    assert_eq!(window.check(0, until, 0, false), OutputVerdict::Stop);
}

// 17. "gives a large frame still in flight after the replay ACK the time it needs to cross"
#[test]
fn gives_large_frame_still_in_flight_after_replay_ack_time_to_cross() {
    let replay = "\x1b[31mred\x1b[0m ".repeat((128 * 1024) / 13);
    let live = "\x1b[32mgrn\x1b[0m ".repeat((64 * 1024) / 13);
    let mut window = OutputWindow::new("w17");
    window.join(&replay, 0, 0, 0);
    let replay_end = window.write(replay.len() as u64, wire_bytes(&replay) as u64);
    let first_end = window.write(live.len() as u64, wire_bytes(&live) as u64);
    let last_end = window.write(live.len() as u64, wire_bytes(&live) as u64);
    window.write(4096, 0);
    assert!(window.blocked());
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Flow);
    assert!(window.acknowledge("w17", replay_end));
    assert!(window.blocked());
    assert_eq!(window.check(0, 4001, 0, false), OutputVerdict::Pause);
    assert!(
        (wire_bytes(&live) as f64 * 1000.0 / OUTPUT_JOIN_BYTES_PER_SECOND as f64)
            > OUTPUT_STALL_MS as f64
    );
    assert_eq!(
        window.check(0, 4001 + OUTPUT_STALL_MS + 100, 0, false),
        OutputVerdict::Pause
    );
    assert!(window.acknowledge("w17", first_end));
    assert_eq!(window.check(0, 7000, 0, false), OutputVerdict::Pause);
    assert!(window.acknowledge("w17", last_end));
    assert_eq!(window.check(0, 9000, 0, false), OutputVerdict::Flow);

    let mut silent = OutputWindow::new("w17-silent");
    silent.write(live.len() as u64, wire_bytes(&live) as u64);
    silent.write(OUTPUT_HIGH_BYTES, 0);
    assert_eq!(silent.check(0, 0, 0, false), OutputVerdict::Pause);
    let deadline = OUTPUT_STALL_MS + crossing_ms(wire_bytes(&live) as u64);
    assert_eq!(
        silent.check(0, deadline - 1, 0, false),
        OutputVerdict::Pause
    );
    assert_eq!(silent.check(0, deadline, 0, false), OutputVerdict::Stop);
}

// 18. "bounds replay in bytes without corrupting Korean or emoji at the cut"
#[test]
fn bounds_replay_in_bytes_without_corrupting_korean_or_emoji_at_cut() {
    let text = "시작🙂끝";
    for limit in 1..=text.len() {
        let mut replay = ReplayBuffer::new(limit);
        replay.append("prefix");
        replay.append(text);
        let tail = replay.text();
        assert!(tail.len() <= limit);
        assert!(!tail.contains('\u{FFFD}'));
        assert!(text.ends_with(&tail));
    }
}

// 19. "says when output has fallen out of the tail"
#[test]
fn says_when_output_has_fallen_out_of_tail() {
    let mut replay = ReplayBuffer::new(16);
    replay.append(&"x".repeat(16));
    assert!(!replay.truncated());
    replay.append("y");
    assert!(replay.truncated());
}

// 20. "leads a late joiner's replay with the modes that fell out of the tail"
#[test]
fn leads_late_joiners_replay_with_modes_that_fell_out_of_tail() {
    let mut replay = ReplayBuffer::new(16);
    replay
        .append("\x1b[?1006l\x1b[?1016l\x1b[?1000l\x1b[?1049h\x1b[?1000h\x1b[?1002;1006h\x1b[?25l");
    replay.append(&"x".repeat(40));
    assert_eq!(
        replay.text(),
        format!(
            "\x1b[?1016l\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?25l{}",
            "x".repeat(16)
        )
    );
    replay.append(&format!("\x1b[?1049l{}", "y".repeat(16)));
    replay.append(&"y".repeat(16));
    assert_eq!(
        replay.text(),
        format!(
            "\x1b[?1016l\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?25l\x1b[?1049l{}",
            "y".repeat(16)
        )
    );
}

// 21. "passes a modifyOtherKeys request that fell out of the tail on to a late joiner"
#[test]
fn passes_modify_other_keys_request_that_fell_out_of_tail_to_late_joiner() {
    let mut replay = ReplayBuffer::new(16);
    replay.append("\x1b[?1049h\x1b[>4;2m");
    replay.append(&"x".repeat(40));
    assert_eq!(
        replay.text(),
        format!("\x1b[?1049h\x1b[>4;2m{}", "x".repeat(16))
    );
    replay.append(&format!("\x1b[>1;2m\x1b[>41m\x1b[>0m{}", "y".repeat(40)));
    assert_eq!(
        replay.text(),
        format!("\x1b[?1049h\x1b[>4;2m{}", "y".repeat(16))
    );
    for off in ["\x1b[>4;0m", "\x1b[>4m", "\x1b[>4n", "\x1b[>m", "\x1b[>n"] {
        replay.append(&format!("\x1b[>4;1m{}{}", off, "z".repeat(40)));
        assert_eq!(replay.text(), format!("\x1b[?1049h{}", "z".repeat(16)));
    }
    replay.append(&format!("\x1b[>4;2m{}", "w".repeat(10)));
    assert_eq!(
        replay.text(),
        format!("\x1b[?1049h\x1b[>4;2m{}", "w".repeat(10))
    );
}

// 22. "replays a short stream as it is, and nothing before any output"
#[test]
fn replays_short_stream_as_it_is_and_nothing_before_any_output() {
    let mut replay = ReplayBuffer::new(1024);
    assert_eq!(replay.text(), "");
    replay.append("\x1b[?1049h\x1b[?1000hhello");
    assert_eq!(replay.text(), "\x1b[?1049h\x1b[?1000hhello");
}

// 23. "keeps no more room than its limit needs after a burst far past it"
#[test]
fn keeps_no_more_room_than_its_limit_needs_after_burst_far_past_it() {
    let mut replay = ReplayBuffer::new(1024);
    replay.append(&"x".repeat(1024 * 1024));
    replay.append("");
    assert_eq!(replay.recent(), "x".repeat(1024));
    assert!(replay.buffer_len() <= 4 * 1024);
}

// 24. "never restores ?2026h across a cut, and ignores an unmatched ?2026l on a stream that never opened a synchronized block"
#[test]
fn never_restores_2026h_across_cut_and_ignores_unmatched_2026l() {
    let mut mid_block = ReplayBuffer::new(32);
    mid_block.append(&format!("\x1b[?2026h{}tail\x1b[?2026l", "a".repeat(40)));
    assert!(mid_block.truncated());
    assert!(mid_block.text().starts_with("\x1b[?2026l"));
    assert!(!mid_block.text().contains("\x1b[?2026h"));

    let mut plain_core = ReplayBuffer::new(32);
    plain_core.append(&format!(
        "\x18\x1b[!p\x1b[?2026l{}plain prompt",
        "b".repeat(40)
    ));
    assert!(plain_core.truncated());
    assert!(!plain_core.text().contains("\x1b[?2026l"));
}

// 25. "replays byte for byte what re-encoding the whole tail on every append gave"
#[test]
fn replays_byte_for_byte_what_re_encoding_whole_tail_on_every_append_gave() {
    struct StringTail {
        tail: String,
        modes: IndexMap<String, char>,
        keys: u64,
        truncated: bool,
        limit: usize,
    }
    impl StringTail {
        fn new(limit: usize) -> Self {
            Self {
                tail: String::new(),
                modes: IndexMap::new(),
                keys: 0,
                truncated: false,
                limit,
            }
        }
        fn append(&mut self, data: &str) {
            let mut combined = self.tail.clone();
            combined.push_str(data);
            let bytes = combined.as_bytes();
            let mut start = bytes.len().saturating_sub(self.limit);
            while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
                start += 1;
            }
            if start > 0 {
                if let Some(escape) = bytes[..start].iter().rposition(|&b| b == 0x1b) {
                    let slice = &bytes[escape..start];
                    let is_incomplete = if slice.len() == 1 {
                        true
                    } else if slice[1] == b'[' {
                        let mut i = 2;
                        while i < slice.len() && (0x30..=0x3f).contains(&slice[i]) {
                            i += 1;
                        }
                        while i < slice.len() && (0x20..=0x2f).contains(&slice[i]) {
                            i += 1;
                        }
                        i == slice.len()
                    } else {
                        false
                    };
                    if is_incomplete {
                        start = escape;
                    }
                }
            }
            if start == 0 {
                self.tail.push_str(data);
                return;
            }
            self.truncated = true;
            let cut = &combined[..start];
            let re_modes = regex::Regex::new(r"\x1b\[\?([\d;]+)([hl])").unwrap();
            for caps in re_modes.captures_iter(cut) {
                let state = caps[2].chars().next().unwrap();
                for mode in caps[1].split(';').filter(|m| !m.is_empty()) {
                    self.modes.shift_remove(mode);
                    self.modes.insert(mode.to_string(), state);
                }
            }
            let re_keys = regex::Regex::new(r"\x1b\[>(4(?:;(\d*))?)?([mn])").unwrap();
            for caps in re_keys.captures_iter(cut) {
                let has_res = caps.get(1).is_some();
                let final_ch = &caps[3];
                self.keys = if has_res && final_ch == "m" {
                    caps.get(2)
                        .and_then(|m| m.as_str().parse::<u64>().ok())
                        .unwrap_or(0)
                } else {
                    0
                };
            }
            self.tail = combined[start..].to_string();
        }
        fn text(&self) -> String {
            if self.tail.is_empty() {
                return String::new();
            }
            let mut out = String::new();
            for (mode, state) in &self.modes {
                out.push_str(&format!("\x1b[?{mode}{state}"));
            }
            if self.keys > 0 {
                out.push_str(&format!("\x1b[>4;{}m", self.keys));
            }
            out.push_str(&self.tail);
            out
        }
    }

    let pieces = [
        "a",
        "xyz",
        "한",
        "🙂",
        "\r\n",
        "\x1b",
        "[",
        "?",
        "1049",
        "h",
        "\x1b[",
        "\x1b[?",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[?1000;1006h",
        "\x1b[?1016l",
        "\x1b[>4;2m",
        "\x1b[>4;0m",
        "\x1b[>m",
        "\x1b[31m",
        "\x1b[2J",
    ];
    let mut seed: u32 = 0x5eed;
    let mut random = |n: usize| -> usize {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        ((seed >> 8) as usize) % n
    };

    for limit in [1, 2, 3, 5, 8, 13, 21, 34, 64, 200] {
        let mut replay = ReplayBuffer::new(limit);
        let mut expected = StringTail::new(limit);
        for _step in 0..400 {
            let count = if random(10) == 0 {
                random(limit * 2 + 20)
            } else {
                random(6)
            };
            let mut data = String::new();
            for _ in 0..count {
                data.push_str(pieces[random(pieces.len())]);
            }
            replay.append(&data);
            expected.append(&data);
            assert_eq!(replay.text(), expected.text());
            assert_eq!(replay.recent(), expected.tail);
            assert_eq!(replay.truncated(), expected.truncated);
            assert_eq!(
                replay.alternate_screen(),
                expected.modes.get("1049") == Some(&'h')
            );
        }
    }
}
