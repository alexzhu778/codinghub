//! Framed `herdr-core` streaming transport (`subscribe_events` & `attach_pane`).
//!
//! Strictly reuses the ported Ovis protocol crates (`ovis-herdr-core-proto`,
//! `ovis-herdr-adapter-events`, `ovis-terminal-flow`) — zero hand-rolled framing or invented RPC
//! methods. Connects directly over the `herdr-core` Unix domain socket (never starts a core),
//! performs the `hello` (`framed: true`) handshake via [`parse_hello`], opens `events.subscribe` /
//! `terminal.attach` streams on channel 0, and routes post-attach PTY input/resize/credit/close
//! over binary channel frames (`FRAME_DATA` / `FRAME_RESIZE` / `FRAME_CREDIT` / `FRAME_CLOSE`).

use crate::attach_filter::{
    is_valid_automatic_reply, sequence_after, take_replies, CursorModeTracker, SequenceState,
    TerminalDisplay, Utf8StreamDecoder, ASK_DISPLAY, CLEAR_HISTORY, FOCUS_OFF, FOCUS_ON,
};
use crate::state::{HerdrEventStream, PtyAttachOpts, PtyInbound, PtyStreamHandle};
use anyhow::{anyhow, Context as _, Result};
use axum::body::Bytes;
use ovis_herdr_adapter_events::EVENT_LINE_BYTES;
use ovis_herdr_core_proto::{
    encode_credit_payload, encode_frame, encode_frame_str, encode_resize_payload, parse_hello,
    FrameReader, HelloInfo, LineReader, AUTOMATIC_INPUT_FEATURE, FRAME_AUTOMATIC_INPUT,
    FRAME_CLOSE, FRAME_CREDIT, FRAME_DATA, FRAME_FACTS, FRAME_FOCUS, FRAME_RESIZE, HC_GENERATION,
    HELLO_TIMEOUT_MS,
};
use ovis_terminal_flow::TERMINAL_HISTORY_LINES;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// Default terminal geometry when `PtyAttachOpts` omits `cols`/`rows`.
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

fn decode_resize_payload(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() < 4 {
        return None;
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    if cols == 0 || rows == 0 {
        return None;
    }
    Some((cols, rows))
}

pub(crate) struct OpenedFramedStream {
    pub(crate) channel: u32,
    pub(crate) read_half: OwnedReadHalf,
    pub(crate) write_half: OwnedWriteHalf,
    pub(crate) frame_reader: FrameReader,
    pub(crate) early_data: Vec<Vec<u8>>,
    #[allow(dead_code)]
    pub(crate) early_resizes: Vec<(u16, u16)>,
    pub(crate) early_closed: bool,
    #[allow(dead_code)]
    pub(crate) automatic_input: bool,
    pub(crate) initial_size: Option<(u16, u16)>,
}

/// Connects to `socket_path` (never spawning a core), performs the `hello` (`framed: true`)
/// handshake via `ovis_herdr_core_proto::parse_hello`, and sends one stream-opening RPC on
/// channel 0 (`events.subscribe` or `terminal.attach`), preserving any leftover bytes in
/// `FrameReader` and any early frames arriving before `StreamOpened`.
pub(crate) async fn connect_and_open_stream(
    socket_path: &Path,
    method: &str,
    params: Value,
) -> Result<OpenedFramedStream> {
    let stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect herdr-core socket {}", socket_path.display()))?;
    let (read_half, mut write_half) = stream.into_split();

    let hello_line = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "framed": true,
                "generation": HC_GENERATION,
                "features": [AUTOMATIC_INPUT_FEATURE],
            },
        })
    );
    write_half
        .write_all(hello_line.as_bytes())
        .await
        .context("write herdr-core hello")?;
    write_half.flush().await.context("flush herdr-core hello")?;

    let mut buf_reader = BufReader::new(read_half);
    let mut reply_line = String::new();
    let n = tokio::time::timeout(
        Duration::from_millis(HELLO_TIMEOUT_MS),
        buf_reader.read_line(&mut reply_line),
    )
    .await
    .map_err(|_| anyhow!("herdr-core hello timeout"))?
    .context("read herdr-core hello reply")?;
    if n == 0 {
        return Err(anyhow!("herdr-core closed connection during hello"));
    }

    let hello: HelloInfo =
        parse_hello(reply_line.trim()).map_err(|msg| anyhow!("invalid herdr-core hello: {msg}"))?;
    if !hello.methods.is_empty() && !hello.methods.iter().any(|m| m == method) {
        return Err(anyhow!(
            "herdr-core {} does not advertise method {method}",
            hello.version
        ));
    }

    // Preserve any bytes already buffered by BufReader after the hello newline!
    let mut frame_reader = FrameReader::new();
    let leftover = buf_reader.buffer().to_vec();
    let mut read_half = buf_reader.into_inner();

    let open_id: u64 = 2;
    let open_rpc = json!({
        "jsonrpc": "2.0",
        "id": open_id,
        "method": method,
        "params": params,
    })
    .to_string();
    write_half
        .write_all(&encode_frame_str(0, FRAME_DATA, &open_rpc))
        .await
        .with_context(|| format!("write framed {method} request"))?;
    write_half
        .flush()
        .await
        .with_context(|| format!("flush framed {method} request"))?;

    let mut opened_channel: Option<u32> = None;
    let mut open_result: Option<Value> = None;
    let mut early_by_ch: Vec<(u32, u8, Vec<u8>)> = Vec::new();
    let mut pending_bytes = leftover;
    let mut read_buf = [0u8; 16 * 1024];

    while opened_channel.is_none() {
        let chunk = if !pending_bytes.is_empty() {
            std::mem::take(&mut pending_bytes)
        } else {
            let n = tokio::time::timeout(
                Duration::from_millis(HELLO_TIMEOUT_MS),
                read_half.read(&mut read_buf),
            )
            .await
            .map_err(|_| anyhow!("herdr-core timeout waiting for {method} reply"))?
            .with_context(|| format!("read {method} reply from herdr-core"))?;
            if n == 0 {
                return Err(anyhow!("herdr-core closed socket before {method} opened"));
            }
            read_buf[..n].to_vec()
        };

        let fed = frame_reader.feed(&chunk);
        if let Some(reason) = fed.invalid {
            return Err(anyhow!("invalid herdr-core frame: {reason}"));
        }
        for frame in fed.frames {
            if frame.channel == 0 && frame.kind == FRAME_DATA {
                let msg: Value = serde_json::from_slice(&frame.payload)
                    .with_context(|| format!("invalid JSON-RPC frame for {method}"))?;
                if msg.get("id").and_then(Value::as_u64) == Some(open_id) {
                    if let Some(err) = msg.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                        let emsg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("herdr-core RPC error");
                        return Err(anyhow!("{method} rejected ({code}): {emsg}"));
                    }
                    let res = msg.get("result").cloned().unwrap_or(Value::Null);
                    let ch = res
                        .get("channel")
                        .and_then(Value::as_u64)
                        .and_then(|c| u32::try_from(c).ok())
                        .ok_or_else(|| anyhow!("{method} reply missing numeric `channel`"))?;
                    opened_channel = Some(ch);
                    open_result = Some(res);
                }
            } else if frame.channel > 0 {
                early_by_ch.push((frame.channel, frame.kind, frame.payload));
            }
        }
    }

    let channel = opened_channel.ok_or_else(|| anyhow!("{method} missing channel"))?;
    let hello_auto = hello.features.iter().any(|f| f == AUTOMATIC_INPUT_FEATURE);
    let reply_auto = open_result
        .as_ref()
        .and_then(|r| r.get("automatic_input"))
        .and_then(Value::as_bool)
        .unwrap_or(hello_auto);
    let automatic_input = hello_auto && reply_auto;
    let initial_size = open_result.as_ref().and_then(|r| {
        let c = r.get("cols").and_then(Value::as_u64).and_then(|v| u16::try_from(v).ok())?;
        let rows = r.get("rows").and_then(Value::as_u64).and_then(|v| u16::try_from(v).ok())?;
        if c > 0 && rows > 0 {
            Some((c, rows))
        } else {
            None
        }
    });

    let mut early_data = Vec::new();
    let mut early_resizes = Vec::new();
    let mut early_closed = false;
    for (ch, kind, payload) in early_by_ch {
        if ch != channel {
            continue;
        }
        match kind {
            FRAME_DATA => {
                let credit_len = u32::try_from(payload.len()).unwrap_or(0);
                if credit_len > 0 {
                    let credit =
                        encode_frame(channel, FRAME_CREDIT, &encode_credit_payload(credit_len));
                    write_half.write_all(&credit).await?;
                    write_half.flush().await?;
                }
                early_data.push(payload);
            }
            FRAME_RESIZE => {
                if let Some(sz) = decode_resize_payload(&payload) {
                    early_resizes.push(sz);
                }
            }
            FRAME_CLOSE => early_closed = true,
            _ => {}
        }
    }

    Ok(OpenedFramedStream {
        channel,
        read_half,
        write_half,
        frame_reader,
        early_data,
        early_resizes,
        early_closed,
        automatic_input,
        initial_size,
    })
}

fn parse_event_lines(line_reader: &mut LineReader, payload: &[u8], out: &mut Vec<Value>) {
    let fed = line_reader.feed(payload);
    for item in fed.lines {
        if let Ok(val) = serde_json::from_str::<Value>(&item.line) {
            out.push(val);
        }
    }
    if fed.oversize.is_some() {
        out.push(json!({ "method": "resync", "params": { "reason": "event_line_too_long" } }));
    }
}

/// Opens a framed `herdr-core` connection and runs `events.subscribe`, emitting parsed JSON
/// event/missed notifications on [`HerdrEventStream::rx`].
pub async fn subscribe_events(socket_path: &Path) -> Result<HerdrEventStream> {
    let OpenedFramedStream {
        channel,
        mut read_half,
        mut write_half,
        mut frame_reader,
        early_data,
        early_resizes: _,
        early_closed,
        automatic_input: _,
        initial_size: _,
    } = connect_and_open_stream(socket_path, "events.subscribe", json!({})).await?;

    let mut line_reader = LineReader::new(EVENT_LINE_BYTES);
    let (tx, rx) = mpsc::channel::<Value>(256);

    for payload in early_data {
        let mut parsed = Vec::new();
        parse_event_lines(&mut line_reader, &payload, &mut parsed);
        for val in parsed {
            if tx.send(val).await.is_err() {
                return Ok(HerdrEventStream { rx });
            }
        }
    }
    if early_closed {
        return Ok(HerdrEventStream { rx });
    }

    tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = match read_half.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let fed = frame_reader.feed(&buf[..n]);
            for frame in fed.frames {
                if frame.channel != channel {
                    continue;
                }
                match frame.kind {
                    FRAME_DATA => {
                        let credit_len = u32::try_from(frame.payload.len()).unwrap_or(0);
                        if credit_len > 0 {
                            let credit = encode_frame(
                                channel,
                                FRAME_CREDIT,
                                &encode_credit_payload(credit_len),
                            );
                            if write_half.write_all(&credit).await.is_err() {
                                return;
                            }
                            let _ = write_half.flush().await;
                        }
                        let mut parsed = Vec::new();
                        parse_event_lines(&mut line_reader, &frame.payload, &mut parsed);
                        for val in parsed {
                            if tx.send(val).await.is_err() {
                                let close = encode_frame(channel, FRAME_CLOSE, &[]);
                                let _ = write_half.write_all(&close).await;
                                let _ = write_half.flush().await;
                                return;
                            }
                        }
                    }
                    FRAME_CLOSE => return,
                    _ => {}
                }
            }
            if fed.invalid.is_some() {
                break;
            }
        }
    });

    Ok(HerdrEventStream { rx })
}

/// Opens a framed `herdr-core` connection and runs `terminal.attach` matching Ovis `CoreAttachSession`
/// (`attach-session.ts:221`): never sends `observe: true` (read-only enforcement stays in `SessionHub`),
/// runs stateful UTF-8 decoding, `CLEAR_HISTORY` first-paint prefix, `FOCUS_ON + ASK_DISPLAY` injection,
/// `takeReplies()` stripping with `FRAME_FOCUS`/`FRAME_FACTS`, DECCKM cursor mode normalization,
/// `FRAME_AUTOMATIC_INPUT`, and downstream `FRAME_RESIZE` forwarding.
pub async fn attach_pane(
    socket_path: &Path,
    pane_id: &str,
    opts: PtyAttachOpts,
) -> Result<PtyStreamHandle> {
    let cols = opts.cols.unwrap_or(DEFAULT_COLS).max(1);
    let rows = opts.rows.unwrap_or(DEFAULT_ROWS).max(1);
    let mut params = json!({
        "terminal": pane_id,
        "cols": cols,
        "rows": rows,
        "history": TERMINAL_HISTORY_LINES,
    });
    if opts.takeover {
        if let Some(map) = params.as_object_mut() {
            map.insert("takeover".to_string(), Value::Bool(true));
        }
    }

    let OpenedFramedStream {
        channel,
        mut read_half,
        mut write_half,
        mut frame_reader,
        early_data,
        early_resizes,
        early_closed,
        automatic_input,
        initial_size,
    } = connect_and_open_stream(socket_path, "terminal.attach", params).await?;

    let (out_tx, out_rx) = mpsc::channel::<Bytes>(256);
    let (in_tx, mut in_rx) = mpsc::channel::<PtyInbound>(128);
    let (resize_tx, resize_rx) = mpsc::channel::<(u16, u16)>(32);

    let mut utf8 = Utf8StreamDecoder::new();
    let mut cursor_mode = CursorModeTracker::new();
    let mut seq_state = SequenceState::Ground;
    let mut first_output = true;
    let mut ask_waiting: Option<bool> = None;

    for sz in early_resizes {
        let _ = resize_tx.try_send(sz);
    }

    let emit_decoded = |raw: &[u8],
                            utf8: &mut Utf8StreamDecoder,
                            cursor_mode: &mut CursorModeTracker,
                            seq_state: &mut SequenceState,
                            first_output: &mut bool,
                            ask_waiting: &mut Option<bool>|
     -> Vec<Bytes> {
        let mut chunks = Vec::new();
        let mut text = utf8.push(raw);
        if !text.is_empty() {
            cursor_mode.track_output(&text);
            *seq_state = sequence_after(*seq_state, &text);
            if *first_output {
                *first_output = false;
                text = format!("{CLEAR_HISTORY}{text}");
            }
            if text.contains(FOCUS_OFF) {
                text = text.replace(FOCUS_OFF, &format!("{FOCUS_OFF}{FOCUS_ON}"));
            }
            chunks.push(Bytes::from(text));
        }
        if let Some(focus_on) = *ask_waiting {
            if *seq_state == SequenceState::Ground {
                *ask_waiting = None;
                let ask = if focus_on {
                    format!("{FOCUS_ON}{ASK_DISPLAY}")
                } else {
                    ASK_DISPLAY.to_string()
                };
                chunks.push(Bytes::from(ask));
            }
        }
        chunks
    };

    const SYNC_BEGIN: &str = "\x1b[?2026h";
    const SYNC_END: &str = "\x1b[?2026l";
    const SYNC_MAX_BYTES: usize = 64 * 1024;
    const SYNC_MAX_WAIT: Duration = Duration::from_millis(16);

    let ends_in_sync_block = |s: &str| -> bool {
        match (s.rfind(SYNC_BEGIN), s.rfind(SYNC_END)) {
            (Some(b), Some(e)) => b > e,
            (Some(_), None) => true,
            _ => false,
        }
    };

    let mut sync_buf = String::new();
    let mut sync_deadline: Option<tokio::time::Instant> = None;

    for payload in early_data {
        for out_chunk in emit_decoded(
            &payload,
            &mut utf8,
            &mut cursor_mode,
            &mut seq_state,
            &mut first_output,
            &mut ask_waiting,
        ) {
            let text_str = String::from_utf8_lossy(&out_chunk);
            let is_display_query = text_str.as_ref() == ASK_DISPLAY
                || text_str.strip_prefix(FOCUS_ON) == Some(ASK_DISPLAY);
            if !is_display_query && (!sync_buf.is_empty() || ends_in_sync_block(&text_str)) {
                sync_buf.push_str(&text_str);
                if !ends_in_sync_block(&sync_buf) || sync_buf.len() >= SYNC_MAX_BYTES {
                    sync_deadline = None;
                    let flushed = std::mem::take(&mut sync_buf);
                    if out_tx.send(Bytes::from(flushed)).await.is_err() {
                        return Ok(PtyStreamHandle {
                            output_rx: out_rx,
                            input_tx: in_tx,
                            resize_rx: Some(resize_rx),
                            initial_size,
                        });
                    }
                } else {
                    sync_deadline.get_or_insert_with(|| tokio::time::Instant::now() + SYNC_MAX_WAIT);
                }
            } else if out_tx.send(out_chunk).await.is_err() {
                return Ok(PtyStreamHandle {
                    output_rx: out_rx,
                    input_tx: in_tx,
                    resize_rx: Some(resize_rx),
                    initial_size,
                });
            }
        }
    }

    if early_closed {
        if !sync_buf.is_empty() {
            let _ = out_tx.send(Bytes::from(std::mem::take(&mut sync_buf))).await;
        }
        let tail = utf8.finish();
        if !tail.is_empty() {
            let _ = out_tx.send(Bytes::from(tail)).await;
        }
        return Ok(PtyStreamHandle {
            output_rx: out_rx,
            input_tx: in_tx,
            resize_rx: Some(resize_rx),
            initial_size,
        });
    }

    // Request viewer display colors/cell size and enable focus reports on attach (`attach-session.ts:258`).
    if seq_state == SequenceState::Ground {
        let _ = out_tx
            .send(Bytes::from(format!("{FOCUS_ON}{ASK_DISPLAY}")))
            .await;
    } else {
        ask_waiting = Some(true);
    }

    tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        let mut display = TerminalDisplay::default();
        let mut sent_display = "{}".to_string();
        loop {
            tokio::select! {
                _ = async {
                    match sync_deadline {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => {
                    sync_deadline = None;
                    if !sync_buf.is_empty() {
                        let flushed = std::mem::take(&mut sync_buf);
                        if out_tx.send(Bytes::from(flushed)).await.is_err() {
                            let close = encode_frame(channel, FRAME_CLOSE, &[]);
                            let _ = write_half.write_all(&close).await;
                            let _ = write_half.flush().await;
                            return;
                        }
                    }
                }
                read_res = read_half.read(&mut buf) => {
                    let n = match read_res {
                        Ok(0) | Err(_) => {
                            if !sync_buf.is_empty() {
                                let _ = out_tx.send(Bytes::from(std::mem::take(&mut sync_buf))).await;
                            }
                            break;
                        }
                        Ok(n) => n,
                    };
                    let fed = frame_reader.feed(&buf[..n]);
                    let mut batch_payload: Vec<u8> = Vec::new();
                    let mut batch_credit: u32 = 0;
                    let mut got_close = false;
                    for frame in fed.frames {
                        if frame.channel != channel {
                            continue;
                        }
                        match frame.kind {
                            FRAME_DATA => {
                                batch_credit = batch_credit
                                    .saturating_add(u32::try_from(frame.payload.len()).unwrap_or(0));
                                batch_payload.extend_from_slice(&frame.payload);
                            }
                            FRAME_RESIZE => {
                                if let Some(sz) = decode_resize_payload(&frame.payload) {
                                    let _ = resize_tx.try_send(sz);
                                }
                            }
                            FRAME_CLOSE => {
                                got_close = true;
                            }
                            _ => {}
                        }
                    }
                    if batch_credit > 0 {
                        let credit = encode_frame(
                            channel,
                            FRAME_CREDIT,
                            &encode_credit_payload(batch_credit),
                        );
                        if write_half.write_all(&credit).await.is_err() {
                            return;
                        }
                        let _ = write_half.flush().await;
                    }
                    if !batch_payload.is_empty() {
                        for out_chunk in emit_decoded(
                            &batch_payload,
                            &mut utf8,
                            &mut cursor_mode,
                            &mut seq_state,
                            &mut first_output,
                            &mut ask_waiting,
                        ) {
                            let text_str = String::from_utf8_lossy(&out_chunk);
                            let is_display_query = text_str.as_ref() == ASK_DISPLAY
                                || text_str.strip_prefix(FOCUS_ON) == Some(ASK_DISPLAY);
                            if !is_display_query
                                && (!sync_buf.is_empty() || ends_in_sync_block(&text_str))
                            {
                                sync_buf.push_str(&text_str);
                                if !ends_in_sync_block(&sync_buf) || sync_buf.len() >= SYNC_MAX_BYTES
                                {
                                    sync_deadline = None;
                                    let flushed = std::mem::take(&mut sync_buf);
                                    if out_tx.send(Bytes::from(flushed)).await.is_err() {
                                        let close = encode_frame(channel, FRAME_CLOSE, &[]);
                                        let _ = write_half.write_all(&close).await;
                                        let _ = write_half.flush().await;
                                        return;
                                    }
                                } else {
                                    sync_deadline.get_or_insert_with(|| {
                                        tokio::time::Instant::now() + SYNC_MAX_WAIT
                                    });
                                }
                            } else if out_tx.send(out_chunk).await.is_err() {
                                let close = encode_frame(channel, FRAME_CLOSE, &[]);
                                let _ = write_half.write_all(&close).await;
                                let _ = write_half.flush().await;
                                return;
                            }
                        }
                    }
                    if got_close {
                        if !sync_buf.is_empty() {
                            let _ = out_tx.send(Bytes::from(std::mem::take(&mut sync_buf))).await;
                        }
                        let tail = utf8.finish();
                        if !tail.is_empty() {
                            let _ = out_tx.send(Bytes::from(tail)).await;
                        }
                        return;
                    }
                    if fed.invalid.is_some() {
                        if !sync_buf.is_empty() {
                            let _ = out_tx.send(Bytes::from(std::mem::take(&mut sync_buf))).await;
                        }
                        break;
                    }
                }
                inbound = in_rx.recv() => {
                    match inbound {
                        Some(PtyInbound::Data(bytes)) | Some(PtyInbound::AutomaticData(bytes)) if bytes.is_empty() => {
                            continue;
                        }
                        Some(msg @ (PtyInbound::Data(_) | PtyInbound::AutomaticData(_))) => {
                            let (bytes, mut is_auto) = match msg {
                                PtyInbound::Data(b) => (b, false),
                                PtyInbound::AutomaticData(b) => (b, true),
                                _ => unreachable!(),
                            };
                            let text = String::from_utf8_lossy(&bytes);
                            if is_auto {
                                is_auto = is_valid_automatic_reply(&text);
                            }
                            let (rest, focus_events) = take_replies(&text, &mut display);
                            let facts_json = display.to_facts_json().to_string();
                            if facts_json != sent_display {
                                sent_display = facts_json.clone();
                                let frame = encode_frame_str(channel, FRAME_FACTS, &facts_json);
                                if write_half.write_all(&frame).await.is_err() {
                                    break;
                                }
                                let _ = write_half.flush().await;
                            }
                            for focused in focus_events {
                                let frame = encode_frame(channel, FRAME_FOCUS, &[u8::from(focused)]);
                                if write_half.write_all(&frame).await.is_err() {
                                    return;
                                }
                                let _ = write_half.flush().await;
                                if focused {
                                    // Re-query display on focus-in WITHOUT repeating FOCUS_ON (#2815).
                                    if seq_state == SequenceState::Ground {
                                        let _ = out_tx.send(Bytes::from(ASK_DISPLAY)).await;
                                    } else {
                                        ask_waiting = Some(ask_waiting.unwrap_or(false));
                                    }
                                }
                            }
                            if !rest.is_empty() {
                                let normalized = cursor_mode.rewrite_cursor_key(&rest, is_auto);
                                let kind = if is_auto && automatic_input {
                                    FRAME_AUTOMATIC_INPUT
                                } else {
                                    FRAME_DATA
                                };
                                let frame = encode_frame(channel, kind, normalized.as_bytes());
                                if write_half.write_all(&frame).await.is_err() {
                                    break;
                                }
                                let _ = write_half.flush().await;
                            }
                        }
                        Some(PtyInbound::Resize { cols, rows }) => {
                            let payload = encode_resize_payload(cols.max(1), rows.max(1));
                            let frame = encode_frame(channel, FRAME_RESIZE, &payload);
                            if write_half.write_all(&frame).await.is_err() {
                                break;
                            }
                            let _ = write_half.flush().await;
                        }
                        Some(PtyInbound::Focus(focused)) => {
                            let frame = encode_frame(channel, FRAME_FOCUS, &[u8::from(focused)]);
                            if write_half.write_all(&frame).await.is_err() {
                                break;
                            }
                            let _ = write_half.flush().await;
                        }
                        Some(PtyInbound::Facts(val)) => {
                            let frame = encode_frame_str(channel, FRAME_FACTS, &val.to_string());
                            if write_half.write_all(&frame).await.is_err() {
                                break;
                            }
                            let _ = write_half.flush().await;
                        }
                        Some(PtyInbound::Detach) | None => {
                            let close = encode_frame(channel, FRAME_CLOSE, &[]);
                            let _ = write_half.write_all(&close).await;
                            let _ = write_half.flush().await;
                            let _ = write_half.shutdown().await;
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok(PtyStreamHandle {
        output_rx: out_rx,
        input_tx: in_tx,
        resize_rx: Some(resize_rx),
        initial_size,
    })
}

/// Writes raw bytes to `pane_id` over a short `terminal.attach` stream at the terminal's
/// current grid `(cols, rows)` so nothing is resized and no Enter is appended (matching
/// upstream Ovis `server/herdr-core/adapter.ts:type()`).
pub async fn write_pane_bytes(
    socket_path: &Path,
    pane_id: &str,
    cols: u16,
    rows: u16,
    bytes: &[u8],
    automatic: bool,
) -> Result<()> {
    let params = json!({
        "terminal": pane_id,
        "cols": cols.max(1),
        "rows": rows.max(1),
        "history": 0,
        "observe": false,
        "resize_notifications": false,
    });
    let OpenedFramedStream {
        channel,
        mut read_half,
        mut write_half,
        mut frame_reader,
        early_data: _,
        early_closed,
        ..
    } = connect_and_open_stream(socket_path, "terminal.attach", params).await?;
    if early_closed {
        anyhow::bail!("terminal.attach closed immediately for {pane_id}");
    }
    if !bytes.is_empty() {
        let kind = if automatic {
            FRAME_AUTOMATIC_INPUT
        } else {
            FRAME_DATA
        };
        let frame = encode_frame(channel, kind, bytes);
        write_half.write_all(&frame).await?;
    }
    let close = encode_frame(channel, FRAME_CLOSE, &[]);
    write_half.write_all(&close).await?;
    write_half.flush().await?;

    let wait_close = async {
        let mut buf = [0u8; 4096];
        loop {
            match read_half.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let fed = frame_reader.feed(&buf[..n]);
                    let mut closed = false;
                    for f in &fed.frames {
                        if f.channel != channel {
                            continue;
                        }
                        if f.kind == FRAME_DATA && !f.payload.is_empty() {
                            let credit_len = u32::try_from(f.payload.len()).unwrap_or(0);
                            if credit_len > 0 {
                                let credit = encode_frame(
                                    channel,
                                    FRAME_CREDIT,
                                    &encode_credit_payload(credit_len),
                                );
                                let _ = write_half.write_all(&credit).await;
                                let _ = write_half.flush().await;
                            }
                        } else if f.kind == FRAME_CLOSE {
                            closed = true;
                        }
                    }
                    if closed || fed.invalid.is_some() {
                        break;
                    }
                }
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(400), wait_close).await;
    let _ = write_half.shutdown().await;
    Ok(())
}

/// The exact 20 RPC methods exposed by `herdr-core` (`hc 0.1.23`, `hc-api.generated.ts`).
#[cfg(test)]
pub const STRICT_HERDR_METHODS: [&str; 20] = [
    "doc.get",
    "doc.set",
    "events.subscribe",
    "hello",
    "machine.exec",
    "machine.list",
    "server.restart",
    "server.status",
    "terminal.attach",
    "terminal.get",
    "terminal.interrupt",
    "terminal.keys",
    "terminal.kill",
    "terminal.label",
    "terminal.list",
    "terminal.put",
    "terminal.read",
    "terminal.rm",
    "terminal.run",
    "terminal.send",
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::UnixListener;

    #[derive(Debug, Default)]
    struct FakeHerdrLog {
        rpc_methods: Vec<String>,
        attach_params: Vec<Value>,
        channel_data_in: Vec<(u32, Vec<u8>)>,
        channel_resizes: Vec<(u32, u16, u16)>,
        channel_credits: Vec<(u32, u32)>,
        channel_closes: Vec<u32>,
    }

    fn validate_strict_herdr_rpc(
        method: &str,
        params: &Value,
    ) -> std::result::Result<(), (i64, String)> {
        if !STRICT_HERDR_METHODS.contains(&method) {
            return Err((-32601, format!("Method not found: {method}")));
        }
        match method {
            "hello" | "events.subscribe" => {
                if !params.is_object() {
                    return Err((-32602, format!("{method} params must be object")));
                }
            }
            "terminal.attach" => {
                let Some(obj) = params.as_object() else {
                    return Err((-32602, "terminal.attach params must be object".into()));
                };
                if !obj
                    .get("terminal")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    return Err((
                        -32602,
                        "terminal.attach requires non-empty string `terminal`".into(),
                    ));
                }
                if obj.get("cols").and_then(Value::as_u64).is_none()
                    || obj.get("rows").and_then(Value::as_u64).is_none()
                {
                    return Err((
                        -32602,
                        "terminal.attach requires integer `cols` and `rows`".into(),
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn spawn_strict_fake_herdr(
        sock_path: &Path,
        log: Arc<Mutex<FakeHerdrLog>>,
        push_event_lines: Vec<String>,
        push_pty_bytes: Vec<u8>,
    ) {
        let listener = UnixListener::bind(sock_path).expect("bind fake herdr");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let log = Arc::clone(&log);
                let push_event_lines = push_event_lines.clone();
                let push_pty_bytes = push_pty_bytes.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).expect("valid hello json");
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let params = req.get("params").cloned().unwrap_or(json!({}));
                    log.lock().unwrap().rpc_methods.push(method.to_string());

                    if let Err((code, msg)) = validate_strict_herdr_rpc(method, &params) {
                        let err_reply = format!(
                            "{}\n",
                            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
                        );
                        let _ = write_half.write_all(err_reply.as_bytes()).await;
                        let _ = write_half.flush().await;
                        return;
                    }

                    if method != "hello" {
                        let reply = format!(
                            "{}\n",
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        );
                        let _ = write_half.write_all(reply.as_bytes()).await;
                        let _ = write_half.flush().await;
                        return;
                    }

                    let framed = params
                        .get("framed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let hello_reply = format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "core": { "id": "fake-core", "name": "sandbox" },
                                "features": ["automatic-input"],
                                "framed": framed,
                                "generation": HC_GENERATION,
                                "methods": STRICT_HERDR_METHODS,
                                "version": "0.1.23"
                            }
                        })
                    );
                    write_half.write_all(hello_reply.as_bytes()).await.unwrap();
                    write_half.flush().await.unwrap();
                    if !framed {
                        return;
                    }

                    let mut read_half = reader.into_inner();
                    let mut fr = FrameReader::new();
                    let mut buf = [0u8; 8192];
                    let mut next_channel: u32 = 1;
                    loop {
                        let n = match read_half.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        let fed = fr.feed(&buf[..n]);
                        if fed.invalid.is_some() {
                            break;
                        }
                        for f in fed.frames {
                            if f.channel == 0 && f.kind == FRAME_DATA {
                                let rpc: Value = serde_json::from_slice(&f.payload).unwrap();
                                let rid = rpc.get("id").cloned().unwrap_or(json!(0));
                                let rmethod =
                                    rpc.get("method").and_then(Value::as_str).unwrap_or("");
                                let rparams = rpc.get("params").cloned().unwrap_or(json!({}));
                                log.lock().unwrap().rpc_methods.push(rmethod.to_string());
                                if let Err((code, msg)) =
                                    validate_strict_herdr_rpc(rmethod, &rparams)
                                {
                                    let err_json = json!({
                                        "jsonrpc": "2.0",
                                        "id": rid,
                                        "error": { "code": code, "message": msg }
                                    })
                                    .to_string();
                                    let _ = write_half
                                        .write_all(&encode_frame_str(0, FRAME_DATA, &err_json))
                                        .await;
                                    let _ = write_half.flush().await;
                                    continue;
                                }
                                let ch = next_channel;
                                next_channel += 1;
                                match rmethod {
                                    "events.subscribe" => {
                                        let ok_json = json!({
                                            "jsonrpc": "2.0",
                                            "id": rid,
                                            "result": { "channel": ch, "seq": 1, "terminals": [] }
                                        })
                                        .to_string();
                                        write_half
                                            .write_all(&encode_frame_str(0, FRAME_DATA, &ok_json))
                                            .await
                                            .unwrap();
                                        for ev_line in &push_event_lines {
                                            write_half
                                                .write_all(&encode_frame_str(
                                                    ch, FRAME_DATA, ev_line,
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        write_half.flush().await.unwrap();
                                    }
                                    "terminal.attach" => {
                                        log.lock().unwrap().attach_params.push(rparams);
                                        let ok_json = json!({
                                            "jsonrpc": "2.0",
                                            "id": rid,
                                            "result": {
                                                "channel": ch,
                                                "automatic_input": true,
                                                "resize_notifications": true,
                                                "terminal": { "id": "p1", "cols": 120, "rows": 40, "state": "running", "labels": {}, "screen": "" }
                                            }
                                        })
                                        .to_string();
                                        write_half
                                            .write_all(&encode_frame_str(0, FRAME_DATA, &ok_json))
                                            .await
                                            .unwrap();
                                        if !push_pty_bytes.is_empty() {
                                            write_half
                                                .write_all(&encode_frame(
                                                    ch,
                                                    FRAME_DATA,
                                                    &push_pty_bytes,
                                                ))
                                                .await
                                                .unwrap();
                                        }
                                        write_half.flush().await.unwrap();
                                    }
                                    _ => {}
                                }
                            } else if f.channel > 0 {
                                match f.kind {
                                    FRAME_DATA => {
                                        log.lock()
                                            .unwrap()
                                            .channel_data_in
                                            .push((f.channel, f.payload));
                                    }
                                    FRAME_RESIZE if f.payload.len() == 4 => {
                                        let cols = u16::from_le_bytes([f.payload[0], f.payload[1]]);
                                        let rows = u16::from_le_bytes([f.payload[2], f.payload[3]]);
                                        log.lock()
                                            .unwrap()
                                            .channel_resizes
                                            .push((f.channel, cols, rows));
                                    }
                                    FRAME_CREDIT if f.payload.len() == 4 => {
                                        let bytes = u32::from_le_bytes([
                                            f.payload[0],
                                            f.payload[1],
                                            f.payload[2],
                                            f.payload[3],
                                        ]);
                                        log.lock()
                                            .unwrap()
                                            .channel_credits
                                            .push((f.channel, bytes));
                                    }
                                    FRAME_CLOSE => {
                                        log.lock().unwrap().channel_closes.push(f.channel);
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                });
            }
        });
    }

    #[tokio::test]
    async fn subscribe_events_uses_framed_hello_and_events_subscribe() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-herdr.sock");
        let log = Arc::new(Mutex::new(FakeHerdrLog::default()));
        let ev1 = format!(
            "{}\n",
            json!({"method":"event","params":{"type":"status","terminal":"p1","seq":2,"data":{"state":"working"}}})
        );
        let ev1_len = ev1.len() as u32;
        spawn_strict_fake_herdr(&sock, Arc::clone(&log), vec![ev1], Vec::new()).await;

        let mut stream = subscribe_events(&sock).await.expect("subscribe_events");
        let got = tokio::time::timeout(Duration::from_secs(2), stream.rx.recv())
            .await
            .expect("recv timeout")
            .expect("event value");
        assert_eq!(got["method"], "event");
        assert_eq!(got["params"]["terminal"], "p1");

        tokio::time::sleep(Duration::from_millis(50)).await;
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.rpc_methods, vec!["hello", "events.subscribe"]);
        assert_eq!(recorded.channel_credits, vec![(1, ev1_len)]);
    }

    #[tokio::test]
    async fn attach_pane_uses_terminal_attach_and_binary_channel_frames() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("fake-herdr-attach.sock");
        let log = Arc::new(Mutex::new(FakeHerdrLog::default()));
        spawn_strict_fake_herdr(
            &sock,
            Arc::clone(&log),
            Vec::new(),
            b"hello-from-pty\r\n".to_vec(),
        )
        .await;

        let mut handle = attach_pane(
            &sock,
            "p1",
            PtyAttachOpts {
                cols: Some(120),
                rows: Some(40),
                read_only: false,
                takeover: false,
            },
        )
        .await
        .expect("attach_pane");

        let out = tokio::time::timeout(Duration::from_secs(2), handle.output_rx.recv())
            .await
            .expect("pty recv timeout")
            .expect("pty bytes");
        let out_str = String::from_utf8_lossy(&out);
        assert!(
            out_str.starts_with(CLEAR_HISTORY) && out_str.ends_with("hello-from-pty\r\n"),
            "expected CLEAR_HISTORY + hello-from-pty, got {out_str:?}"
        );

        handle
            .input_tx
            .send(PtyInbound::Data(Bytes::from_static(b"ls -la\n")))
            .await
            .unwrap();
        handle
            .input_tx
            .send(PtyInbound::Resize {
                cols: 132,
                rows: 50,
            })
            .await
            .unwrap();
        handle.input_tx.send(PtyInbound::Detach).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.rpc_methods, vec!["hello", "terminal.attach"]);
        assert_eq!(recorded.attach_params.len(), 1);
        assert_eq!(recorded.attach_params[0]["terminal"], "p1");
        assert_eq!(recorded.attach_params[0]["cols"], 120);
        assert_eq!(recorded.attach_params[0]["rows"], 40);
        assert_eq!(recorded.attach_params[0]["history"], TERMINAL_HISTORY_LINES);
        assert!(recorded.attach_params[0].get("observe").is_none());
        assert!(recorded.attach_params[0].get("resize_notifications").is_none());
        assert_eq!(recorded.channel_data_in, vec![(1, b"ls -la\n".to_vec())]);
        assert_eq!(recorded.channel_resizes, vec![(1, 132, 50)]);
        assert_eq!(recorded.channel_closes, vec![1]);
        assert_eq!(
            recorded.channel_credits,
            vec![(1, b"hello-from-pty\r\n".len() as u32)]
        );
    }

    #[test]
    fn strict_fake_herdr_rejects_invented_methods_and_bad_attach_params() {
        for invented in ["event.subscribe", "pane.attach", "pane.input", "pane.resize"] {
            let err = validate_strict_herdr_rpc(invented, &json!({})).unwrap_err();
            assert_eq!(err.0, -32601, "{invented} must be rejected");
        }
        let bad_attach = validate_strict_herdr_rpc(
            "terminal.attach",
            &json!({ "pane_id": "p1", "cols": 80, "rows": 24 }),
        )
        .unwrap_err();
        assert_eq!(bad_attach.0, -32602);
    }

    #[tokio::test]
    async fn c794_sync_2026_coalesces_across_frame_data_and_flushes_at_deadline() {
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("sync2026.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut br = BufReader::new(r);
            let mut hello = String::new();
            let _ = br.read_line(&mut hello).await;
            let reply = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "core": { "id": "fake-core", "name": "sandbox" },
                    "framed": true,
                    "generation": HC_GENERATION,
                    "version": "0.1.23",
                    "methods": ["terminal.attach"],
                    "features": ["automatic_input"]
                }
            });
            w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            w.flush().await.unwrap();

            let mut rh = br.into_inner();
            let mut buf = [0u8; 4096];
            let mut fr = FrameReader::new();
            let mut opened = false;
            while !opened {
                let n = rh.read(&mut buf).await.unwrap();
                for f in fr.feed(&buf[..n]).frames {
                    if f.channel == 0 && f.kind == FRAME_DATA {
                        let req: Value = serde_json::from_slice(&f.payload).unwrap();
                        let id = req["id"].clone();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "channel": 1, "cols": 80, "rows": 24 }
                        })
                        .to_string();
                        w.write_all(&encode_frame_str(0, FRAME_DATA, &resp))
                            .await
                            .unwrap();
                        w.flush().await.unwrap();
                        opened = true;
                    }
                }
            }
            // Send first paint + DEC 2026 begin in frame 1, then pause 4ms and send DEC 2026 end in frame 2.
            w.write_all(&encode_frame(1, FRAME_DATA, b"\x1b[?2026h\x1b[2Jpart1-"))
                .await
                .unwrap();
            w.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(4)).await;
            w.write_all(&encode_frame(1, FRAME_DATA, b"part2\x1b[?2026l"))
                .await
                .unwrap();
            w.flush().await.unwrap();

            // Next send an unclosed DEC 2026 block and wait 40ms -> must flush at ~16ms deadline!
            tokio::time::sleep(Duration::from_millis(10)).await;
            w.write_all(&encode_frame(1, FRAME_DATA, b"\x1b[?2026hunclosed-tail"))
                .await
                .unwrap();
            w.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            w.write_all(&encode_frame(1, FRAME_CLOSE, &[]))
                .await
                .unwrap();
            w.flush().await.unwrap();
        });

        let mut handle = attach_pane(
            &sock,
            "p-sync",
            PtyAttachOpts {
                cols: Some(80),
                rows: Some(24),
                read_only: false,
                takeover: false,
            },
        )
        .await
        .unwrap();

        let mut chunks = Vec::new();
        while let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(500), handle.output_rx.recv()).await
        {
            let s = String::from_utf8_lossy(&chunk).into_owned();
            if s != format!("{FOCUS_ON}{ASK_DISPLAY}") && s != ASK_DISPLAY {
                chunks.push(s);
            }
        }
        srv.await.unwrap();

        assert!(
            chunks
                .iter()
                .any(|c| c.contains("\x1b[?2026h\x1b[2Jpart1-part2\x1b[?2026l")),
            "split DEC 2026 frames must coalesce into one atomic chunk, got: {chunks:?}"
        );
        assert!(
            chunks.iter().any(|c| c.contains("\x1b[?2026hunclosed-tail")),
            "unclosed DEC 2026 frame must flush at 16ms deadline, got: {chunks:?}"
        );
    }
}
