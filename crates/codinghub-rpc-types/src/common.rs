//! Shared lossless-serialization building blocks.
//!
//! Sources: disk mail/ledger files under `work/mail/**` (real 1,500+ records
//! scanned for Stage 185), `core/l3/methods.mjs:86` (`optionalScalar`), and
//! `scripts/mail.mjs:861-864` (fallback trail shape).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Unknown-field bag that preserves both the values and their insertion order
/// of any JSON object keys not modelled by a strongly typed struct.
///
/// Used via `#[serde(flatten)] pub extra: ExtraFields` on record structs so
/// that unknown fields round-trip verbatim instead of being dropped.
pub type ExtraFields = IndexMap<String, serde_json::Value>;

/// Serde helpers for `Option<Option<T>>` fields that must distinguish three
/// states losslessly:
///
/// - key absent -> `None` (serialization is skipped entirely)
/// - key present with `null` -> `Some(None)` (serialization emits `null`)
/// - key present with a value -> `Some(Some(v))` (serialization emits `v`)
///
/// Usage:
/// `#[serde(default, with = "crate::common::double_option", skip_serializing_if = "Option::is_none")]`
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// Deserialize an explicit JSON value as `Option<Option<T>>`: a present
    /// `null` becomes `Some(None)`, a present value becomes `Some(Some(v))`.
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        // `Option<T>` maps null -> None and value -> Some(v); wrapping in Some
        // keeps "key was present" distinguishable from "key was absent"
        // (absent keys never reach this function; they hit `#[serde(default)]`).
        Ok(Some(Option::<T>::deserialize(deserializer)?))
    }

    /// Serialize `Option<Option<T>>`: `Some(Some(v))` emits `v`,
    /// `Some(None)` emits `null`. `None` is normally skipped by
    /// `skip_serializing_if = "Option::is_none"` and never reaches here.
    pub fn serialize<S, T>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        match value {
            Some(Some(v)) => v.serialize(serializer),
            Some(None) | None => serializer.serialize_none(),
        }
    }
}

/// The `signed` field of a mail record, which is a string in
/// `local_standard`/`cloud_reply` records but a boolean (`false`) in
/// `cloud_dispatch` records on disk (see `scripts/mail.mjs` enqueue paths).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SignedValue {
    /// Letter text carried in the `signed` string field.
    Text(String),
    /// Boolean `signed` flag used by external dispatch records.
    Bool(bool),
}

impl Default for SignedValue {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl SignedValue {
    /// Returns the inner text when this value is [`SignedValue::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            Self::Bool(_) => None,
        }
    }

    /// Returns the inner flag when this value is [`SignedValue::Bool`].
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Text(_) => None,
            Self::Bool(b) => Some(*b),
        }
    }
}

/// A timestamp that is epoch milliseconds (`number`) in local mail records
/// and an ISO-8601 string in `cloud_dispatch` records on disk
/// (`deliveredAt`/`readAt` evidence from the real mail store scan).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TimestampValue {
    /// Epoch milliseconds.
    Millis(i64),
    /// ISO-8601 timestamp string.
    Iso(String),
}

impl TimestampValue {
    /// Returns epoch milliseconds when this value is [`TimestampValue::Millis`].
    pub fn as_millis(&self) -> Option<i64> {
        match self {
            Self::Millis(ms) => Some(*ms),
            Self::Iso(_) => None,
        }
    }

    /// Returns the ISO string when this value is [`TimestampValue::Iso`].
    pub fn as_iso(&self) -> Option<&str> {
        match self {
            Self::Millis(_) => None,
            Self::Iso(s) => Some(s),
        }
    }
}

/// String-or-number scalar mirroring `optionalScalar` in
/// `core/l3/methods.mjs:86` (protocol fields that accept either a string or a
/// finite number and keep the original representation).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ScalarValue {
    /// String scalar.
    String(String),
    /// Integer scalar.
    Int(i64),
    /// Floating-point scalar.
    Float(f64),
}

impl Default for ScalarValue {
    fn default() -> Self {
        Self::String(String::new())
    }
}

impl ScalarValue {
    /// Returns the inner string when this value is [`ScalarValue::String`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            Self::Int(_) | Self::Float(_) => None,
        }
    }

    /// Returns the numeric value (`Int` widened to `f64`, or `Float`) when
    /// this value is numeric.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::String(_) => None,
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
        }
    }
}

impl From<String> for ScalarValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for ScalarValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<i64> for ScalarValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for ScalarValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

/// Generates an extensible string enum: known string variants plus
/// `Other(String)` for unknown values, with lossless `Serialize` /
/// `Deserialize` (unknown strings are preserved verbatim, never an error),
/// `as_str`, `From<String>`, `From<&str>` and `Display`.
///
/// Invocation form:
///
/// ```ignore
/// extensible_string_enum! {
///     /// Doc comment (the source citation) becomes the enum doc.
///     pub enum MailType {
///         Ask => "ask",
///         Reply => "reply",
///     }
/// }
/// ```
///
/// The first listed variant is the `Default`.
#[macro_export]
macro_rules! extensible_string_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $first:ident => $first_lit:literal
            $(, $variant:ident => $lit:literal)*
            $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        $vis enum $name {
            /// First known variant (also the `Default`).
            $first,
            $(
                /// Known variant.
                $variant,
            )*
            /// Unknown value, preserved verbatim for lossless round-trips.
            Other(String),
        }

        impl $name {
            /// Returns the wire string for this value.
            pub fn as_str(&self) -> &str {
                match self {
                    Self::$first => $first_lit,
                    $(Self::$variant => $lit,)*
                    Self::Other(s) => s.as_str(),
                }
            }

            /// Returns every known wire string, in declaration order.
            pub fn known_values() -> &'static [&'static str] {
                &[$first_lit, $($lit,)*]
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$first
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $first_lit => Self::$first,
                    $($lit => Self::$variant,)*
                    _ => Self::Other(value),
                }
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self::from(value.to_string())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: ::serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: ::serde::Deserializer<'de>,
            {
                let s = <String as ::serde::Deserialize>::deserialize(deserializer)?;
                Ok(Self::from(s))
            }
        }
    };
}

/// The macro is exported at the crate root by `#[macro_export]`; this
/// re-export also makes it reachable as `crate::common::extensible_string_enum`.
pub use crate::extensible_string_enum;
