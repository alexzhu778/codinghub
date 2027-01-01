//! `m1b`: 1:1 port of `scripts/mail/steps/slash-probe.mjs` — `/` empty-box
//! probe (Stage 092 S3 / AT4 optional step).
//!
//! Purpose: before delivery, confirm the slash-command menu opens and can
//! be undone with backspace — the `/` is never left in the box and Esc is
//! never used (it would interrupt the current turn). Enablement comes
//! entirely from `mail.slashProbe` config ([`crate::config::EngineMailConfig`]);
//! this file holds no engine literals.
//!
//! JS exports mirrored:
//! - `probeSlashEmptyBox` → [`probe_slash_empty_box`] (sync core) /
//!   [`probe_slash_empty_box_async`]

use crate::config::EngineMailConfig;
use crate::input::herdr::KeysOutcome;
use crate::input::lib::{self, InputSpec};
use crate::steps::screen::{self, ScreenTransport};
use std::sync::Arc;

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/slash-probe.mjs";

/// Default post-paste/post-backspace settle (JS `DEFAULT_WAIT_MS`).
pub const DEFAULT_WAIT_MS: u64 = 150;

/// Member view for the probe (JS `member` subset).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SlashMember {
    /// Seat engine id.
    pub engine: String,
    /// Roster `hcTerm` when mapped.
    pub hc_term: Option<String>,
    /// Direct terminal override when roster term is absent.
    pub term: Option<String>,
}

/// Probe options (JS `opts` subset; transport stays on [`SlashDeps`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SlashProbeOpts {
    /// Engine override when the member carries none.
    pub engine: Option<String>,
    /// Terminal override (`opts.term` wins over member terminals).
    pub term: Option<String>,
    /// Sleeps after paste/backspace (`None` ⇒ 150 ms live default).
    pub wait_ms: Option<u64>,
    /// Whole mail-spec override (JS `opts.mailSpec` object).
    pub mail_spec: Option<EngineMailConfig>,
    /// Direct enable flag (test seam; loses to nothing — highest priority
    /// only when the caller explicitly sets it — see resolution order).
    pub slash_enabled: Option<bool>,
}

/// Paste outcome for the probe (JS `paste(...)` throw/success shape).
#[derive(Debug, Clone, PartialEq)]
pub struct SlashPasteOutcome {
    /// Whether the paste landed.
    pub ok: bool,
    /// Failure code (`err.code` analog; `None` ⇒ `error`).
    pub code: Option<String>,
    /// Failure message.
    pub error: Option<String>,
}

/// Screen read for the probe (JS `readScreen(term)` minimal shape).
#[derive(Debug, Clone, PartialEq)]
pub struct SlashReadOutcome {
    /// Screen text.
    pub text: String,
    /// Error code when the read failed.
    pub error: Option<String>,
}

/// Transport seam for the probe (JS `ctx`/`opts` injections).
pub trait SlashDeps: Send + Sync {
    /// Sleep for settle delays.
    fn sleep_ms(&self, ms: u64);
    /// Paste without Enter (must be the no-Enter primitive).
    fn paste_no_enter(&self, term: &str, text: &str) -> SlashPasteOutcome;
    /// Plain screen read.
    fn read_screen(&self, term: &str) -> SlashReadOutcome;
    /// Send keys (backspace only here).
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome;
}

/// Real deps over a [`ScreenTransport`]: framed no-Enter paste, plain read,
/// `hc keys` backspace.
pub struct RealSlashDeps {
    /// Screen transport.
    pub screen: Arc<dyn ScreenTransport>,
}

impl SlashDeps for RealSlashDeps {
    fn sleep_ms(&self, ms: u64) {
        self.screen.sleep_ms(ms);
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> SlashPasteOutcome {
        let o = self.screen.paste_no_enter(term, text);
        SlashPasteOutcome {
            ok: o.ok,
            code: o.reason.clone(),
            error: o.error.clone(),
        }
    }
    fn read_screen(&self, term: &str) -> SlashReadOutcome {
        let r = screen::read_plain_text(self.screen.as_ref(), term);
        SlashReadOutcome {
            text: r.text,
            error: r.error,
        }
    }
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome {
        let r = screen::send_keys_via(self.screen.as_ref(), term, keys);
        KeysOutcome {
            status: r.status,
            error: r.error,
        }
    }
}

/// Probe result (JS `{ skipped, ok, menuDetected?, restored?, reason? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct SlashProbeResult {
    /// Whether the probe was config-disabled (zero keystrokes).
    pub skipped: bool,
    /// Overall verdict.
    pub ok: bool,
    /// Slash menu was observed after pasting `/`.
    pub menu_detected: bool,
    /// Box returned to a locatable state after backspace.
    pub restored: bool,
    /// Machine reason (`disabled` / `paste_failed_*` / `menu_not_detected` / …).
    pub reason: Option<String>,
}

/// Per-line menu test (JS `menuVisible`).
pub fn menu_visible(text: &str, menu_re: &regex::Regex) -> bool {
    text.split('\n').any(|line| menu_re.is_match(line))
}

fn resolve_slash_enabled(engine: &str, opts: &SlashProbeOpts) -> bool {
    if let Some(v) = opts.slash_enabled {
        return v;
    }
    if let Some(spec) = &opts.mail_spec {
        return spec.slash_probe;
    }
    crate::config::load_engine_mail_config(engine, None)
        .map(|c| c.slash_probe)
        .unwrap_or(false)
}

/// `/` empty-box probe (JS `probeSlashEmptyBox`): disabled ⇒ zero
/// keystrokes; enabled ⇒ paste `/` (never Enter) → menu check → backspace
/// (never Esc) → restored check. `spec` is the engine input spec.
pub fn probe_slash_empty_box(
    deps: &dyn SlashDeps,
    member: &SlashMember,
    spec: &InputSpec,
    opts: &SlashProbeOpts,
) -> SlashProbeResult {
    let engine = if member.engine.is_empty() {
        opts.engine.clone().unwrap_or_default()
    } else {
        member.engine.clone()
    };
    if !resolve_slash_enabled(&engine, opts) {
        return SlashProbeResult {
            skipped: true,
            ok: true,
            menu_detected: false,
            restored: false,
            reason: Some("disabled".into()),
        };
    }
    let term = opts
        .term
        .clone()
        .or_else(|| member.hc_term.clone())
        .or_else(|| member.term.clone())
        .unwrap_or_default();
    let wait_ms = opts.wait_ms.unwrap_or(DEFAULT_WAIT_MS);
    let menu_re = lib::build_menu_regex(spec);

    let pasted = deps.paste_no_enter(&term, "/");
    if !pasted.ok {
        let code = pasted.code.as_deref().unwrap_or("error");
        return SlashProbeResult {
            skipped: false,
            ok: false,
            menu_detected: false,
            restored: false,
            reason: Some(format!("paste_failed_{code}")),
        };
    }
    deps.sleep_ms(wait_ms);
    let shown = deps.read_screen(&term);
    let menu_detected = shown.error.is_none()
        && menu_re
            .as_ref()
            .is_some_and(|re| menu_visible(&shown.text, re));

    let keys = deps.send_keys(&term, &["backspace".to_string()]);
    if let Some(err) = &keys.error {
        return SlashProbeResult {
            skipped: false,
            ok: false,
            menu_detected,
            restored: false,
            reason: Some(format!("backspace_failed_{err}")),
        };
    }
    deps.sleep_ms(wait_ms);
    let after = deps.read_screen(&term);
    if after.error.is_some() {
        return SlashProbeResult {
            skipped: false,
            ok: false,
            menu_detected,
            restored: false,
            reason: Some("reread_failed".into()),
        };
    }
    let still_menu = menu_re
        .as_ref()
        .is_some_and(|re| menu_visible(&after.text, re));
    let loc = lib::locate_input(&after.text, spec);
    let restored = !still_menu && loc.state != "ambiguous";
    let ok = menu_detected && restored;
    SlashProbeResult {
        skipped: false,
        ok,
        menu_detected,
        restored,
        reason: if ok {
            None
        } else if menu_detected {
            Some("no_restore".into())
        } else {
            Some("menu_not_detected".into())
        },
    }
}

/// Async probe (JS entry is async): blocking transport work on the pool.
pub async fn probe_slash_empty_box_async(
    deps: Arc<dyn SlashDeps>,
    member: SlashMember,
    spec: InputSpec,
    opts: SlashProbeOpts,
) -> SlashProbeResult {
    tokio::task::spawn_blocking(move || probe_slash_empty_box(&*deps, &member, &spec, &opts))
        .await
        .unwrap_or_else(|e| SlashProbeResult {
            skipped: false,
            ok: false,
            menu_detected: false,
            restored: false,
            reason: Some(format!("probe task failed: {e}")),
        })
}
