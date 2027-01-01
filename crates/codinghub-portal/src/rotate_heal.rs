//! File locks (workspaces & project-save), atomic writes, and C1510 rotate lock self-heal.
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOCK_TIMEOUT_MS: u64 = 5_000;
const LOCK_STALE_MS: u64 = 15_000;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_pid_alive(pid: i32) -> bool {
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

fn now_ms() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() }

struct LockGuard(PathBuf);
impl Drop for LockGuard { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }

fn with_file_lock<T, F: FnOnce() -> T>(lock_path: &Path, f: F) -> Result<T, String> {
    if let Some(p) = lock_path.parent() {
        fs::create_dir_all(p).map_err(|e| format!("创建锁目录失败: {e}"))?;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    }
    let deadline = Instant::now() + Duration::from_millis(LOCK_TIMEOUT_MS);
    loop {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(lock_path) {
            Ok(mut file) => {
                let _ = write!(file, "{}\n{}\n", std::process::id(), now_ms());
                drop(file);
                let _guard = LockGuard(lock_path.to_path_buf());
                return Ok(f());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let stale = fs::metadata(lock_path).ok().map(|meta| {
                    let age = meta.modified().ok().and_then(|m| SystemTime::now().duration_since(m).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                    let pid = fs::read_to_string(lock_path).ok().and_then(|s| s.lines().next().and_then(|l| l.trim().parse::<i32>().ok())).unwrap_or(0);
                    (pid > 0 && !is_pid_alive(pid)) || age > LOCK_STALE_MS
                }).unwrap_or(false);
                if stale { let _ = fs::remove_file(lock_path); continue; }
                if Instant::now() >= deadline { return Err(format!("获取文件锁超时: {}", lock_path.display())); }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("获取文件锁失败 {}: {e}", lock_path.display())),
        }
    }
}

pub fn with_workspaces_file_lock<T, F: FnOnce() -> T>(workspaces_file: &Path, f: F) -> Result<T, String> {
    let mut os = workspaces_file.as_os_str().to_os_string();
    os.push(".lock");
    with_file_lock(&PathBuf::from(os), f)
}

pub fn with_project_save_lock<T, F: FnOnce() -> T>(project_dir: &Path, f: F) -> Result<T, String> {
    with_file_lock(&project_dir.join("work").join("runtime").join(".project-save.lock"), f)
}

pub fn write_file_atomic(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    if let Some(p) = path.parent() { fs::create_dir_all(p)?; }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!("{fname}.tmp-{}-{}-{}", std::process::id(), now_ms(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.write_all(content)?;
        f.flush()?;
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
        fs::rename(&tmp, path)
    })();
    if let Err(e) = res { let _ = fs::remove_file(&tmp); return Err(e); }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    Ok(())
}

fn canonical_dir(p: &Path) -> PathBuf { fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }

fn is_rotate_marker(token: &str) -> bool {
    let base = Path::new(token).file_name().and_then(|n| n.to_str()).unwrap_or("");
    base == "rotate.mjs" || base == "rotate-worker" || base.ends_with("-rotate-worker")
}

fn is_rotate_process_cmdline(pid: i32, expected_dir: &Path, expected_role: &str) -> bool {
    if pid <= 0 || pid as u32 == std::process::id() { return false; }
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let args: Vec<String> = raw.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    let Some(midx) = args.iter().position(|a| is_rotate_marker(a)) else { return false };
    let (mut proj, mut role, mut i) = (None, None, midx + 1);
    while i < args.len() {
        let tok = args[i].as_str();
        if matches!(tok, "--project-root" | "--project") {
            if let Some(v) = args.get(i + 1) { proj = Some(v.clone()); i += 1; }
        } else if let Some(v) = tok.strip_prefix("--project-root=").or_else(|| tok.strip_prefix("--project=")) {
            proj = Some(v.to_string());
        } else if matches!(tok, "--role" | "--seat") {
            if let Some(v) = args.get(i + 1) { role = Some(v.clone()); i += 1; }
        } else if let Some(v) = tok.strip_prefix("--role=").or_else(|| tok.strip_prefix("--seat=")) {
            role = Some(v.to_string());
        } else if matches!(tok, "--engine" | "--model" | "--effort" | "--profile" | "--worker-nonce" | "--nonce" | "--lock-fd" | "--hc-term" | "--term" | "--terminal" | "--native-id") {
            i += 1;
        } else if !tok.starts_with('-') && role.is_none() {
            role = Some(tok.to_string());
        }
        i += 1;
    }
    let Some(p) = proj.filter(|s| !s.trim().is_empty()) else { return false };
    let Some(r) = role.filter(|s| !s.trim().is_empty()) else { return false };
    canonical_dir(Path::new(p.trim())) == canonical_dir(expected_dir) && r.trim() == expected_role
}

/// C1510 self-heal: verify `/proc/<pid>/cmdline` (`rotate-worker` & `rotate.mjs`) against
/// canonical `project_dir` + `role` before SIGTERM, clean `.rotate.lock`/`.rotating`, NEVER delete `.rotate.flock`.
pub fn self_heal_and_clear_rotate_locks(project_dir: &Path, role: &str, hc_term: Option<&str>) -> Vec<String> {
    let _ = hc_term;
    let mut cleaned = Vec::new();
    let Ok(entries) = fs::read_dir(project_dir.join("work").join("handoffs")) else { return cleaned };
    let (target, canon_dir) = (role.trim(), canonical_dir(project_dir));
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if (!target.is_empty() && name != target) || !ent.path().is_dir() { continue; }
        let (lock_path, legacy_path) = (ent.path().join(".rotate.lock"), ent.path().join(".rotating"));
        // `.rotate.flock` is an OS flock inode lock and MUST NEVER be unlinked.
        let mut had_file = false;
        if lock_path.exists() {
            had_file = true;
            if let Ok(text) = fs::read_to_string(&lock_path)
                && let Ok(val) = serde_json::from_str::<Value>(&text)
                && let Some(pid) = val.get("pid").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok())
                && pid > 0 && pid as u32 != std::process::id() && is_pid_alive(pid)
                && is_rotate_process_cmdline(pid, &canon_dir, &name)
            {
                unsafe { libc::kill(pid, libc::SIGTERM); }
            }
            let _ = fs::remove_file(&lock_path);
        }
        if legacy_path.exists() { had_file = true; let _ = fs::remove_file(&legacy_path); }
        if had_file { cleaned.push(name); }
    }
    cleaned
}
