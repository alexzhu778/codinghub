use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::rc::Rc;

use ovis_conversation_delta::{
    ConversationDeltaCoalescer, ConversationDeltaEvent, ConversationDeltaMessage, DeltaKind,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
struct SequenceBatch {
    delay_ms: i64,
    max_bytes: usize,
    ops: Vec<Op>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    PushDelta {
        pane_id: String,
        kind: DeltaKind,
        delta: String,
        item_id: Option<String>,
    },
    PushReset {
        pane_id: String,
        kind: Option<DeltaKind>,
        is_final: bool,
    },
    Advance {
        delta_ms: i64,
    },
    Stop,
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let batch: SequenceBatch = serde_json::from_str(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let emitted: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_cb = Rc::clone(&emitted);
        let mut coalescer = ConversationDeltaCoalescer::with_options(
            move |frame| {
                emitted_cb.borrow_mut().push(frame);
            },
            batch.delay_ms,
            batch.max_bytes,
        );
        let mut now_ms: i64 = 0;

        for op in batch.ops {
            emitted.borrow_mut().clear();
            match op {
                Op::PushDelta {
                    pane_id,
                    kind,
                    delta,
                    item_id,
                } => {
                    coalescer.push(
                        &pane_id,
                        ConversationDeltaEvent::Delta {
                            kind,
                            delta,
                            item_id,
                        },
                        now_ms,
                    );
                }
                Op::PushReset {
                    pane_id,
                    kind,
                    is_final,
                } => {
                    coalescer.push(
                        &pane_id,
                        ConversationDeltaEvent::Reset { kind, is_final },
                        now_ms,
                    );
                }
                Op::Advance { delta_ms } => {
                    now_ms += delta_ms;
                    coalescer.tick(now_ms);
                }
                Op::Stop => {
                    coalescer.stop();
                }
            }
            let step = json!({
                "emitted": *emitted.borrow(),
                "stopped": coalescer.is_stopped(),
                "pending": coalescer.pending_count(),
            });
            serde_json::to_writer(&mut out, &step).map_err(io::Error::other)?;
            out.write_all(b"\n")?;
        }
        out.flush()?;
    }
    Ok(())
}
