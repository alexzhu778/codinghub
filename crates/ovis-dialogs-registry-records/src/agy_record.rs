use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::core_compat::shared::{RecordRequest, cached_regex};
use crate::record::{AgentRecord, DialogShape, OpenRequests};

/// A step of Antigravity's conversation database (`steps`) that waits on the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPendingStep {
    pub idx: i64,
    pub payload: Vec<u8>,
}

struct Field<'a> {
    number: u64,
    bytes: Option<&'a [u8]>,
}

fn varint(bytes: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    let mut index = at;
    while index < bytes.len() && shift < 64 {
        let byte = bytes[index];
        if shift < 53 {
            value = value.wrapping_add(u64::from(byte & 0x7f) << shift);
        }
        if (byte & 0x80) == 0 {
            return Some((value, index + 1));
        }
        shift += 7;
        index += 1;
    }
    None
}

/// A protobuf message's fields, the length-delimited ones with their bytes; None for bytes that are no message.
fn fields(bytes: &[u8]) -> Option<Vec<Field<'_>>> {
    let mut found = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let (tag_value, next_at) = varint(bytes, at)?;
        if tag_value < 8 {
            return None;
        }
        let number = tag_value / 8;
        let wire = tag_value % 8;
        at = next_at;
        match wire {
            0 => {
                let (_, v_next) = varint(bytes, at)?;
                at = v_next;
                found.push(Field {
                    number,
                    bytes: None,
                });
            }
            1 | 5 => {
                let step = if wire == 1 { 8usize } else { 4usize };
                at = at.checked_add(step)?;
                if at > bytes.len() {
                    return None;
                }
                found.push(Field {
                    number,
                    bytes: None,
                });
            }
            2 => {
                let (len_u64, len_next) = varint(bytes, at)?;
                let len = usize::try_from(len_u64).ok()?;
                let end = len_next.checked_add(len)?;
                if end > bytes.len() {
                    return None;
                }
                found.push(Field {
                    number,
                    bytes: Some(&bytes[len_next..end]),
                });
                at = end;
            }
            _ => return None,
        }
    }
    Some(found)
}

fn decode_utf8(bytes: Option<&[u8]>) -> Result<Option<String>, std::str::Utf8Error> {
    match bytes {
        Some(b) => Ok(Some(std::str::from_utf8(b)?.to_string())),
        None => Ok(None),
    }
}

fn first<'a>(bytes: Option<&'a [u8]>, path: &[u64]) -> Option<&'a [u8]> {
    let mut at = bytes;
    for &number in path {
        let slice = at?;
        let parsed = fields(slice)?;
        at = parsed
            .into_iter()
            .find(|field| field.number == number)
            .and_then(|field| field.bytes);
    }
    at
}

fn extract_command_inner(
    payload: &[u8],
) -> Result<(Option<String>, Option<String>), std::str::Utf8Error> {
    let entries = first(Some(payload), &[56, 21])
        .and_then(fields)
        .unwrap_or_default();
    let mut keyed_bytes: Option<&[u8]> = None;
    for entry in entries {
        if entry.number != 1 {
            continue;
        }
        if decode_utf8(first(entry.bytes, &[1]))?.as_deref() == Some("command") {
            keyed_bytes = entry.bytes;
            break;
        }
    }
    let call = decode_utf8(first(Some(payload), &[5, 4, 1]))?;
    let command = decode_utf8(first(keyed_bytes, &[2]))?;
    Ok((call, command))
}

fn extract_command(payload: &[u8]) -> (Option<String>, Option<String>) {
    extract_command_inner(payload).unwrap_or((None, None))
}

pub fn agy_dialog_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Requesting permission for:$")
}

pub fn agy_cut_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^⋯\s*\(\d+\s+lines?\s+hidden\)$")
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AgyRecord;

pub const AGY_RECORD: AgyRecord = AgyRecord;

impl AgyRecord {
    pub fn pending_steps(&self, steps: &[AgyPendingStep]) -> Option<RecordRequest> {
        let mut waiting = OpenRequests::new();
        for step in steps {
            let (call, shell) = extract_command(&step.payload);
            let id = format!("{}:{}", step.idx, call.as_deref().unwrap_or(""));
            waiting.open(id, shell);
        }
        waiting.only()
    }

    pub fn dialog_shape(&self) -> DialogShape<'static> {
        DialogShape {
            dialog: agy_dialog_re(),
            cut: agy_cut_re(),
            ..Default::default()
        }
    }
}

impl AgentRecord<[AgyPendingStep]> for AgyRecord {
    fn pending(&self, source: &[AgyPendingStep]) -> Option<RecordRequest> {
        self.pending_steps(source)
    }

    fn shape(&self) -> DialogShape<'_> {
        self.dialog_shape()
    }
}
