use std::collections::HashSet;

use serde_json::Value;

use crate::error::StorePrimitivesError;

/// Maximum nesting depth permitted by `within_retention_budget` (mirrors `depth > 100`).
pub const MAX_RETENTION_DEPTH: usize = 100;

/// A node in an arbitrary object/map graph supporting cycle deduplication (mirrors JS `WeakSet`).
#[derive(Debug, Clone)]
pub enum BudgetNode {
    Primitive,
    String(String),
    Object {
        id: u64,
        entries: Vec<(BudgetNode, BudgetNode)>,
    },
}

/// Returns `true` if `value` fits within `limit` estimated memory bytes and max depth 100.
///
/// Mirrors `withinRetentionBudget(value, limit)` from `server/retention-budget.ts`:
/// - `depth > 100` => `false`
/// - `string` => `2 * utf16_len`
/// - `object` / `array` => `64` + visit every `(key, item)` from `Object.entries` at `depth + 1`
/// - primitive (`null`, `bool`, `number`) => `8`
pub fn within_retention_budget(value: &Value, limit: usize) -> bool {
    check_retention_budget(value, limit).is_ok()
}

/// Checks `value` against `limit` and returns the estimated byte count, or `BudgetExceeded`.
pub fn check_retention_budget(value: &Value, limit: usize) -> Result<usize, StorePrimitivesError> {
    let mut bytes = 0usize;
    visit_json(value, 0, limit, &mut bytes)?;
    Ok(bytes)
}

fn visit_json(
    value: &Value,
    depth: usize,
    limit: usize,
    bytes: &mut usize,
) -> Result<(), StorePrimitivesError> {
    if depth > MAX_RETENTION_DEPTH {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    match value {
        Value::String(s) => {
            *bytes = bytes.saturating_add(2usize.saturating_mul(s.encode_utf16().count()));
        }
        Value::Object(map) => {
            *bytes = bytes.saturating_add(64);
            if *bytes > limit {
                return Err(StorePrimitivesError::BudgetExceeded {
                    limit,
                    estimated: *bytes,
                });
            }
            for (key, item) in map {
                visit_str(key, depth + 1, limit, bytes)?;
                visit_json(item, depth + 1, limit, bytes)?;
            }
        }
        Value::Array(items) => {
            *bytes = bytes.saturating_add(64);
            if *bytes > limit {
                return Err(StorePrimitivesError::BudgetExceeded {
                    limit,
                    estimated: *bytes,
                });
            }
            for (idx, item) in items.iter().enumerate() {
                // JS `Object.entries(array)` yields stringified indices `"0"`, `"1"`, ...
                let idx_str = idx.to_string();
                visit_str(&idx_str, depth + 1, limit, bytes)?;
                visit_json(item, depth + 1, limit, bytes)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            *bytes = bytes.saturating_add(8);
        }
    }
    if *bytes > limit {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    Ok(())
}

fn visit_str(
    s: &str,
    depth: usize,
    limit: usize,
    bytes: &mut usize,
) -> Result<(), StorePrimitivesError> {
    if depth > MAX_RETENTION_DEPTH {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    *bytes = bytes.saturating_add(2usize.saturating_mul(s.encode_utf16().count()));
    if *bytes > limit {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    Ok(())
}

/// Checks a [`BudgetNode`] graph (supporting shared/cyclic object IDs via a seen set) against `limit`.
pub fn check_retention_budget_graph(
    root: &BudgetNode,
    limit: usize,
) -> Result<usize, StorePrimitivesError> {
    let mut bytes = 0usize;
    let mut seen = HashSet::new();
    visit_graph(root, 0, limit, &mut bytes, &mut seen)?;
    Ok(bytes)
}

fn visit_graph(
    node: &BudgetNode,
    depth: usize,
    limit: usize,
    bytes: &mut usize,
    seen: &mut HashSet<u64>,
) -> Result<(), StorePrimitivesError> {
    if depth > MAX_RETENTION_DEPTH {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    match node {
        BudgetNode::String(s) => {
            *bytes = bytes.saturating_add(2usize.saturating_mul(s.encode_utf16().count()));
        }
        BudgetNode::Object { id, entries } => {
            if !seen.insert(*id) {
                return Ok(());
            }
            *bytes = bytes.saturating_add(64);
            if *bytes > limit {
                return Err(StorePrimitivesError::BudgetExceeded {
                    limit,
                    estimated: *bytes,
                });
            }
            for (k, v) in entries {
                visit_graph(k, depth + 1, limit, bytes, seen)?;
                visit_graph(v, depth + 1, limit, bytes, seen)?;
            }
        }
        BudgetNode::Primitive => {
            *bytes = bytes.saturating_add(8);
        }
    }
    if *bytes > limit {
        return Err(StorePrimitivesError::BudgetExceeded {
            limit,
            estimated: *bytes,
        });
    }
    Ok(())
}
