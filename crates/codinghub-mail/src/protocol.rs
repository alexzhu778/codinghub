//! `m1a`: 1:1 port of `scripts/protocol.mjs` (+ shared `pub(crate)` helpers for `m1a`).

use chrono::{DateTime, SecondsFormat, Utc};
use codinghub_rpc_types::error::CoreRpcError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1a";
/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/protocol.mjs";

pub const COORD_LOCK_STALE_MS: i64 = 15_000;
pub const COORD_LOCK_WAIT_MS: i64 = 15_000;

pub const VALID_POSITIONS: &[&str] = &["leader", "architect", "supervisor", "verifier"];
pub const VALID_VERDICTS: &[&str] = &["pass", "fail", "block"];
pub const COORD_OWNERSHIP_GUARDED_TYPES: &[&str] = &["ask", "query", "notify"];

pub const EXTERNAL_FROM_RE: &str = r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$";
pub const EXTERNAL_IDEMPOTENCY_KEY_RE: &str = r"^[A-Za-z0-9:._-]{1,128}$";
pub const EXTERNAL_RESERVED_NAMES: &[&str] = &[
    "human",
    "watchdog",
    "system",
    "rotate",
    "courier",
    "scheduler",
    "unknown",
    "leader",
    "architect",
    "supervisor",
    "verifier",
    "subcli",
];

pub const EXTERNAL_MANAGED_TERMINAL_ERROR: &str =
    "--external-from is only permitted from host-side external bridges outside managed terminals";

pub const AGENT_TYPES_USAGE: &str = "\
可用 --type 结构化指令（M 模式 agent 禁传自由正文）：
  leader:     stage_dispatch --stage NNN | stage_pass --stage NNN | stage_reject --stage NNN [--id C###]
              reply --id C### | query --id C### | verify_start --round R1|R2 | nudge (--stage NNN | --id C###)
  architect:  ask --id C### | response --id C### | notify --id C###
  supervisor: stage_done --stage NNN | ask --id C### | response --id C### | notify --id C###
  verifier:   verify_done --round R1|R2 --verdict pass|fail|block --pass N --fail N --block N
              ask --id C### | response --id C### | notify --id C###";

const EXTERNAL_FORBIDDEN_PARAMS: &[(&str, &str)] = &[
    ("type", "--type"),
    ("stage", "--stage"),
    ("id", "--id"),
    ("round", "--round"),
    ("verdict", "--verdict"),
    ("pass", "--pass"),
    ("fail", "--fail"),
    ("block", "--block"),
    ("code", "--code"),
    ("metric", "--metric"),
    ("role", "--role"),
    ("urgent", "--urgent"),
    ("sessionScoped", "--session-scoped"),
    ("boundNativeId", "--bound-native-id"),
    ("bypassRotateQueue", "--bypass-rotate-queue"),
];

// ---------- Shared crate-internal helpers (avoid touching lib.rs) ----------

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn format_iso_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn format_sv_minute(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

pub(crate) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(crate) fn unique_tmp_path(target: &Path) -> PathBuf {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = now_ms();
    dir.join(format!(".{name}.tmp-{pid}-{ts}-{seq}"))
}

pub(crate) fn atomic_write_file(
    file: &Path,
    content: &str,
    mode: Option<u32>,
) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = unique_tmp_path(file);
    let res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(m) = mode {
                opts.mode(m);
            }
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, file)?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(file, fs::Permissions::from_mode(m));
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn is_pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub(crate) fn assert_writable_root(
    root: &Path,
    caller: &str,
) -> Result<(), codinghub_rpc_types::error::CoreRpcError> {
    if root.as_os_str().is_empty() {
        return Err(codinghub_rpc_types::error::CoreRpcError::invalid_params(
            format!("{caller}: projectRoot 不能为空"),
        ));
    }
    codinghub_project::test_guard::assert_writable_root(root, caller, None).map_err(|e| {
        codinghub_rpc_types::error::CoreRpcError::new(
            codinghub_rpc_types::error::codes::TEST_GUARD_BLOCKED,
            e.message,
            3,
        )
    })
}

pub(crate) fn assert_test_write_allowed_path(
    target: &Path,
    caller: &str,
) -> Result<(), codinghub_rpc_types::error::CoreRpcError> {
    codinghub_project::test_guard::assert_test_write_allowed(target, caller, None).map_err(|e| {
        codinghub_rpc_types::error::CoreRpcError::new(
            codinghub_rpc_types::error::codes::TEST_GUARD_BLOCKED,
            e.message,
            3,
        )
    })
}

pub use codinghub_project::roster::{ParsedRoster, RosterMember};

pub(crate) fn parse_roster(root: &Path) -> Result<ParsedRoster, String> {
    codinghub_project::roster::parse_roster(root).map_err(|e| e.to_string())
}

pub(crate) fn resolve_roster_position(root: &Path, name: &str) -> Option<String> {
    if name.is_empty() || !root.join("ledger").join("roster.md").exists() {
        return None;
    }
    let roster = parse_roster(root).ok()?;
    roster
        .members
        .into_iter()
        .find(|m| m.name == name || m.role == name)
        .map(|m| m.position)
        .filter(|s| !s.is_empty())
}

pub(crate) fn render_system_prompt(code: &str, vars: &[(&str, &str)]) -> Result<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for &(k, v) in vars {
        map.insert(k.to_string(), v.to_string());
    }
    codinghub_project::system_prompts::render_system_prompt(
        code,
        &map,
        &codinghub_project::system_prompts::RenderOptions::default(),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn is_rotate_overlimit_v2_enabled(env_override: Option<&str>) -> bool {
    match env_override {
        Some(raw) => {
            let mut env = HashMap::new();
            env.insert("CODINGHUB_ROTATE_OVERLIMIT_V2".to_string(), raw.to_string());
            codinghub_project::rotate_overlimit::is_rotate_overlimit_v2_enabled_with_env(&env)
        }
        None => codinghub_project::rotate_overlimit::is_rotate_overlimit_v2_enabled(None),
    }
}

pub(crate) fn is_rotate_passable_letter(
    from: &str,
    system: bool,
    system_code: Option<&str>,
) -> bool {
    codinghub_project::rotate_overlimit::is_rotate_passable_letter_fields(from, system, system_code)
}

pub(crate) fn read_rotate_overlimit_state(
    root: &Path,
) -> codinghub_rpc_types::RotateOverlimitFile {
    codinghub_project::rotate_overlimit::read_rotate_overlimit_state(root)
}

pub(crate) fn is_seat_hold_active_for_rotate(
    root: &Path,
    role: &str,
    current_native_id: Option<&str>,
    env_override: Option<&str>,
    roster_member_exists: bool,
) -> bool {
    match env_override {
        Some(raw) => {
            let mut env = HashMap::new();
            env.insert("CODINGHUB_ROTATE_OVERLIMIT_V2".to_string(), raw.to_string());
            codinghub_project::rotate_overlimit::is_seat_hold_active_for_rotate_with_env(
                root,
                role,
                current_native_id,
                &env,
                roster_member_exists,
            )
        }
        None => codinghub_project::rotate_overlimit::is_seat_hold_active_for_rotate(
            root,
            role,
            current_native_id,
            None,
            roster_member_exists,
        ),
    }
}

pub(crate) fn clear_rotate_overlimit_seat(root: &Path, role: &str) -> bool {
    codinghub_project::rotate_overlimit::clear_rotate_overlimit_seat(root, role)
}

pub(crate) fn mark_rotate_require_delivered(
    root: &Path,
    role: &str,
    letter_id: &str,
    now: i64,
) -> bool {
    codinghub_project::rotate_overlimit::mark_rotate_require_delivered(
        root,
        role,
        letter_id,
        Some(now),
    )
    .hold_active
}

// ---------- Exported protocol.mjs functions ----------

/// Returns `(exec_file, sub_file)` for a supervisor role name.
pub fn supervisor_stage_files(role: &str) -> (String, String) {
    (
        format!("execution-{role}.md"),
        format!("submission-{role}.md"),
    )
}

/// Normalizes a 1–3 digit stage number into zero-padded `NNN` (`001`..=`999`).
pub fn normalize_stage(raw: &str) -> Option<String> {
    let re = Regex::new(r"^0*(\d{1,3})$").expect("valid regex");
    let caps = re.captures(raw.trim())?;
    let n: u32 = caps[1].parse().ok()?;
    if (1..=999).contains(&n) {
        Some(format!("{n:03}"))
    } else {
        None
    }
}

/// Normalizes a coordination ID into `C###`.
pub fn normalize_coord_id(raw: &str) -> Option<String> {
    let re = Regex::new(r"(?i)^c?0*(\d{1,4})$").expect("valid regex");
    let caps = re.captures(raw.trim())?;
    let n: u32 = caps[1].parse().ok()?;
    if n >= 1 {
        Some(format!("C{n:03}"))
    } else {
        None
    }
}

/// Normalizes verification round (`R1` | `R2`).
pub fn normalize_round(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_uppercase();
    if s == "R1" || s == "R2" {
        Some(s)
    } else {
        None
    }
}

/// Persisted coordination ID ownership claim (`.coord-claims/C###.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoordClaim {
    pub id: String,
    pub owner: Option<String>,
    pub pid: u32,
    pub created_at: i64,
}

/// Options for [`allocate_next_coord_id`].
#[derive(Debug, Clone, Default)]
pub struct AllocateCoordOpts<'a> {
    pub coordination_dir: Option<&'a Path>,
    pub stale_lock_ms: Option<i64>,
    pub lock_wait_ms: Option<i64>,
    pub owner: Option<&'a str>,
}

pub(crate) fn coord_claims_dir(coord_dir: &Path) -> PathBuf {
    coord_dir.join(".coord-claims")
}

pub(crate) fn file_mtime_ms_meta(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
pub(crate) fn file_ino_meta(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
pub(crate) fn file_ino_meta(_meta: &fs::Metadata) -> u64 {
    0
}

fn coord_lock_owner_alive(lock_path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(text.trim()) else {
        return false;
    };
    val.get("pid")
        .and_then(Value::as_i64)
        .is_some_and(is_pid_alive)
}

pub(crate) fn remove_stale_coord_lock(lock_path: &Path, stale_ms: i64) -> bool {
    let before = match fs::metadata(lock_path) {
        Ok(m) => m,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let age = now_ms() - file_mtime_ms_meta(&before);
    if age <= stale_ms {
        return false;
    }
    let alive = coord_lock_owner_alive(lock_path);
    if !alive || age > stale_ms {
        let after = match fs::metadata(lock_path) {
            Ok(m) => m,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        };
        if file_mtime_ms_meta(&after) != file_mtime_ms_meta(&before)
            || file_ino_meta(&after) != file_ino_meta(&before)
        {
            return true;
        }
        return fs::remove_file(lock_path)
            .map(|_| true)
            .unwrap_or_else(|e| e.kind() == std::io::ErrorKind::NotFound);
    }
    false
}

pub(crate) fn allocate_under_lock(
    coord_dir: &Path,
    claims_dir: &Path,
    owner: Option<&str>,
    lock_file: &mut fs::File,
) -> Result<String, String> {
    let info = serde_json::json!({
        "pid": std::process::id(),
        "createdAt": now_ms(),
    });
    lock_file
        .write_all(info.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    lock_file.sync_all().map_err(|e| e.to_string())?;

    let seq_re = Regex::new(r"(?i)^C?0*(\d+)$").expect("valid regex");
    let seq_num = fs::read_to_string(coord_dir.join(".coord-id.seq"))
        .ok()
        .and_then(|s| seq_re.captures(s.trim()).and_then(|c| c[1].parse::<u32>().ok()))
        .unwrap_or(0);
    let file_re = Regex::new(r"^C(\d+)-").expect("valid regex");
    let mut max_file = 0u32;
    if let Ok(rd) = fs::read_dir(coord_dir) {
        for e in rd.flatten() {
            if let Some(n) = e
                .file_name()
                .to_str()
                .and_then(|s| file_re.captures(s))
                .and_then(|c| c[1].parse::<u32>().ok())
            {
                max_file = max_file.max(n);
            }
        }
    }
    let claim_re = Regex::new(r"(?i)^C(\d+)\.json$").expect("valid regex");
    let mut max_claim = 0u32;
    if let Ok(rd) = fs::read_dir(claims_dir) {
        for e in rd.flatten() {
            if let Some(n) = e
                .file_name()
                .to_str()
                .and_then(|s| claim_re.captures(s))
                .and_then(|c| c[1].parse::<u32>().ok())
            {
                max_claim = max_claim.max(n);
            }
        }
    }

    let mut next = max_file.max(seq_num).max(max_claim) + 1;
    let coord_id;
    let mut attempt = 0u32;
    loop {
        if attempt >= 10_000 {
            return Err(format!(
                "协调编号分配失败：连续 {attempt} 次冲突（{}）",
                coord_dir.display()
            ));
        }
        attempt += 1;
        let candidate = format!("C{next:03}");
        let claim_path = claims_dir.join(format!("{candidate}.json"));
        let reserved_path = coord_dir.join(format!("{candidate}-.reserved"));

        let claim = CoordClaim {
            id: candidate.clone(),
            owner: owner.map(str::to_string),
            pid: std::process::id(),
            created_at: now_ms(),
        };
        let mut claim_opts = OpenOptions::new();
        claim_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            claim_opts.mode(0o644);
        }
        match claim_opts.open(&claim_path) {
            Ok(mut f) => {
                let body = serde_json::to_string(&claim).map_err(|e| e.to_string())?;
                f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                next += 1;
                continue;
            }
            Err(e) => return Err(e.to_string()),
        }
        let mut res_opts = OpenOptions::new();
        res_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            res_opts.mode(0o644);
        }
        match res_opts.open(&reserved_path) {
            Ok(f) => {
                f.sync_all().map_err(|e| e.to_string())?;
                coord_id = candidate;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&claim_path);
                next += 1;
                continue;
            }
            Err(e) => {
                let _ = fs::remove_file(&claim_path);
                return Err(e.to_string());
            }
        }
    }
    atomic_write_file(
        &coord_dir.join(".coord-id.seq"),
        &format!("{next}\n"),
        Some(0o644),
    )
    .map_err(|e| e.to_string())?;
    Ok(coord_id)
}

/// Atomically allocates the next coordination ID (`C###`) synchronously.
pub fn allocate_next_coord_id(root: &Path, opts: &AllocateCoordOpts<'_>) -> Result<String, String> {
    if root.as_os_str().is_empty() {
        return Err("allocateNextCoordId 需要项目根目录".to_string());
    }
    assert_writable_root(root, "protocol.allocateNextCoordId").map_err(|e| e.message)?;
    let owned_default = root.join("work").join("coordination");
    let coord_dir = opts.coordination_dir.unwrap_or(&owned_default);
    let stale_ms = opts.stale_lock_ms.unwrap_or(COORD_LOCK_STALE_MS);
    let wait_ms = opts.lock_wait_ms.unwrap_or(COORD_LOCK_WAIT_MS);
    let owner = opts.owner.map(str::trim).filter(|s| !s.is_empty());

    fs::create_dir_all(coord_dir).map_err(|e| e.to_string())?;
    let claims_dir = coord_claims_dir(coord_dir);
    fs::create_dir_all(&claims_dir).map_err(|e| e.to_string())?;

    let lock_path = coord_dir.join(".coord-id.lock");
    let deadline = now_ms() + wait_ms;
    let mut lock_file;
    let lock_ino: u64;
    loop {
        let mut lock_opts = OpenOptions::new();
        lock_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o644);
        }
        match lock_opts.open(&lock_path) {
            Ok(f) => {
                lock_ino = f.metadata().map(|m| file_ino_meta(&m)).unwrap_or(0);
                lock_file = f;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if remove_stale_coord_lock(&lock_path, stale_ms) {
                    continue;
                }
                if now_ms() >= deadline {
                    return Err(format!(
                        "协调编号领取超时：锁文件 {} 被占用超过 {wait_ms}ms",
                        lock_path.display()
                    ));
                }
                let jitter = 2 + (now_ms().unsigned_abs() % 9);
                thread::sleep(Duration::from_millis(jitter));
            }
            Err(e) => return Err(e.to_string()),
        }
    }

    let res = allocate_under_lock(coord_dir, &claims_dir, owner, &mut lock_file);
    drop(lock_file);
    if let Ok(meta) = fs::metadata(&lock_path)
        && file_ino_meta(&meta) == lock_ino
    {
        let _ = fs::remove_file(&lock_path);
    }
    res
}

/// Reads `.coord-claims/C###.json`.
pub fn read_coord_claim(root: &Path, coord_id: &str) -> Option<CoordClaim> {
    let cid = normalize_coord_id(coord_id)?;
    let path = coord_claims_dir(&root.join("work").join("coordination")).join(format!("{cid}.json"));
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Cross-role ownership guard for `ask`/`query`/`notify` sent from managed terminals.
pub fn assert_coord_ownership(
    root: &Path,
    coord_id: &str,
    from_role: &str,
    msg_type: &str,
    in_hc_terminal: bool,
) -> Result<(), (i32, String)> {
    if !in_hc_terminal || !COORD_OWNERSHIP_GUARDED_TYPES.contains(&msg_type) {
        return Ok(());
    }
    let Some(cid) = normalize_coord_id(coord_id) else {
        return Ok(());
    };
    let Some(claim) = read_coord_claim(root, &cid) else {
        return Ok(());
    };
    let owner = claim.owner.as_deref().map(str::trim).unwrap_or("");
    if owner.is_empty() {
        return Ok(());
    }
    let sender = from_role.trim();
    if owner != sender {
        return Err((
            2,
            format!("协调编号 {cid} 已由 {owner} 领取，禁止 {sender} 冒用或覆盖"),
        ));
    }
    Ok(())
}

/// Removes `C###-.reserved` once verified.
pub fn cleanup_coord_reservation(root: &Path, coord_id: &str) -> bool {
    let Some(cid) = normalize_coord_id(coord_id) else {
        return false;
    };
    fs::remove_file(
        root.join("work")
            .join("coordination")
            .join(format!("{cid}-.reserved")),
    )
    .is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageDirInfo {
    pub nnn: String,
    pub slug_dir: String,
    pub rel_dir: String,
}

/// Resolves `work/stages/<NNN>-*`.
pub fn resolve_stage_dir(root: &Path, stage_arg: &str) -> Result<StageDirInfo, String> {
    let Some(nnn) = normalize_stage(stage_arg) else {
        return Err(format!("非法阶段编号 \"{stage_arg}\"（期望三位数字如 008）"));
    };
    let stages_root = root.join("work").join("stages");
    if !stages_root.exists() {
        return Err("缺少阶段目录根: work/stages/".to_string());
    }
    let prefix = format!("{nnn}-");
    let mut hits = Vec::new();
    if let Ok(rd) = fs::read_dir(&stages_root) {
        for entry in rd.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(name) = entry.file_name().to_str()
                && name.starts_with(&prefix)
            {
                hits.push(name.to_string());
            }
        }
    }
    if hits.is_empty() {
        return Err(format!("未找到阶段目录 work/stages/{nnn}-*"));
    }
    if hits.len() > 1 {
        return Err(format!(
            "阶段 {nnn} 命中多个目录（{}），违反单活跃阶段契约",
            hits.join(", ")
        ));
    }
    let slug_dir = hits.remove(0);
    let rel_dir = format!("work/stages/{slug_dir}");
    Ok(StageDirInfo {
        nnn,
        slug_dir,
        rel_dir,
    })
}

/// Verifies a document exists, is non-empty, and optionally isn't an unedited template.
pub fn assert_non_empty_doc(
    root: &Path,
    rel_path: &str,
    desc: &str,
    reject_unedited_template: bool,
) -> Result<String, String> {
    let full = root.join(rel_path);
    if !full.exists() {
        return Err(format!("协议前置失败：缺少 {desc}（{rel_path}），禁止发送空指针"));
    }
    let text = fs::read_to_string(&full)
        .map_err(|e| format!("协议前置失败：读取 {rel_path} 失败：{e}"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("协议前置失败：{rel_path} 内容为空，请先落盘实质内容再通知"));
    }
    if reject_unedited_template {
        let re = Regex::new(r"^#\s*(?:T###|NNN)-<slug>").expect("valid regex");
        if re.is_match(trimmed) {
            return Err(format!(
                "协议前置失败：{rel_path} 首行仍为未替换的模板占位（# NNN-<slug> / # T###-<slug>），请改写标题为当前阶段编号与名称并填入实质内容"
            ));
        }
    }
    Ok(trimmed.to_string())
}

/// Verifies `## 验收结论` exists and is non-empty after stripping HTML comments.
pub fn assert_contract_conclusion_filled(root: &Path, rel_path: &str) -> Result<(), String> {
    let text = assert_non_empty_doc(root, rel_path, "阶段契约", true)?;
    let re = Regex::new(r"(?m)^##\s*验收结论[^\n]*\n([\s\S]*)$").expect("valid regex");
    let Some(caps) = re.captures(&text) else {
        return Err(format!(
            "协议前置失败：{rel_path} 缺少「## 验收结论」小节，请先写入验收结论再发 stage_pass"
        ));
    };
    let comment_re = Regex::new(r"<!--[\s\S]*?-->").expect("valid regex");
    let body = comment_re.replace_all(&caps[1], "").trim().to_string();
    if body.is_empty() {
        return Err(format!(
            "协议前置失败：{rel_path} 的「## 验收结论」小节为空，请先补齐验收结论与证据后再发 stage_pass"
        ));
    }
    Ok(())
}

/// Resolves the newest `work/verification/<R1|R2>-*.md` (or `<R1|R2>.md`).
pub fn resolve_verification_doc(root: &Path, round: &str) -> Result<String, String> {
    let ver_dir = root.join("work").join("verification");
    if !ver_dir.exists() {
        return Err("缺少独立验收目录 work/verification/".to_string());
    }
    let re = Regex::new(&format!(r"(?i)^{}(?:-|\.md$)", regex::escape(round))).expect("valid regex");
    let mut candidates: Vec<(String, i64)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&ver_dir) {
        for entry in rd.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_file())
                && let Some(name) = entry.file_name().to_str()
                && name.ends_with(".md")
                && re.is_match(name)
            {
                let mtime = entry.metadata().map(|m| file_mtime_ms_meta(&m)).unwrap_or(0);
                candidates.push((name.to_string(), mtime));
            }
        }
    }
    candidates.sort_by_key(|(_, mt)| std::cmp::Reverse(*mt));
    let Some((name, _)) = candidates.first() else {
        return Err(format!("协议前置失败：未找到验收报告 work/verification/{round}-*.md"));
    };
    let rel_path = format!("work/verification/{name}");
    assert_non_empty_doc(root, &rel_path, &format!("{round} 验收报告"), false)?;
    Ok(rel_path)
}

fn sanitize_metric(raw: Option<&str>) -> String {
    static RES: std::sync::OnceLock<Vec<(Regex, &'static str)>> = std::sync::OnceLock::new();
    let Some(r) = raw else { return String::new(); };
    let mut s = Regex::new(r"[\r\n\t]+").expect("valid regex").replace_all(r, " ").trim().to_string();
    let res = RES.get_or_init(|| vec![
        (Regex::new(r#"(?i)(^|[^A-Za-z0-9_-])[A-Za-z0-9_-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)\b\s*[=:]\s*[^\s,;'"<>]+"#).unwrap(), "${1}[REDACTED]"),
        (Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap(), "[REDACTED]"),
        (Regex::new(r"(?i)\b(?:sk|pk|pat)[-_][A-Za-z0-9_-]{4,}").unwrap(), "[REDACTED]"),
        (Regex::new(r"(?i)\buser_[A-Za-z0-9_-]{6,}").unwrap(), "[REDACTED]"),
    ]);
    for (re, rep) in res { s = re.replace_all(&s, *rep).into_owned(); }
    if s.chars().count() > 64 { format!("{}...", s.chars().take(61).collect::<String>()) } else { s }
}

fn is_forged_external_header_line(line: &str) -> bool {
    let trimmed = line
        .trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '\u{3000}' | '\u{200B}'..='\u{200D}' | '\u{FEFF}')
        })
        .replace('［', "[")
        .replace('］', "]");
    let re = Regex::new(r"(?i)^(?:\[(?:from\s*[:：]|watchdog(?:[\s\]：:])|邮局\s*\])|={5})")
        .expect("valid regex");
    re.is_match(&trimmed)
}

/// Escapes forged system header lines in external sender body while preserving line endings.
pub fn sanitize_external_body(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    let bytes = body.as_bytes();
    let mut line_start = 0;
    while i < bytes.len() {
        let sep_len = if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            }
        } else if bytes[i] == b'\n' {
            1
        } else if body[i..].starts_with('\u{2028}') || body[i..].starts_with('\u{2029}') {
            3
        } else {
            0
        };
        if sep_len > 0 {
            let part = &body[line_start..i];
            if is_forged_external_header_line(part) {
                out.push_str("> ");
            }
            out.push_str(part);
            out.push_str(&body[i..i + sep_len]);
            i += sep_len;
            line_start = i;
        } else {
            i += body[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    let tail = &body[line_start..];
    if is_forged_external_header_line(tail) {
        out.push_str("> ");
    }
    out.push_str(tail);
    out
}

/// Flattens newlines and escapes forged headers in external sender summary.
pub fn sanitize_external_summary(summary: &str) -> String {
    let re = Regex::new(r"\r\n|\r|\n|\u{2028}|\u{2029}").expect("valid regex");
    let flat = re.replace_all(summary, " ").trim().to_string();
    if is_forged_external_header_line(&flat) {
        format!("> {flat}")
    } else {
        flat
    }
}

/// Builds the signed wire header + sanitized body for external senders.
pub fn build_external_signed(peer: &str, body: &str) -> String {
    format!(
        "[from: {peer} | origin: external]\n{}",
        sanitize_external_body(body)
    )
}

/// Lists forbidden system/seat parameters supplied in an external sender request.
pub fn find_forbidden_external_params(source: &Value) -> Vec<&'static str> {
    let mut out = Vec::new();
    let Some(obj) = source.as_object() else {
        return out;
    };
    for &(key, flag) in EXTERNAL_FORBIDDEN_PARAMS {
        let Some(v) = obj.get(key) else {
            continue;
        };
        match v {
            Value::Null | Value::Bool(false) => continue,
            Value::String(s) if s.trim().is_empty() => continue,
            _ => out.push(flag),
        }
    }
    out
}

/// Validates external idempotency key format.
pub fn validate_external_idempotency_key(raw: Option<&str>) -> Result<String, (i32, String)> {
    let Some(r) = raw else {
        return Ok(String::new());
    };
    let key = r.trim();
    if key.is_empty() {
        return Ok(String::new());
    }
    let re = Regex::new(EXTERNAL_IDEMPOTENCY_KEY_RE).expect("valid regex");
    if !re.is_match(key) {
        return Err((
            2,
            format!("非法幂等键（invalid external idempotency key）：{key:?}"),
        ));
    }
    Ok(key.to_string())
}

/// Returns the colliding local member name/role if `peer` matches case-insensitively.
pub fn find_local_member_collision(members: &[RosterMember], peer: &str) -> Option<String> {
    let wanted = peer.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    for m in members {
        for cand in [m.name.as_str(), m.role.as_str()] {
            let t = cand.trim();
            if !t.is_empty() && t.to_ascii_lowercase() == wanted {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// Validates an external sender identity and parameters.
pub fn validate_external_sender(
    external_from: &str,
    explicit_from: Option<&str>,
    in_hc_terminal: bool,
    roster_members: &[RosterMember],
    source: &Value,
) -> Result<(String, String), (i32, String)> {
    if in_hc_terminal {
        return Err((2, EXTERNAL_MANAGED_TERMINAL_ERROR.to_string()));
    }
    let peer = external_from.trim();
    let re = Regex::new(EXTERNAL_FROM_RE).expect("valid regex");
    if peer.is_empty() || !re.is_match(peer) {
        return Err((
            2,
            format!("外部发件人名称非法（invalid external sender name）：{external_from:?}"),
        ));
    }
    let is_reserved = EXTERNAL_RESERVED_NAMES.contains(&peer.to_ascii_lowercase().as_str());
    if let Some(exp) = explicit_from
        && !exp.trim().is_empty()
        && exp != peer
    {
        return Err((
            2,
            format!("--from 与 --external-from 冲突（from/external conflict）：--from {exp} / --external-from {peer}"),
        ));
    }
    if find_local_member_collision(roster_members, peer).is_some() {
        let reserved_note = if is_reserved {
            "（外部发件人名称保留，禁止使用 / reserved external sender name）"
        } else {
            ""
        };
        return Err((
            2,
            format!(
                "external sender cannot impersonate registered local member: {peer}{reserved_note}"
            ),
        ));
    }
    if is_reserved {
        return Err((
            2,
            format!("外部发件人名称保留，禁止使用（reserved external sender name）：{peer}"),
        ));
    }
    let forbidden = find_forbidden_external_params(source);
    if !forbidden.is_empty() {
        return Err((
            2,
            format!(
                "外部发件人仅支持自由正文，禁止系统/席位专用参数（external sender may only send free text; forbidden system/seat parameters）：{}",
                forbidden.join(", ")
            ),
        ));
    }
    let idem_raw = source.get("idempotencyKey").and_then(Value::as_str);
    let idem_key = validate_external_idempotency_key(idem_raw)?;
    Ok((peer.to_string(), idem_key))
}

#[derive(Debug, Clone)]
pub struct ProtocolMessageOpts<'a> {
    pub root: &'a Path,
    pub mode: &'a str,
    pub from_role: &'a str,
    pub to_role: &'a str,
    pub from_position: Option<&'a str>,
    pub to_position: Option<&'a str>,
    pub in_hc_terminal: bool,
    pub explicit_from: Option<&'a str>,
    pub msg_type: Option<&'a str>,
    pub stage: Option<&'a str>,
    pub id: Option<&'a str>,
    pub round: Option<&'a str>,
    pub verdict: Option<&'a str>,
    pub pass_count: Option<&'a str>,
    pub fail_count: Option<&'a str>,
    pub block_count: Option<&'a str>,
    pub code: Option<&'a str>,
    pub metric: Option<&'a str>,
    pub role: Option<&'a str>,
    pub file_rel: Option<&'a str>,
    pub free_text_parts: &'a [String],
}

impl Default for ProtocolMessageOpts<'_> {
    fn default() -> Self {
        Self {
            root: Path::new(""),
            mode: "",
            from_role: "",
            to_role: "",
            from_position: None,
            to_position: None,
            in_hc_terminal: false,
            explicit_from: None,
            msg_type: None,
            stage: None,
            id: None,
            round: None,
            verdict: None,
            pass_count: None,
            fail_count: None,
            block_count: None,
            code: None,
            metric: None,
            role: None,
            file_rel: None,
            free_text_parts: &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolMessageResult {
    pub signed: String,
    pub is_watchdog: bool,
    pub is_human_free_text: bool,
    pub cc_leader_signed: Option<String>,
}

struct CoordSpec {
    senders: &'static [&'static str],
    receivers: &'static [&'static str],
    suffix: &'static str,
    desc: &'static str,
    label: &'static str,
    msg: &'static str,
}

fn coord_spec(msg_type: &str) -> Option<CoordSpec> {
    match msg_type {
        "ask" => Some(CoordSpec {
            senders: &["supervisor", "verifier", "architect"],
            receivers: &["leader"],
            suffix: "request",
            desc: "请示单",
            label: "ASK",
            msg: "请示阻塞/设计缺口",
        }),
        "reply" => Some(CoordSpec {
            senders: &["leader"],
            receivers: &["supervisor", "verifier", "architect"],
            suffix: "reply",
            desc: "答复单",
            label: "REPLY",
            msg: "请示已裁决答复",
        }),
        "query" => Some(CoordSpec {
            senders: &["leader"],
            receivers: &["supervisor", "verifier", "architect"],
            suffix: "query",
            desc: "问询单",
            label: "QUERY",
            msg: "发起主动问询/核查",
        }),
        "response" => Some(CoordSpec {
            senders: &["supervisor", "verifier", "architect"],
            receivers: &["leader"],
            suffix: "response",
            desc: "回复单",
            label: "RESPONSE",
            msg: "问询回复已落盘",
        }),
        "notify" => Some(CoordSpec {
            senders: &["supervisor", "verifier", "architect"],
            receivers: &["leader"],
            suffix: "notify",
            desc: "知会单",
            label: "NOTIFY",
            msg: "阶段进展/里程碑知会（免答复）",
        }),
        _ => None,
    }
}

/// Validates caller permissions, target documents, and synthesizes the wire-format signed message.
pub fn build_protocol_message(
    opts: &ProtocolMessageOpts<'_>,
) -> Result<ProtocolMessageResult, CoreRpcError> {
    let err = |exit_code: i32, msg: String| {
        CoreRpcError::new(
            codinghub_rpc_types::error::codes::INVALID_PARAMS,
            msg,
            exit_code,
        )
    };
    let mode = if opts.mode.is_empty() { "M" } else { opts.mode };

    if opts.in_hc_terminal && matches!(opts.explicit_from, Some("watchdog") | Some("human")) {
        return Err(err(
            2,
            format!(
                "权限越界：hc 终端内代理禁止伪造 --from {}",
                opts.explicit_from.unwrap_or("")
            ),
        ));
    }
    if opts.in_hc_terminal
        && let Some(exp) = opts.explicit_from
        && !exp.is_empty()
        && !opts.from_role.is_empty()
        && exp != opts.from_role
    {
        return Err(err(
            2,
            format!(
                "权限越界：hc 终端内代理（当前职位 \"{}\"）禁止伪造 --from {exp}",
                opts.from_role
            ),
        ));
    }

    if opts.file_rel.is_some()
        && !matches!(opts.msg_type, Some("reply" | "response" | "query" | "notify"))
    {
        return Err(err(
            2,
            "--file 仅支持 --type reply / response / query / notify，不支持其他 --type".to_string(),
        ));
    }

    if opts.msg_type == Some("mail_dead") {
        let allowed =
            opts.from_role == "watchdog" || (opts.from_role == "human" && !opts.in_hc_terminal);
        if !allowed {
            return Err(err(
                2,
                format!(
                    "权限越界：--type mail_dead 仅限 watchdog 系统通道与宿主机 human 发往 leader（当前 \"{}\"）",
                    opts.from_role
                ),
            ));
        }
        if opts.to_role != "leader" {
            return Err(err(
                2,
                format!(
                    "路由越界：--type mail_dead 只能发给 leader，不能发给 \"{}\"",
                    opts.to_role
                ),
            ));
        }
        let dead_id = opts.id.unwrap_or("").trim();
        let id_re = Regex::new(r"^\d{13}-\d{6}-[A-Za-z0-9_-]+$").expect("valid regex");
        if !id_re.is_match(dead_id) {
            return Err(err(
                2,
                "--type mail_dead 必须提供合法死信 ID（--id <ts13>-<seq6>-<发件人>）".to_string(),
            ));
        }
        let reason_raw = sanitize_metric(opts.code);
        let reason = if reason_raw.is_empty() {
            "expired"
        } else {
            &reason_raw
        };
        let orig_raw = sanitize_metric(opts.metric);
        let orig_to = if orig_raw.is_empty() {
            "unknown"
        } else {
            &orig_raw
        };
        let body = render_system_prompt(
            "mail_dead",
            &[("id", dead_id), ("orig_to", orig_to), ("reason", reason)],
        )
        .map_err(|e| err(1, format!("系统提示词渲染失败：{e}")))?;
        return Ok(ProtocolMessageResult {
            signed: format!("[from: {}] {body}", opts.from_role),
            is_watchdog: true,
            is_human_free_text: false,
            cc_leader_signed: None,
        });
    }

    if opts.from_role == "watchdog" {
        if !opts.free_text_parts.is_empty() && opts.msg_type.is_none() {
            return Err(err(
                2,
                "watchdog 调用须使用 --type watchdog_inquiry | watchdog_alert | watchdog_revived"
                    .to_string(),
            ));
        }
        let target_name = opts.role.filter(|s| !s.is_empty()).unwrap_or(opts.to_role);
        match opts.msg_type {
            Some("watchdog_inquiry") => {
                let body = render_system_prompt("watchdog_inquiry", &[("seat", target_name)])
                    .map_err(|e| err(1, format!("系统提示词渲染失败：{e}")))?;
                return Ok(ProtocolMessageResult {
                    signed: format!("[from: watchdog] {body}"),
                    is_watchdog: true,
                    is_human_free_text: false,
                    cc_leader_signed: None,
                });
            }
            Some("watchdog_revived") => {
                let body = render_system_prompt("watchdog_revived", &[("seat", target_name)])
                    .map_err(|e| err(1, format!("系统提示词渲染失败：{e}")))?;
                return Ok(ProtocolMessageResult {
                    signed: format!("[from: watchdog] {body}"),
                    is_watchdog: true,
                    is_human_free_text: false,
                    cc_leader_signed: None,
                });
            }
            Some("watchdog_alert") => {
                let m = sanitize_metric(opts.metric);
                let code = opts.code.unwrap_or("");
                let (prompt_code, metric_note) = match code {
                    "broken" => ("watchdog_broken", String::new()),
                    "survivor" => ("watchdog_survivor", String::new()),
                    "down" => ("watchdog_down", String::new()),
                    "revived" => ("watchdog_alert_revived", String::new()),
                    "reconcile" => ("watchdog_reconcile", String::new()),
                    "all_paused" => ("watchdog_all_paused", String::new()),
                    "blocked" => (
                        "watchdog_blocked",
                        if m.is_empty() { String::new() } else { format!("：{m}") },
                    ),
                    "stuck" => ("watchdog_stuck", String::new()),
                    "false_idle" => (
                        "watchdog_false_idle",
                        if m.is_empty() { String::new() } else { format!("（{m}）") },
                    ),
                    "rss_high" => ("watchdog_rss_high", String::new()),
                    "rotate_warn" => ("rotate_warn", String::new()),
                    "rotate_advise" => ("rotate_advise", String::new()),
                    "rotate_require" => ("rotate_require", String::new()),
                    "rotate_required_leader" => ("rotate_required_leader", String::new()),
                    "rotate_blocked" => (
                        "rotate_blocked",
                        if m.is_empty() { String::new() } else { format!("（{m}）") },
                    ),
                    "rotate_retry" => ("rotate_retry", String::new()),
                    "seat_error" => (
                        "seat_error",
                        if m.is_empty() { String::new() } else { format!("：{m}") },
                    ),
                    "rotate_escalate" => (
                        "rotate_escalate",
                        if m.is_empty() { String::new() } else { format!("：{m}") },
                    ),
                    _ => return Err(err(2, format!("未知 watchdog_alert --code \"{code}\""))),
                };
                let body = render_system_prompt(
                    prompt_code,
                    &[
                        ("seat", target_name),
                        ("metric", &m),
                        ("metric_note", &metric_note),
                    ],
                )
                .map_err(|e| err(1, format!("系统提示词渲染失败：{e}")))?;
                let signed = if code == "all_paused" {
                    body
                } else {
                    format!("[from: watchdog] {body}")
                };
                return Ok(ProtocolMessageResult {
                    signed,
                    is_watchdog: true,
                    is_human_free_text: false,
                    cc_leader_signed: None,
                });
            }
            other => {
                return Err(err(
                    2,
                    format!("watchdog 不支持的 --type \"{}\"", other.unwrap_or("")),
                ));
            }
        }
    }

    if opts.from_role == "human" && !opts.in_hc_terminal && opts.msg_type.is_none() {
        if opts.free_text_parts.is_empty() {
            return Err(err(
                2,
                format!("缺少消息内容或 --type 参数。\n{AGENT_TYPES_USAGE}"),
            ));
        }
        let text = opts.free_text_parts.join(" ").trim().to_string();
        if text.is_empty() {
            return Err(err(2, "消息正文不能为空".to_string()));
        }
        return Ok(ProtocolMessageResult {
            signed: format!("[from: human] {text}"),
            is_watchdog: false,
            is_human_free_text: true,
            cc_leader_signed: None,
        });
    }

    if !opts.free_text_parts.is_empty() {
        let preview: String = opts.free_text_parts.join(" ").chars().take(40).collect();
        let who = if mode == "M" { "M 模式代理" } else { "结构化调用" };
        return Err(err(
            2,
            format!(
                "协议拒绝：{who}禁止传入自由正文（\"{preview}\"）——一切细则须先写入文件，再以 --type 发指针。\n{AGENT_TYPES_USAGE}"
            ),
        ));
    }
    let Some(msg_type) = opts.msg_type else {
        return Err(err(2, format!("缺少 --type 参数。\n{AGENT_TYPES_USAGE}")));
    };

    let from_pos = opts
        .from_position
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| resolve_roster_position(opts.root, opts.from_role))
        .unwrap_or_else(|| opts.from_role.to_string());
    let to_pos = opts
        .to_position
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| resolve_roster_position(opts.root, opts.to_role))
        .unwrap_or_else(|| opts.to_role.to_string());
    let allow_human_bypass = opts.from_role == "human" && !opts.in_hc_terminal;
    let is_same_position_peer = !allow_human_bypass
        && VALID_POSITIONS.contains(&from_pos.as_str())
        && from_pos == to_pos
        && opts.from_role != opts.to_role;
    if is_same_position_peer && msg_type != "notify" {
        return Err(err(2, format!("路由越界：同级席位（{} → {}，职位 {from_pos}）禁止发送 --type {msg_type}：同级只能通知（仅允许 --type notify --id C###）", opts.from_role, opts.to_role)));
    }

    let check_perm = |allowed_senders: &[&str], allowed_receivers: &[&str]| -> Result<(), String> {
        if !allow_human_bypass && !allowed_senders.contains(&from_pos.as_str()) {
            return Err(format!(
                "权限越界：发送方 \"{}\" 无权发送 --type {msg_type}（仅允许: {}）",
                opts.from_role,
                allowed_senders.join(", ")
            ));
        }
        if !allowed_receivers.contains(&to_pos.as_str()) {
            return Err(format!(
                "路由越界：--type {msg_type} 只能发给 {}，不能发给 \"{}\"",
                allowed_receivers.join("/"),
                opts.to_role
            ));
        }
        Ok(())
    };

    match msg_type {
        "stage_dispatch" => {
            check_perm(&["leader"], &["supervisor"]).map_err(|m| err(2, m))?;
            let st = resolve_stage_dir(opts.root, opts.stage.unwrap_or(""))
                .map_err(|m| err(4, m))?;
            let rel = format!("{}/contract.md", st.rel_dir);
            assert_non_empty_doc(opts.root, &rel, "阶段契约", true).map_err(|m| err(4, m))?;
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [STAGE {}] 新阶段契约已立，见 {rel}",
                    opts.from_role, st.nnn
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "stage_done" => {
            check_perm(&["supervisor"], &["leader"]).map_err(|m| err(2, m))?;
            let st = resolve_stage_dir(opts.root, opts.stage.unwrap_or(""))
                .map_err(|m| err(4, m))?;
            let (exec_file, sub_file) = supervisor_stage_files(opts.from_role);
            let mut sub_rel = format!("{}/{sub_file}", st.rel_dir);
            let mut exe_rel = format!("{}/{exec_file}", st.rel_dir);
            if opts.from_role == "supervisor"
                && !opts.root.join(&sub_rel).exists()
                && !opts.root.join(&exe_rel).exists()
                && opts.root.join(format!("{}/submission.md", st.rel_dir)).exists()
                && opts.root.join(format!("{}/execution.md", st.rel_dir)).exists()
            {
                sub_rel = format!("{}/submission.md", st.rel_dir);
                exe_rel = format!("{}/execution.md", st.rel_dir);
            }
            assert_non_empty_doc(opts.root, &sub_rel, "阶段提交", true).map_err(|m| err(4, m))?;
            assert_non_empty_doc(opts.root, &exe_rel, "阶段执行账", true)
                .map_err(|m| err(4, m))?;
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [STAGE_DONE {}] 阶段自检已提交，见 {sub_rel}",
                    opts.from_role, st.nnn
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "stage_pass" => {
            check_perm(&["leader"], &["supervisor"]).map_err(|m| err(2, m))?;
            let st = resolve_stage_dir(opts.root, opts.stage.unwrap_or(""))
                .map_err(|m| err(4, m))?;
            let rel = format!("{}/contract.md", st.rel_dir);
            assert_contract_conclusion_filled(opts.root, &rel).map_err(|m| err(4, m))?;
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [STAGE_PASS {}] 阶段验收通过并已收口，见 {rel}",
                    opts.from_role, st.nnn
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "stage_reject" => {
            check_perm(&["leader"], &["supervisor"]).map_err(|m| err(2, m))?;
            let st = resolve_stage_dir(opts.root, opts.stage.unwrap_or(""))
                .map_err(|m| err(4, m))?;
            let rel = format!("{}/contract.md", st.rel_dir);
            assert_non_empty_doc(opts.root, &rel, "阶段契约", true).map_err(|m| err(4, m))?;
            let mut ptr = rel;
            if let Some(id) = opts.id {
                let cid = normalize_coord_id(id)
                    .ok_or_else(|| err(2, format!("非法请示编号 \"{id}\"（期望 C###）")))?;
                let rep_rel = format!("work/coordination/{cid}-reply.md");
                assert_non_empty_doc(opts.root, &rep_rel, "返工说明", true)
                    .map_err(|m| err(4, m))?;
                ptr = format!("{ptr} 与 {rep_rel}");
            }
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [STAGE_REJECT {}] 未通过需返工，差项与整改要求已落盘，见 {ptr}",
                    opts.from_role, st.nnn
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "verify_start" => {
            check_perm(&["leader"], &["verifier"]).map_err(|m| err(2, m))?;
            let rnd = normalize_round(opts.round.unwrap_or(""))
                .ok_or_else(|| err(2, "--type verify_start 必须提供 --round R1 或 R2".to_string()))?;
            assert_non_empty_doc(opts.root, "ledger/tasks.md", "任务总表", false)
                .map_err(|m| err(4, m))?;
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [PROJECT_VERIFY {rnd}] 请按 ledger/tasks.md 与 work/stages/*/contract.md 启动独立验收",
                    opts.from_role
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "verify_done" => {
            check_perm(&["verifier"], &["leader"]).map_err(|m| err(2, m))?;
            let rnd = normalize_round(opts.round.unwrap_or(""))
                .ok_or_else(|| err(2, "--type verify_done 必须提供 --round R1 或 R2".to_string()))?;
            let v = opts.verdict.unwrap_or("").trim().to_ascii_lowercase();
            if !VALID_VERDICTS.contains(&v.as_str()) {
                return Err(err(2, "--verdict 必须为 pass | fail | block".to_string()));
            }
            let uint_re = Regex::new(r"^\d+$").expect("valid regex");
            for (flag, raw) in [
                ("--pass", opts.pass_count),
                ("--fail", opts.fail_count),
                ("--block", opts.block_count),
            ] {
                if !uint_re.is_match(raw.unwrap_or("")) {
                    return Err(err(2, format!("--type verify_done 必须提供非负整数 {flag}")));
                }
            }
            let pass_n = opts.pass_count.unwrap_or("0");
            let fail_n = opts.fail_count.unwrap_or("0");
            let block_n = opts.block_count.unwrap_or("0");
            if v == "pass"
                && (fail_n.parse::<u64>().unwrap_or(1) > 0 || block_n.parse::<u64>().unwrap_or(1) > 0)
            {
                return Err(err(
                    2,
                    format!(
                        "协议拒绝：--verdict pass 时 --fail 与 --block 必须均为 0（当前 fail={fail_n}, block={block_n}）"
                    ),
                ));
            }
            let ver_rel = resolve_verification_doc(opts.root, &rnd).map_err(|m| err(4, m))?;
            Ok(ProtocolMessageResult {
                signed: format!(
                    "[from: {}] [VERIFY_DONE {rnd}] verdict={v} (pass={pass_n} fail={fail_n} block={block_n})，见 {ver_rel}",
                    opts.from_role
                ),
                is_watchdog: false,
                is_human_free_text: false,
                cc_leader_signed: None,
            })
        }
        "nudge" => {
            check_perm(&["leader"], &["supervisor", "verifier"]).map_err(|m| err(2, m))?;
            if let Some(stage) = opts.stage {
                let st = resolve_stage_dir(opts.root, stage).map_err(|m| err(4, m))?;
                let rel = format!("{}/contract.md", st.rel_dir);
                assert_non_empty_doc(opts.root, &rel, "阶段契约", true).map_err(|m| err(4, m))?;
                return Ok(ProtocolMessageResult {
                    signed: format!(
                        "[from: {}] [RESUME] 请核对 {rel} 并继续推进当前阶段",
                        opts.from_role
                    ),
                    is_watchdog: false,
                    is_human_free_text: false,
                    cc_leader_signed: None,
                });
            }
            if let Some(id) = opts.id {
                let cid = normalize_coord_id(id)
                    .ok_or_else(|| err(2, format!("非法协调编号 \"{id}\"")))?;
                let q_rel = format!("work/coordination/{cid}-query.md");
                let r_rel = format!("work/coordination/{cid}-reply.md");
                let use_query = !opts.root.join(&r_rel).exists() && opts.root.join(&q_rel).exists();
                let (rel, desc) = if use_query {
                    (q_rel, "问询单")
                } else {
                    (r_rel, "答复单")
                };
                assert_non_empty_doc(opts.root, &rel, desc, true).map_err(|m| err(4, m))?;
                return Ok(ProtocolMessageResult {
                    signed: format!("[from: {}] [RESUME] 请核对 {rel} 并继续推进", opts.from_role),
                    is_watchdog: false,
                    is_human_free_text: false,
                    cc_leader_signed: None,
                });
            }
            Err(err(2, "--type nudge 必须指定 --stage NNN 或 --id C###".to_string()))
        }
        other => {
            if let Some(spec) = coord_spec(other) {
                let peer_notify = other == "notify" && is_same_position_peer && spec.senders.contains(&from_pos.as_str());
                if !peer_notify {
                    check_perm(spec.senders, spec.receivers).map_err(|m| err(2, m))?;
                }
                let cid = normalize_coord_id(opts.id.unwrap_or(""))
                    .ok_or_else(|| err(2, format!("--type {other} 必须提供合法 --id C###")))?;
                assert_coord_ownership(opts.root, &cid, opts.from_role, other, opts.in_hc_terminal)
                    .map_err(|(code, msg)| err(code, msg))?;
                let rel = opts
                    .file_rel
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("work/coordination/{cid}-{}.md", spec.suffix));
                assert_non_empty_doc(opts.root, &rel, spec.desc, true).map_err(|m| err(4, m))?;
                cleanup_coord_reservation(opts.root, &cid);
                let (signed, cc_leader_signed) = if peer_notify {
                    (
                        format!("[from: {}] [NOTIFY {cid}] 同级知会（已抄送 leader），见 {rel}", opts.from_role),
                        Some(format!("[from: {}] [NOTIFY {cid}] [CC→{}] 同级知会，见 {rel}", opts.from_role, opts.to_role)),
                    )
                } else {
                    (format!("[from: {}] [{} {cid}] {}，见 {rel}", opts.from_role, spec.label, spec.msg), None)
                };
                Ok(ProtocolMessageResult { signed, is_watchdog: false, is_human_free_text: false, cc_leader_signed })
            } else {
                Err(err(2, format!("未知 --type \"{other}\"。\n{AGENT_TYPES_USAGE}")))
            }
        }
    }
}
