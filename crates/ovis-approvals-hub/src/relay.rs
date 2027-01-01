//! Port of `server/approvals/relay.ts`.
//!
//! AES-256-GCM (`aes-gcm`) + HMAC-SHA256 (`hmac`) + OS CSPRNG (`getrandom`) sealing/unsealing
//! byte-for-byte compatible with Node.js `node:crypto`, plus relay envelope parsing,
//! CLI option parsing, and preload detection.

use std::sync::OnceLock;

use aes_gcm::aead::{AeadInPlace, KeyInit as AeadKeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::ApprovalHubError;

/// The most of a line either side sends: an event, sealed and encoded, and its envelope.
pub const LINE_MAX: usize = 2 * 1024 * 1024;

const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const SEAL_CONTEXT: &[u8] = b"ovis approvals seal";

/// Which side of the relay exchange sealed a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelaySide {
    Request,
    Answer,
}

impl RelaySide {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Answer => "answer",
        }
    }
}

/// Parsed CLI options for `ovis-server approval-hook`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayOptions {
    pub socket: String,
    pub launch_file: String,
}

/// SHA-256 hex digest of a launch key (`keyDigest` in `relay.ts`).
#[must_use]
pub fn key_digest(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    hex_encode(&digest)
}

/// Generates a 16-byte (32 hex char) random nonce (`newNonce` in `relay.ts`).
pub fn new_nonce() -> Result<String, ApprovalHubError> {
    let mut bytes = [0u8; 16];
    fill_random_bytes(&mut bytes)?;
    Ok(hex_encode(&bytes))
}

/// Returns `true` if `value` is a 32-character lowercase hex string (`isNonce` in `relay.ts`).
#[must_use]
pub fn is_nonce(value: &Value) -> bool {
    value.as_str().is_some_and(is_nonce_str)
}

/// Returns `true` if `s` is a 32-character lowercase hex string.
#[must_use]
pub fn is_nonce_str(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Maximum exact integer representable in IEEE-754 double precision (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Returns `true` if `value` is a positive safe integer PID (`isPid` in `relay.ts`).
#[must_use]
pub fn is_pid(value: &Value) -> bool {
    pid_value(value).is_some()
}

/// Extracts a positive safe integer PID from a JSON value, matching `isPid`.
#[must_use]
pub fn pid_value(value: &Value) -> Option<u64> {
    let n = value.as_number()?;
    if let Some(u) = n.as_u64() {
        return (u > 0 && u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(f) = n.as_f64() {
        if f.is_finite() && f > 0.0 && f.fract() == 0.0 && f <= MAX_SAFE_INTEGER as f64 {
            return Some(f as u64);
        }
    }
    None
}

/// Derives the 32-byte AES-256 sealing key via `HMAC-SHA256(key, "ovis approvals seal")`.
#[must_use]
pub fn sealing_key(key: &str) -> [u8; 32] {
    hmac_sha256(key.as_bytes(), SEAL_CONTEXT)
}

/// Computes the AAD binding bytes: `JSON.stringify(pid ? [side, nonce, pid] : [side, nonce])`.
#[must_use]
pub fn bound_to(side: RelaySide, nonce: &str, pid: Option<u64>) -> Vec<u8> {
    let val = match pid {
        Some(p) => serde_json::json!([side.as_str(), nonce, p]),
        None => serde_json::json!([side.as_str(), nonce]),
    };
    val.to_string().into_bytes()
}

/// Seals `text` under `key`, `side`, `nonce`, and optional `pid` with a fresh random 12-byte IV.
pub fn seal(
    key: &str,
    side: RelaySide,
    nonce: &str,
    text: &str,
    pid: Option<u64>,
) -> Result<String, ApprovalHubError> {
    let mut iv = [0u8; IV_BYTES];
    fill_random_bytes(&mut iv)?;
    Ok(seal_with_iv(key, side, nonce, text, pid, iv))
}

/// Seals `text` deterministically using the supplied 12-byte IV (`seal` in `relay.ts`).
///
/// Output format is base64(`iv[12] || ciphertext || tag[16]`), byte-for-byte identical
/// to Node.js `createCipheriv("aes-256-gcm", sealingKey(key), iv, { authTagLength: 16 })`.
#[must_use]
pub fn seal_with_iv(
    key: &str,
    side: RelaySide,
    nonce: &str,
    text: &str,
    pid: Option<u64>,
    iv: [u8; IV_BYTES],
) -> String {
    let sk = sealing_key(key);
    let aad = bound_to(side, nonce, pid);
    let (ciphertext, tag) = aes_256_gcm_encrypt(&sk, &iv, &aad, text.as_bytes());
    let mut combined = Vec::with_capacity(IV_BYTES + ciphertext.len() + TAG_BYTES);
    combined.extend_from_slice(&iv);
    combined.extend_from_slice(&ciphertext);
    combined.extend_from_slice(&tag);
    BASE64_STANDARD.encode(combined)
}

/// Unseals a JSON value (`unseal` in `relay.ts`), returning `None` for non-strings or any mismatch.
#[must_use]
pub fn unseal(
    key: &str,
    side: RelaySide,
    nonce: &str,
    sealed: &Value,
    pid: Option<u64>,
) -> Option<String> {
    let s = sealed.as_str()?;
    unseal_str(key, side, nonce, s, pid)
}

/// Unseals a base64-encoded sealed payload (`unseal` in `relay.ts`).
#[must_use]
pub fn unseal_str(
    key: &str,
    side: RelaySide,
    nonce: &str,
    sealed: &str,
    pid: Option<u64>,
) -> Option<String> {
    let bytes = decode_node_base64(sealed)?;
    if bytes.len() < IV_BYTES + TAG_BYTES {
        return None;
    }
    let mut iv = [0u8; IV_BYTES];
    iv.copy_from_slice(bytes.get(0..IV_BYTES)?);
    let ct_end = bytes.len().checked_sub(TAG_BYTES)?;
    let ciphertext = bytes.get(IV_BYTES..ct_end)?;
    let mut tag = [0u8; TAG_BYTES];
    tag.copy_from_slice(bytes.get(ct_end..)?);

    let sk = sealing_key(key);
    let aad = bound_to(side, nonce, pid);
    let plaintext = aes_256_gcm_decrypt(&sk, &iv, &aad, ciphertext, &tag)?;
    String::from_utf8(plaintext).ok()
}

/// Parses one JSON object per line, or `None` for anything else (`lineObject` in `relay.ts`).
#[must_use]
pub fn line_object(line: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(line).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Parses `--socket <address> --launch-file <path>` from argv (`relayOptions` in `relay.ts`).
#[must_use]
pub fn relay_options(argv: &[String]) -> Option<RelayOptions> {
    let find_val = |name: &str| -> Option<String> {
        let at = argv.iter().position(|a| a == name)?;
        let next = argv.get(at + 1)?;
        (!next.is_empty()).then(|| next.clone())
    };
    let socket = find_val("--socket")?;
    let launch_file = find_val("--launch-file")?;
    Some(RelayOptions {
        socket,
        launch_file,
    })
}

fn preload_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:-r|--preload|--require|--import)(?:=|$)").ok())
        .as_ref()
}

/// Returns `true` if `exec_argv` requests preloading a module (`preloaded` in `relay.ts`).
#[must_use]
pub fn preloaded(exec_argv: &[String]) -> bool {
    let Some(re) = preload_regex() else {
        return false;
    };
    exec_argv.iter().any(|arg| re.is_match(arg))
}

/// Builds a sealed request JSON line (`{ launch, nonce, pid?, sealed }\n`).
pub fn format_request_line(
    key: &str,
    nonce: &str,
    event: &str,
    pid: Option<u64>,
) -> Result<String, ApprovalHubError> {
    let sealed = seal(key, RelaySide::Request, nonce, event, pid)?;
    Ok(format_request_line_with_sealed(key, nonce, &sealed, pid))
}

/// Builds a request JSON line from an already-sealed string.
#[must_use]
pub fn format_request_line_with_sealed(
    key: &str,
    nonce: &str,
    sealed: &str,
    pid: Option<u64>,
) -> String {
    let digest = key_digest(key);
    let obj = match pid {
        Some(p) => serde_json::json!({
            "launch": digest,
            "nonce": nonce,
            "pid": p,
            "sealed": sealed,
        }),
        None => serde_json::json!({
            "launch": digest,
            "nonce": nonce,
            "sealed": sealed,
        }),
    };
    format!("{obj}\n")
}

/// Builds a sealed answer JSON line (`{ sealed }\n`).
pub fn format_answer_line(
    key: &str,
    nonce: &str,
    answer: &str,
) -> Result<String, ApprovalHubError> {
    let sealed = seal(key, RelaySide::Answer, nonce, answer, None)?;
    Ok(format!("{}\n", serde_json::json!({ "sealed": sealed })))
}

/// Hex-encodes a byte slice as lowercase hex.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Fills `buf` with cryptographically strong random bytes from the OS CSPRNG via `getrandom`.
pub fn fill_random_bytes(buf: &mut [u8]) -> Result<(), ApprovalHubError> {
    getrandom::fill(buf).map_err(|err| ApprovalHubError::Entropy(err.to_string()))
}

/// Decodes standard base64 (handling optional missing padding for Node compatibility).
fn decode_node_base64(input: &str) -> Option<Vec<u8>> {
    if let Ok(bytes) = BASE64_STANDARD.decode(input) {
        return Some(bytes);
    }
    // Reject non-base64 characters (e.g. accented characters like "é") cleanly.
    if !input
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
    {
        return None;
    }
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(input.trim_end_matches('='))
        .ok()
}

// ===========================================================================
// HMAC-SHA256 (`hmac` + `sha2`) & AES-256-GCM (`aes-gcm`)
// ===========================================================================

type HmacSha256 = Hmac<Sha256>;

/// Computes `HMAC-SHA256(key, data)`.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(key) else {
        return [0u8; 32];
    };
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Encrypts `plaintext` with AES-256-GCM (12-byte IV, 16-byte tag).
#[must_use]
pub fn aes_256_gcm_encrypt(
    key: &[u8; 32],
    iv: &[u8; IV_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; TAG_BYTES]) {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(iv);
    let mut buf = plaintext.to_vec();
    match cipher.encrypt_in_place_detached(nonce, aad, &mut buf) {
        Ok(tag) => {
            let mut tag_bytes = [0u8; TAG_BYTES];
            tag_bytes.copy_from_slice(&tag);
            (buf, tag_bytes)
        }
        Err(_) => (Vec::new(), [0u8; TAG_BYTES]),
    }
}

/// Decrypts `ciphertext` with AES-256-GCM, verifying the 16-byte tag in constant time.
#[must_use]
pub fn aes_256_gcm_decrypt(
    key: &[u8; 32],
    iv: &[u8; IV_BYTES],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; TAG_BYTES],
) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(iv);
    let mut buf = ciphertext.to_vec();
    cipher
        .decrypt_in_place_detached(nonce, aad, &mut buf, Tag::from_slice(tag))
        .ok()?;
    Some(buf)
}
