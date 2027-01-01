//! Insertion-order-preserving JSON value backed by `IndexMap` to match JS `JSON.stringify`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// A JSON value whose objects preserve key insertion order (matching ECMAScript `JSON.parse`/`JSON.stringify`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<JsonValue>),
    Object(IndexMap<String, JsonValue>),
}

impl JsonValue {
    /// Returns the object map if this value is a JSON object.
    #[must_use]
    pub fn as_object(&self) -> Option<&IndexMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    /// Returns the mutable object map if this value is a JSON object.
    pub fn as_object_mut(&mut self) -> Option<&mut IndexMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    /// Returns the string slice if this value is a JSON string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the array slice if this value is a JSON array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(arr) => Some(arr.as_slice()),
            _ => None,
        }
    }

    /// Returns the bool if this value is a JSON bool.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the `f64` representation if this value is a JSON number.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    /// Returns the `i64` representation if this value is an integer JSON number.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    /// Returns the `u64` representation if this value is a non-negative integer JSON number.
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    /// Returns the `i64` representation if this value is an exact JS safe integer.
    #[must_use]
    pub fn as_safe_int(&self) -> Option<i64> {
        match self {
            Self::Number(n) => {
                if let Some(i) = n.as_i64() {
                    const MAX_SAFE: i64 = 9_007_199_254_740_991;
                    if (-MAX_SAFE..=MAX_SAFE).contains(&i) {
                        return Some(i);
                    }
                    return None;
                }
                if let Some(u) = n.as_u64() {
                    const MAX_SAFE_U: u64 = 9_007_199_254_740_991;
                    if u <= MAX_SAFE_U {
                        return i64::try_from(u).ok();
                    }
                    return None;
                }
                if let Some(f) = n.as_f64()
                    && f.is_finite()
                    && f.fract() == 0.0
                    && f.abs() <= 9_007_199_254_740_991.0
                {
                    #[allow(clippy::cast_possible_truncation)]
                    return Some(f as i64);
                }
                None
            }
            _ => None,
        }
    }

    /// Returns true if this value is `JsonValue::Null`.
    #[must_use]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns true if this value is `JsonValue::Array`.
    #[must_use]
    pub fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    /// Returns true if this value is `JsonValue::Object`.
    #[must_use]
    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    /// Looks up a field on an object, returning `None` if not an object or missing.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|map| map.get(key))
    }

    /// Serializes to compact JSON string matching JS `JSON.stringify`.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Convenience alias for an insertion-ordered JSON object.
pub type JsonObject = IndexMap<String, JsonValue>;

/// Parses a JSON string into an insertion-order-preserving [`JsonValue`].
///
/// # Errors
/// Returns `serde_json::Error` if `s` is not valid JSON.
pub fn parse_json(s: &str) -> Result<JsonValue, serde_json::Error> {
    serde_json::from_str(s)
}

/// Serializes a [`JsonValue`] to a compact JSON string matching JS `JSON.stringify`.
#[must_use]
pub fn to_json_string(value: &JsonValue) -> String {
    value.to_json_string()
}

/// Extracts an object clone or empty map (mirrors Ovis's `record(value)`).
#[must_use]
pub fn as_record(value: Option<&JsonValue>) -> JsonObject {
    match value {
        Some(JsonValue::Object(map)) => map.clone(),
        _ => JsonObject::new(),
    }
}

/// Serializes an `IndexMap` object to a compact JSON string.
#[must_use]
pub fn object_to_json_string(map: &JsonObject) -> String {
    serde_json::to_string(map).unwrap_or_default()
}
