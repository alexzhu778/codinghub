//! D-091 plugin subcommand forwarding: `plugins.conf` switch parsing,
//! manifest scanning, fail-closed conflict detection, realpath traversal
//! protection, and spawn passthrough with exit-code forwarding.
//! Mirrors `chub.mjs:2304-2578`.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Plugin manifest `apiVersion` constant.
pub const PLUGIN_API_VERSION: &str = "plugin-api-v1";

fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn valid_switch_key(name: &str) -> bool {
    name.strip_prefix("plugin_").is_some_and(valid_plugin_name)
        && name.len() > "plugin_".len()
}

/// Resolves the plugins directory.
pub fn resolve_plugins_dir(env: &HashMap<String, String>, cwd: &Path) -> PathBuf {
    if let Some(v) = crate::util::env_nonempty(env, "CODINGHUB_PLUGINS_DIR") {
        return crate::util::absolutize(cwd, Path::new(v.trim()));
    }
    let base = match crate::util::env_nonempty(env, "XDG_CONFIG_HOME") {
        Some(v) => PathBuf::from(v),
        None => crate::util::home_dir(env).join(".config"),
    };
    base.join("codinghub/plugins")
}

/// Parses `plugins.conf`; returns enabled switch keys (`plugin_<name>`).
pub fn parse_plugins_conf(text: &str) -> Vec<String> {
    let mut states: HashMap<String, bool> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        let value = line[eq + 1..].trim();
        if !valid_switch_key(key) {
            continue;
        }
        let enabled = match value {
            "1" => true,
            "0" => false,
            _ => continue,
        };
        if !states.contains_key(key) {
            order.push(key.to_string());
        }
        states.insert(key.to_string(), enabled);
    }
    order.into_iter().filter(|k| states.get(k) == Some(&true)).collect()
}

/// Extracts the top-level subcommand token exactly like `extractTopSubcommand`.
pub fn extract_top_subcommand(argv: &[String]) -> Option<String> {
    let value_flags = ["--lang", "--language", "--project-root"];
    let mut i = 0;
    while i < argv.len() {
        let token = &argv[i];
        if token.is_empty() {
            i += 1;
            continue;
        }
        if token == "--" {
            return None;
        }
        if token.starts_with('-') {
            let flag = token.split('=').next().unwrap_or(token.as_str());
            if value_flags.contains(&flag) {
                if !token.contains('=') {
                    i += 1;
                }
                i += 1;
                continue;
            }
            return None;
        }
        if token == "help" {
            return None;
        }
        return Some(token.clone());
    }
    None
}

#[derive(Debug, Clone)]
struct PluginEntry {
    name: String,
    root: PathBuf,
    config_dir: PathBuf,
    config_dir_name: String,
    overrides: Vec<(String, String)>,
    commands: Vec<(String, String)>,
}

fn string_map(value: &Value) -> Vec<(String, String)> {
    match value {
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect(),
        _ => Vec::new(),
    }
}

fn load_plugins(plugins_dir: &Path, enabled: &HashSet<String>) -> Vec<PluginEntry> {
    let Ok(entries) = std::fs::read_dir(plugins_dir) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            !name.starts_with('.') && valid_plugin_name(&name) && p.is_dir()
        })
        .collect();
    dirs.sort();
    let mut plugins = Vec::new();
    for config_dir in dirs {
        let dir_name = config_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let manifest_link = config_dir.join("plugin.json");
        if !manifest_link.exists() {
            continue;
        }
        let Ok(manifest_real) = std::fs::canonicalize(&manifest_link) else { continue };
        let Ok(text) = std::fs::read_to_string(&manifest_real) else { continue };
        let Ok(manifest) = serde_json::from_str::<Value>(&text) else { continue };
        if !manifest.is_object() {
            continue;
        }
        if manifest.get("apiVersion").and_then(Value::as_str) != Some(PLUGIN_API_VERSION) {
            continue;
        }
        let Some(switch_key) = manifest.get("switchKey").and_then(Value::as_str) else { continue };
        if !valid_switch_key(switch_key) || !enabled.contains(switch_key) {
            continue;
        }
        let root = manifest_real.parent().map(Path::to_path_buf).unwrap_or_else(|| config_dir.clone());
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| valid_plugin_name(n))
            .map(str::to_string)
            .unwrap_or_else(|| dir_name.clone());
        plugins.push(PluginEntry {
            name,
            root,
            config_dir: config_dir.clone(),
            config_dir_name: dir_name,
            overrides: string_map(manifest.get("overrides").unwrap_or(&Value::Null)),
            commands: string_map(manifest.get("commands").unwrap_or(&Value::Null)),
        });
    }
    plugins
}

/// Routing decision for the current invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginRoute {
    /// Fall through to the built-in CLI (with a debug reason).
    Core(String),
    /// Fail-closed error, exit 2.
    Error(String),
    /// Spawn the plugin target.
    Spawn(Box<SpawnRoute>),
}

/// A resolved plugin spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRoute {
    pub plugin_name: String,
    pub plugin_dir: PathBuf,
    pub plugin_config_dir: PathBuf,
    pub target_path: PathBuf,
    pub use_node: bool,
    pub argv: Vec<String>,
}

/// Resolves the plugin route for `argv` (all tokens after the program name).
pub fn resolve_route(argv: &[String], env: &HashMap<String, String>, cwd: &Path) -> PluginRoute {
    if crate::util::env_nonempty(env, "CODINGHUB_BYPASS_PLUGIN_OVERRIDE").is_some_and(|v| v.trim() == "1") {
        return PluginRoute::Core("bypass".to_string());
    }
    let plugins_dir = resolve_plugins_dir(env, cwd);
    let conf_path = match crate::util::env_nonempty(env, "CODINGHUB_PLUGINS_CONF") {
        Some(v) => crate::util::absolutize(cwd, Path::new(v.trim())),
        None => plugins_dir.join("plugins.conf"),
    };
    let Ok(conf_text) = std::fs::read_to_string(&conf_path) else {
        return PluginRoute::Core("missing-conf".to_string());
    };
    let enabled_list = parse_plugins_conf(&conf_text);
    if enabled_list.is_empty() {
        return PluginRoute::Core("none-enabled".to_string());
    }
    let enabled: HashSet<String> = enabled_list.into_iter().collect();
    let plugins = load_plugins(&plugins_dir, &enabled);
    if plugins.is_empty() {
        return PluginRoute::Core("no-valid-plugins".to_string());
    }

    // Build the route table with fail-closed conflict detection.
    let mut table: HashMap<String, (PluginEntry, String)> = HashMap::new();
    let mut seen_names: HashMap<String, PluginEntry> = HashMap::new();
    for plugin in &plugins {
        if let Some(prev) = seen_names.get(&plugin.name) {
            return PluginRoute::Error(format!(
                "plugin conflict: duplicate plugin name \"{}\" resolved from \"{}\" and \"{}\"",
                plugin.name, prev.config_dir_name, plugin.config_dir_name
            ));
        }
        seen_names.insert(plugin.name.clone(), plugin.clone());
        for (kind, entries) in [("overrides", &plugin.overrides), ("commands", &plugin.commands)] {
            for (cmd, target) in entries {
                if target.trim().is_empty() {
                    return PluginRoute::Error(format!("plugin conflict: invalid {kind} entry for \"{cmd}\" in plugin \"{}\"", plugin.name));
                }
                if let Some((prev_plugin, _)) = table.get(cmd) {
                    let via = if prev_plugin.name == plugin.name {
                        format!("plugin \"{}\" (duplicate declaration)", plugin.name)
                    } else {
                        format!("plugin \"{}\" and plugin \"{}\"", prev_plugin.name, plugin.name)
                    };
                    return PluginRoute::Error(format!("plugin conflict: top-level command \"{cmd}\" is declared by {via}"));
                }
                table.insert(cmd.clone(), (plugin.clone(), target.trim().to_string()));
            }
        }
    }

    let Some(cmd) = extract_top_subcommand(argv) else {
        return PluginRoute::Core("no-subcommand".to_string());
    };
    let Some((plugin, target)) = table.get(&cmd) else {
        return PluginRoute::Core("unmatched".to_string());
    };
    let plugin_dir = plugin.root.clone();
    let candidate = crate::util::absolutize(&plugin_dir, Path::new(target));
    if !candidate.exists() {
        return PluginRoute::Error(format!("plugin \"{}\" target for \"{cmd}\" does not exist: {target}", plugin.name));
    }
    let real_target = match std::fs::canonicalize(&candidate) {
        Ok(p) => p,
        Err(e) => {
            return PluginRoute::Error(format!("plugin \"{}\" target for \"{cmd}\" unresolvable: {target} ({e})", plugin.name));
        }
    };
    // Path-traversal guard: the realpath must stay strictly inside the
    // plugin root (symlink escapes included).
    let escaped = match real_target.strip_prefix(&plugin_dir) {
        Ok(rel) => rel.as_os_str().is_empty() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)),
        Err(_) => true,
    };
    if escaped {
        return PluginRoute::Error(format!("plugin \"{}\" target for \"{cmd}\" escapes plugin directory: {target}", plugin.name));
    }
    let ext = real_target.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "mjs" | "js" | "cjs") {
        return PluginRoute::Error(format!(
            "plugin \"{}\" target for \"{cmd}\" uses unsupported Node script (.{ext}): {target}",
            plugin.name
        ));
    }
    PluginRoute::Spawn(Box::new(SpawnRoute {
        plugin_name: plugin.name.clone(),
        plugin_dir: plugin.root.clone(),
        plugin_config_dir: plugin.config_dir.clone(),
        target_path: real_target,
        use_node: false,
        argv: argv.to_vec(),
    }))
}

/// Spawns the plugin target with inherited stdio and the D-091 env
/// injections; forwards the child exit code (128+signal on signals).
pub fn run_spawn(route: &SpawnRoute, env: &HashMap<String, String>, core_bin: &Path) -> i32 {
    let mut command = Command::new(&route.target_path);
    command.args(&route.argv);
    for (k, v) in env {
        command.env(k, v);
    }
    command.env("CODINGHUB_CORE_BIN", core_bin);
    command.env("CODINGHUB_PLUGIN_DIR", &route.plugin_dir);
    command.env("CODINGHUB_PLUGIN_CONFIG_DIR", &route.plugin_config_dir);
    match command.status() {
        Ok(status) => crate::run::exit_code_from_status(status),
        Err(e) => {
            eprintln!("codinghub: plugin \"{}\" failed to start: {e}", route.plugin_name);
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_plugin(dir: &Path, name: &str, manifest: Value) {
        let plugin_dir = dir.join(name);
        std::fs::create_dir_all(&plugin_dir).expect("mkdir");
        std::fs::write(plugin_dir.join("plugin.json"), serde_json::to_string(&manifest).expect("json")).expect("manifest");
    }

    #[test]
    fn conf_parsing_last_wins() {
        let enabled = parse_plugins_conf("# comment\nplugin_a=1\nplugin_b=0\nplugin_a=0\nplugin_c=1\nbad=1\nplugin_d=2\n");
        assert_eq!(enabled, vec!["plugin_c".to_string()]);
    }

    #[test]
    fn route_happy_and_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugins = dir.path().join("plugins");
        write_plugin(
            &plugins,
            "demo",
            serde_json::json!({
                "apiVersion": "plugin-api-v1",
                "switchKey": "plugin_demo",
                "name": "demo",
                "commands": { "demo-cmd": "run.sh" }
            }),
        );
        let demo_dir = plugins.join("demo");
        std::fs::write(demo_dir.join("run.sh"), "#!/bin/sh\nexit 7\n").expect("script");
        std::fs::write(plugins.join("plugins.conf"), "plugin_demo=1\n").expect("conf");
        let mut env = HashMap::new();
        env.insert("CODINGHUB_PLUGINS_DIR".to_string(), plugins.to_string_lossy().into_owned());
        match resolve_route(&["demo-cmd".to_string(), "x".to_string()], &env, dir.path()) {
            PluginRoute::Spawn(route) => {
                assert!(!route.use_node);
                assert_eq!(route.argv, vec!["demo-cmd".to_string(), "x".to_string()]);
            }
            other => panic!("expected spawn, got {other:?}"),
        }
        // traversal via ../ escape must fail closed with exit-2 style error
        write_plugin(
            &plugins,
            "evil",
            serde_json::json!({
                "apiVersion": "plugin-api-v1",
                "switchKey": "plugin_evil",
                "name": "evil",
                "commands": { "evil-cmd": "../outside.sh" }
            }),
        );
        std::fs::write(plugins.join("outside.sh"), "#!/bin/sh\n").expect("outside");
        std::fs::write(plugins.join("plugins.conf"), "plugin_demo=1\nplugin_evil=1\n").expect("conf2");
        match resolve_route(&["evil-cmd".to_string()], &env, dir.path()) {
            PluginRoute::Error(msg) => assert!(msg.contains("escapes plugin directory"), "{msg}"),
            other => panic!("expected error, got {other:?}"),
        }
        // bypass switch short-circuits everything
        env.insert("CODINGHUB_BYPASS_PLUGIN_OVERRIDE".to_string(), "1".to_string());
        assert_eq!(
            resolve_route(&["demo-cmd".to_string()], &env, dir.path()),
            PluginRoute::Core("bypass".to_string())
        );
    }

    #[test]
    fn conflict_is_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plugins = dir.path().join("plugins");
        for name in ["one", "two"] {
            write_plugin(
                &plugins,
                name,
                serde_json::json!({
                    "apiVersion": "plugin-api-v1",
                    "switchKey": format!("plugin_{name}"),
                    "name": name,
                    "commands": { "shared": "run.sh" }
                }),
            );
            std::fs::write(plugins.join(name).join("run.sh"), "x").expect("script");
        }
        std::fs::write(plugins.join("plugins.conf"), "plugin_one=1\nplugin_two=1\n").expect("conf");
        let mut env = HashMap::new();
        env.insert("CODINGHUB_PLUGINS_DIR".to_string(), plugins.to_string_lossy().into_owned());
        match resolve_route(&["shared".to_string()], &env, dir.path()) {
            PluginRoute::Error(msg) => assert!(msg.contains("plugin conflict"), "{msg}"),
            other => panic!("expected conflict, got {other:?}"),
        }
    }
}
