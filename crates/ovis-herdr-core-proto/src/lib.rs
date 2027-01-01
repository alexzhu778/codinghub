#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod connection;
pub mod core_socket;
pub mod errors;
pub mod js_blank;
pub mod line_reader;
pub mod pipe;
pub mod restore_screen;

pub use connection::{
    AUTOMATIC_INPUT_FEATURE, CallId, ConnectionEvent, CoreInfo, CreditMode, DEFAULT_TIMEOUT_MS,
    FRAME_AUTOMATIC_INPUT, FRAME_CLOSE, FRAME_CREDIT, FRAME_DATA, FRAME_FACTS, FRAME_FOCUS,
    FRAME_RESIZE, Frame, FrameFeedResult, FrameReader, HC_GENERATION, HEADER_BYTES,
    HELLO_TIMEOUT_MS, HcConnection, HcConnectionOptions, HcTransport, HelloInfo, LogoutWarning,
    MAX_PAYLOAD_BYTES, MockTransport, MockTransportHandle, ReentrantFrameReader, TransportRead,
    encode_credit_payload, encode_focus_payload, encode_frame, encode_frame_str,
    encode_resize_payload, logout_warning, parse_hello, parse_reason,
};
pub use core_socket::{
    CoreSocket, CoreSocketOptions, MAX_CONFIG_BYTES, UserRuntimeDir, core_socket, environment_home,
    is_user_core, live_sessions_refused, normalize_config_bom, parse_top_level_socket_toml,
    plain_session, read_configured_socket, same_socket, same_socket_with_cwd, user_home,
};
pub use errors::{AdapterError, HcError, HcReplyError};
pub use line_reader::{LineFeedResult, LineItem, LineReader};
pub use pipe::{
    PIPE_PREFIX, Platform, adapter_address, adapter_address_with_cwd, is_core_adapter_socket,
    is_named_pipe, pipe_identity, pipe_identity_with_id, posix_basename, posix_join,
    posix_normalize, win32_normalize, win32_resolve,
};
pub use restore_screen::{
    EnvMap, hc_config_path, restore_screen_supported, with_restore_screen, write_restore_screen,
};
