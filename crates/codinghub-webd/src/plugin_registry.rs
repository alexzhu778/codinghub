use crate::auth::{AuthResult, check_same_origin, json_resp};
use crate::guards::decode_uri_component;
use crate::static_dist::RespBody;
use codinghub_scaffold::allowlist::{for_browse, homedir};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const PLUGIN_API_VERSION: &str = "plugin-api-v1";
const PREREQ_HOOK_TIMEOUT: Duration = Duration::from_secs(5);
const LIFECYCLE_HOOK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HOOK_STDOUT_BYTES: usize = 256 * 1024;
const MAX_HOOK_STDERR_BYTES: usize = 4000;

#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub name: String, pub display_name: String, pub description: String, pub switch_key: String,
    pub enabled: bool, pub plugin_root: PathBuf, pub descriptor: Map<String, Value>, pub dir_name: String,
}

struct HookResult { ok: bool, stdout: String }

fn trunc(s: &str, max: usize) -> String { s.chars().take(max).collect() }
fn str_trimmed<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) }
fn err_resp(status: StatusCode, code: &str, msg: impl Into<String>) -> Response<RespBody> { json_resp(status, json!({ "ok": false, "code": code, "error": msg.into() }), &[]) }

pub fn is_valid_plugin_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}
pub fn is_valid_switch_key(key: &str) -> bool {
    key.strip_prefix("plugin_").is_some_and(|r| {
        let b = r.as_bytes();
        !b.is_empty() && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    })
}
fn is_valid_field_key(key: &str) -> bool { !key.is_empty() && key.len() <= 64 && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) }
pub fn match_toggle_plugin_path(pathname: &str) -> Option<&str> {
    let rest = pathname.strip_prefix("/_portal/api/plugins/")?.strip_suffix("/toggle")?;
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}
pub fn is_portal_plugins_registry_path(pathname: &str) -> bool { pathname == "/_portal/api/plugins" || match_toggle_plugin_path(pathname).is_some() }
pub fn is_unmatched_plugin_path(pathname: &str) -> bool { pathname.starts_with("/_portal/api/plugins/") || pathname == "/_portal/plugins" || pathname.starts_with("/_portal/plugins/") }
pub fn unmatched_plugin_not_found() -> Response<RespBody> { err_resp(StatusCode::NOT_FOUND, "not_found", "接口不存在") }

fn lexical_resolve(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path) };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp { Component::CurDir => {}, Component::ParentDir => { out.pop(); }, other => out.push(other.as_os_str()) }
    }
    if out.as_os_str().is_empty() { out.push("/"); }
    out
}

pub fn resolve_plugins_dir(explicit: Option<&str>, xdg_config_home: Option<&str>, home: Option<&Path>) -> PathBuf {
    if let Some(dir) = explicit.map(str::trim).filter(|s| !s.is_empty()) { return lexical_resolve(Path::new(dir)); }
    let root = xdg_config_home.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| home.map(Path::to_path_buf).unwrap_or_else(homedir).join(".config"));
    root.join("codinghub").join("plugins")
}
pub fn get_plugins_dir() -> PathBuf {
    resolve_plugins_dir(std::env::var("CODINGHUB_PLUGINS_DIR").ok().as_deref(), std::env::var("XDG_CONFIG_HOME").ok().as_deref(), None)
}

/// Parse `plugins.conf` stripping inline `# ...` comments; last duplicate line wins.
pub fn parse_plugins_conf_text(text: &str) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for raw_line in text.lines() {
        let code = raw_line.split_once('#').map_or(raw_line, |(c, _)| c).trim();
        let Some((k, v)) = code.split_once('=') else { continue };
        let (key, val) = (k.trim(), v.trim());
        if is_valid_switch_key(key) && (val == "0" || val == "1") { out.insert(key.to_string(), val == "1"); }
    }
    out
}
pub fn read_plugins_conf(plugins_dir: &Path) -> HashMap<String, bool> {
    fs::read_to_string(plugins_dir.join("plugins.conf")).map(|s| parse_plugins_conf_text(&s)).unwrap_or_default()
}

/// Parse `plugin_ovis` from `plugins.conf` text (`1`/`true` => true; `0`/`false`/absent => false; last line wins).
pub fn parse_plugin_ovis_enabled(text: &str) -> bool {
    let mut enabled = false;
    for raw_line in text.lines() {
        let code = raw_line.split_once('#').map_or(raw_line, |(c, _)| c).trim();
        let Some((k, v)) = code.split_once('=') else { continue };
        if k.trim() == "plugin_ovis" {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" => enabled = true,
                "0" | "false" => enabled = false,
                _ => {}
            }
        }
    }
    enabled
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OvisBootSyncOutcome {
    Skipped(&'static str),
    Started,
    Failed(String),
}

/// Sync `ovis.service` on `codinghub-webd` startup according to `plugins.conf`'s `plugin_ovis`.
pub async fn sync_ovis_service_on_startup_inner(
    plugins_dir: &Path,
    env: &HashMap<String, String>,
) -> OvisBootSyncOutcome {
    for flag in ["CODINGHUB_TEST", "CODINGHUB_SKIP_SCHEDULER", "CODINGHUB_OVIS_LIFECYCLE_DRY_RUN"] {
        if env.get(flag).is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true")) {
            return OvisBootSyncOutcome::Skipped("test_or_dry_run");
        }
    }
    let enabled = fs::read_to_string(plugins_dir.join("plugins.conf"))
        .map(|s| parse_plugin_ovis_enabled(&s))
        .unwrap_or(false);
    if !enabled {
        return OvisBootSyncOutcome::Skipped("plugin_ovis_disabled");
    }
    let systemctl = env.get("CODINGHUB_SYSTEMCTL_BIN").map(String::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("systemctl");
    let mut cmd = Command::new(systemctl);
    cmd.args(["--user", "start", "ovis.service"])
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => OvisBootSyncOutcome::Started,
        Ok(Ok(out)) => OvisBootSyncOutcome::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => OvisBootSyncOutcome::Skipped("no_systemctl"),
        Ok(Err(e)) => OvisBootSyncOutcome::Failed(e.to_string()),
        Err(_) => OvisBootSyncOutcome::Failed("systemctl_timeout".to_string()),
    }
}

/// Non-blocking startup hook called by `codinghub-webd` main.
pub fn sync_ovis_service_on_startup(plugins_dir: PathBuf, env: HashMap<String, String>) {
    tokio::spawn(async move {
        let outcome = sync_ovis_service_on_startup_inner(&plugins_dir, &env).await;
        match outcome {
            OvisBootSyncOutcome::Started => tracing::info!("ovis boot sync: started ovis.service (plugin_ovis=1)"),
            OvisBootSyncOutcome::Skipped(reason) => tracing::debug!(reason, "ovis boot sync skipped"),
            OvisBootSyncOutcome::Failed(err) => tracing::warn!(error = %err, "ovis boot sync failed"),
        }
    });
}

pub fn scan_installed_plugins(plugins_dir: &Path) -> Result<Vec<InstalledPlugin>, String> {
    let conf = read_plugins_conf(plugins_dir);
    let Ok(entries) = fs::read_dir(plugins_dir) else { return Ok(Vec::new()); };
    let (mut plugins, mut seen_names): (Vec<InstalledPlugin>, HashMap<String, String>) = (Vec::new(), HashMap::new());
    for entry in entries.flatten() {
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        if dir_name.is_empty() || dir_name.starts_with('.') || !is_valid_plugin_name(&dir_name) { continue; }
        let dir_path = plugins_dir.join(&dir_name);
        if !fs::metadata(&dir_path).is_ok_and(|m| m.is_dir()) { continue; }
        let Ok(manifest_real) = fs::canonicalize(dir_path.join("plugin.json")) else { continue };
        let Ok(raw) = fs::read_to_string(&manifest_real) else { continue };
        let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&raw) else { continue };
        if doc.get("apiVersion").and_then(Value::as_str) != Some(PLUGIN_API_VERSION) { continue; }
        let Some(switch_key) = doc.get("switchKey").and_then(Value::as_str).filter(|k| is_valid_switch_key(k)) else { continue };
        let name = doc.get("name").and_then(Value::as_str).filter(|n| is_valid_plugin_name(n)).unwrap_or(&dir_name).to_string();
        if let Some(prev) = seen_names.insert(name.clone(), dir_name.clone()) {
            return Err(format!("插件名冲突：目录 \"{prev}\" 与 \"{dir_name}\" 均解析为已安装插件 \"{name}\""));
        }
        let Some(plugin_root) = manifest_real.parent().map(Path::to_path_buf) else { continue };
        let display_name = str_trimmed(&doc, "displayName").or_else(|| str_trimmed(&doc, "title")).map(|s| trunc(s, 120)).unwrap_or_else(|| name.clone());
        let description = doc.get("description").and_then(Value::as_str).map(|s| trunc(s.trim(), 1000)).unwrap_or_default();
        plugins.push(InstalledPlugin {
            display_name, description, switch_key: switch_key.to_string(),
            enabled: conf.get(switch_key).copied().unwrap_or(false), name, plugin_root, descriptor: doc, dir_name,
        });
    }
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(plugins)
}

fn resolve_hook_file(plugin_root: &Path, raw_hook: &str) -> Result<PathBuf, &'static str> {
    let trimmed = raw_hook.trim();
    if plugin_root.as_os_str().is_empty() || trimmed.is_empty() { return Err("missing"); }
    let root_abs = lexical_resolve(plugin_root);
    let candidate = lexical_resolve(&root_abs.join(trimmed));
    if !candidate.starts_with(&root_abs) { return Err("escape"); }
    let hook_real = fs::canonicalize(&candidate).map_err(|_| "missing")?;
    let root_real = fs::canonicalize(&root_abs).unwrap_or(root_abs);
    if !hook_real.starts_with(&root_real) { return Err("escape"); }
    if !fs::metadata(&hook_real).map_err(|_| "unreadable")?.is_file() { return Err("not_file"); }
    Ok(hook_real)
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    let (mut out, mut buf) = (Vec::new(), [0u8; 4096]);
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 { break; }
        if out.len() < cap { out.extend_from_slice(&buf[..(cap - out.len()).min(n)]); }
    }
    out
}

async fn run_plugin_hook(hook_real: &Path, cwd: &Path, payload: &Value, timeout: Duration) -> HookResult {
    let ext = hook_real.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "mjs" | "js" | "cjs") {
        return HookResult { ok: false, stdout: String::new() };
    }
    let mut cmd = Command::new(hook_real);
    cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else { return HookResult { ok: false, stdout: String::new() }; };
    let body = serde_json::to_vec(payload).unwrap_or_default();
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move { let _ = stdin.write_all(&body).await; let _ = stdin.shutdown().await; });
    }
    let stdout_fut = child.stdout.take().map(|s| read_capped(s, MAX_HOOK_STDOUT_BYTES));
    let stderr_fut = child.stderr.take().map(|s| read_capped(s, MAX_HOOK_STDERR_BYTES));
    let res = tokio::time::timeout(timeout, async {
        let (out_bytes, _) = tokio::join!(
            async { match stdout_fut { Some(f) => f.await, None => Vec::new() } },
            async { match stderr_fut { Some(f) => f.await, None => Vec::new() } },
        );
        (child.wait().await, out_bytes)
    }).await;
    match res {
        Ok((Ok(status), out_bytes)) => HookResult { ok: status.success(), stdout: String::from_utf8_lossy(&out_bytes).into_owned() },
        _ => { let _ = child.kill().await; HookResult { ok: false, stdout: String::new() } }
    }
}

fn sanitize_str_list(raw: Option<&Value>, max_items: usize, max_len: usize) -> Vec<Value> {
    raw.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).take(max_items).map(|s| Value::String(trunc(s, max_len))).collect()
}
fn sanitize_guide(raw: Option<&Value>) -> String { raw.and_then(Value::as_str).map(|s| trunc(s.trim(), 1024)).unwrap_or_default() }
fn extract_read_state_prereq(parsed: &Value) -> Option<Value> {
    let obj = parsed.as_object()?;
    let src = obj.get("prerequisites").and_then(Value::as_object)
        .or_else(|| (obj.contains_key("ready") || obj.contains_key("missing") || obj.contains_key("guide")).then_some(obj))?;
    Some(json!({ "ready": src.get("ready").and_then(Value::as_bool) != Some(false), "missing": sanitize_str_list(src.get("missing"), 32, 240), "guide": sanitize_guide(src.get("guide")) }))
}
fn extract_status_prereq(parsed: Option<&Value>) -> Value {
    let Some(obj) = parsed.and_then(Value::as_object) else { return json!({ "ready": false, "missing": [], "guide": "" }); };
    json!({ "ready": obj.get("ready").and_then(Value::as_bool).unwrap_or(false), "missing": sanitize_str_list(obj.get("missingDeps"), 32, 240), "guide": sanitize_guide(obj.get("installHint")) })
}

pub async fn read_plugin_prerequisites(plugin: &InstalledPlugin) -> Value {
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let payload = json!({ "projectRoot": project_root.to_string_lossy() });
    let read_state = plugin.descriptor.get("initializerExtension").and_then(Value::as_object).and_then(|e| str_trimmed(e, "readStateHook"));
    if let Some(raw_hook) = read_state && let Ok(hook_real) = resolve_hook_file(&plugin.plugin_root, raw_hook) {
        let res = run_plugin_hook(&hook_real, &plugin.plugin_root, &payload, PREREQ_HOOK_TIMEOUT).await;
        if res.ok && let Ok(parsed) = serde_json::from_str::<Value>(res.stdout.trim()) && let Some(ext) = extract_read_state_prereq(&parsed) {
            return ext;
        }
    }
    let status_hook = plugin.descriptor.get("viewportExtension").and_then(Value::as_object).and_then(|e| str_trimmed(e, "statusHook"));
    if let Some(raw_hook) = status_hook {
        let Ok(hook_real) = resolve_hook_file(&plugin.plugin_root, raw_hook) else { return json!({ "ready": true, "missing": [], "guide": "" }); };
        let res = run_plugin_hook(&hook_real, &plugin.plugin_root, &payload, PREREQ_HOOK_TIMEOUT).await;
        let parsed = res.ok.then(|| serde_json::from_str::<Value>(res.stdout.trim()).ok()).flatten();
        return extract_status_prereq(parsed.as_ref());
    }
    json!({ "ready": true, "missing": [], "guide": "" })
}

fn public_plugin_json(plugin: &InstalledPlugin, enabled: bool, prerequisites: Value) -> Value {
    json!({ "name": plugin.name, "displayName": plugin.display_name, "description": plugin.description, "switchKey": plugin.switch_key, "enabled": enabled, "prerequisites": prerequisites })
}

pub async fn list_installed_plugins(plugins_dir: &Path) -> Result<Vec<Value>, String> {
    let plugins = scan_installed_plugins(plugins_dir)?;
    let mut out = Vec::with_capacity(plugins.len());
    for plugin in &plugins { out.push(public_plugin_json(plugin, plugin.enabled, read_plugin_prerequisites(plugin).await)); }
    Ok(out)
}
fn write_plugins_conf_atomic(plugins_dir: &Path, content: &str) -> std::io::Result<()> {
    fs::create_dir_all(plugins_dir)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let tmp = plugins_dir.join(format!(".plugins.conf.tmp-{}-{nanos}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, plugins_dir.join("plugins.conf"))
    })();
    if res.is_err() { let _ = fs::remove_file(&tmp); }
    res
}

pub fn build_updated_conf_text(raw_text: &str, switch_key: &str, enabled_value: bool) -> String {
    let value = if enabled_value { "1" } else { "0" };
    if raw_text.is_empty() { return format!("{switch_key}={value}\n"); }
    let has_trailing = raw_text.ends_with('\n');
    let lines: Vec<&str> = raw_text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let match_idx: Vec<usize> = lines.iter().enumerate().filter_map(|(i, line)| {
        let code = line.split_once('#').map_or(*line, |(c, _)| c).trim_start();
        code.strip_prefix(switch_key).is_some_and(|rest| rest.trim_start().starts_with('=')).then_some(i)
    }).collect();
    if match_idx.is_empty() {
        return format!("{raw_text}{}{switch_key}={value}\n", if has_trailing { "" } else { "\n" });
    }
    let last = *match_idx.last().unwrap();
    let drop_set: HashSet<usize> = match_idx[..match_idx.len() - 1].iter().copied().collect();
    lines.iter().enumerate().filter_map(|(i, line)| {
        if i == last { Some(format!("{switch_key}={value}")) } else if drop_set.contains(&i) { None } else { Some((*line).to_string()) }
    }).collect::<Vec<_>>().join("\n")
}

pub async fn toggle_plugin_switch(plugins_dir: &Path, plugin_name: &str, enabled: bool) -> (StatusCode, Value) {
    let plugins = match scan_installed_plugins(plugins_dir) {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "plugin_scan_failed", "error": e })),
    };
    let Some(plugin) = plugins.iter().find(|p| p.name == plugin_name) else {
        return (StatusCode::NOT_FOUND, json!({ "ok": false, "code": "not_found", "error": "插件未安装" }));
    };
    let mut prereq = None;
    if enabled {
        let p = read_plugin_prerequisites(plugin).await;
        if p.get("ready").and_then(Value::as_bool) == Some(false) {
            return (StatusCode::PRECONDITION_FAILED, json!({ "ok": false, "code": "prerequisites_not_met", "error": "前置条件未满足", "prerequisites": p }));
        }
        prereq = Some(p);
    }
    let (existed, original) = match fs::read_to_string(plugins_dir.join("plugins.conf")) { Ok(s) => (true, s), Err(_) => (false, String::new()) };
    if write_plugins_conf_atomic(plugins_dir, &build_updated_conf_text(&original, &plugin.switch_key, enabled)).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "plugins_conf_write_failed", "error": "写入 plugins.conf 失败" }));
    }
    let hook_name = if enabled { "onEnable" } else { "onDisable" };
    let raw_hook = plugin.descriptor.get("lifecycleHooks").and_then(Value::as_object).and_then(|h| str_trimmed(h, hook_name));
    if let Some(raw_hook) = raw_hook {
        let hook_ok = match resolve_hook_file(&plugin.plugin_root, raw_hook) {
            Ok(hook_real) => run_plugin_hook(&hook_real, &plugin.plugin_root, &json!({ "action": hook_name, "pluginName": plugin.name, "enabled": enabled }), LIFECYCLE_HOOK_TIMEOUT).await.ok,
            Err(_) => false,
        };
        if !hook_ok {
            let _ = write_plugins_conf_atomic(plugins_dir, if existed { &original } else { "" });
            let mut body = json!({ "ok": false, "code": "lifecycle_hook_failed", "error": "插件生命周期钩子执行失败" });
            if let Some(p) = prereq && let Some(m) = body.as_object_mut() { m.insert("prerequisites".into(), p); }
            return (StatusCode::INTERNAL_SERVER_ERROR, body);
        }
    }
    let final_prereq = match prereq { Some(p) => p, None => read_plugin_prerequisites(plugin).await };
    (StatusCode::OK, json!({ "ok": true, "plugin": public_plugin_json(plugin, enabled, final_prereq) }))
}

fn sanitize_field(field: &Value) -> Option<Value> {
    let f = field.as_object()?;
    let key = str_trimmed(f, "key").or_else(|| str_trimmed(f, "name"))?;
    if !is_valid_field_key(key) { return None; }
    let label = f.get("label").or_else(|| f.get("title")).and_then(Value::as_str).unwrap_or(key);
    let raw = f.get("type").and_then(Value::as_str).unwrap_or("");
    let norm = if raw == "string" { "text" } else { raw };
    let ftype = if matches!(norm, "text" | "textarea" | "select" | "checkbox" | "number" | "password") { norm } else { "text" };
    let mut out = json!({ "key": key, "label": trunc(label, 120), "type": ftype });
    let m = out.as_object_mut().unwrap();
    if let Some(ph) = f.get("placeholder").and_then(Value::as_str) { m.insert("placeholder".into(), json!(trunc(ph, 200))); }
    if let Some(opts) = f.get("options").and_then(Value::as_array) {
        let items: Vec<Value> = opts.iter().take(50).filter_map(|o| {
            if let Some(s) = o.as_str() { let t = trunc(s, 100); Some(json!({ "value": t, "label": t })) }
            else {
                let obj = o.as_object()?;
                let v = trunc(obj.get("value").or_else(|| obj.get("id")).and_then(Value::as_str).unwrap_or(""), 100);
                let l = trunc(obj.get("label").or_else(|| obj.get("title")).and_then(Value::as_str).unwrap_or(&v), 100);
                Some(json!({ "value": v, "label": l }))
            }
        }).collect();
        m.insert("options".into(), Value::Array(items));
    }
    if let Some(d) = f.get("default") && (d.is_string() || d.is_number() || d.is_boolean()) { m.insert("default".into(), d.clone()); }
    if f.get("required").and_then(Value::as_bool) == Some(true) { m.insert("required".into(), json!(true)); }
    Some(out)
}

fn sanitize_seat(seat: &Value) -> Option<Value> {
    if let Some(s) = seat.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let short = trunc(s, 100); return Some(json!({ "id": short, "label": short }));
    }
    let obj = seat.as_object()?;
    let id = str_trimmed(obj, "id").or_else(|| str_trimmed(obj, "name")).or_else(|| str_trimmed(obj, "key")).filter(|s| s.len() <= 100)?;
    let label = obj.get("label").or_else(|| obj.get("title")).and_then(Value::as_str).unwrap_or(id);
    let mut out = json!({ "id": id, "label": trunc(label, 120) });
    if let Some(d) = str_trimmed(obj, "description") { out.as_object_mut().unwrap().insert("description".into(), json!(trunc(d, 240))); }
    Some(out)
}

fn sanitize_disabled_when(raw: Option<&Value>) -> Option<Value> {
    let mut out = Map::new();
    for (rk, rv) in raw.and_then(Value::as_object)? {
        if out.len() >= 16 { break; }
        let (key, Some(arr)) = (rk.trim(), rv.as_array()) else { continue };
        if !is_valid_field_key(key) { continue; }
        let vals: Vec<Value> = arr.iter().filter_map(Value::as_str).take(50).map(|s| json!(trunc(s, 100))).collect();
        if !vals.is_empty() { out.insert(key.to_string(), Value::Array(vals)); }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn sanitize_seat_columns(seat_schema: Option<&Value>) -> Vec<Value> {
    let Some(items) = seat_schema.and_then(|s| s.get("items")).and_then(Value::as_object) else { return Vec::new(); };
    let Some(props) = items.get("properties").and_then(Value::as_object) else { return Vec::new(); };
    let req: HashSet<&str> = items.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let mut cols = Vec::new();
    for (rk, pv) in props {
        if cols.len() >= 16 { break; }
        let (key, Some(p)) = (rk.trim(), pv.as_object()) else { continue };
        if !is_valid_field_key(key) { continue; }
        let title = trunc(p.get("title").or_else(|| p.get("label")).and_then(Value::as_str).unwrap_or(key), 120);
        let ctype = str_trimmed(p, "type").map(|s| trunc(s, 32)).unwrap_or_else(|| "string".into());
        let mut col = json!({ "key": key, "title": title, "type": ctype, "required": req.contains(key) });
        let m = col.as_object_mut().unwrap();
        if let Some(en) = p.get("enum").and_then(Value::as_array) {
            let vals: Vec<Value> = en.iter().filter_map(Value::as_str).take(50).map(|s| json!(trunc(s, 100))).collect();
            if !vals.is_empty() { m.insert("enum".into(), Value::Array(vals)); }
        }
        if let Some(d) = p.get("default") && (d.is_string() || d.is_number() || d.is_boolean()) { m.insert("default".into(), d.clone()); }
        if let Some(ph) = p.get("placeholder").and_then(Value::as_str) { m.insert("placeholder".into(), json!(trunc(ph, 200))); }
        if p.get("readOnly").and_then(Value::as_bool) == Some(true) { m.insert("readOnly".into(), json!(true)); }
        if p.get("deprecated").and_then(Value::as_bool) == Some(true) { m.insert("deprecated".into(), json!(true)); }
        if let Some(dw) = sanitize_disabled_when(p.get("disabledWhen")) { m.insert("disabledWhen".into(), dw); }
        cols.push(col);
    }
    cols
}

pub fn is_project_scoped_initializer_extension(ext: &Value) -> bool {
    let Some(obj) = ext.as_object() else { return false };
    str_trimmed(obj, "postInitHook").is_some()
        || ["fields", "projectFields", "seatColumns", "seats"].iter().any(|k| obj.get(*k).and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
        || !sanitize_seat_columns(obj.get("seatSchema")).is_empty()
}

fn sanitize_initializer_extension(name: &str, ext: &Map<String, Value>) -> Value {
    let raw_fields = ext.get("fields").and_then(Value::as_array).or_else(|| ext.get("projectFields").and_then(Value::as_array));
    json!({
        "pluginName": name, "title": str_trimmed(ext, "title").map(|s| trunc(s, 120)).unwrap_or_else(|| name.into()),
        "description": ext.get("description").and_then(Value::as_str).map(|s| trunc(s, 500)).unwrap_or_default(),
        "fields": raw_fields.into_iter().flatten().take(50).filter_map(sanitize_field).collect::<Vec<_>>(),
        "seats": ext.get("seats").and_then(Value::as_array).into_iter().flatten().take(100).filter_map(sanitize_seat).collect::<Vec<_>>(),
        "seatColumns": sanitize_seat_columns(ext.get("seatSchema")),
    })
}

async fn read_plugin_initial_state(plugin: &InstalledPlugin, ext: &Map<String, Value>, project_root: &Path) -> Option<Value> {
    let hook_real = resolve_hook_file(&plugin.plugin_root, str_trimmed(ext, "readStateHook")?).ok()?;
    let base = project_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let res = run_plugin_hook(&hook_real, &plugin.plugin_root, &json!({ "projectName": base, "projectSlug": base, "projectRoot": project_root.to_string_lossy() }), PREREQ_HOOK_TIMEOUT).await;
    let obj_val = res.ok.then(|| serde_json::from_str::<Value>(res.stdout.trim()).ok()).flatten()?;
    let obj = obj_val.as_object()?;
    let mut out = json!({
        "enabled": obj.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "config": obj.get("config").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
        "seats": obj.get("seats").or_else(|| obj.get("externalSeats")).filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
    });
    if let Some(raw_blocks) = obj.get("copyBlocks").and_then(Value::as_array) {
        let blocks: Vec<Value> = raw_blocks.iter().enumerate().take(20).filter_map(|(idx, item)| {
            let b = item.as_object()?;
            let (title, content) = (str_trimmed(b, "title")?, b.get("content").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?);
            let id = str_trimmed(b, "id").map(|s| trunc(s, 80)).unwrap_or_else(|| format!("block-{idx}"));
            let mut blk = json!({ "id": id, "title": trunc(title, 120), "content": trunc(content, 16384) });
            for (k, max) in [("group", 120), ("subtitle", 240), ("badge", 48)] {
                if let Some(v) = str_trimmed(b, k) { blk.as_object_mut().unwrap().insert(k.into(), json!(trunc(v, max))); }
            }
            Some(blk)
        }).collect();
        if !blocks.is_empty() { out.as_object_mut().unwrap().insert("copyBlocks".into(), Value::Array(blocks)); }
    }
    if let Some(pr) = obj.get("prerequisites") {
        let p_obj = pr.as_object();
        let mut p_out = json!({ "ready": p_obj.and_then(|m| m.get("ready")).and_then(Value::as_bool) != Some(false), "missing": sanitize_str_list(p_obj.and_then(|m| m.get("missing")), 12, 240) });
        let guide = sanitize_guide(p_obj.and_then(|m| m.get("guide")));
        if !guide.is_empty() { p_out.as_object_mut().unwrap().insert("guide".into(), json!(guide)); }
        out.as_object_mut().unwrap().insert("prerequisites".into(), p_out);
    }
    Some(out)
}

pub async fn list_initializer_plugin_extensions(plugins_dir: &Path, project_root: Option<&Path>) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for plugin in &scan_installed_plugins(plugins_dir)? {
        if !plugin.enabled { continue; }
        let Some(ext_val) = plugin.descriptor.get("initializerExtension").filter(|v| is_project_scoped_initializer_extension(v)) else { continue };
        let Some(ext) = ext_val.as_object() else { continue };
        let mut item = sanitize_initializer_extension(&plugin.name, ext);
        if let Some(root) = project_root && let Some(state) = read_plugin_initial_state(plugin, ext, root).await {
            item.as_object_mut().unwrap().insert("initialState".into(), state);
        }
        out.push(item);
    }
    Ok(out)
}

pub async fn handle_init_plugins_api(plugins_dir: &Path, query: Option<&str>) -> Response<RespBody> {
    let dir_param = query.unwrap_or("").split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "dir").then(|| decode_uri_component(&v.replace('+', " ")).unwrap_or_default())
    }).map(|s| s.trim().to_string()).unwrap_or_default();
    let project_root = if dir_param.is_empty() { None } else {
        let expanded = if dir_param == "~" { homedir() } else if let Some(r) = dir_param.strip_prefix("~/") { homedir().join(r) } else { PathBuf::from(&dir_param) };
        let guard = for_browse(&expanded);
        guard.ok.then_some(guard.resolved).flatten().filter(|p| p.exists())
    };
    match list_initializer_plugin_extensions(plugins_dir, project_root.as_deref()).await {
        Ok(list) => json_resp(StatusCode::OK, Value::Array(list), &[]),
        Err(e) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": e }), &[]),
    }
}

pub async fn handle_portal_plugins_registry_bytes(
    plugins_dir: &Path, method: &Method, headers: &HeaderMap, pathname: &str, body_bytes: &[u8], auth: &AuthResult, max_body_bytes: usize,
) -> Response<RespBody> {
    if !auth.authenticated { return err_resp(StatusCode::UNAUTHORIZED, "unauthorized", "未鉴权：请先完成门户设备白名单认证"); }
    if pathname == "/_portal/api/plugins" {
        if !matches!(*method, Method::GET | Method::HEAD) { return err_resp(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "仅支持 GET"); }
        return match list_installed_plugins(plugins_dir).await {
            Ok(plugins) => json_resp(StatusCode::OK, json!({ "ok": true, "plugins": plugins }), &[]),
            Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "plugin_list_failed", e),
        };
    }
    let Some(raw_name) = match_toggle_plugin_path(pathname) else { return unmatched_plugin_not_found(); };
    if *method != Method::POST { return err_resp(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "仅支持 POST"); }
    if auth.role == "watch" { return err_resp(StatusCode::FORBIDDEN, "forbidden_watch_role", "只读观察设备无权切换插件"); }
    if let Err(reason) = check_same_origin(method, headers) { return err_resp(StatusCode::FORBIDDEN, "invalid_origin", reason); }
    let Some(plugin_name) = decode_uri_component(raw_name) else { return err_resp(StatusCode::BAD_REQUEST, "invalid_plugin_name", "非法插件名"); };
    if body_bytes.len() > max_body_bytes { return err_resp(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体超过大小限制"); }
    let Ok(body) = serde_json::from_slice::<Value>(body_bytes) else { return err_resp(StatusCode::BAD_REQUEST, "invalid_json", "非法 JSON 请求体"); };
    let Some(enabled) = body.as_object().and_then(|o| o.get("enabled")).and_then(Value::as_bool) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_body", "请求体必须为 JSON 对象且包含布尔字段 enabled");
    };
    let (status, payload) = toggle_plugin_switch(plugins_dir, &plugin_name, enabled).await;
    json_resp(status, payload, &[])
}

pub async fn handle_portal_plugins_registry_api(
    plugins_dir: &Path, req: Request<Incoming>, auth: &AuthResult, max_body_bytes: usize,
) -> Response<RespBody> {
    let (method, headers, pathname) = (req.method().clone(), req.headers().clone(), req.uri().path().to_string());
    if !auth.authenticated {
        return handle_portal_plugins_registry_bytes(plugins_dir, &method, &headers, &pathname, &[], auth, max_body_bytes).await;
    }
    let mut acc = Vec::new();
    if method == Method::POST {
        let mut body = req.into_body();
        let read_res = tokio::time::timeout(crate::proxy::BODY_READ_TIMEOUT, async {
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else { return Err(err_resp(StatusCode::BAD_REQUEST, "invalid_json", "非法 JSON 请求体")); };
                if let Some(d) = frame.data_ref() {
                    if acc.len() + d.len() > max_body_bytes { return Err(err_resp(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体超过大小限制")); }
                    acc.extend_from_slice(d);
                }
            }
            Ok(())
        }).await;
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(_) => return err_resp(StatusCode::REQUEST_TIMEOUT, "body_read_timeout", "读取请求体超时"),
        }
    }
    handle_portal_plugins_registry_bytes(plugins_dir, &method, &headers, &pathname, &acc, auth, max_body_bytes).await
}
