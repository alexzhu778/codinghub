//! `m1e`: 1:1 port of `scripts/courier.mjs` — thin facade re-exporting all
//! mail courier symbols (standalone `--tick` CLI removed in `C1469` §二.1:
//! only the core daemon drives the courier).

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/courier.mjs";

// ---- Re-exports mirroring `scripts/courier.mjs` ----

pub use crate::constants::{
    letter_marker, notification_marker, notify_repeat_ms, retry_interval_ms, stuck_timings,
    BACKDOOR_STASH_MAX, BACKSPACE_BATCH_MAX, BACKSPACE_EXTRA, BATCH_MAX_BYTES, BATCH_MAX_LETTERS,
    CLAUDE_SOCKET_DISABLE_ENV, CLAUDE_SOCKET_ENV, CLAUDE_SOCKET_MIN_PID_ROOT,
    CLAUDE_SOCKET_TIMEOUT_MS, CLEAR_FIRST_READBACK_MS, CLEAR_READBACK_MS, CLEAR_ROUNDS_MAX,
    DELIVER_LOCK_FILENAME, DELIVER_LOCK_TTL_MS, HC_CIRCUIT_COOLDOWN_MS,
    HC_CIRCUIT_FAILURE_THRESHOLD, LOCK_RENEW_MS, MAIL_PHASE_LABEL, MAIL_STUCK_LEDGER,
    MAIL_STUCK_OSC_ID, MAIL_STUCK_PID_MIN, MAIL_UNTIL_LABEL, NOTIFY_REPEAT_ENV, NOTIFY_REPEAT_MS,
    PREVIEW_MS, RESTORE_FIRST_READBACK_MS, RESTORE_IDLE_SETTLE_MS, RESTORE_READBACK_INTERVAL_MS,
    RESTORE_READBACK_MS, RESTORE_READBACK_WINDOW_MS, RESTORE_VERIFY_WINDOW_MS, RETRY_INTERVAL_ENV,
    RETRY_INTERVAL_MS, SEND_TIMEOUT_MS, SERVER_MAIL_HC_TIMEOUT_MS,
    SERVER_MAIL_HC_WRITE_TIMEOUT_MS, STABILITY_MAX_WAIT_MS, STABLE_QUIET_MS, STASH_DELETE_AGE_MS,
    STASH_DELETE_COPIED_MS, STASH_STATE_PENDING_VERIFY, STUCK_ESCALATE_ENV, STUCK_ESCALATE_MS,
    STUCK_SENDING_MS, STUCK_UNHANDLED_ENV, STUCK_UNHANDLED_MS,
};

pub use crate::steps::identity::{
    check_gate, detect_live_pane_engine, get_terminal_circuit_state, hc_async_default,
    is_all_rotate_system_batch, is_confirmed_idle_status, is_hc_timeout, is_terminal_circuit_open,
    read_watchdog_anomaly, reset_terminal_circuit_breakers, run_hc_async, safe_get,
    safe_get_async, RotatingStateLookupFn,
};

pub use crate::steps::lock::{
    acquire_deliver_lock, has_fresh_deliver_lock, release_deliver_lock,
};

pub use crate::steps::screen::{
    clear_input, history_match_engines, make_input_deps, read_screen_pair,
};

pub use crate::steps::slash_probe::probe_slash_empty_box;

pub use crate::mail::append_mail_log;
pub use crate::steps::stash::{
    delete_stash_files, emergency_restore, letter_belongs_to_pane, list_stashes, read_stash,
    resolve_pane_address, restore_manual_clear_stash, restore_stashes, stash_draft, sweep_stashes,
    update_stash_meta,
};

pub use crate::steps::confirm::{
    advance_stuck_letters, advance_stuck_letters_with_osc, attempt_due,
    build_mail_stuck_osc_payload, compose_notify_text, default_human_watchdog_reminder,
    default_mail_stuck_reminder, finalize_mail_stuck_osc_write, mail_stuck_human_term,
    notification_window, notification_window_needs_idle, read_stuck_ledger, shell_single_quote,
};

pub use crate::steps::dispatch::{
    assemble_channel_steps, cleanup_sibling_spools, default_channel_registry,
    deliver_with_unified_lock, dispatch_payload_via_channels, engine_requires_gate_screen,
    merge_channel_params, resolve_engine_mail_channels, resolve_raw_command_fallback_channels,
    rotating_state_safe, run_unified_delivery_rounds,
};

pub use crate::flow::{
    build_courier_ctx, deliver_system_now, manual_send, probe_recipient_idle, recover_in_flight,
    reset_housekeeping_throttle, resolve_engine_retry_ms, run_courier_tick, CourierCtx,
    CourierCtxOpts, CourierTickOutcome, DeliverSystemNowOpts, DeliverSystemNowResult,
    HOUSEKEEPING_INTERVAL_MS, ManualSendResult, RecoveryOutcome, RoleTickResult,
};
