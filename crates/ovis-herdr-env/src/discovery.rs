//! Discovering `herdr-core` (`hc`), verifying POSIX/Windows trust boundaries & ACLs,
//! and locating the core's socket without ever starting a core.
//!
//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/discovery.ts` (including `core-socket.ts`
//! and `user-home.ts`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::env_traits::{
    Clock, CommandRequest, CommandRunner, EnvMap, Platform, current_gid, current_uid,
    current_username,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};
use crate::worktrees::posix_relative;

/// Default timeout for a single `--version` probe (3 seconds).
pub const PROBE_TIMEOUT_MS: u64 = 3_000;

/// Extended timeout for the desktop app's bundled `hc` (`OVIS_HC_BIN_BUNDLED=1`).
pub const BUNDLED_PROBE_TIMEOUT_MS: u64 = 10_000;

/// Grace period after process exit before abandoning lingering stdout holders.
pub const EXIT_GRACE_MS: u64 = 500;

/// Maximum stdout bytes accepted from a `--version` probe (64 KiB).
pub const PROBE_OUTPUT_LIMIT: usize = 64 * 1024;

/// Maximum time an ACL read command (`getfacl` / `ls`) may take.
pub const ACL_READ_TIMEOUT_MS: u64 = 2_000;

/// How long a cached `discover_hc` result stands before `herdr_core_facts` refreshes it.
pub const FIND_TTL_MS: u64 = 5 * 60_000;

/// Maximum symlink hops followed during `trust_refusal` (Linux `MAXSYMLINKS`).
pub const MAX_LINKS: usize = 40;

/// Maximum `config.toml` size read during `core_socket` (1 MiB).
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Fallback `PATH` directories when no user `PATH` directory passes the trust check.
pub const SYSTEM_PATH: &[&str] = &["/usr/bin", "/bin"];

/// Fallback `PATH` value when not even `SYSTEM_PATH` passes the trust check.
pub const NO_PATH: &str = "/dev/null";

/// Homebrew prefixes where macOS `admin` (gid 80) group-write is considered harmless.
pub const HOMEBREW_PREFIXES: &[&str] = &["/opt/homebrew", "/usr/local"];

/// Local NSS account sources whose complete membership is visible in `/etc`.
const LOCAL_SOURCES: &[&str] = &["files", "systemd"];

/// macOS ACL rights that permit modifying, adding, deleting, or taking over entries.
const MAC_WRITE_RIGHTS: &[&str] = &[
    "write",
    "append",
    "add_file",
    "add_subdirectory",
    "delete",
    "delete_child",
    "writeattr",
    "writeextattr",
    "writesecurity",
    "chown",
];

/// Result of finding a verified `herdr-core` binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundHc {
    /// Executable path as found (resolved).
    pub bin: String,
    /// Version reported after `hc ` by `--version`.
    pub version: String,
    /// Bundled `hc` path that failed to answer when this binary was chosen instead.
    #[serde(rename = "insteadOf", skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<String>,
}

/// Core socket location and presence check (never connects to the socket).
pub use ovis_herdr_core_proto::CoreSocket;

/// Summary facts exposed to Settings (`HerdrCoreFacts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrCoreFacts {
    pub version: Option<String>,
    pub session: Option<String>,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundled_unused: Option<bool>,
}

/// Options for [`core_socket`].
#[derive(Debug, Clone, Default)]
pub struct CoreSocketOptions {
    pub env: EnvMap,
    pub home: Option<String>,
    pub os_home: Option<String>,
    pub platform: Option<Platform>,
    /// Override for `/run/user/<uid>` (`Some(Some(dir))` = use dir, `Some(None)` = none, `None` = probe OS).
    pub user_runtime_dir: Option<Option<String>>,
    /// Override for current UID when probing `/run/user/<uid>`.
    pub uid: Option<Option<u32>>,
}

/// How `getfacl` is located by [`DefaultAclReader`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GetfaclOption {
    /// Search `SYSTEM_PATH` (`/usr/bin`, `/bin`) for `getfacl`.
    #[default]
    Auto,
    /// Treat `getfacl` as absent (falls back to `/bin/ls -ld`).
    Disabled,
    /// Use an explicit `getfacl` executable path.
    Path(String),
}

/// Returns the user's home directory from `env` according to `platform` (`user-home.ts`).
#[must_use]
pub fn environment_home(env: &EnvMap, platform: Platform) -> String {
    if platform.is_win32() {
        env.get("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| env.get("HOME").filter(|v| !v.is_empty()))
            .cloned()
            .unwrap_or_default()
    } else {
        env.get("HOME")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_default()
    }
}

/// Returns the user's home directory, falling back to `os_home` on Windows only (`user-home.ts`),
/// delegated to `ovis-file-reader::user_home`.
#[must_use]
pub fn user_home(env: &EnvMap, platform: Platform, os_home: &str) -> String {
    let plat = match platform {
        Platform::Win32 => "win32",
        Platform::Darwin => "darwin",
        Platform::Linux => "linux",
        Platform::Other => "other",
    };
    ovis_file_reader::user_home::user_home_with_fallback(env, plat, || Some(os_home.to_owned()))
}

fn plain_session_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9_.-]{1,64}$").expect("valid static regex")
    })
}

/// Returns `Some(session)` only when `session` is a plain folder name accepted by `hc`.
#[must_use]
pub fn plain_session(session: &str) -> Option<String> {
    if plain_session_re().is_match(session) && session != "." && session != ".." {
        Some(session.to_owned())
    } else {
        None
    }
}

/// Resolves the `herdr-core` socket path and whether the socket file currently exists.
#[must_use]
pub fn core_socket(options: &CoreSocketOptions) -> CoreSocket {
    let platform = options.platform.unwrap_or_else(Platform::current);
    let os_home = options.os_home.as_deref().unwrap_or("");
    let home = options
        .home
        .clone()
        .unwrap_or_else(|| user_home(&options.env, platform, os_home));
    let session = options
        .env
        .get("HC_SESSION")
        .map(|s| js_trim(s))
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_owned();

    let config_root = options
        .env
        .get("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| join_path(&home, ".config"));
    let config_path = join_path(&join_path(&config_root, "herdr-core"), "config.toml");

    let state_root = options
        .env
        .get("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| join_path(&join_path(&home, ".local"), "state"));
    let state_dir = join_path(&join_path(&state_root, "herdr-core"), &session);

    let path = options
        .env
        .get("HC_SOCKET")
        .filter(|v| !v.is_empty())
        .cloned()
        .or_else(|| configured_socket(&config_path))
        .unwrap_or_else(|| {
            if platform.is_win32() {
                let user: String = options
                    .env
                    .get("USERNAME")
                    .map(|u| {
                        u.chars()
                            .filter(|c| c.is_ascii_alphanumeric())
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                format!(r"\\.\pipe\herdr-core-{user}-{session}.sock")
            } else {
                match resolve_runtime_dir(&options.env, options) {
                    Some(run) => {
                        join_path(&join_path(&run, "herdr-core"), &format!("{session}.sock"))
                    }
                    None => join_path(&state_dir, &format!("{session}.sock")),
                }
            }
        });

    let running = socket_exists(&path);
    CoreSocket {
        session,
        path,
        running,
    }
}

fn resolve_runtime_dir(env: &EnvMap, options: &CoreSocketOptions) -> Option<String> {
    if let Some(dir) = env.get("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Some(dir.clone());
    }
    if let Some(override_dir) = &options.user_runtime_dir {
        return override_dir.clone();
    }
    let uid = options.uid.unwrap_or_else(current_uid)?;
    let dir = format!("/run/user/{uid}");
    match fs::metadata(&dir) {
        Ok(m) if m.is_dir() => Some(dir),
        _ => None,
    }
}

fn socket_exists(path: &str) -> bool {
    match fs::metadata(path) {
        Ok(_) => true,
        Err(err) => err.raw_os_error() == Some(16), // EBUSY
    }
}

/// Reads top-level `socket = "..."` from a regular `config.toml` file (at most `MAX_CONFIG_BYTES`).
pub(crate) fn configured_socket(config_path: &str) -> Option<String> {
    let meta = fs::metadata(config_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let bytes = fs::read(config_path).ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    parse_toml_top_level_socket(&text).filter(|s| !s.is_empty())
}

/// Minimal, spec-faithful top-level TOML `socket = "..."` / `'...'` extractor with BOM handling
/// and full basic-string escape decoding (`\uXXXX`, `\UXXXXXXXX`, `\n`, `\t`, `\\`, `\"`, etc.).
fn parse_toml_top_level_socket(text: &str) -> Option<String> {
    let mut in_table = false;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line);
        let trimmed = js_trim(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_table = true;
            continue;
        }
        if in_table {
            continue;
        }
        let Some((key, rest)) = trimmed.split_once('=') else {
            continue;
        };
        let key = js_trim(key);
        if key != "socket" && key != "\"socket\"" && key != "'socket'" {
            continue;
        }
        let val = js_trim_start(rest);
        if let Some(after_quote) = val.strip_prefix('"') {
            return decode_toml_basic_string(after_quote);
        }
        if let Some(after_quote) = val.strip_prefix('\'') {
            let end = after_quote.find('\'')?;
            return Some(after_quote[..end].to_owned());
        }
    }
    None
}

fn decode_toml_basic_string(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => {
                let esc = chars.next()?;
                match esc {
                    'b' => out.push('\u{0008}'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'f' => out.push('\u{000C}'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if hex.len() != 4 {
                            return None;
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    'U' => {
                        let hex: String = chars.by_ref().take(8).collect();
                        if hex.len() != 8 {
                            return None;
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            other => out.push(other),
        }
    }
    None
}

/// Standard install directories for `herdr-core` on the given platform.
#[must_use]
pub fn usual_hc_dirs(home: &str, platform: Platform, env: &EnvMap) -> Vec<String> {
    if platform.is_win32() {
        let local_app_data = env
            .get("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| join_path(&join_path(home, "AppData"), "Local"));
        return vec![
            join_path(&join_path(&local_app_data, "Programs"), "herdr-core"),
            join_path(&join_path(home, ".cargo"), "bin"),
        ];
    }
    vec![
        join_path(&join_path(home, ".local"), "bin"),
        "/opt/homebrew/bin".to_owned(),
        "/usr/local/bin".to_owned(),
        join_path(
            &join_path(&join_path(&join_path(home, ".local"), "share"), "mise"),
            "shims",
        ),
        join_path(&join_path(home, ".nix-profile"), "bin"),
        "/run/current-system/sw/bin".to_owned(),
        join_path(&join_path(home, ".cargo"), "bin"),
    ]
}

/// Returns `Some(gid)` when `gid` is `user`'s private group according to local `/etc/group`,
/// `/etc/passwd`, and `/etc/nsswitch.conf`; otherwise `None`.
#[must_use]
pub fn private_group(
    user: &str,
    gid: u32,
    groups: &str,
    passwd: &str,
    nsswitch: &str,
) -> Option<u32> {
    let mut databases = HashSet::new();
    for line in nsswitch.split('\n') {
        let trimmed = js_trim_start(line);
        let Some((db_part, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let db = js_trim_end(db_part);
        if db != "passwd" && db != "group" && db != "initgroups" {
            continue;
        }
        databases.insert(db);
        for source in rest.split(is_js_whitespace) {
            if !source.is_empty() && !source.starts_with('[') && !LOCAL_SOURCES.contains(&source) {
                return None;
            }
        }
    }
    if !databases.contains("passwd") || !databases.contains("group") {
        return None;
    }
    if is_js_blank(passwd) {
        return None;
    }

    let mut matched_any = false;
    for line in groups.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 4 {
            continue;
        }
        let gid_str = js_trim(fields[2]);
        if gid_str.is_empty() || !gid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(parsed_gid) = gid_str.parse::<u32>() else {
            continue;
        };
        if parsed_gid != gid {
            continue;
        }
        matched_any = true;
        if fields[0] != user {
            return None;
        }
        for member in fields[3].split(',') {
            let m = js_trim(member);
            if !m.is_empty() && m != user {
                return None;
            }
        }
    }
    if !matched_any {
        return None;
    }

    for line in passwd.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 4 || fields[0] == user {
            continue;
        }
        let pgid_str = js_trim(fields[3]);
        if !pgid_str.is_empty()
            && pgid_str.bytes().all(|b| b.is_ascii_digit())
            && pgid_str.parse::<u32>().ok() == Some(gid)
        {
            return None;
        }
    }
    Some(gid)
}

/// Builds a predicate identifying groups whose write access is harmless on `platform`.
pub fn harmless_groups<'a>(
    platform: Platform,
    own: Box<dyn Fn() -> Option<u32> + 'a>,
) -> impl Fn(u32, &str) -> bool + 'a {
    let cached: Cell<Option<Option<u32>>> = Cell::new(None);
    move |group: u32, path: &str| {
        if platform.is_darwin() && group == 80 {
            return HOMEBREW_PREFIXES
                .iter()
                .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")));
        }
        let gid = match cached.get() {
            Some(v) => v,
            None => {
                let v = own();
                cached.set(Some(v));
                v
            }
        };
        gid == Some(group)
    }
}

/// Default `ownGroup` lookup reading `/etc/group`, `/etc/passwd`, and `/etc/nsswitch.conf`.
#[must_use]
pub fn own_group() -> Option<u32> {
    let user = current_username()?;
    let gid = current_gid()?;
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let nsswitch = fs::read_to_string("/etc/nsswitch.conf").unwrap_or_default();
    private_group(&user, gid, &groups, &passwd, &nsswitch)
}

/// Parses a Linux `getfacl -cpn` listing to determine whether an ACL lets another account write.
#[must_use]
pub fn linux_acl_grants_write(
    acl: &str,
    uid: u32,
    harmless: &dyn Fn(u32) -> bool,
    owning_group: u32,
) -> bool {
    let mut entries: Vec<Vec<&str>> = Vec::new();
    for raw_line in acl.split('\n') {
        let without_comment = match raw_line.find('#') {
            Some(idx) => &raw_line[..idx],
            None => raw_line,
        };
        let line = js_trim(without_comment);
        if line.is_empty() || line.starts_with("default:") {
            continue;
        }
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() != 3 {
            return true;
        }
        entries.push(fields);
    }

    if let Some(mask) = entries.iter().find(|f| f[0] == "mask")
        && !mask[2].contains('w')
    {
        return false;
    }

    entries.iter().any(|fields| {
        let (kind, who, perms) = (fields[0], fields[1], fields[2]);
        if !perms.contains('w') {
            return false;
        }
        match kind {
            "user" => {
                if who.is_empty() {
                    return false;
                }
                match who.parse::<u32>() {
                    Ok(id) => id != uid && id != 0,
                    Err(_) => true,
                }
            }
            "group" => {
                if who.is_empty() {
                    !harmless(owning_group)
                } else {
                    match who.parse::<u32>() {
                        Ok(g) => !harmless(g),
                        Err(_) => true,
                    }
                }
            }
            "other" => true,
            _ => false,
        }
    })
}

fn mac_entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^(.+?)\s+(?:inherited\s+)?(allow|deny)\s+([A-Za-z_,]+)$")
            .expect("valid static regex")
    })
}

/// Parses a macOS `ls -lde` listing to determine whether an ACL lets anyone other than `user` write.
#[must_use]
pub fn mac_acl_grants_write(listing: &str, user: &str) -> bool {
    let user_principal = format!("user:{user}");
    for line in listing.split('\n') {
        let trimmed = js_trim_start(line);
        let digits_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            continue;
        }
        let after_digits = &trimmed[digits_len..];
        let Some(after_colon) = after_digits.strip_prefix(':') else {
            continue;
        };
        let first_ws = after_colon.chars().next().is_some_and(is_js_whitespace);
        if !first_ws {
            continue;
        }
        let body = js_trim(after_colon);
        if let Some(caps) = mac_entry_re().captures(body) {
            let principal = caps.get(1).map_or("", |m| m.as_str());
            let action = caps.get(2).map_or("", |m| m.as_str());
            let rights = caps.get(3).map_or("", |m| m.as_str());
            if action == "allow"
                && principal != user_principal
                && rights.split(',').any(|r| MAC_WRITE_RIGHTS.contains(&r))
            {
                return true;
            }
        } else if body
            .split(|c: char| is_js_whitespace(c) || c == ',' || c == ':')
            .any(|word| MAC_WRITE_RIGHTS.contains(&word))
        {
            return true;
        }
    }
    false
}

/// Abstraction for querying POSIX/macOS ACLs on paths.
pub trait AclReader {
    /// Whether this reader targets macOS (`darwin`).
    fn darwin(&self) -> bool;

    /// Whether an ACL grants write access to another account on `path`.
    fn grants_write(&self, path: &str, uid: u32, harmless: &dyn Fn(u32, &str) -> bool) -> bool;

    /// Whether `path`'s group mode bits represent a Linux ACL mask rather than owning-group perms.
    fn masks(&self, path: &str) -> bool;
}

/// Computes the cache stamp `<ino>:<ctime_ms>:<mode>:<uid>:<gid>` for `path`.
fn acl_stamp(path: &str) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime_ms = meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000;
        Some(format!(
            "{}:{}:{}:{}:{}",
            meta.ino(),
            ctime_ms,
            meta.mode(),
            meta.uid(),
            meta.gid()
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn mask_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?m)^mask::").expect("valid static regex")
    })
}

fn ls_acl_plus_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\S{10}\+").expect("valid static regex")
    })
}

/// Stamp-cached [`AclReader`] backed by an injectable [`CommandRunner`].
pub struct DefaultAclReader<'a> {
    darwin: bool,
    runner: &'a dyn CommandRunner,
    username: String,
    getfacl: RefCell<Option<Option<String>>>,
    grants_cache: RefCell<BTreeMap<String, (String, bool)>>,
    listings_cache: RefCell<BTreeMap<String, (String, Option<String>)>>,
}

impl<'a> DefaultAclReader<'a> {
    /// Creates a new [`DefaultAclReader`] for `platform` using `runner`.
    #[must_use]
    pub fn new(
        platform: Platform,
        getfacl: GetfaclOption,
        runner: &'a dyn CommandRunner,
        username: Option<String>,
    ) -> Self {
        let initial_getfacl = match getfacl {
            GetfaclOption::Auto => None,
            GetfaclOption::Disabled => Some(None),
            GetfaclOption::Path(p) => Some(Some(p)),
        };
        Self {
            darwin: platform.is_darwin(),
            runner,
            username: username.or_else(current_username).unwrap_or_default(),
            getfacl: RefCell::new(initial_getfacl),
            grants_cache: RefCell::new(BTreeMap::new()),
            listings_cache: RefCell::new(BTreeMap::new()),
        }
    }

    fn read_cmd(&self, program: &str, args: &[&str]) -> Option<String> {
        let mut req = CommandRequest::new(program, args.iter().map(|s| (*s).to_owned()).collect());
        let mut env = EnvMap::new();
        env.insert("LC_ALL".to_owned(), "C".to_owned());
        req.env = Some(env);
        req.timeout_ms = Some(ACL_READ_TIMEOUT_MS);
        req.capture_stderr = false;
        let out = self.runner.run(&req).ok()?;
        if !out.timed_out && out.code == Some(0) {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            None
        }
    }

    fn resolve_getfacl(&self) -> Option<String> {
        let mut slot = self.getfacl.borrow_mut();
        if let Some(known) = slot.as_ref() {
            return known.clone();
        }
        let found = SYSTEM_PATH.iter().find_map(|dir| {
            let candidate = join_path(dir, "getfacl");
            if is_file(&candidate) {
                Some(candidate)
            } else {
                None
            }
        });
        *slot = Some(found.clone());
        found
    }

    /// `None` => no `getfacl` installed; `Some(None)` => read failed; `Some(Some(out))` => listing.
    fn facl(&self, path: &str) -> Option<Option<String>> {
        let bin = self.resolve_getfacl()?;
        let Some(stamp) = acl_stamp(path) else {
            return Some(None);
        };
        if let Some((kept_stamp, listing)) = self.listings_cache.borrow().get(path)
            && *kept_stamp == stamp
        {
            return Some(listing.clone());
        }
        let listing = self.read_cmd(&bin, &["-cpn", "--", path]);
        self.listings_cache
            .borrow_mut()
            .insert(path.to_owned(), (stamp, listing.clone()));
        Some(listing)
    }

    fn compute_grants(&self, path: &str, uid: u32, harmless: &dyn Fn(u32, &str) -> bool) -> bool {
        if self.darwin {
            let Some(listing) = self.read_cmd("/bin/ls", &["-lde", "--", path]) else {
                return true;
            };
            return mac_acl_grants_write(&listing, &self.username);
        }
        match self.facl(path) {
            None => {
                let Some(listing) = self.read_cmd("/bin/ls", &["-ld", "--", path]) else {
                    return true;
                };
                ls_acl_plus_re().is_match(&listing)
            }
            Some(None) => true,
            Some(Some(acl)) => {
                #[cfg(unix)]
                let owning_group = {
                    use std::os::unix::fs::MetadataExt;
                    match fs::metadata(path) {
                        Ok(m) => m.gid(),
                        Err(_) => return true,
                    }
                };
                #[cfg(not(unix))]
                let owning_group = 0_u32;
                linux_acl_grants_write(&acl, uid, &|gid| harmless(gid, path), owning_group)
            }
        }
    }
}

impl AclReader for DefaultAclReader<'_> {
    fn darwin(&self) -> bool {
        self.darwin
    }

    fn grants_write(&self, path: &str, uid: u32, harmless: &dyn Fn(u32, &str) -> bool) -> bool {
        let Some(stamp) = acl_stamp(path) else {
            return true;
        };
        if let Some((kept_stamp, grants)) = self.grants_cache.borrow().get(path)
            && *kept_stamp == stamp
        {
            return *grants;
        }
        let answer = self.compute_grants(path, uid, harmless);
        self.grants_cache
            .borrow_mut()
            .insert(path.to_owned(), (stamp, answer));
        answer
    }

    fn masks(&self, path: &str) -> bool {
        if self.darwin {
            return false;
        }
        match self.facl(path) {
            Some(Some(listing)) => mask_line_re().is_match(&listing),
            _ => false,
        }
    }
}

/// Returns `true` when `trust_refusal` returns `None` for `path`.
#[must_use]
pub fn owned_by_user(
    path: &str,
    harmless: &dyn Fn(u32, &str) -> bool,
    as_folder: bool,
    acl: &dyn AclReader,
    uid: Option<u32>,
) -> bool {
    trust_refusal(path, harmless, as_folder, acl, uid).is_none()
}

/// Explains why POSIX trust checks refuse `path`, or returns `None` if trusted.
#[must_use]
pub fn trust_refusal(
    path: &str,
    harmless: &dyn Fn(u32, &str) -> bool,
    as_folder: bool,
    acl: &dyn AclReader,
    uid_opt: Option<u32>,
) -> Option<String> {
    let Some(uid) = uid_opt else {
        return Some("no user id to check against".to_owned());
    };
    #[cfg(not(unix))]
    {
        let _ = (path, harmless, as_folder, acl, uid);
        return Some("no user id to check against".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let owned = |meta: &fs::Metadata, at: &str| -> Option<String> {
            if meta.uid() == uid || meta.uid() == 0 {
                None
            } else {
                Some(format!(
                    "{at} is owned by uid {}, not you or root",
                    meta.uid()
                ))
            }
        };

        let writable = |meta: &fs::Metadata, at: &str| -> Option<String> {
            let mode = meta.mode();
            if (mode & 0o002) != 0 {
                return Some(format!("{at} is writable by everyone"));
            }
            let group = (mode & 0o020) != 0;
            if group && !harmless(meta.gid(), at) && !acl.masks(at) {
                return Some(format!(
                    "{at} is group-writable by gid {}, not trusted as your own private group (it has other members, or /etc/nsswitch.conf reads accounts from more than files and systemd, as sss does)",
                    meta.gid()
                ));
            }
            if !group && !acl.darwin() {
                return None;
            }
            if acl.grants_write(at, uid, harmless) {
                Some(format!("an ACL on {at} may let another account write it"))
            } else {
                None
            }
        };

        let split_parts = |p: &str| -> Vec<String> {
            p.split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .map(ToOwned::to_owned)
                .collect()
        };

        let mut folder = "/".to_owned();
        let mut here = match fs::metadata("/") {
            Ok(m) => m,
            Err(err) => {
                return Some(format!(
                    "{path} could not be checked ({})",
                    errno_code(&err)
                ));
            }
        };
        let mut rest = split_parts(path);
        let mut links = 0_usize;

        loop {
            if !here.is_dir() {
                return Some(format!("{folder} is not a folder"));
            }
            if let Some(reason) = owned(&here, &folder) {
                return Some(reason);
            }
            if rest.is_empty() {
                return if as_folder {
                    writable(&here, &folder)
                } else {
                    Some(format!("{path} is a folder"))
                };
            }
            let name = rest.remove(0);
            let open = writable(&here, &folder);
            if open.is_some() && (here.mode() & 0o1000) == 0 {
                return open;
            }
            if name == ".." {
                folder = posix_dirname(&folder);
                here = match fs::metadata(&folder) {
                    Ok(m) => m,
                    Err(err) => {
                        return Some(format!(
                            "{path} could not be checked ({})",
                            errno_code(&err)
                        ));
                    }
                };
                continue;
            }
            let entry = join_path(&folder, &name);
            let stats = match fs::symlink_metadata(&entry) {
                Ok(m) => m,
                Err(err) => {
                    return Some(format!(
                        "{path} could not be checked ({})",
                        errno_code(&err)
                    ));
                }
            };
            if let Some(reason) = owned(&stats, &entry) {
                return Some(reason);
            }
            if stats.file_type().is_symlink() {
                links += 1;
                if links > MAX_LINKS {
                    return Some(format!("{path} goes through more than {MAX_LINKS} links"));
                }
                let target_pb = match fs::read_link(&entry) {
                    Ok(t) => t,
                    Err(err) => {
                        return Some(format!(
                            "{path} could not be checked ({})",
                            errno_code(&err)
                        ));
                    }
                };
                let target = target_pb.to_string_lossy();
                let mut target_parts = split_parts(&target);
                target_parts.extend(rest);
                rest = target_parts;
                if target.starts_with('/') {
                    folder = "/".to_owned();
                    here = match fs::metadata("/") {
                        Ok(m) => m,
                        Err(err) => {
                            return Some(format!(
                                "{path} could not be checked ({})",
                                errno_code(&err)
                            ));
                        }
                    };
                }
                continue;
            }
            if rest.is_empty() && !stats.is_dir() {
                if as_folder || !stats.is_file() {
                    return Some(format!("{entry} is not a regular file"));
                }
                return writable(&stats, &entry).or(open);
            }
            folder = entry;
            here = stats;
        }
    }
}

fn errno_code(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "ENOENT".to_owned(),
        std::io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
        std::io::ErrorKind::NotADirectory => "ENOTDIR".to_owned(),
        _ => err.to_string(),
    }
}

/// Windows trust boundary: `bin` (both as written and after following links) must lie strictly
/// inside `home`.
fn inside_profile(bin: &str, home: &str, cwd: &Path) -> Result<String, String> {
    let is_inside = |from: &str, to: &str| -> bool {
        let rel = posix_relative(from, to);
        !rel.is_empty() && rel != ".." && !rel.starts_with("../") && !rel.starts_with('/')
    };
    let real_bin = fs::canonicalize(bin)
        .map_err(|err| format!("{bin} could not be checked ({})", errno_code(&err)))?;
    let real_home = fs::canonicalize(home)
        .map_err(|err| format!("{bin} could not be checked ({})", errno_code(&err)))?;
    let resolved_home = resolve_path(cwd, home);
    let resolved_bin = resolve_path(cwd, bin);
    let real_bin_str = real_bin.to_string_lossy().into_owned();
    let real_home_str = real_home.to_string_lossy().into_owned();
    if is_inside(&resolved_home, &resolved_bin) && is_inside(&real_home_str, &real_bin_str) {
        Ok(real_bin_str)
    } else {
        Err(format!(
            "{bin} is outside your profile folder, where another account may have put it"
        ))
    }
}

fn hc_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^hc (\d+\.\d+\.\d+[0-9A-Za-z.+-]*)").expect("valid static regex")
    })
}

/// Parses `hc <semver>` from `--version` stdout, matching `^hc (\d+\.\d+\.\d+[0-9A-Za-z.+-]*)(?:\s|$)`.
#[must_use]
pub fn parse_hc_version(text: &str) -> Option<String> {
    let caps = hc_version_re().captures(text)?;
    let full = caps.get(0)?;
    let rest = &text[full.end()..];
    if rest.is_empty() || rest.chars().next().is_some_and(is_js_whitespace) {
        Some(caps.get(1)?.as_str().to_owned())
    } else {
        None
    }
}

/// Probes `bin --version` via `runner` with timeout and output limit, returning the version string.
#[must_use]
pub fn hc_version(
    bin: &str,
    env: &EnvMap,
    timeout_ms: u64,
    runner: &dyn CommandRunner,
) -> Option<String> {
    let mut req = CommandRequest::new(bin, vec!["--version".to_owned()]);
    req.env = Some(env.clone());
    req.timeout_ms = Some(timeout_ms);
    req.exit_grace_ms = Some(EXIT_GRACE_MS);
    req.max_stdout_bytes = Some(PROBE_OUTPUT_LIMIT);
    req.capture_stderr = false;
    let out = runner.run(&req).ok()?;
    if out.timed_out || out.truncated || out.code != Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_hc_version(&text)
}

/// Type alias for a custom `--version` probe callback.
pub type VersionProbeFn<'a> = &'a mut dyn FnMut(&str, &EnvMap, u64) -> Option<String>;

/// Type alias for a custom login-shell `PATH` provider callback.
pub type LoginShellPathFn<'a> = &'a mut dyn FnMut() -> Option<String>;

/// Type alias for a refusal observer callback `(bin, reason)`.
pub type OnRefusedFn<'a> = &'a mut dyn FnMut(&str, &str);

/// Options for [`find_hc`].
pub struct FindHcOptions<'a> {
    pub env: EnvMap,
    pub version_env: Option<EnvMap>,
    pub home: Option<String>,
    pub os_home: Option<String>,
    pub cwd: Option<PathBuf>,
    pub platform: Platform,
    pub usual_dirs: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
    pub getfacl: GetfaclOption,
    pub uid: Option<Option<u32>>,
    pub own_group_override: Option<Option<u32>>,
    pub username: Option<String>,
    pub runner: &'a dyn CommandRunner,
    pub login_shell_path: Option<LoginShellPathFn<'a>>,
    pub version_probe: Option<VersionProbeFn<'a>>,
    pub on_refused: Option<OnRefusedFn<'a>>,
}

impl<'a> FindHcOptions<'a> {
    /// Creates default [`FindHcOptions`] backed by `runner`.
    #[must_use]
    pub fn new(env: EnvMap, runner: &'a dyn CommandRunner) -> Self {
        Self {
            env,
            version_env: None,
            home: None,
            os_home: None,
            cwd: None,
            platform: Platform::current(),
            usual_dirs: None,
            timeout_ms: None,
            getfacl: GetfaclOption::Auto,
            uid: None,
            own_group_override: None,
            username: None,
            runner,
            login_shell_path: None,
            version_probe: None,
            on_refused: None,
        }
    }
}

/// Finds the first trusted `herdr-core` binary according to Ovis precedence rules.
pub fn find_hc(mut options: FindHcOptions<'_>) -> Option<FoundHc> {
    let platform = options.platform;
    let cwd = options
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let os_home = options.os_home.as_deref().unwrap_or("");
    let home = options
        .home
        .clone()
        .unwrap_or_else(|| user_home(&options.env, platform, os_home));
    let exe = if platform.is_win32() { ".exe" } else { "" };
    let delim = platform.path_delimiter();
    let uid = options.uid.unwrap_or_else(current_uid);

    let names = |dir: &str| -> Vec<String> {
        vec![
            join_path(dir, &format!("herdr-core{exe}")),
            join_path(dir, &format!("hc{exe}")),
        ]
    };
    let dirs_on = |path_var: Option<&str>| -> Vec<String> {
        path_var
            .unwrap_or("")
            .split(delim)
            .filter(|d| !d.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };

    let own_override = options.own_group_override;
    let harmless_fn = harmless_groups(
        platform,
        Box::new(move || own_override.unwrap_or_else(own_group)),
    );
    let acl = DefaultAclReader::new(
        platform,
        options.getfacl.clone(),
        options.runner,
        options.username.clone(),
    );

    let profile = options
        .home
        .clone()
        .or_else(|| {
            options
                .env
                .get("USERPROFILE")
                .filter(|v| !v.is_empty())
                .cloned()
        })
        .unwrap_or_else(|| os_home.to_owned());

    let mut seen = HashSet::new();
    let mut probe_env_cache: Option<EnvMap> = None;
    let default_timeout = options.timeout_ms.unwrap_or(PROBE_TIMEOUT_MS);

    let mut build_probe_env = || -> EnvMap {
        if let Some(cached) = &probe_env_cache {
            return cached.clone();
        }
        let version_env = options
            .version_env
            .clone()
            .unwrap_or_else(|| options.env.clone());
        let computed = if platform.is_win32() {
            version_env
        } else {
            let check_dirs = |dirs: Vec<String>| -> Vec<String> {
                let mut out = Vec::new();
                let mut dedup = HashSet::new();
                for dir in dirs {
                    let resolved = resolve_path(&cwd, &dir);
                    if owned_by_user(&resolved, &harmless_fn, true, &acl, uid)
                        && dedup.insert(resolved.clone())
                    {
                        out.push(resolved);
                    }
                }
                out
            };
            let user_dirs = check_dirs(dirs_on(options.env.get("PATH").map(String::as_str)));
            let safe_path = if !user_dirs.is_empty() {
                user_dirs.join(":")
            } else {
                let sys_dirs = check_dirs(SYSTEM_PATH.iter().map(|s| (*s).to_owned()).collect());
                if !sys_dirs.is_empty() {
                    sys_dirs.join(":")
                } else {
                    NO_PATH.to_owned()
                }
            };
            let mut env = version_env;
            env.insert("PATH".to_owned(), safe_path);
            env
        };
        probe_env_cache = Some(computed.clone());
        computed
    };

    let mut pick = |candidates: Vec<String>, named: bool, timeout_ms: u64| -> Option<FoundHc> {
        for candidate in candidates {
            let bin = resolve_path(&cwd, &candidate);
            if !seen.insert(bin.clone()) {
                continue;
            }
            if !is_file(&bin) {
                continue;
            }
            let checked_bin = if named {
                bin
            } else if platform.is_win32() {
                match inside_profile(&bin, &profile, &cwd) {
                    Ok(real) => real,
                    Err(reason) => {
                        if let Some(cb) = options.on_refused.as_deref_mut() {
                            cb(&bin, &reason);
                        }
                        continue;
                    }
                }
            } else if let Some(reason) = trust_refusal(&bin, &harmless_fn, false, &acl, uid) {
                if let Some(cb) = options.on_refused.as_deref_mut() {
                    cb(&bin, &reason);
                }
                continue;
            } else {
                bin
            };

            let p_env = build_probe_env();
            let version = match options.version_probe.as_deref_mut() {
                Some(probe) => probe(&checked_bin, &p_env, timeout_ms),
                None => hc_version(&checked_bin, &p_env, timeout_ms, options.runner),
            };
            if let Some(ver) = version {
                return Some(FoundHc {
                    bin: checked_bin,
                    version: ver,
                    instead_of: None,
                });
            }
        }
        None
    };

    let configured = options
        .env
        .get("OVIS_HC_BIN")
        .filter(|v| !v.is_empty())
        .cloned();
    let bare = configured
        .as_deref()
        .is_some_and(|c| !c.contains('/') && !c.contains('\\'));
    let named_candidates: Vec<String> = match &configured {
        None => Vec::new(),
        Some(cfg) if !bare => vec![cfg.clone()],
        Some(cfg) => {
            let has_ext = has_file_extension(cfg);
            let filename = if platform.is_win32() && !has_ext {
                format!("{cfg}.exe")
            } else {
                cfg.clone()
            };
            dirs_on(options.env.get("PATH").map(String::as_str))
                .into_iter()
                .map(|dir| join_path(&dir, &filename))
                .collect()
        }
    };

    let bundled = configured.is_some()
        && options.env.get("OVIS_HC_BIN_BUNDLED").map(String::as_str) == Some("1");

    if configured.is_some() && !bundled {
        return pick(named_candidates, !bare, default_timeout);
    }
    if bundled {
        if let Some(own) = pick(named_candidates, !bare, BUNDLED_PROBE_TIMEOUT_MS) {
            return Some(own);
        }
        let other = search_usual(
            &mut pick,
            &options.usual_dirs,
            &home,
            platform,
            &options.env,
            &names,
            &dirs_on,
            &mut options.login_shell_path,
            default_timeout,
        );
        return other.map(|mut found| {
            let cfg = configured.unwrap_or_default();
            found.instead_of = Some(if bare { cfg } else { resolve_path(&cwd, &cfg) });
            found
        });
    }

    search_usual(
        &mut pick,
        &options.usual_dirs,
        &home,
        platform,
        &options.env,
        &names,
        &dirs_on,
        &mut options.login_shell_path,
        default_timeout,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_usual(
    pick: &mut dyn FnMut(Vec<String>, bool, u64) -> Option<FoundHc>,
    usual_dirs: &Option<Vec<String>>,
    home: &str,
    platform: Platform,
    env: &EnvMap,
    names: &dyn Fn(&str) -> Vec<String>,
    dirs_on: &dyn Fn(Option<&str>) -> Vec<String>,
    login_shell_path: &mut Option<LoginShellPathFn<'_>>,
    timeout_ms: u64,
) -> Option<FoundHc> {
    let dirs = usual_dirs
        .clone()
        .unwrap_or_else(|| usual_hc_dirs(home, platform, env));
    let usual_candidates: Vec<String> = dirs.iter().flat_map(|d| names(d)).collect();
    if let Some(found) = pick(usual_candidates, false, timeout_ms) {
        return Some(found);
    }
    let path_candidates: Vec<String> = dirs_on(env.get("PATH").map(String::as_str))
        .iter()
        .flat_map(|d| names(d))
        .collect();
    if let Some(found) = pick(path_candidates, false, timeout_ms) {
        return Some(found);
    }
    let login_path = login_shell_path.as_deref_mut().and_then(|f| f());
    let login_candidates: Vec<String> = dirs_on(login_path.as_deref())
        .iter()
        .flat_map(|d| names(d))
        .collect();
    pick(login_candidates, false, timeout_ms)
}

/// Stateful cache for `discover_hc`, `rediscover_hc`, and `herdr_core_facts` with injectable clock.
pub struct HcDiscoveryState<'a> {
    clock: &'a dyn Clock,
    found: Option<(u64, Option<FoundHc>)>,
}

impl<'a> HcDiscoveryState<'a> {
    /// Creates a new empty [`HcDiscoveryState`] backed by `clock`.
    #[must_use]
    pub const fn new(clock: &'a dyn Clock) -> Self {
        Self { clock, found: None }
    }

    /// Runs `find_hc` without invoking the login shell and caches the result with the current timestamp.
    pub fn discover_hc(&mut self, mut options: FindHcOptions<'_>) -> Option<FoundHc> {
        options.login_shell_path = None;
        let hc = find_hc(options);
        self.found = Some((self.clock.now_ms(), hc.clone()));
        hc
    }

    /// Runs a fresh `discover_hc` pass (equivalent to `rediscoverHc` in single-threaded Rust).
    pub fn rediscover_hc(&mut self, options: FindHcOptions<'_>) -> Option<FoundHc> {
        self.discover_hc(options)
    }

    /// Returns whether the cached discovery result is missing or older than [`FIND_TTL_MS`].
    #[must_use]
    pub fn is_stale(&self) -> bool {
        match &self.found {
            None => true,
            Some((at, _)) => self.clock.now_ms().saturating_sub(*at) > FIND_TTL_MS,
        }
    }

    /// Returns [`HerdrCoreFacts`] from the cached discovery result and `socket_options`,
    /// or `None` if `discover_hc` has not completed yet.
    #[must_use]
    pub fn herdr_core_facts(&self, socket_options: &CoreSocketOptions) -> Option<HerdrCoreFacts> {
        let (_, hc) = self.found.as_ref()?;
        let socket = core_socket(socket_options);
        Some(HerdrCoreFacts {
            version: hc.as_ref().map(|f| f.version.clone()),
            session: plain_session(&socket.session),
            running: socket.running,
            bundled_unused: hc
                .as_ref()
                .and_then(|f| f.instead_of.as_ref())
                .map(|_| true),
        })
    }
}

fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn has_file_extension(name: &str) -> bool {
    match name.rfind('.') {
        Some(idx) => idx + 1 < name.len(),
        None => false,
    }
}

pub(crate) fn join_path(base: &str, segment: &str) -> String {
    if base.is_empty() {
        return segment.to_owned();
    }
    if base == "/" {
        return format!("/{segment}");
    }
    let trimmed = base.trim_end_matches('/');
    format!("{trimmed}/{segment}")
}

pub(crate) fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    match trimmed.rsplit_once('/') {
        Some(("", _)) => "/".to_owned(),
        Some((parent, _)) => parent.to_owned(),
        None => ".".to_owned(),
    }
}

/// Resolves `candidate` against `cwd` lexically (matching Node's `path.resolve`).
pub(crate) fn resolve_path(cwd: &Path, candidate: &str) -> String {
    let combined = if Path::new(candidate).is_absolute() {
        PathBuf::from(candidate)
    } else {
        cwd.join(candidate)
    };
    let mut stack: Vec<String> = Vec::new();
    let mut has_root = false;
    for comp in combined.components() {
        match comp {
            Component::RootDir => {
                has_root = true;
                stack.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(seg) => {
                stack.push(seg.to_string_lossy().into_owned());
            }
            Component::Prefix(pref) => {
                stack.push(pref.as_os_str().to_string_lossy().into_owned());
            }
        }
    }
    if has_root {
        if stack.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", stack.join("/"))
        }
    } else if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join("/")
    }
}
