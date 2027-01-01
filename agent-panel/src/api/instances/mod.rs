use super::profiles::{apply_runtime_settings_overlay_to_api_view, decrypt_row_payload};
use super::{ApiError, AppState};
use crate::herdr::{
    encode_frame, env_to_btree, read_frame, sanitize_instance_name, HerdrClient, HerdrError,
    HerdrTerminal, RunTerminalParams, KIND_CLOSE, KIND_CREDIT, KIND_DATA, KIND_FOCUS, KIND_RESIZE,
};
use crate::models::{
    AgentKind, AuthKind, DiscoveredSession, InstanceView, RestartInstanceRequest,
    ResumeSessionRequest, StoredInstanceRecord, SubcliPoolEntry, SwitchInstanceProfileRequest,
    SwitchOptionItem, SwitchOptionsResponse,
};
use crate::providers::provider_for;
use anyhow::{bail, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::Response,
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;
use tokio::io::AsyncWriteExt;

mod launch;
pub use launch::*;

mod restart;
pub use restart::*;

mod process;
pub use process::*;

mod terminal;
pub use terminal::*;

mod mail;
use mail::*;

mod config;
use config::*;

mod trash;
pub use trash::*;

mod matching;
pub use matching::*;

mod rebind;
pub(crate) use rebind::*;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod launch_seam_tests;

#[cfg(test)]
mod stage209_rebind_tests;
