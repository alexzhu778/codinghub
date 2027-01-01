//! Faithful port of `shared/browser-input.ts` + `server/core/browser-control.ts`.
//!
//! Validates `browser-control` and `browser-input` WS frames, enforces read-only / observe /
//! open-LAN / disabled-host refusal (`browser_refused`), and forwards accepted actions to an
//! injectable [`BrowserHost`].

use std::sync::Arc;

use ovis_core_connections::connections::ClientRole;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::traits::{BrowserHost, BrowserInputOutcome, BrowserTakeOutcome, ClientId, ClientMeta};

/// Maximum UTF-8 byte length of a browser `insert` payload (`shared/browser-input.ts:22`).
pub const MAX_INSERT_BYTES: usize = 1024 * 1024;
const MAX_KEY: usize = 64;
const MAX_WHEEL: f64 = 10_000.0;

/// Validated browser input command (`shared/browser-input.ts:13`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum BrowserInput {
    Mouse {
        #[serde(rename = "type")]
        event_type: String,
        x: f64,
        y: f64,
        button: String,
        clicks: u8,
        modifiers: u8,
    },
    Wheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        modifiers: u8,
    },
    Key {
        #[serde(rename = "type")]
        event_type: String,
        key: String,
        code: String,
        text: String,
        modifiers: u8,
    },
    Compose {
        text: String,
        start: usize,
        end: usize,
    },
    Insert {
        text: String,
    },
    Copy,
}

fn is_valid_tab_id(tab: &str) -> bool {
    !tab.is_empty()
        && tab.len() <= 64
        && tab
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_fraction(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    if n.is_finite() && (0.0..=1.0).contains(&n) {
        Some(n)
    } else {
        None
    }
}

fn parse_finite(v: Option<&Value>, limit: f64) -> Option<f64> {
    let n = v?.as_f64()?;
    if n.is_finite() && n.abs() <= limit {
        Some(n)
    } else {
        None
    }
}

fn parse_modifiers(v: Option<&Value>) -> Option<u8> {
    let n = v?.as_i64()?;
    if (0..=15).contains(&n) {
        u8::try_from(n).ok()
    } else {
        None
    }
}

fn parse_short_str(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    if s.chars().count() <= MAX_KEY {
        Some(s.to_owned())
    } else {
        None
    }
}

/// Parses a wire JSON value into a validated [`BrowserInput`] (`shared/browser-input.ts:37`).
#[must_use]
pub fn parse_browser_input(value: &Value) -> Option<BrowserInput> {
    let obj = value.as_object()?;
    match obj.get("kind")?.as_str()? {
        "mouse" => {
            let event_type = obj.get("type")?.as_str()?;
            if !matches!(event_type, "pressed" | "released" | "moved") {
                return None;
            }
            let x = parse_fraction(obj.get("x"))?;
            let y = parse_fraction(obj.get("y"))?;
            let button = obj.get("button")?.as_str()?;
            if !matches!(button, "left" | "middle" | "right" | "none") {
                return None;
            }
            let clicks_i64 = obj.get("clicks")?.as_i64()?;
            if !(0..=3).contains(&clicks_i64) {
                return None;
            }
            let clicks = u8::try_from(clicks_i64).ok()?;
            let modifiers = parse_modifiers(obj.get("modifiers"))?;
            Some(BrowserInput::Mouse {
                event_type: event_type.to_owned(),
                x,
                y,
                button: button.to_owned(),
                clicks,
                modifiers,
            })
        }
        "wheel" => {
            let x = parse_fraction(obj.get("x"))?;
            let y = parse_fraction(obj.get("y"))?;
            let dx = parse_finite(obj.get("dx"), MAX_WHEEL)?;
            let dy = parse_finite(obj.get("dy"), MAX_WHEEL)?;
            let modifiers = parse_modifiers(obj.get("modifiers"))?;
            Some(BrowserInput::Wheel {
                x,
                y,
                dx,
                dy,
                modifiers,
            })
        }
        "key" => {
            let event_type = obj.get("type")?.as_str()?;
            if !matches!(event_type, "down" | "up") {
                return None;
            }
            let key = parse_short_str(obj.get("key"))?;
            if key.is_empty() {
                return None;
            }
            let code = parse_short_str(obj.get("code"))?;
            let text = parse_short_str(obj.get("text"))?;
            let modifiers = parse_modifiers(obj.get("modifiers"))?;
            Some(BrowserInput::Key {
                event_type: event_type.to_owned(),
                key,
                code,
                text,
                modifiers,
            })
        }
        "compose" => {
            let text = obj.get("text")?.as_str()?;
            let char_len = text.chars().count();
            if char_len > MAX_KEY * 16 {
                return None;
            }
            let start_i64 = obj.get("start")?.as_i64()?;
            let end_i64 = obj.get("end")?.as_i64()?;
            if start_i64 < 0 || end_i64 < start_i64 {
                return None;
            }
            let start = usize::try_from(start_i64).ok()?;
            let end = usize::try_from(end_i64).ok()?;
            if end > char_len {
                return None;
            }
            Some(BrowserInput::Compose {
                text: text.to_owned(),
                start,
                end,
            })
        }
        "insert" => {
            let text = obj.get("text")?.as_str()?;
            if text.is_empty() || text.len() > MAX_INSERT_BYTES {
                return None;
            }
            Some(BrowserInput::Insert {
                text: text.to_owned(),
            })
        }
        "copy" => Some(BrowserInput::Copy),
        _ => None,
    }
}

/// Server-side `browser-control` & `browser-input` coordinator (`server/core/browser-control.ts:14`).
pub struct BrowserControl {
    host: Option<Arc<dyn BrowserHost>>,
}

impl BrowserControl {
    #[must_use]
    pub fn new(host: Option<Arc<dyn BrowserHost>>) -> Self {
        Self { host }
    }

    fn allowed(
        &self,
        meta: &ClientMeta,
        role: ClientRole,
        closing: bool,
        tab: Option<&str>,
    ) -> Result<String, Value> {
        if self.host.is_some()
            && !meta.read_only
            && role == ClientRole::Interact
            && !closing
            && !meta.open
            && meta.recheck_ms.is_none()
            && let Some(t) = tab
            && is_valid_tab_id(t)
        {
            return Ok(t.to_owned());
        }
        Err(json!({
            "type": "error",
            "code": "browser_refused",
            "message": "This connection cannot take the agents' browser tabs",
        }))
    }

    /// Handles a `browser-control` frame, returning an optional outbound WS JSON frame.
    pub async fn handle_control(
        &self,
        client_id: ClientId,
        meta: &ClientMeta,
        role: ClientRole,
        closing: bool,
        message: &Value,
    ) -> Option<Value> {
        let action = message.get("action").and_then(Value::as_str);
        let tab = message.get("tab").and_then(Value::as_str);

        if action == Some("give") {
            if let (Some(host), Some(t)) = (&self.host, tab) {
                host.give(t, client_id).await;
            }
            return None;
        }

        let tab_id = match self.allowed(meta, role, closing, tab) {
            Ok(t) => t,
            Err(err_frame) => return Some(err_frame),
        };
        let host = self.host.as_ref()?;
        match host.take(&tab_id, client_id).await {
            BrowserTakeOutcome::Taken => None,
            BrowserTakeOutcome::Gone => Some(json!({
                "type": "error",
                "code": "browser_tab_gone",
                "message": "That tab is no longer open",
            })),
            BrowserTakeOutcome::Busy => Some(json!({
                "type": "error",
                "code": "browser_busy",
                "message": "Someone else has taken control of that tab",
            })),
        }
    }

    /// Handles a `browser-input` frame, returning an optional outbound WS JSON frame.
    pub async fn handle_input(
        &self,
        client_id: ClientId,
        meta: &ClientMeta,
        role: ClientRole,
        closing: bool,
        message: &Value,
    ) -> Option<Value> {
        let tab = message.get("tab").and_then(Value::as_str);
        let tab_id = match self.allowed(meta, role, closing, tab) {
            Ok(t) => t,
            Err(err_frame) => return Some(err_frame),
        };
        let Some(raw_input) = message.get("input") else {
            return Some(json!({
                "type": "error",
                "code": "invalid_browser_input",
                "message": "That input is not one the browser takes",
            }));
        };
        let Some(parsed) = parse_browser_input(raw_input) else {
            return Some(json!({
                "type": "error",
                "code": "invalid_browser_input",
                "message": "That input is not one the browser takes",
            }));
        };
        let encoded = serde_json::to_value(&parsed).unwrap_or(Value::Null);
        let host = self.host.as_ref()?;
        match host.input(&tab_id, client_id, encoded).await {
            Ok(BrowserInputOutcome::NotHeld) => Some(json!({
                "type": "error",
                "code": "browser_not_held",
                "message": "Take control of that tab first",
            })),
            Ok(BrowserInputOutcome::Applied { copied }) => copied.map(|text| {
                json!({
                    "type": "browser-copied",
                    "tab": tab_id,
                    "text": text,
                })
            }),
            Err(err) => Some(json!({
                "type": "error",
                "code": "browser_input_failed",
                "message": err.to_string(),
            })),
        }
    }

    /// Releases all browser tabs held by `client_id` on disconnect (`BrowserControl::leave`).
    pub fn leave(&self, client_id: ClientId) {
        if let Some(host) = &self.host {
            host.leave(client_id);
        }
    }
}
