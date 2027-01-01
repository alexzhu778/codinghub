use ovis_terminal_flow::attach_session::{
    encode_frame, AttachAction, CoreAttachSession, Frame, FrameReader, AUTOMATIC_INPUT_FEATURE,
    FRAME_AUTOMATIC_INPUT, FRAME_CLOSE, FRAME_CREDIT, FRAME_DATA, FRAME_FACTS, FRAME_FOCUS,
    FRAME_RESIZE,
};
use ovis_terminal_flow::TERMINAL_HISTORY_LINES;

const CHANNEL: u32 = 7;
/// What the session asks the viewers' terminal on attach, as `hc attach` asks its own.
const ASKED: &str = "\x1b[?1004h\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b[16t\x1b[c";
const ASKED_AGAIN: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b[16t\x1b[c";
/// What goes ahead of hc's first bytes.
const CLEARED: &str = "\x1b[?1049l\x1b[3J\x1b[H\x1b[2J";

#[derive(Default)]
struct HarnessOptions {
    paint_first: Option<String>,
    hold_reply: bool,
    answer_close: Option<bool>,
    features: Option<Vec<String>>,
    confirm_automatic: bool,
}

struct AttachHarness {
    session: CoreAttachSession,
    sent: Vec<Frame>,
    seen: Vec<String>,
    events: Vec<String>,
    exits: Vec<Option<i32>>,
    exited: bool,
    killed: bool,
    ends: Vec<String>,
    attach_params: Option<(String, u16, u16, usize)>,
    automatic_input: bool,
    answer_close: bool,
    closing_pending: bool,
    reply_pending: bool,
    paint_first: Option<String>,
    reader: FrameReader,
}

impl AttachHarness {
    fn new(opts: HarnessOptions) -> Self {
        let features = opts
            .features
            .unwrap_or_else(|| vec!["framed".into(), "attach".into()]);
        let automatic_input =
            features.iter().any(|f| f == AUTOMATIC_INPUT_FEATURE) && opts.confirm_automatic;
        let (session, init_actions) = CoreAttachSession::new("t3", 80, 24);
        let mut h = Self {
            session,
            sent: Vec::new(),
            seen: Vec::new(),
            events: Vec::new(),
            exits: Vec::new(),
            exited: false,
            killed: false,
            ends: Vec::new(),
            attach_params: None,
            automatic_input,
            answer_close: opts.answer_close.unwrap_or(true),
            closing_pending: false,
            reply_pending: opts.hold_reply,
            paint_first: opts.paint_first,
            reader: FrameReader::new(),
        };
        h.dispatch(init_actions);
        h
    }

    fn complete_attach(&mut self) {
        if let Some(paint) = self.paint_first.take() {
            let acts = self.session.on_channel_data(paint.as_bytes());
            self.dispatch(acts);
        }
        self.reply_pending = false;
        let acts = self.session.on_channel_opened();
        self.dispatch(acts);
    }

    fn output(&mut self, text: &str) {
        let acts = self.session.on_channel_data(text.as_bytes());
        self.dispatch(acts);
    }

    fn end_from_core(&mut self, exit_code: Option<i32>) {
        if self.closing_pending {
            self.closing_pending = false;
            let acts = self.session.on_channel_close_settled();
            self.dispatch(acts);
        } else {
            let acts = self.session.on_channel_close(exit_code);
            self.dispatch(acts);
        }
    }

    fn close_timeout(&mut self) {
        if self.closing_pending {
            self.closing_pending = false;
            self.ends.push("timeout".to_string());
            self.killed = true;
            let acts = self.session.on_channel_close_settled();
            self.dispatch(acts);
        }
    }

    fn write(&mut self, data: &str) -> bool {
        self.write_with_automatic(data, false)
    }

    fn write_with_automatic(&mut self, data: &str, automatic: bool) -> bool {
        let (ok, acts) = self.session.write(data, automatic);
        self.dispatch(acts);
        ok
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let acts = self.session.resize(cols, rows);
        self.dispatch(acts);
    }

    fn winch(&mut self) {
        self.session.winch();
    }

    fn pause(&mut self) {
        self.session.pause();
    }

    fn resume(&mut self) {
        let acts = self.session.resume();
        self.dispatch(acts);
    }

    fn kill(&mut self) {
        let acts = self.session.kill();
        self.dispatch(acts);
    }

    fn push_encoded_frame(&mut self, kind: u8, payload: &[u8]) {
        let wire = encode_frame(CHANNEL, kind, payload);
        let decoded = self.reader.push(&wire).unwrap();
        for frame in decoded {
            self.sent.push(frame);
        }
    }

    fn dispatch(&mut self, actions: Vec<AttachAction>) {
        for action in actions {
            match action {
                AttachAction::Open {
                    terminal,
                    cols,
                    rows,
                    history,
                } => {
                    self.attach_params = Some((terminal, cols, rows, history));
                }
                AttachAction::Data { data, .. } => {
                    if data != ASKED {
                        self.events.push(data.clone());
                    }
                    self.seen.push(data);
                }
                AttachAction::PaintEnd => {
                    self.events.push("END".to_string());
                }
                AttachAction::Exit { code } => {
                    self.exits.push(code);
                    self.exited = true;
                }
                AttachAction::ChannelWrite { data } => {
                    self.push_encoded_frame(FRAME_DATA, data.as_bytes());
                }
                AttachAction::ChannelWriteAutomatic { data } => {
                    let kind = if self.automatic_input {
                        FRAME_AUTOMATIC_INPUT
                    } else {
                        FRAME_DATA
                    };
                    self.push_encoded_frame(kind, data.as_bytes());
                }
                AttachAction::ChannelResize { cols, rows } => {
                    let mut buf = [0u8; 4];
                    buf[0..2].copy_from_slice(&cols.to_le_bytes());
                    buf[2..4].copy_from_slice(&rows.to_le_bytes());
                    self.push_encoded_frame(FRAME_RESIZE, &buf);
                }
                AttachAction::ChannelFocus { focused } => {
                    self.push_encoded_frame(FRAME_FOCUS, &[u8::from(focused)]);
                }
                AttachAction::ChannelFacts { display } => {
                    let json = serde_json::to_vec(&display).unwrap();
                    self.push_encoded_frame(FRAME_FACTS, &json);
                }
                AttachAction::ChannelCredit { bytes } => {
                    self.push_encoded_frame(FRAME_CREDIT, &(bytes as u32).to_le_bytes());
                }
                AttachAction::ChannelClose => {
                    self.push_encoded_frame(FRAME_CLOSE, &[]);
                    if self.answer_close {
                        let acts = self.session.on_channel_close_settled();
                        self.dispatch(acts);
                    } else {
                        self.closing_pending = true;
                    }
                }
            }
        }
    }

    fn of(&self, kind: u8) -> Vec<&Frame> {
        self.sent
            .iter()
            .filter(|f| f.channel == CHANNEL && f.kind == kind)
            .collect()
    }

    fn typed(&self) -> Vec<String> {
        self.of(FRAME_DATA)
            .into_iter()
            .map(|f| String::from_utf8(f.payload.clone()).unwrap())
            .collect()
    }
}

// 1. "attaches at the viewer's grid with its history, and types what was written before hc answered, in order"
#[test]
fn attaches_at_viewers_grid_with_history_and_types_before_hc_answered_in_order() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.write("a");
    h.write("b");
    h.complete_attach();
    assert_eq!(
        h.attach_params,
        Some(("t3".to_string(), 80, 24, TERMINAL_HISTORY_LINES))
    );
    assert_eq!(h.typed(), vec!["a", "b"]);
}

// 2. "sends a resize, even one before hc answered, as hc's RESIZE frame, and nothing for winch"
#[test]
fn sends_resize_even_before_hc_answered_and_nothing_for_winch() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.resize(100, 30);
    h.complete_attach();
    h.winch();
    h.write("x");
    let grids: Vec<[u16; 2]> = h
        .of(FRAME_RESIZE)
        .into_iter()
        .map(|f| {
            [
                u16::from_le_bytes([f.payload[0], f.payload[1]]),
                u16::from_le_bytes([f.payload[2], f.payload[3]]),
            ]
        })
        .collect();
    assert_eq!(grids, vec![[100, 30]]);
}

// 3. "credits what it took, holds the credit while paused, and pays it on resume"
#[test]
fn credits_what_it_took_holds_credit_while_paused_and_pays_on_resume() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    let credited = |h: &AttachHarness| -> Vec<u32> {
        h.of(FRAME_CREDIT)
            .into_iter()
            .map(|f| u32::from_le_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]))
            .collect()
    };
    h.output("hello");
    assert_eq!(credited(&h), vec![5]);
    h.pause();
    h.output("held");
    assert_eq!(credited(&h), vec![5]);
    h.resume();
    assert_eq!(credited(&h), vec![5, 4]);
    assert_eq!(
        h.seen.concat().replace(ASKED, ""),
        format!("{CLEARED}helloheld")
    );
}

// 4. "ends with the program's exit code when hc closes the stream"
#[test]
fn ends_with_programs_exit_code_when_hc_closes_stream() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    h.end_from_core(Some(3));
    assert!(h.exited);
    assert_eq!(h.exits, vec![Some(3)]);
    assert!(!h.write("x"));
}

// 5. "hears a first paint that hc sent before its reply to the attach, after erasing the viewer's scrollback once"
#[test]
fn hears_first_paint_sent_before_reply_after_erasing_scrollback_once() {
    let mut h = AttachHarness::new(HarnessOptions {
        paint_first: Some("first screen".into()),
        ..Default::default()
    });
    h.complete_attach();
    // First data is CLEARED + "first screen", followed by ASKED on open
    assert!(h
        .seen
        .concat()
        .starts_with(&format!("{CLEARED}first screen")));
    assert_eq!(h.of(FRAME_CREDIT).len(), 1);
}

// 6. "settles exited only once hc answered the detach, so a next attach cannot overlap it"
#[test]
fn settles_exited_only_once_hc_answered_detach() {
    let mut h = AttachHarness::new(HarnessOptions {
        answer_close: Some(false),
        ..Default::default()
    });
    h.complete_attach();
    h.write("x");
    assert_eq!(h.of(FRAME_DATA).len(), 1);
    h.kill();
    assert_eq!(h.of(FRAME_CLOSE).len(), 1);
    assert!(!h.exited);
    assert!(h.exits.is_empty());
    h.end_from_core(None);
    assert!(h.exited);
    assert_eq!(h.exits, vec![None]);
}

// 7. "ends the line when hc never answers the detach, so a next attach cannot overlap the old viewer (#4488)"
#[test]
fn ends_line_when_hc_never_answers_detach_4488() {
    let mut h = AttachHarness::new(HarnessOptions {
        answer_close: Some(false),
        ..Default::default()
    });
    h.complete_attach();
    h.kill();
    h.close_timeout();
    assert!(h.exited);
    assert_eq!(h.ends, vec!["timeout"]);
    assert!(h.killed);
}

// 8. "lets the stream go on kill, once, with no exit code, even when killed before hc answered"
#[test]
fn lets_stream_go_on_kill_once_with_no_exit_code_even_before_hc_answered() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.kill();
    h.kill();
    h.complete_attach();
    assert!(h.exited);
    assert_eq!(h.exits, vec![None]);
    assert_eq!(h.of(FRAME_CLOSE).len(), 1);
    assert!(!h.write("x"));
}

// 9. "asks the viewers' terminal what it looks like once attached, and tells hc what it answered"
#[test]
fn asks_viewers_terminal_what_it_looks_like_once_attached_and_tells_hc() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    assert!(h.seen.concat().contains(ASKED));
    h.write(
        "\x1b]10;rgb:eeee/eeee/eeee\x1b\\\x1b]11;rgb:1818/1818/1818\x07\x1b[6;17;9t\x1b[?62;22ca",
    );
    assert_eq!(h.typed(), vec!["a"]);
    let facts: Vec<serde_json::Value> = h
        .of(FRAME_FACTS)
        .into_iter()
        .map(|f| serde_json::from_slice(&f.payload).unwrap())
        .collect();
    assert_eq!(
        facts,
        vec![serde_json::json!({ "fg": "#eeeeee", "bg": "#181818", "cell": [9, 17] })]
    );
    h.write("\x1b]11;rgb:1818/1818/1818\x07b");
    assert_eq!(h.typed(), vec!["a", "b"]);
    assert_eq!(h.of(FRAME_FACTS).len(), 1);
}

// 10. "turns focus reports into hc's FOCUS, asks again on focus, and keeps focus reports on"
#[test]
fn turns_focus_reports_into_hc_focus_asks_again_on_focus_and_keeps_focus_on() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    h.write("\x1b[O\x1b[I");
    let focus_bytes: Vec<u8> = h
        .of(FRAME_FOCUS)
        .into_iter()
        .map(|f| f.payload[0])
        .collect();
    assert_eq!(focus_bytes, vec![0, 1]);
    assert_eq!(h.of(FRAME_DATA).len(), 0);
    assert_eq!(h.seen.concat().split(ASKED).count(), 2);
    assert_eq!(h.seen.concat().split(ASKED_AGAIN).count(), 3);

    h.output("off\x1b[?1004l");
    assert!(h.seen.concat().contains("off\x1b[?1004l\x1b[?1004h"));

    let marker = "\x1b[?9001l";
    for split in 1..marker.len() {
        let start = h.seen.len();
        h.output(&format!("\x18\x1b[!p\x1b[?1004lbody{}", &marker[..split]));
        h.output(&format!("{}END_{split}", &marker[split..]));
        assert!(h.seen[start..]
            .concat()
            .contains(&format!("{marker}END_{split}")));
    }
    h.kill();
}

// 11. "tells the end of hc's first paint once, right after the bytes that close it with the 9001 mark, though a frame splits the mark"
#[test]
fn tells_end_of_first_paint_once_right_after_9001_mark_even_when_split() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    h.output("\x18history\r\nscreen\x1b[0m\x1b[?9001");
    h.output("hprompt");
    h.output("live 1\x1b[?9001l");
    h.output("live 2");
    assert_eq!(
        h.events,
        vec![
            format!("{CLEARED}\x18history\r\nscreen\x1b[0m\x1b[?9001"),
            "hprompt".to_string(),
            "END".to_string(),
            "live 1\x1b[?9001l".to_string(),
            "live 2".to_string(),
        ]
    );
    h.kill();
}

// 12. "asks the viewer's terminal again only once hc's stream is between sequences, never inside one a frame cut"
#[test]
fn asks_viewers_terminal_again_only_between_sequences_never_inside_cut() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    for (cut, rest) in [
        ("Label:\x1b[", "31mRED"),
        ("title\x1b]2;a", "b\x1b\\done"),
        ("osc\x1b]2;x\x1b", "\\end"),
    ] {
        h.output(cut);
        h.write("\x1b[I");
        h.output(rest);
        assert!(h
            .seen
            .concat()
            .ends_with(&format!("{cut}{rest}{ASKED_AGAIN}")));
    }
    h.kill();
}

// 13. "types a lone cursor key in the cursor mode hc's stream last set, not the one the viewer's terminal still believed in"
#[test]
fn types_lone_cursor_key_in_cursor_mode_hc_stream_last_set() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    h.output("less\x1b[?");
    h.output("1h");
    h.write("\x1b[A");
    h.write("\x1b[H");
    h.output("\x1b[?1004:1l");
    h.write("\x1b[B");
    h.write("\x1b[1;5A");
    h.write("\x1b[A\r");
    h.output("\x1b[?1l$ ");
    h.write("\x1bOA");
    assert_eq!(
        h.typed(),
        vec![
            "\x1bOA",
            "\x1bOH",
            "\x1bOB",
            "\x1b[1;5A",
            "\x1b[A\r",
            "\x1b[A"
        ]
    );
    h.kill();
}

// 14. "puts cursor keys back in normal mode on a terminal reset, and reads a mode list split anywhere or zero-padded"
#[test]
fn puts_cursor_keys_back_in_normal_mode_on_reset_and_reads_split_or_zero_padded_mode_list() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    h.output("\x1b[?1h");
    h.output("\x1bc$ ");
    h.write("\x1b[A");
    h.output("\x1b[?1h");
    h.output("\x1b[!p$ ");
    h.write("\x1b[H");
    h.output("x\x1b[?1000;1006;1015;");
    h.output("1");
    h.output("h");
    h.write("\x1b[A");
    h.output("\x1b[?0");
    h.output("01l");
    h.write("\x1bOB");
    h.output("\x1b[?01h");
    h.write("\x1b[F");
    assert_eq!(
        h.typed(),
        vec!["\x1b[A", "\x1b[H", "\x1bOA", "\x1b[B", "\x1bOF"]
    );
    h.kill();
}

// 15. "does not keep asking viewers whose terminal answers every focus-reports switch with a focus-in (#2815)"
#[test]
fn does_not_keep_asking_viewers_answering_focus_reports_switch_2815() {
    let mut h = AttachHarness::new(HarnessOptions::default());
    h.complete_attach();
    let mut answers = Vec::new();
    let mut seen_idx = 0usize;
    let collect_answers = |seen: &[String], idx: &mut usize, answers: &mut Vec<&'static str>| {
        while *idx < seen.len() {
            let chunk = &seen[*idx];
            for _ in chunk.matches("\x1b[?1004h") {
                answers.push("\x1b[I");
                answers.push("\x1b[I");
            }
            *idx += 1;
        }
    };
    collect_answers(&h.seen, &mut seen_idx, &mut answers);
    let mut rounds = 0;
    while !answers.is_empty() && rounds < 10 {
        let batch = std::mem::take(&mut answers);
        for ans in batch {
            h.write(ans);
        }
        collect_answers(&h.seen, &mut seen_idx, &mut answers);
        rounds += 1;
    }
    assert!(answers.is_empty());
    assert_eq!(rounds, 1);
    h.kill();
}

// 16. HcConnection streams: "tells hc to end a stream whose attach call already gave up waiting"
#[test]
fn tells_hc_to_end_stream_whose_attach_call_already_gave_up_waiting() {
    let mut h = AttachHarness::new(HarnessOptions {
        hold_reply: true,
        ..Default::default()
    });
    // Caller gives up waiting (closes/abandons) before hc's attach reply arrives:
    h.kill();
    assert!(h.reply_pending);
    // Late reply arrives -> session immediately sends FRAME_CLOSE for the abandoned channel:
    h.complete_attach();
    assert_eq!(h.of(FRAME_CLOSE).len(), 1);
}

const REPLY: &str = "\x1b[5;10R";

// 17. "sends the viewer terminal's own replies as AUTOMATIC_INPUT once hello named it and the attach confirmed it"
#[test]
fn sends_viewer_terminal_replies_as_automatic_input_when_confirmed() {
    let mut h = AttachHarness::new(HarnessOptions {
        features: Some(vec![
            "framed".into(),
            "attach".into(),
            "automatic_input".into(),
        ]),
        confirm_automatic: true,
        ..Default::default()
    });
    h.complete_attach();
    h.write_with_automatic(REPLY, true);
    h.write("ls\r");
    let auto: Vec<String> = h
        .of(FRAME_AUTOMATIC_INPUT)
        .into_iter()
        .map(|f| String::from_utf8(f.payload.clone()).unwrap())
        .collect();
    assert_eq!(auto, vec![REPLY]);
    assert_eq!(h.typed(), vec!["ls\r"]);
    h.kill();
}

// 18. "keeps a reply written before hc answered the attach automatic, in its place"
#[test]
fn keeps_reply_written_before_hc_answered_automatic_in_its_place() {
    let mut h = AttachHarness::new(HarnessOptions {
        features: Some(vec!["automatic_input".into()]),
        confirm_automatic: true,
        ..Default::default()
    });
    h.write("a");
    h.write_with_automatic(REPLY, true);
    h.write("b");
    h.complete_attach();
    let kinds_and_data: Vec<(u8, String)> = h
        .sent
        .iter()
        .filter(|f| f.kind == FRAME_DATA || f.kind == FRAME_AUTOMATIC_INPUT)
        .map(|f| (f.kind, String::from_utf8(f.payload.clone()).unwrap()))
        .collect();
    assert_eq!(
        kinds_and_data,
        vec![
            (FRAME_DATA, "a".to_string()),
            (FRAME_AUTOMATIC_INPUT, REPLY.to_string()),
            (FRAME_DATA, "b".to_string()),
        ]
    );
    h.kill();
}

// 19. "types text that is no terminal reply as DATA, even tagged automatic by the client"
#[test]
fn types_text_that_is_no_terminal_reply_as_data_even_tagged_automatic() {
    let mut h = AttachHarness::new(HarnessOptions {
        features: Some(vec!["automatic_input".into()]),
        confirm_automatic: true,
        ..Default::default()
    });
    h.complete_attach();
    h.write_with_automatic("rm -rf ~/x\r", true);
    h.write_with_automatic("\x1b[A\r", true);
    assert_eq!(h.typed(), vec!["rm -rf ~/x\r", "\x1b[A\r"]);
    assert!(h.of(FRAME_AUTOMATIC_INPUT).is_empty());
    h.kill();
}

// 20. "types a reply as DATA, as before, when hello does not name it"
#[test]
fn types_reply_as_data_when_hello_does_not_name_automatic_input() {
    let mut h = AttachHarness::new(HarnessOptions {
        confirm_automatic: true,
        ..Default::default()
    });
    h.complete_attach();
    h.write_with_automatic(REPLY, true);
    assert_eq!(h.typed(), vec![REPLY]);
    assert!(h.of(FRAME_AUTOMATIC_INPUT).is_empty());
    h.kill();
}

// 21. "types a reply as DATA, as before, when the attach does not confirm it"
#[test]
fn types_reply_as_data_when_attach_does_not_confirm_automatic_input() {
    let mut h = AttachHarness::new(HarnessOptions {
        features: Some(vec!["automatic_input".into()]),
        confirm_automatic: false,
        ..Default::default()
    });
    h.complete_attach();
    h.write_with_automatic(REPLY, true);
    assert_eq!(h.typed(), vec![REPLY]);
    assert!(h.of(FRAME_AUTOMATIC_INPUT).is_empty());
    h.kill();
}
