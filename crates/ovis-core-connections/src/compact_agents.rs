//! Compact wire representation for machine-event agent snapshots (`shared/compact-agents.ts`).

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::error::ConnectionError;

/// Fixed v1 contract of fields inherited by `agent_refs` rows from their matching pane row.
pub const SHARED_FIELDS: [&str; 16] = [
    "terminal_id",
    "agent",
    "terminal_title",
    "terminal_title_stripped",
    "agent_status",
    "agent_session",
    "workspace_id",
    "tab_id",
    "focused",
    "cwd",
    "foreground_cwd",
    "revision",
    "title",
    "display_agent",
    "tokens",
    "state_labels",
];

const REFS_KEY_EXTRA: usize = "agent_refs".len() - "agents".len();

fn named_row(row: &Value) -> Option<&Map<String, Value>> {
    let map = row.as_object()?;
    let pane_id = map.get("pane_id")?.as_str()?;
    let _ = pane_id;
    if map.contains_key("__proto__") || map.contains_key("constructor") {
        return None;
    }
    Some(map)
}

fn own_omit(row: &Value) -> bool {
    row.as_object().is_some_and(|m| m.contains_key("_omit"))
}

/// Removes foreign `agent_refs` and per-agent `_omit` markers before wire encoding.
#[must_use]
pub fn without_compact_markers(snapshot: &Value) -> Value {
    let Some(obj) = snapshot.as_object() else {
        return snapshot.clone();
    };
    let omitted = obj
        .get("agents")
        .and_then(Value::as_array)
        .is_some_and(|agents| agents.iter().any(own_omit));
    if !obj.contains_key("agent_refs") && !omitted {
        return snapshot.clone();
    }
    let mut full = obj.clone();
    full.remove("agent_refs");
    if omitted && let Some(Value::Array(agents)) = full.get_mut("agents") {
        for agent in agents.iter_mut() {
            if let Some(map) = agent.as_object_mut() {
                map.remove("_omit");
            }
        }
    }
    Value::Object(full)
}

/// Compacts a `SessionSnapshot` by replacing `agents` with `agent_refs` when doing so saves bytes.
#[must_use]
pub fn compact_snapshot(received: &Value) -> Value {
    let snapshot = without_compact_markers(received);
    let Some(obj) = snapshot.as_object() else {
        return snapshot;
    };
    let (Some(pane_list), Some(agents)) = (
        obj.get("panes").and_then(Value::as_array),
        obj.get("agents").and_then(Value::as_array),
    ) else {
        return snapshot;
    };
    if !pane_list.iter().all(Value::is_object) {
        return snapshot;
    }

    let mut panes: HashMap<&str, &Map<String, Value>> = HashMap::with_capacity(pane_list.len());
    for pane in pane_list {
        if let Some(map) = pane.as_object()
            && let Some(pane_id) = map.get("pane_id").and_then(Value::as_str)
        {
            panes.insert(pane_id, map);
        }
    }

    for agent in agents {
        let Some(map) = named_row(agent) else {
            return snapshot;
        };
        let Some(pane_id) = map.get("pane_id").and_then(Value::as_str) else {
            return snapshot;
        };
        if !panes.contains_key(pane_id) {
            return snapshot;
        }
    }

    let mut saved = false;
    let mut refs: Vec<Value> = Vec::with_capacity(agents.len());
    for agent in agents {
        let Some(agent_map) = agent.as_object() else {
            return snapshot;
        };
        let Some(pane_id) = agent_map.get("pane_id").and_then(Value::as_str) else {
            return snapshot;
        };
        let Some(pane) = panes.get(pane_id) else {
            return snapshot;
        };

        let mut ref_map = agent_map.clone();
        let mut omit: Vec<Value> = Vec::new();
        for key in SHARED_FIELDS {
            let Some(pane_val) = pane.get(key) else {
                continue;
            };
            match agent_map.get(key) {
                None => {
                    omit.push(Value::String(key.to_owned()));
                    ref_map.remove(key);
                }
                Some(agent_val) => {
                    if agent_val == pane_val {
                        ref_map.remove(key);
                        saved = true;
                    }
                }
            }
        }
        if !omit.is_empty() {
            ref_map.insert("_omit".to_owned(), Value::Array(omit));
        }
        refs.push(Value::Object(ref_map));
    }

    if !saved {
        return snapshot;
    }

    let refs_val = Value::Array(refs);
    let refs_len = serde_json::to_string(&refs_val).map_or(usize::MAX, |s| s.len());
    let agents_len = serde_json::to_string(agents).map_or(0, |s| s.len());
    if refs_len.saturating_add(REFS_KEY_EXTRA) >= agents_len {
        return snapshot;
    }

    let mut out = obj.clone();
    out.remove("agents");
    out.insert("agent_refs".to_owned(), refs_val);
    Value::Object(out)
}

/// Expands a compact snapshot (`agent_refs`) back into a full `agents` list.
///
/// # Errors
/// Returns [`ConnectionError::CompactAgents`] if `panes`, `agent_refs`, or `_omit` are malformed.
pub fn expand_snapshot(snapshot: &Value) -> Result<Value, ConnectionError> {
    let Some(obj) = snapshot.as_object() else {
        return Ok(without_compact_markers(snapshot));
    };
    if obj.contains_key("agents") || !obj.contains_key("agent_refs") {
        return Ok(without_compact_markers(snapshot));
    }
    let Some(refs) = obj.get("agent_refs").and_then(Value::as_array) else {
        return Err(ConnectionError::CompactAgents(
            "compact snapshot without panes or agent_refs".to_owned(),
        ));
    };
    let Some(pane_list) = obj.get("panes").and_then(Value::as_array) else {
        return Err(ConnectionError::CompactAgents(
            "compact snapshot without panes or agent_refs".to_owned(),
        ));
    };
    if !pane_list.iter().all(Value::is_object) {
        return Err(ConnectionError::CompactAgents(
            "compact snapshot without panes or agent_refs".to_owned(),
        ));
    }

    let mut panes: HashMap<&str, &Map<String, Value>> = HashMap::with_capacity(pane_list.len());
    for pane in pane_list {
        if let Some(map) = pane.as_object()
            && let Some(pane_id) = map.get("pane_id").and_then(Value::as_str)
        {
            panes.insert(pane_id, map);
        }
    }

    let mut agents = Vec::with_capacity(refs.len());
    for item in refs {
        let Some(ref_map) = named_row(item) else {
            return Err(ConnectionError::CompactAgents(
                "agent_refs row names no pane of its snapshot".to_owned(),
            ));
        };
        let Some(pane_id) = ref_map.get("pane_id").and_then(Value::as_str) else {
            return Err(ConnectionError::CompactAgents(
                "agent_refs row names no pane of its snapshot".to_owned(),
            ));
        };
        let Some(pane) = panes.get(pane_id) else {
            return Err(ConnectionError::CompactAgents(
                "agent_refs row names no pane of its snapshot".to_owned(),
            ));
        };

        let mut omit_keys: Vec<&str> = Vec::new();
        if let Some(omit_val) = ref_map.get("_omit") {
            let Some(arr) = omit_val.as_array() else {
                return Err(ConnectionError::CompactAgents(
                    "_omit is not a list of field names".to_owned(),
                ));
            };
            for entry in arr {
                let Some(s) = entry.as_str() else {
                    return Err(ConnectionError::CompactAgents(
                        "_omit is not a list of field names".to_owned(),
                    ));
                };
                omit_keys.push(s);
            }
        }

        let mut expanded = Map::new();
        for key in SHARED_FIELDS {
            if let Some(pane_val) = pane.get(key)
                && !omit_keys.contains(&key)
            {
                expanded.insert(key.to_owned(), pane_val.clone());
            }
        }
        for (k, v) in ref_map {
            if k != "_omit" {
                expanded.insert(k.clone(), v.clone());
            }
        }
        agents.push(Value::Object(expanded));
    }

    let mut out = obj.clone();
    out.remove("agent_refs");
    out.insert("agents".to_owned(), Value::Array(agents));
    Ok(Value::Object(out))
}

/// Transforms a machine object for wire transmission (compact or full, never carrying foreign markers).
#[must_use]
pub fn wire_machine(machine: &Value, compact: bool) -> Value {
    let Some(obj) = machine.as_object() else {
        return machine.clone();
    };
    let Some(snapshot) = obj.get("snapshot") else {
        return machine.clone();
    };
    if snapshot.is_null() {
        return machine.clone();
    }
    let mut out = obj.clone();
    out.insert(
        "snapshot".to_owned(),
        if compact {
            compact_snapshot(snapshot)
        } else {
            without_compact_markers(snapshot)
        },
    );
    Value::Object(out)
}

/// Expands a wire machine's snapshot back into full form.
///
/// # Errors
/// Returns [`ConnectionError::CompactAgents`] if snapshot expansion fails.
pub fn expand_machine(machine: &Value) -> Result<Value, ConnectionError> {
    let Some(obj) = machine.as_object() else {
        return Ok(machine.clone());
    };
    let Some(snapshot) = obj.get("snapshot") else {
        return Ok(machine.clone());
    };
    if snapshot.is_null() {
        return Ok(machine.clone());
    }
    let mut out = obj.clone();
    out.insert("snapshot".to_owned(), expand_snapshot(snapshot)?);
    Ok(Value::Object(out))
}

/// Encodes a `MachineEvent` for wire transmission.
#[must_use]
pub fn wire_machine_event(event: &Value, compact: bool) -> Value {
    let Some(obj) = event.as_object() else {
        return event.clone();
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if kind == Some("machines")
        && let Some(machines) = obj.get("machines").and_then(Value::as_array)
    {
        let mut out = obj.clone();
        out.insert(
            "machines".to_owned(),
            Value::Array(machines.iter().map(|m| wire_machine(m, compact)).collect()),
        );
        return Value::Object(out);
    }
    if kind == Some("machine-message")
        && let Some(msg) = obj.get("message").and_then(Value::as_object)
        && msg.get("type").and_then(Value::as_str) == Some("snapshot")
        && let Some(snapshot) = msg.get("snapshot")
    {
        let mut next_msg = msg.clone();
        next_msg.insert(
            "snapshot".to_owned(),
            if compact {
                compact_snapshot(snapshot)
            } else {
                without_compact_markers(snapshot)
            },
        );
        let mut out = obj.clone();
        out.insert("message".to_owned(), Value::Object(next_msg));
        return Value::Object(out);
    }
    event.clone()
}

/// Expands a wire `MachineEvent` back into full form.
///
/// # Errors
/// Returns [`ConnectionError::CompactAgents`] if any embedded snapshot fails expansion.
pub fn expand_machine_event(event: &Value) -> Result<Value, ConnectionError> {
    let Some(obj) = event.as_object() else {
        return Ok(event.clone());
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if kind == Some("machines")
        && let Some(machines) = obj.get("machines").and_then(Value::as_array)
    {
        let mut expanded = Vec::with_capacity(machines.len());
        for m in machines {
            expanded.push(expand_machine(m)?);
        }
        let mut out = obj.clone();
        out.insert("machines".to_owned(), Value::Array(expanded));
        return Ok(Value::Object(out));
    }
    if kind == Some("machine-message")
        && let Some(msg) = obj.get("message").and_then(Value::as_object)
        && msg.get("type").and_then(Value::as_str) == Some("snapshot")
        && let Some(snapshot) = msg.get("snapshot")
    {
        let mut next_msg = msg.clone();
        next_msg.insert("snapshot".to_owned(), expand_snapshot(snapshot)?);
        let mut out = obj.clone();
        out.insert("message".to_owned(), Value::Object(next_msg));
        return Ok(Value::Object(out));
    }
    Ok(event.clone())
}
