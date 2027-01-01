//! Strongly typed error definitions for `ovis-herdr-runtime-misc`.

use ovis_herdr_adapter_core::HcError;
use ovis_herdr_adapter_events::AdapterEventsError;
use thiserror::Error;

/// Unified error type for `ovis-herdr-runtime-misc`.
#[derive(Debug, Error)]
pub enum RuntimeMiscError {
    /// Unknown `OVIS_RUNTIME` value.
    #[error(
        "OVIS_RUNTIME={value} is not a runtime Ovis knows: use herdr (the default), herdr-core or alt-runtime"
    )]
    UnknownRuntime { value: String },

    /// `NoHerdrCoreError`: no verified `herdr-core` binary was found.
    #[error("{0}")]
    NoHerdrCore(String),

    /// `NoAltRuntimeError`: `alt-runtime` is not supported yet.
    #[error("{0}")]
    NoAltRuntime(String),

    /// `herdr-core` requested on an unsupported operating system.
    #[error("OVIS_RUNTIME=herdr-core is served on Linux, macOS and Windows, not {platform}")]
    UnsupportedPlatform { platform: String },

    /// The `herdr-core` state directory is owned by another user.
    #[error("the herdr-core state directory is not owned by this user")]
    StateDirNotOwned,

    /// Remote machine was renamed or removed from `machine.list`.
    #[error("herdr-core no longer calls this machine {machine}: it was renamed or removed")]
    MachineRenamedOrRemoved { machine: String },

    /// Machine bridge subprocess failed to start or answer.
    #[error("{0}")]
    BridgeStartFailed(String),

    /// Underlying `herdr-core` RPC/connection error.
    #[error(transparent)]
    Hc(#[from] HcError),

    /// Underlying adapter events/facade error.
    #[error(transparent)]
    AdapterEvents(#[from] AdapterEventsError),

    /// Filesystem or OS I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or parsing failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Generic runtime failure (e.g., injected discovery callback error).
    #[error("{0}")]
    Other(String),
}
