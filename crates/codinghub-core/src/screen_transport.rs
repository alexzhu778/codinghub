//! `ScreenTransport` adapter backed by [`CoreTerminalIo`] and optional shared `TerminalBreakerStore`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codinghub_mail::hc::{HcResult, now_ms};
use codinghub_mail::pty_lock::{PasteOpts, PasteOutcome, clean_paste_text, paste_text_no_enter_sync};
use codinghub_mail::steps::identity::TerminalBreakerStore;
use codinghub_mail::steps::screen::ScreenTransport;

use crate::lifecycle_adapters::{CoreTerminalIo, HC_SEND_TIMEOUT_MS};

pub struct CoreScreenTransport {
    io: Arc<CoreTerminalIo>,
    breaker: Option<Arc<Mutex<TerminalBreakerStore>>>,
}

impl CoreScreenTransport {
    pub fn new(io: Arc<CoreTerminalIo>, breaker: Option<Arc<Mutex<TerminalBreakerStore>>>) -> Self {
        Self { io, breaker }
    }

    fn resolve_socket_path(&self) -> PathBuf {
        for key in ["HC_SOCKET", "HERDR_CORE_SOCKET"] {
            if let Some(s) = self.io.env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
                return PathBuf::from(s);
            }
        }
        if let Some(xdg) = self.io.env.get("XDG_RUNTIME_DIR").map(|v| v.trim()).filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("herdr-core").join("default.sock");
        }
        codinghub_mail::input::herdr::default_framed_socket_path()
    }
}
impl ScreenTransport for CoreScreenTransport {
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        match self.io.run_hc(args, timeout_ms) {
            Ok((status, out, err)) => HcResult { status, out, err, error: None },
            Err(e) => HcResult { status: 1, out: String::new(), err: e.message.clone(), error: Some(e.message) },
        }
    }

    fn is_circuit_open(&self, term: &str) -> bool {
        let t = term.trim();
        let Some(store) = &self.breaker else { return false; };
        if t.is_empty() { return false; }
        let now = now_ms();
        let mut g = store.lock().unwrap_or_else(|e| e.into_inner());
        let key = g.last_addr_by_name.get(t).cloned().unwrap_or_else(|| t.to_string());
        let Some(entry) = g.entries.get_mut(&key) else { return false; };
        if entry.open_until <= 0 { return false; }
        if now >= entry.open_until {
            entry.open_until = 0; entry.half_open = true; entry.half_open_at = now; entry.alerted = false;
            return false;
        }
        true
    }

    fn sleep_ms(&self, ms: u64) { if ms > 0 { std::thread::sleep(Duration::from_millis(ms)); } }
    fn now_ms(&self) -> i64 { now_ms() }

    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        let clean = clean_paste_text(text);
        if clean.trim().is_empty() {
            return PasteOutcome { ok: false, skipped: true, reason: Some("empty".into()), error: None, bytes: 0, cols: 0, rows: 0 };
        }
        let sock = self.resolve_socket_path();
        if std::fs::metadata(&sock).is_err() && self.io.env.get("HC_BIN").is_some_and(|v| !v.trim().is_empty()) {
            let args = vec!["paste-no-enter".to_string(), term.to_string(), clean.clone()];
            return match self.io.run_hc(&args, HC_SEND_TIMEOUT_MS) {
                Ok((0, _, _)) => PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: clean.len(), cols: 120, rows: 36 },
                Ok((st, _, err)) => PasteOutcome { ok: false, skipped: false, reason: Some(format!("hc_exit_{st}")), error: Some(err), bytes: 0, cols: 0, rows: 0 },
                Err(e) => PasteOutcome { ok: false, skipped: false, reason: Some("hc_error".into()), error: Some(e.message), bytes: 0, cols: 0, rows: 0 },
            };
        }
        paste_text_no_enter_sync(term, &clean, &PasteOpts { socket_path: Some(&sock), ..Default::default() })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use codinghub_mail::steps::identity::TerminalCircuitEntry;

    #[test]
    fn core_screen_transport_custom_hc_socket_and_real_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("hc_calls.log");
        let fake_hc = dir.path().join("fake-hc.sh");
        std::fs::write(&fake_hc, format!("#!/usr/bin/env bash\necho \"HC_SOCKET=$HC_SOCKET ARGS=$*\" >> '{}'\nprintf '{{\"text\":\"ok\",\"complete\":true}}'\n", log_file.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = HashMap::new();
        env.insert("HC_BIN".into(), fake_hc.to_string_lossy().to_string());
        env.insert("HC_SOCKET".into(), "/tmp/custom-r3-hc.sock".into());
        let io = Arc::new(CoreTerminalIo::new(env));
        let breaker = Arc::new(Mutex::new(TerminalBreakerStore::default()));
        let transport = CoreScreenTransport::new(io, Some(Arc::clone(&breaker)));

        assert_eq!(transport.run_hc(&["read".into(), "t-1".into()], 5_000).status, 0);
        assert_eq!(transport.run_hc(&["keys".into(), "t-1".into(), "enter".into()], 5_000).status, 0);
        assert!(transport.paste_no_enter("t-1", "draft text").ok);
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.lines().count() >= 3 && calls.lines().all(|l| l.contains("HC_SOCKET=/tmp/custom-r3-hc.sock")));
        assert!(!transport.is_circuit_open("t-1"));
        let now = codinghub_lifecycle::traits::now_ms();
        breaker.lock().unwrap().entries.insert("t-1".into(), TerminalCircuitEntry { failures: 5, last_fail_kind: None, last_reason: None, open_until: now + 60_000, alerted: false, half_open: false, half_open_at: 0, recovered_at: 0, last_updated_at: now });
        assert!(transport.is_circuit_open("t-1"));
    }

    #[test]
    fn subcli_done_mail_routes_by_roster_without_stale_term_or_session() {
        use codinghub_rpc_types::subcli::SubcliJobMeta;
        use codinghub_subcli::MailNotifier;
        let dir = tempfile::tempdir().unwrap();
        let meta = SubcliJobMeta { job: "j-rot-1".into(), subcli: "sub-1".into(), parent_name: "coder".into(), parent_term: "t-old-coder".into(), parent_native_id: "sess-old-1".into(), ..Default::default() };
        assert!(!crate::lifecycle_adapters::CoreSubcliMailNotifier::standalone().notify_subcli_done(dir.path(), &meta, "done card").unwrap().is_empty());
        let f = std::fs::read_dir(dir.path().join("work/mail/coder/queue")).unwrap().flatten().find(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap();
        assert!(v.get("targetTerm").is_none_or(serde_json::Value::is_null) && v.get("boundNativeId").is_none_or(serde_json::Value::is_null), "{v}");
    }
}
