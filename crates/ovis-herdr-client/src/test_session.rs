//! Test-session isolation rules and canonical socket path normalization.
//!
//! Ported from `server/herdr/test-session.ts`, reusing `ovis_herdr_core_proto`.

pub use ovis_herdr_core_proto::{
    EnvMap, Platform, live_sessions_refused, same_socket, same_socket_with_cwd,
};
