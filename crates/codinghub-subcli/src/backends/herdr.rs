//! herdr terminal backend, aligned with
//! `scripts/subcli/backends/herdr.mjs` (Stage 134 S1a) but driven
//! through the injectable `hc` binary (`hc run` / `hc ls` /
//! `hc kill` / `hc read`) so tests can substitute a fake `hc`
//! without ever touching the host herdr-core.
//!
//! Terminal naming (C535, 32-char cap): job ids within 32 chars are
//! used verbatim; longer ids take the first 23 chars + `-` + the
//! first 8 hex chars of the SHA-1 digest.

use super::{
    CmdOutput, PaneLocator, PaneProbe, SpawnPaneRequest, TerminalBackend, clean_client_env,
    cleanup_one_shot_env_files_for_job, collect_forward_env, one_shot_env_loader_argv,
    run_command_timeout, split_pane_env, valid_parent_term, write_one_shot_env_file,
};
use crate::error::SubcliResult;
use crate::jobs::{is_native_copy_job, opt_str, opt_value};
use codinghub_rpc_types::subcli::{SubcliAttachInfoResult, SubcliJobMeta};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default `hc` invocation timeout (legacy RPC timeout).
pub const DEFAULT_HC_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimal SHA-1 (FIPS 180-1) used only for terminal-name hashing.
fn sha1_hex(input: &[u8]) -> String {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data: Vec<u8> = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Herdr terminal name for a job id (32-char cap, C535).
pub fn herdr_terminal_name_for_job(job_id: &str) -> String {
    if job_id.chars().count() <= 32 {
        return job_id.to_string();
    }
    let prefix: String = job_id.chars().take(23).collect();
    let digest = sha1_hex(job_id.as_bytes());
    format!("{prefix}-{}", &digest[..8])
}

#[derive(Debug, Clone, Default)]
struct HerdrTerminal {
    address: Option<String>,
    name: Option<String>,
    state: Option<String>,
    labels: BTreeMap<String, String>,
}

impl HerdrTerminal {
    fn is_live(&self) -> bool {
        match self.state.as_deref() {
            None => true,
            Some(s) => s.trim().is_empty() || s.trim() == "live",
        }
    }
}

fn parse_terminal(value: &Value) -> Option<HerdrTerminal> {
    let obj = value.as_object()?;
    let str_field = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(Value::String(s)) = obj.get(*k)
                && !s.trim().is_empty()
            {
                return Some(s.clone());
            }
        }
        None
    };
    let mut labels = BTreeMap::new();
    if let Some(Value::Object(map)) = obj.get("labels") {
        for (k, v) in map {
            if let Value::String(s) = v {
                labels.insert(k.clone(), s.clone());
            }
        }
    }
    let terminal = HerdrTerminal {
        address: str_field(&["address", "id", "terminal"]),
        name: str_field(&["name"]),
        state: str_field(&["state", "status"]),
        labels,
    };
    if terminal.address.is_none() && terminal.name.is_none() {
        None
    } else {
        Some(terminal)
    }
}

fn parse_terminal_list(stdout: &str) -> Vec<HerdrTerminal> {
    let Ok(value) = serde_json::from_str::<Value>(stdout.trim()) else {
        return Vec::new();
    };
    let items: Vec<Value> = if let Some(arr) = value.as_array() {
        arr.clone()
    } else if let Some(arr) = value.get("terminals").and_then(Value::as_array) {
        arr.clone()
    } else if let Some(arr) = value.get("result").and_then(|r| r.get("terminals")).and_then(Value::as_array) {
        arr.clone()
    } else {
        Vec::new()
    };
    items.iter().filter_map(parse_terminal).collect()
}

/// herdr backend: defaults to direct `herdr-core` UDS JSON-RPC (`hello` +
/// `terminal.{run,list,kill,rm,read}`) when a socket is resolved from `env`,
/// and falls back to `hc run --bg` CLI (env via `/usr/bin/env -i` after `--`,
/// never unsupported `--env`/`--outlive-parent`/`--no-notify`/`--no-parent`).
#[derive(Debug, Clone)]
pub struct HerdrBackend {
    hc_bin: Option<PathBuf>,
    socket_path: Option<PathBuf>,
    use_uds: bool,
    env: BTreeMap<String, String>,
    timeout: Duration,
}

fn read_socket_from_herdr_config(home: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(home.join(".config/herdr-core/config.toml")).ok()?;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((k, v)) = line.split_once('=') && k.trim() == "socket" {
            let s = v.trim().trim_matches('"').trim_matches('\'').trim();
            if !s.is_empty() {
                return Some(PathBuf::from(s));
            }
        }
    }
    None
}

/// Resolves the `herdr-core` UDS socket solely from `env`; returns `(path, explicit)`.
pub fn resolve_herdr_socket(env: &BTreeMap<String, String>) -> (Option<PathBuf>, bool) {
    for key in ["HC_SOCKET", "HERDR_CORE_SOCKET"] {
        if let Some(v) = env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return (Some(PathBuf::from(v)), true);
        }
    }
    let session = env.get("HC_SESSION").map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("default");
    if let Some(home) = env.get("HOME").map(|s| s.trim()).filter(|s| !s.is_empty())
        && let Some(sock) = read_socket_from_herdr_config(Path::new(home))
        && sock.exists()
    {
        return (Some(sock), false);
    }
    if let Some(xdg) = env.get("XDG_RUNTIME_DIR").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let cand = PathBuf::from(xdg).join("herdr-core").join(format!("{session}.sock"));
        if cand.exists() {
            return (Some(cand), false);
        }
    }
    if let Some(home) = env.get("HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let cand = PathBuf::from(home).join(".local/state/herdr-core").join(session).join(format!("{session}.sock"));
        if cand.exists() {
            return (Some(cand), false);
        }
    }
    (None, false)
}

impl HerdrBackend {
    pub fn new(hc_bin: Option<&Path>, env: &BTreeMap<String, String>) -> Self {
        let (socket_path, explicit) = resolve_herdr_socket(env);
        let transport = env.get("CODINGHUB_SUBCLI_HERDR_TRANSPORT").map(|s| s.trim().to_ascii_lowercase());
        let hc_bin_env = env.get("HC_BIN").is_some_and(|v| !v.trim().is_empty());
        let use_uds = match transport.as_deref() {
            Some("cli") => false,
            Some("uds") => true,
            _ => explicit || (!hc_bin_env && socket_path.is_some()),
        };
        Self {
            hc_bin: hc_bin.map(Path::to_path_buf).or_else(|| resolve_hc_bin(env)),
            socket_path,
            use_uds,
            env: env.clone(),
            timeout: DEFAULT_HC_TIMEOUT,
        }
    }

    /// Backend bound directly to a `herdr-core` UDS socket (always UDS).
    pub fn with_socket(socket_path: PathBuf, env: &BTreeMap<String, String>) -> Self {
        Self { hc_bin: None, socket_path: Some(socket_path), use_uds: true, env: env.clone(), timeout: DEFAULT_HC_TIMEOUT }
    }

    pub fn with_options(hc_bin: PathBuf, env: &BTreeMap<String, String>, timeout: Duration) -> Self {
        let (socket_path, explicit) = resolve_herdr_socket(env);
        Self { hc_bin: Some(hc_bin), socket_path, use_uds: explicit, env: env.clone(), timeout }
    }

    pub fn hc_bin(&self) -> Option<&Path> { self.hc_bin.as_deref() }
    pub fn socket_path(&self) -> Option<&Path> { self.socket_path.as_deref() }

    fn uds_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let sock = self.socket_path.as_ref().ok_or("未找到 herdr-core UDS socket（设 HC_SOCKET 指定）")?;
        if !sock.exists() {
            return Err(format!("herdr-core socket 不存在: {}", sock.display()));
        }
        let mut stream = UnixStream::connect(sock).map_err(|e| format!("herdr-core socket 连接失败: {e}"))?;
        let deadline = Instant::now() + self.timeout;
        let set_io = |s: &UnixStream| {
            let t = deadline.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(10), Duration::from_millis(500));
            let _ = s.set_read_timeout(Some(t));
            let _ = s.set_write_timeout(Some(t));
        };
        set_io(&stream);
        stream.write_all(format!("{}\n", json!({"jsonrpc":"2.0","id":0,"method":"hello","params":{}})).as_bytes())
            .map_err(|e| format!("herdr-core hello 写入失败: {e}"))?;
        let _ = stream.flush();

        let (mut buf, mut chunk, mut req_sent) = (Vec::<u8>::new(), [0u8; 8192], false);
        loop {
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = buf.drain(..=nl).collect();
                let Ok(msg) = serde_json::from_str::<Value>(String::from_utf8_lossy(&raw).trim()) else { continue };
                let Some(id) = msg.get("id").and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64))) else { continue };
                if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                    return Err(err.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| err.to_string()));
                }
                if id == 0 && !req_sent {
                    req_sent = true;
                    set_io(&stream);
                    let req = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
                    stream.write_all(format!("{req}\n").as_bytes()).map_err(|e| format!("herdr-core {method} 写入失败: {e}"))?;
                    let _ = stream.flush();
                } else if id == 1 {
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            if Instant::now() >= deadline {
                return Err(format!("herdr-core {method} RPC 超时"));
            }
            match stream.read(&mut chunk) {
                Ok(0) => return Err(format!("herdr-core 在 {method} 响应前关闭了连接")),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => set_io(&stream),
                Err(e) => return Err(format!("herdr-core socket 读取失败: {e}")),
            }
        }
    }

    fn run_hc(&self, args: &[String]) -> CmdOutput {
        let Some(bin) = &self.hc_bin else {
            return CmdOutput {
                status: None,
                stdout: String::new(),
                stderr: "未找到 hc/herdr-core 可执行（设 HC_BIN 指定）".to_string(),
            };
        };
        let client_env = clean_client_env(&self.env);
        run_command_timeout(bin, args, &client_env, None, self.timeout)
    }

    fn list_terminals(&self) -> Vec<HerdrTerminal> {
        if self.use_uds {
            return self
                .uds_rpc("terminal.list", json!({ "all": true }))
                .map(|val| parse_terminal_list(&val.to_string()))
                .unwrap_or_default();
        }
        let res = self.run_hc(&["ls".to_string(), "--json".to_string()]);
        if res.status != Some(0) {
            return Vec::new();
        }
        parse_terminal_list(&res.stdout)
    }

    fn find_by_job(&self, job_id: &str) -> Option<HerdrTerminal> {
        self.list_terminals()
            .into_iter()
            .find(|t| t.labels.get("job").map(String::as_str) == Some(job_id) && t.is_live())
    }

    /// Direct addressing for a locator (legacy `addressOf`):
    /// a present-but-empty/blank `address` yields NO direct target
    /// and must fall back to the job label only — never to `name`.
    /// A missing (`None`) address may use `name`.
    fn locator_direct(locator: &PaneLocator) -> Option<String> {
        match &locator.herdr_address {
            Some(a) => {
                let trimmed = a.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => locator
                .herdr_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }

    fn locator_job_id(locator: &PaneLocator) -> Option<String> {
        locator
            .job_id
            .clone()
            .or_else(|| locator.labels.get("job").cloned())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn resolve_target(&self, locator: &PaneLocator) -> Option<String> {
        if let Some(direct) = Self::locator_direct(locator) {
            return Some(direct);
        }
        // Address empty/missing: job-label lookup ONLY (never the
        // stored name when the address was an empty string).
        let job_id = Self::locator_job_id(locator)?;
        self.find_by_job(&job_id)
            .and_then(|terminal| terminal.address.or(terminal.name))
    }
}

/// Resolves the `hc` binary from an env map only (`HC_BIN`, then
/// `PATH` entries, then `$HOME/.local/bin/hc`).
pub fn resolve_hc_bin(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(v) = env.get("HC_BIN")
        && !v.trim().is_empty()
    {
        let p = PathBuf::from(v.trim());
        if p.exists() {
            return Some(p);
        }
    }
    if let Some(path) = env.get("PATH") {
        for dir in path.split(':').filter(|d| !d.is_empty()) {
            let cand = PathBuf::from(dir).join("hc");
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    if let Some(home) = env.get("HOME")
        && !home.trim().is_empty()
    {
        let cand = PathBuf::from(home.trim()).join(".local/bin/hc");
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

impl TerminalBackend for HerdrBackend {
    fn backend_name(&self) -> &'static str {
        "herdr"
    }

    fn spawn_pane(&self, req: &SpawnPaneRequest) -> SubcliResult<PaneLocator> {
        let project = req
            .project_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut labels = req.labels.clone();
        labels.insert("kind".to_string(), "subcli".to_string());
        labels.insert("job".to_string(), req.job_id.clone());
        labels.insert("project".to_string(), project.clone());

        let mut extra = req.env.clone();
        extra.insert("CODINGHUB_SUBCLI_JOB".to_string(), req.job_id.clone());
        extra.insert(
            "CODINGHUB_PROJECT_ROOT".to_string(),
            req.project_root.to_string_lossy().into_owned(),
        );
        let forward_env = collect_forward_env(&self.env, &extra);
        let (safe_env, sensitive_env) = split_pane_env(&forward_env);
        let name = herdr_terminal_name_for_job(&req.job_id);
        let parent = valid_parent_term(req.parent_term.as_deref());

        let mut address: Option<String> = None;
        let mut term_name: Option<String> = None;
        let mut created_env_file: Option<PathBuf> = None;

        if self.use_uds {
            // C1674: `params["env"]` carries ONLY whitelisted non-sensitive keys;
            // sensitive/extra keys go strictly via a `0600` NUL-delimited one-shot file
            // under `$XDG_RUNTIME_DIR` (never in `argv`, never in `herdr-core` `terminals.json`).
            let launch_argv = if sensitive_env.is_empty() {
                req.argv.clone()
            } else {
                let path = write_one_shot_env_file(&self.env, &req.job_id, &sensitive_env)?;
                let argv = one_shot_env_loader_argv(&path, &req.argv);
                created_env_file = Some(path);
                argv
            };
            let mut params = Map::new();
            params.insert("argv".to_string(), json!(launch_argv));
            params.insert("cwd".to_string(), json!(req.cwd.to_string_lossy()));
            params.insert("name".to_string(), json!(name));
            params.insert("env".to_string(), json!(safe_env));
            params.insert("labels".to_string(), json!(labels));
            params.insert("outlive_parent".to_string(), json!(true));
            params.insert("no_notify".to_string(), json!(true));
            if let Some(p) = &parent {
                params.insert("no_parent".to_string(), json!(false));
                params.insert("parent".to_string(), json!(p));
            } else {
                params.insert("no_parent".to_string(), json!(true));
            }
            let val = match self.uds_rpc("terminal.run", Value::Object(params)) {
                Ok(v) => v,
                Err(detail) => {
                    if let Some(p) = created_env_file.take() {
                        let _ = std::fs::remove_file(p);
                    }
                    return Err(super::launch_failed(format!(
                        "启动 subcli herdr pane 失败 ({name}): {detail}"
                    )));
                }
            };
            let raw = val.get("terminal").unwrap_or(&val);
            address = parse_terminal(raw).and_then(|t| t.address);
            term_name = parse_terminal(raw).and_then(|t| t.name);
        } else {
            // CLI fallback (`hc run --bg`): NEVER put any env values/secrets in CLI argv;
            // deliver `forward_env` strictly via the `0600` one-shot NUL-delimited file under `$XDG_RUNTIME_DIR`.
            let path = write_one_shot_env_file(&self.env, &req.job_id, &forward_env)?;
            let launch_argv = one_shot_env_loader_argv(&path, &req.argv);
            created_env_file = Some(path);
            let mut args: Vec<String> = vec![
                "run".to_string(),
                "--bg".to_string(),
                "--name".to_string(),
                name.clone(),
                "--cwd".to_string(),
                req.cwd.to_string_lossy().into_owned(),
            ];
            for (k, v) in &labels {
                args.push("--label".to_string());
                args.push(format!("{k}={v}"));
            }
            args.push("--".to_string());
            args.extend(launch_argv);

            let res = self.run_hc(&args);
            if res.status != Some(0) {
                if let Some(p) = created_env_file.take() {
                    let _ = std::fs::remove_file(p);
                }
                let detail = if !res.stderr.trim().is_empty() {
                    res.stderr.trim().to_string()
                } else if !res.stdout.trim().is_empty() {
                    res.stdout.trim().to_string()
                } else {
                    "hc run 失败".to_string()
                };
                return Err(super::launch_failed(format!(
                    "启动 subcli herdr pane 失败 ({name}): {detail}"
                )));
            }
            // Tolerate JSON or plain-text locator output.
            if let Ok(value) = serde_json::from_str::<Value>(res.stdout.trim()) {
                let raw = value.get("terminal").unwrap_or(&value);
                address = parse_terminal(raw).and_then(|t| t.address);
                term_name = parse_terminal(raw).and_then(|t| t.name);
            }
        }
        Ok(PaneLocator {
            backend: "herdr".to_string(),
            socket: None,
            session: None,
            window: None,
            pane_id: None,
            target: term_name.clone().or_else(|| address.clone()),
            herdr_address: address,
            herdr_name: term_name.or(Some(name)),
            project_root: Some(req.project_root.clone()),
            parent_name: Some(req.parent_name.clone()),
            job_id: Some(req.job_id.clone()),
            cli: None,
            labels,
        })
    }

    fn is_pane_alive(&self, locator: &PaneLocator) -> bool {
        if locator.cli.as_deref() == Some("native") {
            return false;
        }
        let terminals = self.list_terminals();
        // Exact addressing first: once that one terminal is found,
        // its liveness decides — a dead exact terminal is dead,
        // even if some other live terminal shares the job label.
        if let Some(target) = Self::locator_direct(locator)
            && let Some(hit) = terminals.iter().find(|terminal| {
                terminal.address.as_deref() == Some(target.as_str())
                    || terminal.name.as_deref() == Some(target.as_str())
            })
        {
            return hit.is_live();
        }
        match Self::locator_job_id(locator) {
            Some(job) => terminals
                .iter()
                .any(|t| t.labels.get("job").map(String::as_str) == Some(job.as_str()) && t.is_live()),
            None => false,
        }
    }

    fn kill_pane(&self, locator: &PaneLocator) -> bool {
        if let Some(job_id) = Self::locator_job_id(locator) {
            let _ = cleanup_one_shot_env_files_for_job(&self.env, &job_id);
        }
        let Some(target) = self.resolve_target(locator) else {
            return false;
        };
        if self.use_uds {
            if self
                .uds_rpc("terminal.kill", json!({ "terminal": target }))
                .is_err()
            {
                return false;
            }
            let _ = self.uds_rpc("terminal.rm", json!({ "terminal": target }));
            return true;
        }
        let res = self.run_hc(&["kill".to_string(), target.clone()]);
        if res.status != Some(0) {
            return false;
        }
        // Legacy: delete the stopped terminal record too; an rm
        // failure never breaks the kill success semantics.
        let _ = self.run_hc(&["rm".to_string(), target]);
        true
    }

    fn attach_info(&self, _project_root: &Path, meta: &SubcliJobMeta) -> SubcliAttachInfoResult {
        if is_native_copy_job(meta) {
            let wt = opt_str(&meta.worktree).map(str::to_string);
            return SubcliAttachInfoResult {
                job: meta.job.clone(),
                backend: "worktree".to_string(),
                worktree: wt.clone(),
                command: wt.map(|w| format!("worktree {w}")),
                ..SubcliAttachInfoResult::default()
            };
        }
        let target = opt_str(&meta.herdr_address)
            .or_else(|| opt_str(&meta.herdr_name))
            .map(str::to_string)
            .unwrap_or_else(|| meta.job.clone());
        SubcliAttachInfoResult {
            job: meta.job.clone(),
            backend: "herdr".to_string(),
            worktree: None,
            herdr_target: Some(target.clone()),
            tmux_socket: None,
            tmux_session: None,
            tmux_window: None,
            tmux_pane_id: None,
            command: Some(format!(
                "herdr: 只读观察 hc read {target}，或在面板 7320 只读查看（终端 {target}）"
            )),
            extra: Default::default(),
        }
    }

    fn capture_pane(&self, locator: &PaneLocator, lines: Option<usize>) -> String {
        let Some(target) = self.resolve_target(locator) else {
            return String::new();
        };
        if self.use_uds {
            let mut params = Map::new();
            params.insert("terminal".to_string(), json!(target));
            if let Some(n) = lines.filter(|n| *n > 0) {
                params.insert("lines".to_string(), json!(n));
            }
            return self
                .uds_rpc("terminal.read", Value::Object(params))
                .ok()
                .and_then(|v| {
                    v.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| v.as_str().map(str::to_string))
                })
                .unwrap_or_default();
        }
        let mut args: Vec<String> = vec!["read".to_string(), target];
        if let Some(n) = lines.filter(|n| *n > 0) {
            args.push("--lines".to_string());
            args.push(n.to_string());
        }
        let res = self.run_hc(&args);
        if res.status == Some(0) {
            res.stdout
        } else {
            String::new()
        }
    }

    fn probe_meta(&self, _project_root: &Path, meta: &SubcliJobMeta) -> PaneProbe {
        if is_native_copy_job(meta) {
            return PaneProbe::default();
        }
        let terminals = self.list_terminals();
        // Direct address: a present address wins; an empty-string
        // address suppresses the name and goes job-label only; a
        // missing address may use the stored name (legacy
        // `addressOf` null-vs-empty semantics).
        let direct: Option<String> = match opt_str(&meta.herdr_address) {
            Some(a) if a.trim().is_empty() => None,
            Some(a) => Some(a.trim().to_string()),
            None => opt_str(&meta.herdr_name)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let labels_job = opt_value(&meta.herdr_labels)
            .map(|l| l.job.clone())
            .filter(|s| !s.is_empty());
        let job_id = if meta.job.is_empty() {
            labels_job.clone().unwrap_or_default()
        } else {
            meta.job.clone()
        };
        let mut probe = PaneProbe {
            socket: opt_str(&meta.tmux_socket).map(str::to_string),
            session: opt_str(&meta.tmux_session).map(str::to_string),
            window: opt_str(&meta.tmux_window).map(str::to_string),
            window_name: opt_str(&meta.tmux_window).map(str::to_string),
            pane_id: opt_str(&meta.tmux_pane_id).map(str::to_string),
            ..PaneProbe::default()
        };
        let apply_hit = |probe: &mut PaneProbe, terminal: &HerdrTerminal| {
            probe.matched = true;
            probe.alive = terminal.is_live();
            probe.pane_dead = Some(!terminal.is_live());
            probe.job_option = terminal.labels.get("job").cloned();
        };
        if let Some(target) = &direct
            && let Some(hit) = terminals.iter().find(|terminal| {
                terminal.address.as_deref() == Some(target.as_str())
                    || terminal.name.as_deref() == Some(target.as_str())
            })
        {
            // Found by exact address: it alone decides (dead
            // stays dead; no fallback to another live terminal).
            apply_hit(&mut probe, hit);
            return probe;
        }
        if !job_id.is_empty()
            && let Some(hit) = terminals
                .iter()
                .find(|terminal| terminal.labels.get("job").map(String::as_str) == Some(job_id.as_str()))
        {
            apply_hit(&mut probe, hit);
        }
        probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            sha1_hex(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            sha1_hex(b""),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
    }

    #[test]
    fn terminal_name_cap() {
        assert_eq!(herdr_terminal_name_for_job("short"), "short");
        let long = "a".repeat(40);
        let name = herdr_terminal_name_for_job(&long);
        assert_eq!(name.chars().count(), 32);
        assert!(name.starts_with(&"a".repeat(23)));
    }
}
