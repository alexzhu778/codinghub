//! Port of `server/approvals/extension.ts`.
//!
//! Shared approval-extension builder, event parsers (`to_card`, `run_turn`,
//! `context_usage`, `delta_event`, `permission_decision`), injectable settings
//! file writer, relay retry state machine, and live delta stream state machine.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::js_blank::is_js_blank;
use crate::types::{
    ApprovalDecision, ApprovalRequest, ConversationDeltaEvent, DeltaKind, HookCommand, PaneContext,
    TurnEvent, TurnPhase,
};

/// Maximum UTF-8 bytes accepted in a single streamed delta chunk.
pub const DELTA_CHUNK_MAX: usize = 65_536;
/// Maximum UTF-16 code unit length of a streamed item identifier.
pub const DELTA_ITEM_ID_MAX: usize = 128;

/// Maximum UTF-16 code units per emitted stream chunk in `attachDeltaStream`.
pub const STREAM_CHUNK_UNITS: usize = 12_000;

/// Dialog option labels that correspond directly to a hub decision.
pub const ALLOW_LABEL: &str = "Allow once";
pub const DENY_LABEL: &str = "Deny";

/// Retry backoff schedule (ms) when the relay produces no answer.
pub const RELAY_RETRY_MS: [u64; 7] = [250, 500, 1_000, 2_000, 4_000, 4_000, 4_000];

/// Exact JavaScript helper block embedded into every generated extension file.
///
/// Byte-for-byte identical to `ASK` in `server/approvals/extension.ts`.
pub const ASK: &str = r##"
const RETRY_MS = [250,500,1000,2000,4000,4000,4000];

function relayOnce(event, signal) {
  return new Promise((resolve) => {
    let out = "";
    let done = false;
    const finish = (decision) => {
      if (done) return;
      done = true;
      signal.removeEventListener("abort", stop);
      resolve(decision);
    };
    const child = spawn(HOOK.command, HOOK.args, { stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
    const stop = () => child.kill();
    signal.addEventListener("abort", stop, { once: true });
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => { out += chunk; });
    child.stdin.on("error", () => {});
    // no answer at all (undefined) is a failure, and the relay is run again; {"decision":null} is the hub's own
    child.on("error", () => finish(undefined));
    child.on("close", () => {
      let answer;
      try { answer = JSON.parse(out); } catch { return finish(undefined); }
      const decision = answer?.decision;
      finish(decision === "allow" || decision === "deny" || decision === null ? decision : undefined);
    });
    child.stdin.end(JSON.stringify(event));
  });
}

const pause = (ms, signal) => new Promise((resolve) => {
  const timer = setTimeout(resolve, ms);
  signal.addEventListener("abort", () => { clearTimeout(timer); resolve(); }, { once: true });
});

async function ask(event, signal) {
  for (let attempt = 0; attempt <= RETRY_MS.length && !signal.aborted; attempt++) {
    if (attempt > 0) await pause(RETRY_MS[attempt - 1], signal);
    if (signal.aborted) break;
    const decision = await relayOnce(event, signal);
    if (decision !== undefined) return decision;
  }
  return null;
}

/** The hub's decision, or a promise that never settles where it gives none: the dialog's answer is then the only one. */
const hubDecision = (event, signal) => ask(event, signal).then((decision) => decision ?? new Promise(() => {}));

let telling = Promise.resolve();

/**
 * Tells the hub what asks nothing (a run of the agent's began or ended): one relay run, its answer not read, each after
 * the one told before it, so that the hub hears them in their order. One that fails, or takes longer than TELL_MS, is not
 * told again; nor does one keep the agent from exiting.
 */
const TELL_MS = 5000;
function tell(event) {
  telling = telling.then(() => new Promise((resolve) => {
    const child = spawn(HOOK.command, HOOK.args, { stdio: ["pipe", "ignore", "ignore"], windowsHide: true });
    const timer = setTimeout(() => child.kill(), TELL_MS);
    timer.unref?.();
    child.unref();
    const done = () => { clearTimeout(timer); resolve(); };
    child.on("error", done);
    child.on("close", done);
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify(event));
  }));
}

/**
 * The live session knows both the used tokens and the current model's window. OmO can know the window but not the
 * used tokens after compacting: tell that as unknown, not zero, so an earlier exact sample stops taking precedence.
 */
function tellContext(_event, ctx) {
  if (typeof ctx?.getContextUsage !== "function") return;
  let usage;
  try { usage = ctx.getContextUsage(); } catch { return; }
  tell({ contextUsage: usage?.tokens == null ? null : { used: usage.tokens, window: usage.contextWindow } });
}

/**
 * Registers multiple local handlers per extension event name behind a single pi.on(name, ...) call,
 * isolating each handler's exceptions so context/delta/approval hooks cannot break one another.
 */
function createListener(pi) {
  const byEvent = new Map();
  return (name, handler) => {
    let list = byEvent.get(name);
    if (list === undefined) {
      list = [];
      byEvent.set(name, list);
      pi.on(name, (event, ctx) => {
        for (const fn of list) {
          try { fn(event, ctx); } catch {}
        }
      });
    }
    list.push(handler);
  };
}

function hookOption(name) {
  const at = HOOK.args.indexOf(name);
  return at >= 0 && typeof HOOK.args[at + 1] === "string" && HOOK.args[at + 1] !== "" ? HOOK.args[at + 1] : null;
}

const STREAM_SOCKET = hookOption("--socket");
const STREAM_LAUNCH_FILE = hookOption("--launch-file");
const STREAM_COALESCE_MS = 25;
const STREAM_MAX_BYTES = 16_384;
const STREAM_HIGH_WATER = 65_536;
const STREAM_IDLE_MS = 15_000;
const STREAM_HEALTHY_MS = 1_000;
const STREAM_REUSED_CONFIRM_MS = 15;
const STREAM_CHUNK_UNITS = 12_000;
const STREAM_BACKOFF_MS = [250, 1000, 3000, 5000];

/**
 * Streams live assistant text/thinking deltas directly over a persistent sealed connection to the approval hub,
 * avoiding per-token process spawns. Never keeps the agent process alive on exit and drops silently on failure.
 */
function attachDeltaStream(on, isMain) {
  if (STREAM_SOCKET === null || STREAM_LAUNCH_FILE === null) return;
  let activeConn = null;
  let idleTimer = null;
  let flushTimer = null;
  let backoffIndex = 0;
  let nextConnectAt = 0;
  let msgSeq = 0;
  let activeMsg = false;
  let settlingTurn = false;
  let messageBroken = false;
  let trackReused = false;
  let lastTextIndex = null;
  let lastThinkingIndex = null;
  let pending = null;
  let lastFlushAt = 0;

  const clearIdle = () => {
    if (idleTimer !== null) { clearTimeout(idleTimer); idleTimer = null; }
  };
  const clearFlush = () => {
    if (flushTimer !== null) { clearTimeout(flushTimer); flushTimer = null; }
  };
  const noteFailure = () => {
    const wait = STREAM_BACKOFF_MS[Math.min(backoffIndex, STREAM_BACKOFF_MS.length - 1)];
    backoffIndex += 1;
    nextConnectAt = Date.now() + wait;
  };
  const loadCreds = () => {
    try {
      const key = readFileSync(STREAM_LAUNCH_FILE, "utf8");
      if (key === "") return null;
      return {
        digest: createHash("sha256").update(key).digest("hex"),
        sealKey: createHmac("sha256", key).update("ovis approvals seal").digest(),
      };
    } catch {
      return null;
    }
  };
  const closeSocket = () => {
    clearIdle();
    const conn = activeConn;
    activeConn = null;
    if (conn === null) return;
    if (conn.confirmTimer !== null) { clearTimeout(conn.confirmTimer); conn.confirmTimer = null; }
    conn.selfClosed = true;
    conn.reusedWrites = [];
    if (conn.connected && Date.now() - conn.openedAt >= STREAM_HEALTHY_MS) {
      backoffIndex = 0;
      nextConnectAt = 0;
    }
    if (!conn.sock.destroyed) conn.sock.end();
  };
  const scheduleIdle = () => {
    clearIdle();
    if (activeConn === null || activeConn.sock.destroyed) return;
    idleTimer = setTimeout(() => { idleTimer = null; closeSocket(); }, STREAM_IDLE_MS);
    idleTimer.unref?.();
  };
  const sealEnvelope = (activeCreds, payload) => {
    const nonce = randomBytes(16).toString("hex");
    const pid = Number.isSafeInteger(process.pid) && process.pid > 0 ? process.pid : undefined;
    const iv = randomBytes(12);
    const cipher = createCipheriv("aes-256-gcm", activeCreds.sealKey, iv, { authTagLength: 16 });
    cipher.setAAD(Buffer.from(JSON.stringify(pid === undefined ? ["request", nonce] : ["request", nonce, pid])));
    const body = Buffer.concat([cipher.update(JSON.stringify({ conversationDelta: payload }), "utf8"), cipher.final()]);
    const sealed = Buffer.concat([iv, body, cipher.getAuthTag()]).toString("base64");
    return JSON.stringify(pid === undefined
      ? { launch: activeCreds.digest, nonce, sealed }
      : { launch: activeCreds.digest, nonce, pid, sealed }) + "\n";
  };
  const ensureConn = (bypassBackoff = false) => {
    if (activeConn !== null && !activeConn.sock.destroyed) return { conn: activeConn, fresh: false };
    if (!bypassBackoff && Date.now() < nextConnectAt) return null;
    const loaded = loadCreds();
    if (loaded === null) { noteFailure(); return null; }
    let sock;
    try {
      sock = connect(STREAM_SOCKET);
    } catch {
      noteFailure();
      return null;
    }
    sock.unref?.();
    sock.resume();
    const conn = {
      sock,
      creds: loaded,
      openedAt: Date.now(),
      connected: false,
      selfClosed: false,
      reusedWrites: [],
      reusedOverflow: false,
      retriedReused: false,
      confirmTimer: null,
    };
    activeConn = conn;
    sock.on("connect", () => { conn.connected = true; });
    const drop = () => {
      if (activeConn !== conn) return;
      activeConn = null;
      clearIdle();
      if (conn.confirmTimer !== null) { clearTimeout(conn.confirmTimer); conn.confirmTimer = null; }
      // If an idle socket closed right as a new message started (e.g. across a server restart
      // before EOF was polled), reopen once and replay the first buffered frame(s) unless the
      // burst overflowed the replay buffer (which must not send a truncated prefix).
      if (!conn.selfClosed && !conn.reusedOverflow && conn.reusedWrites.length > 0 && !conn.retriedReused) {
        const replay = conn.reusedWrites;
        conn.reusedWrites = [];
        const reopened = ensureConn(true);
        if (reopened !== null) {
          reopened.conn.retriedReused = true;
          try {
            for (const payload of replay) reopened.conn.sock.write(sealEnvelope(reopened.conn.creds, payload));
            if (!activeMsg) scheduleIdle();
            return;
          } catch {
            reopened.conn.sock.destroy();
          }
        }
      }
      if (activeMsg) messageBroken = true;
      if (!conn.selfClosed) {
        if (!conn.connected || Date.now() - conn.openedAt < STREAM_HEALTHY_MS) noteFailure();
        else { backoffIndex = 0; nextConnectAt = 0; }
      }
    };
    sock.on("error", () => { drop(); sock.destroy(); });
    sock.on("close", drop);
    return { conn, fresh: true };
  };
  const sendPayload = (payload) => {
    clearIdle();
    const entry = ensureConn(false);
    if (entry === null) return false;
    const { conn, fresh } = entry;
    if (conn.sock.writableLength > STREAM_HIGH_WATER) {
      conn.reusedWrites = [];
      conn.sock.destroy();
      return false;
    }
    if (conn.connected && Date.now() - conn.openedAt >= STREAM_HEALTHY_MS) {
      backoffIndex = 0;
      nextConnectAt = 0;
    }
    if (!fresh && trackReused && !conn.retriedReused) {
      if (!conn.reusedOverflow && conn.reusedWrites.length < 4) {
        conn.reusedWrites.push(payload);
      } else {
        conn.reusedOverflow = true;
        conn.reusedWrites = [];
      }
      if (conn.confirmTimer === null) {
        conn.confirmTimer = setTimeout(() => {
          conn.confirmTimer = null;
          conn.reusedWrites = [];
          conn.reusedOverflow = false;
          trackReused = false;
        }, STREAM_REUSED_CONFIRM_MS);
        conn.confirmTimer.unref?.();
      }
    } else if (fresh) {
      trackReused = false;
    }
    try {
      conn.sock.write(sealEnvelope(conn.creds, payload));
      return true;
    } catch {
      conn.sock.destroy();
      return false;
    }
  };
  const flushPending = () => {
    clearFlush();
    if (pending === null) return true;
    const batch = pending;
    pending = null;
    lastFlushAt = Date.now();
    const ok = sendPayload({ kind: batch.kind, delta: batch.delta, itemId: batch.itemId });
    if (!ok) {
      messageBroken = true;
      return false;
    }
    return true;
  };
  const queuePiece = (kind, itemId, piece) => {
    if (messageBroken || piece === "") return;
    activeMsg = true;
    settlingTurn = false;
    if (pending !== null && (pending.kind !== kind || pending.itemId !== itemId)) {
      if (!flushPending()) return;
    }
    const addedBytes = Buffer.byteLength(piece);
    if (pending !== null && pending.bytes + addedBytes > STREAM_MAX_BYTES) {
      if (!flushPending()) return;
    }
    if (pending === null) pending = { kind, itemId, delta: piece, bytes: addedBytes };
    else { pending.delta += piece; pending.bytes += addedBytes; }
    const elapsed = Date.now() - lastFlushAt;
    if (pending.bytes >= STREAM_MAX_BYTES || elapsed >= STREAM_COALESCE_MS) {
      flushPending();
      return;
    }
    if (flushTimer === null) {
      flushTimer = setTimeout(() => { flushTimer = null; flushPending(); }, Math.max(1, STREAM_COALESCE_MS - elapsed));
      flushTimer.unref?.();
    }
  };
  const emitReset = (final) => {
    if (final) {
      if (!activeMsg) return;
      const ok = !messageBroken && flushPending();
      activeMsg = false;
      messageBroken = false;
      lastTextIndex = null;
      lastThinkingIndex = null;
      if (ok) {
        if (sendPayload({ reset: true, final: true })) settlingTurn = true;
        scheduleIdle();
      } else {
        pending = null;
        clearFlush();
        sendPayload({ reset: true });
        settlingTurn = false;
        scheduleIdle();
      }
      return;
    }
    pending = null;
    clearFlush();
    const hadState = activeMsg || settlingTurn;
    activeMsg = false;
    settlingTurn = false;
    messageBroken = false;
    lastTextIndex = null;
    lastThinkingIndex = null;
    if (hadState) {
      sendPayload({ reset: true });
      scheduleIdle();
    }
  };

  on("agent_start", (event, ctx) => {
    if (!isMain(event, ctx)) return;
    msgSeq += 1;
    trackReused = true;
    emitReset(false);
  });
  on("message_start", (event, ctx) => {
    if (!isMain(event, ctx) || event?.message?.role !== "assistant") return;
    if (activeMsg) emitReset(false);
    msgSeq += 1;
    activeMsg = false;
    messageBroken = false;
    trackReused = true;
    lastTextIndex = null;
    lastThinkingIndex = null;
    pending = null;
    clearFlush();
  });
  on("message_update", (event, ctx) => {
    if (!isMain(event, ctx)) return;
    const ame = event?.assistantMessageEvent;
    if (!ame || typeof ame !== "object") return;
    if (ame.type === "error") {
      emitReset(false);
      messageBroken = true;
      return;
    }
    if (ame.type !== "text_delta" && ame.type !== "thinking_delta") return;
    const delta = ame.delta;
    if (typeof delta !== "string" || delta === "") return;
    const idx = Number.isSafeInteger(ame.contentIndex) && ame.contentIndex >= 0 ? ame.contentIndex : 0;
    const kind = ame.type === "text_delta" ? "text" : "thinking";
    const itemId = "m" + msgSeq + (kind === "text" ? ":t" : ":r");
    // Separate distinct content blocks of the same kind within one assistant message so a later
    // block extends instead of replacing earlier streamed text in the live overlay.
    let text = delta;
    if (kind === "text") {
      if (lastTextIndex !== null && lastTextIndex !== idx) text = "\n\n" + text;
      lastTextIndex = idx;
    } else {
      if (lastThinkingIndex !== null && lastThinkingIndex !== idx) text = "\n\n" + text;
      lastThinkingIndex = idx;
    }
    if (text.length <= STREAM_CHUNK_UNITS) {
      queuePiece(kind, itemId, text);
      return;
    }
    let offset = 0;
    while (offset < text.length && !messageBroken) {
      let end = Math.min(text.length, offset + STREAM_CHUNK_UNITS);
      if (end < text.length) {
        const code = text.charCodeAt(end - 1);
        if (code >= 0xd800 && code <= 0xdbff) end += 1;
      }
      queuePiece(kind, itemId, text.slice(offset, end));
      offset = end;
    }
  });
  on("message_end", (event, ctx) => {
    if (!isMain(event, ctx) || event?.message?.role !== "assistant") return;
    const stop = event?.message?.stopReason;
    if (stop === "error" || stop === "aborted") emitReset(false);
    else emitReset(true);
  });
  on("agent_end", (event, ctx) => {
    if (!isMain(event, ctx)) return;
    if (event?.willRetry === true || event?.aborted === true) emitReset(false);
    else if (activeMsg) emitReset(true);
    if (event?.willRetry !== true) closeSocket();
  });
  on("agent_settled", (event, ctx) => {
    if (!isMain(event, ctx)) return;
    if (event?.aborted === true) emitReset(false);
    else if (activeMsg) emitReset(true);
    closeSocket();
  });
  for (const name of ["session_start", "session_switch", "session_branch", "session_tree", "session_compact", "session_abort"]) {
    on(name, (event, ctx) => {
      if (!isMain(event, ctx)) return;
      emitReset(false);
    });
  }
  on("session_shutdown", (event, ctx) => {
    if (!isMain(event, ctx)) return;
    emitReset(false);
    closeSocket();
  });
}
"##;

/// Errors returned while serializing or persisting an approval extension file.
#[derive(Debug, Error)]
pub enum ExtensionError {
    #[error("failed to serialize hook command: {0}")]
    SerializeHook(#[from] serde_json::Error),
    #[error("filesystem error writing extension file: {0}")]
    Io(#[from] std::io::Error),
    #[error("extension cache validation failed: {0}")]
    CacheValidation(String),
}

/// Injectable storage abstraction for persisting content-addressed extension files.
pub trait ExtensionFileStore {
    fn write_extension_file(
        &self,
        content: &str,
        dir: &Path,
        suffix: &str,
    ) -> Result<PathBuf, ExtensionError>;
}

/// Real filesystem implementation mirroring `server/claude-settings-file.ts::settingsFile`.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsExtensionFileStore;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Computes the lowercase hex SHA-256 digest of `content`.
#[must_use]
pub fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn normalize_absolute(dir: &Path) -> Result<PathBuf, ExtensionError> {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn verify_dir_unchanged(dir: &Path, expected_id: (u64, u64)) -> Result<(), ExtensionError> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() || file_identity(&meta) != expected_id {
        return Err(ExtensionError::CacheValidation(
            "Redirected extension cache directory".to_owned(),
        ));
    }
    Ok(())
}

fn ensure_cache_dir(dir: &Path) -> Result<(PathBuf, (u64, u64)), ExtensionError> {
    let absolute = normalize_absolute(dir)?;
    let mut current = PathBuf::new();
    let mut last_id = (0u64, 0u64);
    for comp in absolute.components() {
        match comp {
            Component::Prefix(p) => current.push(p.as_os_str()),
            Component::RootDir => current.push(comp.as_os_str()),
            Component::Normal(part) => {
                current.push(part);
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(ExtensionError::Io(err)),
                }
                let meta = fs::symlink_metadata(&current)?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(ExtensionError::CacheValidation(
                        "Redirected extension cache directory".to_owned(),
                    ));
                }
                last_id = file_identity(&meta);
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }
    Ok((absolute, last_id))
}

fn write_new_file(path: &Path, content: &str) -> Result<(u64, u64), ExtensionError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ExtensionError::CacheValidation(
            "Non-regular extension cache entry".to_owned(),
        ));
    }
    Ok(file_identity(&meta))
}

fn verify_regular_holds(
    path: &Path,
    expected: &str,
    expected_id: Option<(u64, u64)>,
) -> Result<bool, ExtensionError> {
    let lmeta = fs::symlink_metadata(path)?;
    if !lmeta.is_file() || lmeta.file_type().is_symlink() {
        return Err(ExtensionError::CacheValidation(
            "Redirected extension cache entry".to_owned(),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(ExtensionError::CacheValidation(
            "Non-regular extension cache entry".to_owned(),
        ));
    }
    let fid = file_identity(&fmeta);
    if fid != file_identity(&lmeta) {
        return Err(ExtensionError::CacheValidation(
            "Extension cache entry changed".to_owned(),
        ));
    }
    if let Some(want) = expected_id
        && fid != want
    {
        return Err(ExtensionError::CacheValidation(
            "Extension cache write changed".to_owned(),
        ));
    }
    let mut actual = String::new();
    std::io::Read::read_to_string(&mut file, &mut actual)?;
    Ok(actual == expected)
}

impl ExtensionFileStore for FsExtensionFileStore {
    fn write_extension_file(
        &self,
        content: &str,
        dir: &Path,
        suffix: &str,
    ) -> Result<PathBuf, ExtensionError> {
        let (resolved, dir_id) = ensure_cache_dir(dir)?;
        let file_name = format!("{}{}", sha256_hex(content), suffix);
        let path = resolved.join(file_name);

        match write_new_file(&path, content) {
            Ok(written_id) => {
                verify_dir_unchanged(&resolved, dir_id)?;
                if !verify_regular_holds(&path, content, Some(written_id))? {
                    return Err(ExtensionError::CacheValidation(
                        "Extension cache write changed".to_owned(),
                    ));
                }
                return Ok(path);
            }
            Err(ExtensionError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }

        verify_dir_unchanged(&resolved, dir_id)?;
        if verify_regular_holds(&path, content, None)? {
            return Ok(path);
        }

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            "{}.{}.{}.tmp",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("ext"),
            std::process::id(),
            seq
        );
        let temporary = resolved.join(tmp_name);
        let replace_res = (|| -> Result<(u64, u64), ExtensionError> {
            let tmp_id = write_new_file(&temporary, content)?;
            verify_dir_unchanged(&resolved, dir_id)?;
            // Refuse replacing a symlink.
            let _ = verify_regular_holds(&path, content, None)?;
            fs::rename(&temporary, &path)?;
            verify_dir_unchanged(&resolved, dir_id)?;
            Ok(tmp_id)
        })();

        match replace_res {
            Ok(tmp_id) => {
                if !verify_regular_holds(&path, content, Some(tmp_id))? {
                    return Err(ExtensionError::CacheValidation(
                        "Extension cache write changed".to_owned(),
                    ));
                }
            }
            Err(err) => {
                let _ = fs::remove_file(&temporary);
                verify_dir_unchanged(&resolved, dir_id)?;
                if !verify_regular_holds(&path, content, None)? {
                    return Err(err);
                }
            }
        }

        Ok(path)
    }
}

/// In-memory [`ExtensionFileStore`] for hermetic unit tests without touching disk.
#[derive(Debug, Default)]
pub struct MemoryExtensionFileStore {
    files: Mutex<IndexMap<PathBuf, String>>,
}

impl MemoryExtensionFileStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn get(&self, path: &Path) -> Option<String> {
        self.files
            .lock()
            .ok()
            .and_then(|guard| guard.get(path).cloned())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files.lock().map(|guard| guard.len()).unwrap_or(0)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ExtensionFileStore for MemoryExtensionFileStore {
    fn write_extension_file(
        &self,
        content: &str,
        dir: &Path,
        suffix: &str,
    ) -> Result<PathBuf, ExtensionError> {
        let path = dir.join(format!("{}{}", sha256_hex(content), suffix));
        if let Ok(mut guard) = self.files.lock() {
            guard.insert(path.clone(), content.to_owned());
        }
        Ok(path)
    }
}

/// Builds the complete JavaScript source for an approval extension.
pub fn extension_source(hook: &HookCommand, glue: &str) -> Result<String, ExtensionError> {
    let hook_json = serde_json::to_string(hook)?;
    let parts = [
        "// Ovis's approval hook for one launch of this agent (server/approvals/extension.ts). Written by Ovis, read once at start.",
        r#"import { spawn } from "node:child_process";"#,
        r#"import { createCipheriv, createHash, createHmac, randomBytes } from "node:crypto";"#,
        r#"import { readFileSync } from "node:fs";"#,
        r#"import { connect } from "node:net";"#,
        &format!("const HOOK = {hook_json};"),
        ASK,
        glue,
    ];
    Ok(parts.join("\n"))
}

/// Returns `["-e", "<file>", ...args]` after writing the extension file via `store`.
pub fn extension_args_with_store(
    args: Option<&[String]>,
    hook: &HookCommand,
    dir: &Path,
    glue: &str,
    store: &dyn ExtensionFileStore,
) -> Result<Vec<String>, ExtensionError> {
    let source = extension_source(hook, glue)?;
    let file_path = store.write_extension_file(&source, dir, ".js")?;
    let mut out = Vec::with_capacity(2 + args.map_or(0, <[String]>::len));
    out.push("-e".to_owned());
    out.push(file_path.to_string_lossy().into_owned());
    if let Some(extra) = args {
        out.extend(extra.iter().cloned());
    }
    Ok(out)
}

/// Returns `["-e", "<file>", ...args]` using the default filesystem store.
pub fn extension_args(
    args: Option<&[String]>,
    hook: &HookCommand,
    dir: &Path,
    glue: &str,
) -> Result<Vec<String>, ExtensionError> {
    extension_args_with_store(args, hook, dir, glue, &FsExtensionFileStore)
}

/// A shell command's request, as the extension sends it, or `None` for anything else.
#[must_use]
pub fn to_card(event: &Value) -> Option<ApprovalRequest> {
    let map = event.as_object()?;
    if map.get("tool")?.as_str()? != "bash" {
        return None;
    }
    let command = map.get("command")?.as_str()?;
    if is_js_blank(command) {
        return None;
    }
    let description = map
        .get("description")
        .and_then(Value::as_str)
        .filter(|desc| !is_js_blank(desc))
        .map(str::to_owned);
    Some(ApprovalRequest {
        command: command.to_owned(),
        description,
    })
}

/// A run of the agent's an extension told began or ended (`tell({ run })`), or `None`.
#[must_use]
pub fn run_turn(event: &Value) -> Option<TurnEvent> {
    let run = event.as_object()?.get("run")?.as_str()?;
    let turn = match run {
        "began" => TurnPhase::Began,
        "ended" => TurnPhase::Ended,
        _ => return None,
    };
    Some(TurnEvent { turn, prompt: None })
}

/// Result of parsing a `contextUsage` event (`PaneContext | null | undefined` in TS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum ContextUsageResult {
    /// Not a context event (TypeScript `undefined`).
    NotContextEvent,
    /// Agent explicitly reported it cannot measure context yet (TypeScript `null`).
    Unknown,
    /// Measured context usage `{ used, window }`.
    Measured(PaneContext),
}

/// Parses `{ contextUsage }` matching `extension.ts::contextUsage`.
#[must_use]
pub fn context_usage(event: &Value) -> ContextUsageResult {
    let Some(map) = event.as_object() else {
        return ContextUsageResult::NotContextEvent;
    };
    let Some(usage) = map.get("contextUsage") else {
        return ContextUsageResult::NotContextEvent;
    };
    if usage.is_null() {
        return ContextUsageResult::Unknown;
    }
    let Some(usage_obj) = usage.as_object() else {
        return ContextUsageResult::NotContextEvent;
    };
    let Some(used_val) = usage_obj.get("used").and_then(Value::as_f64) else {
        return ContextUsageResult::NotContextEvent;
    };
    let Some(window_val) = usage_obj.get("window").and_then(Value::as_f64) else {
        return ContextUsageResult::NotContextEvent;
    };
    if !used_val.is_finite() || used_val < 0.0 || !window_val.is_finite() || window_val <= 0.0 {
        return ContextUsageResult::NotContextEvent;
    }
    let used = if used_val == 0.0 { 0.0 } else { used_val };
    ContextUsageResult::Measured(PaneContext {
        used,
        window: Some(window_val),
    })
}

/// Parses `{ conversationDelta }` matching `extension.ts::deltaEvent`.
#[must_use]
pub fn delta_event(event: &Value) -> Option<ConversationDeltaEvent> {
    let map = event.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let payload = map.get("conversationDelta")?.as_object()?;

    if let Some(reset_val) = payload.get("reset") {
        if reset_val != &Value::Bool(true) {
            return None;
        }
        let kind = match payload.get("kind") {
            None => None,
            Some(v) => match v.as_str() {
                Some("text") => Some(DeltaKind::Text),
                Some("thinking") => Some(DeltaKind::Thinking),
                _ => return None,
            },
        };
        let is_final = match payload.get("final") {
            None => None,
            Some(Value::Bool(true)) => Some(true),
            Some(Value::Bool(false)) => None,
            Some(_) => return None,
        };
        return Some(ConversationDeltaEvent::Reset {
            reset: true,
            kind,
            is_final,
        });
    }

    let kind = match payload.get("kind")?.as_str()? {
        "text" => DeltaKind::Text,
        "thinking" => DeltaKind::Thinking,
        _ => return None,
    };
    let delta = payload.get("delta")?.as_str()?;
    if delta.is_empty() || delta.len() > DELTA_CHUNK_MAX {
        return None;
    }
    let item_id = match payload.get("itemId") {
        None => None,
        Some(v) => {
            let s = v.as_str()?;
            if s.is_empty() || s.encode_utf16().count() > DELTA_ITEM_ID_MAX {
                return None;
            }
            Some(s.to_owned())
        }
    };
    Some(ConversationDeltaEvent::Delta {
        kind,
        delta: delta.to_owned(),
        item_id,
    })
}

/// Maps a dialog option label to a hub decision (`Allow once` / `Deny`).
#[must_use]
pub fn permission_decision(label: &str) -> Option<ApprovalDecision> {
    if label == ALLOW_LABEL {
        Some(ApprovalDecision::Allow)
    } else if label == DENY_LABEL {
        Some(ApprovalDecision::Deny)
    } else {
        None
    }
}

/// Serializes an approval decision into the JSON payload expected by the extension relay.
#[must_use]
pub fn to_answer(decision: Option<ApprovalDecision>) -> String {
    let val = match decision {
        Some(ApprovalDecision::Allow) => json!({ "decision": "allow" }),
        Some(ApprovalDecision::Deny) => json!({ "decision": "deny" }),
        None => json!({ "decision": Value::Null }),
    };
    val.to_string()
}

/// Adapter descriptor built by [`extension_approvals`], [`crate::omp::omp_approvals`],
/// and [`crate::pi::pi_approvals`].
pub type RefusesArgsFn = fn(Option<&[String]>) -> bool;

#[derive(Clone, Copy)]
pub struct ExtensionApprovalAdapter {
    pub kind: &'static str,
    pub glue: &'static str,
    supports_fn: fn(&str) -> bool,
    decision_fn: fn(&str) -> Option<ApprovalDecision>,
    refuses_fn: Option<RefusesArgsFn>,
    has_context: bool,
}

impl ExtensionApprovalAdapter {
    #[must_use]
    pub const fn new(
        kind: &'static str,
        supports_fn: fn(&str) -> bool,
        glue: &'static str,
    ) -> Self {
        Self {
            kind,
            glue,
            supports_fn,
            decision_fn: permission_decision,
            refuses_fn: None,
            has_context: false,
        }
    }

    #[must_use]
    pub const fn with_decision(
        mut self,
        decision_fn: fn(&str) -> Option<ApprovalDecision>,
    ) -> Self {
        self.decision_fn = decision_fn;
        self
    }

    #[must_use]
    pub const fn with_refuses(mut self, refuses_fn: RefusesArgsFn) -> Self {
        self.refuses_fn = Some(refuses_fn);
        self
    }

    #[must_use]
    pub const fn with_context(mut self) -> Self {
        self.has_context = true;
        self
    }

    #[must_use]
    pub fn supports(&self, version: &str) -> bool {
        (self.supports_fn)(version)
    }

    pub fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
    ) -> Result<Option<Vec<String>>, ExtensionError> {
        self.launch_args_with_store(args, hook, dir, &FsExtensionFileStore)
    }

    pub fn launch_args_with_store(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
        store: &dyn ExtensionFileStore,
    ) -> Result<Option<Vec<String>>, ExtensionError> {
        if let Some(refuses) = self.refuses_fn
            && refuses(args)
        {
            return Ok(None);
        }
        extension_args_with_store(args, hook, dir, self.glue, store).map(Some)
    }

    #[must_use]
    pub fn to_card(&self, event: &Value) -> Option<ApprovalRequest> {
        to_card(event)
    }

    #[must_use]
    pub fn delta(&self, event: &Value) -> Option<ConversationDeltaEvent> {
        delta_event(event)
    }

    #[must_use]
    pub fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        (self.decision_fn)(label)
    }

    #[must_use]
    pub fn to_answer(&self, decision: Option<ApprovalDecision>) -> String {
        to_answer(decision)
    }

    #[must_use]
    pub fn context(&self, event: &Value) -> Option<ContextUsageResult> {
        self.has_context.then(|| context_usage(event))
    }
}

/// Creates a base [`ExtensionApprovalAdapter`] matching `extension.ts::extensionApprovals`.
#[must_use]
pub const fn extension_approvals(
    kind: &'static str,
    supports: fn(&str) -> bool,
    glue: &'static str,
) -> ExtensionApprovalAdapter {
    ExtensionApprovalAdapter::new(kind, supports, glue)
}

/// Injectable relay transport for testing `ask()` retry semantics without child processes.
pub trait RelayTransport {
    /// Executes one relay attempt.
    /// - `None`: transport/parse failure (triggers retry)
    /// - `Some(None)`: hub explicitly returned `{"decision": null}` (stops retrying)
    /// - `Some(Some(d))`: hub returned `"allow"` or `"deny"`
    fn relay_once(&mut self, event: &Value) -> Option<Option<ApprovalDecision>>;

    /// Records a retry backoff wait (in ms). Returns `false` if aborted during pause.
    fn pause(&mut self, _ms: u64) -> bool {
        true
    }

    /// Returns `true` if the abort signal is active.
    fn is_aborted(&self) -> bool {
        false
    }
}

/// Parses raw relay stdout identically to `relayOnce` in `ASK`.
#[must_use]
pub fn parse_relay_stdout(stdout: &str) -> Option<Option<ApprovalDecision>> {
    let val: Value = serde_json::from_str(stdout).ok()?;
    let decision = val.as_object()?.get("decision")?;
    match decision {
        Value::String(s) if s == "allow" => Some(Some(ApprovalDecision::Allow)),
        Value::String(s) if s == "deny" => Some(Some(ApprovalDecision::Deny)),
        Value::Null => Some(None),
        _ => None,
    }
}

/// Executes the retry loop from `ASK::ask(event, signal)` against an injectable transport.
pub fn ask_with_transport<T: RelayTransport>(
    event: &Value,
    transport: &mut T,
) -> Option<ApprovalDecision> {
    for attempt in 0..=RELAY_RETRY_MS.len() {
        if transport.is_aborted() {
            break;
        }
        if attempt > 0 && !transport.pause(RELAY_RETRY_MS[attempt - 1]) {
            break;
        }
        if transport.is_aborted() {
            break;
        }
        if let Some(decision) = transport.relay_once(event) {
            return decision;
        }
    }
    None
}

/// Splits `text` into chunks of at most `max_utf16_units` UTF-16 code units without
/// ever splitting a surrogate pair (matching `attachDeltaStream` in `ASK`).
#[must_use]
pub fn split_utf16_chunks(text: &str, max_utf16_units: usize) -> Vec<String> {
    let limit = max_utf16_units.max(1);
    if text.encode_utf16().count() <= limit {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let ch_units = ch.len_utf16();
        // Match JS: if a surrogate pair starts on the last code unit (units == limit - 1),
        // JS extends `end += 1` so the full pair stays in the current chunk.
        if units >= limit {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += ch_units;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Pure-Rust state machine mirroring `attachDeltaStream` in `ASK` for hermetic testing.
#[derive(Debug, Default)]
pub struct DeltaStreamState {
    msg_seq: u64,
    active_msg: bool,
    settling_turn: bool,
    message_broken: bool,
    last_text_index: Option<i64>,
    last_thinking_index: Option<i64>,
    emitted: Vec<ConversationDeltaEvent>,
    socket_closed: bool,
}

impl DeltaStreamState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn emitted(&self) -> &[ConversationDeltaEvent] {
        &self.emitted
    }

    pub fn take_emitted(&mut self) -> Vec<ConversationDeltaEvent> {
        std::mem::take(&mut self.emitted)
    }

    #[must_use]
    pub fn is_socket_closed(&self) -> bool {
        self.socket_closed
    }

    fn emit_reset(&mut self, is_final: bool) {
        if is_final {
            if !self.active_msg {
                return;
            }
            let ok = !self.message_broken;
            self.active_msg = false;
            self.message_broken = false;
            self.last_text_index = None;
            self.last_thinking_index = None;
            if ok {
                self.emitted.push(ConversationDeltaEvent::Reset {
                    reset: true,
                    kind: None,
                    is_final: Some(true),
                });
                self.settling_turn = true;
            } else {
                self.emitted.push(ConversationDeltaEvent::Reset {
                    reset: true,
                    kind: None,
                    is_final: None,
                });
                self.settling_turn = false;
            }
            return;
        }
        let had_state = self.active_msg || self.settling_turn;
        self.active_msg = false;
        self.settling_turn = false;
        self.message_broken = false;
        self.last_text_index = None;
        self.last_thinking_index = None;
        if had_state {
            self.emitted.push(ConversationDeltaEvent::Reset {
                reset: true,
                kind: None,
                is_final: None,
            });
        }
    }

    /// Processes an extension event when `is_main` is `true`.
    pub fn handle_event(&mut self, name: &str, event: &Value, is_main: bool) {
        if !is_main {
            return;
        }
        match name {
            "agent_start" => {
                self.msg_seq += 1;
                self.socket_closed = false;
                self.emit_reset(false);
            }
            "message_start" => {
                if event
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    != Some("assistant")
                {
                    return;
                }
                if self.active_msg {
                    self.emit_reset(false);
                }
                self.msg_seq += 1;
                self.active_msg = false;
                self.message_broken = false;
                self.socket_closed = false;
                self.last_text_index = None;
                self.last_thinking_index = None;
            }
            "message_update" => {
                let Some(ame) = event
                    .get("assistantMessageEvent")
                    .and_then(Value::as_object)
                else {
                    return;
                };
                let Some(ame_type) = ame.get("type").and_then(Value::as_str) else {
                    return;
                };
                if ame_type == "error" {
                    self.emit_reset(false);
                    self.message_broken = true;
                    return;
                }
                let kind = match ame_type {
                    "text_delta" => DeltaKind::Text,
                    "thinking_delta" => DeltaKind::Thinking,
                    _ => return,
                };
                let Some(delta) = ame.get("delta").and_then(Value::as_str) else {
                    return;
                };
                if delta.is_empty() || self.message_broken {
                    return;
                }
                let idx = ame
                    .get("contentIndex")
                    .and_then(Value::as_i64)
                    .filter(|&i| i >= 0)
                    .unwrap_or(0);
                let item_id = format!(
                    "m{}{}",
                    self.msg_seq,
                    if kind == DeltaKind::Text { ":t" } else { ":r" }
                );
                let mut text = delta.to_owned();
                match kind {
                    DeltaKind::Text => {
                        if let Some(prev) = self.last_text_index
                            && prev != idx
                        {
                            text = format!("\n\n{text}");
                        }
                        self.last_text_index = Some(idx);
                    }
                    DeltaKind::Thinking => {
                        if let Some(prev) = self.last_thinking_index
                            && prev != idx
                        {
                            text = format!("\n\n{text}");
                        }
                        self.last_thinking_index = Some(idx);
                    }
                }
                for chunk in split_utf16_chunks(&text, STREAM_CHUNK_UNITS) {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.active_msg = true;
                    self.settling_turn = false;
                    self.socket_closed = false;
                    self.emitted.push(ConversationDeltaEvent::Delta {
                        kind,
                        delta: chunk,
                        item_id: Some(item_id.clone()),
                    });
                }
            }
            "message_end" => {
                if event
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    != Some("assistant")
                {
                    return;
                }
                let stop = event
                    .get("message")
                    .and_then(|m| m.get("stopReason"))
                    .and_then(Value::as_str);
                if matches!(stop, Some("error" | "aborted")) {
                    self.emit_reset(false);
                } else {
                    self.emit_reset(true);
                }
            }
            "agent_end" => {
                let will_retry = event.get("willRetry") == Some(&Value::Bool(true));
                let aborted = event.get("aborted") == Some(&Value::Bool(true));
                if will_retry || aborted {
                    self.emit_reset(false);
                } else if self.active_msg {
                    self.emit_reset(true);
                }
                if !will_retry {
                    self.socket_closed = true;
                }
            }
            "agent_settled" => {
                let aborted = event.get("aborted") == Some(&Value::Bool(true));
                if aborted {
                    self.emit_reset(false);
                } else if self.active_msg {
                    self.emit_reset(true);
                }
                self.socket_closed = true;
            }
            "session_start" | "session_switch" | "session_branch" | "session_tree"
            | "session_compact" | "session_abort" => {
                self.emit_reset(false);
            }
            "session_shutdown" => {
                self.emit_reset(false);
                self.socket_closed = true;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod carbon_007_m9_regression {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn write_extension_file_rejects_symlink_target() {
        let base = std::env::temp_dir().join(format!("ovis-ext-m9-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dir = base.join("cache");
        let outside = base.join("outside.js");
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(&outside, "outside").expect("write");
        let content = "export default 1;\n";
        let target = dir.join(format!("{}.js", sha256_hex(content)));
        std::os::unix::fs::symlink(&outside, &target).expect("symlink");
        let store = FsExtensionFileStore;
        let err = store
            .write_extension_file(content, &dir, ".js")
            .expect_err("must reject symlink target");
        assert!(matches!(err, ExtensionError::CacheValidation(_)));
        assert_eq!(fs::read_to_string(&outside).expect("read"), "outside");
        let _ = fs::remove_dir_all(&base);
    }
}
