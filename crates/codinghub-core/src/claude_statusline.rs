use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const BACKUP_FILE_NAME: &str = "codinghub-statusline-backup.json";
const BACKUP_META_VERSION: u32 = 1;
const CHAIN_FLAG: &str = "--chain";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatuslinePaths {
    #[serde(rename = "homeDir")]
    pub home_dir: String,
    #[serde(rename = "configDir")]
    pub config_dir: String,
    #[serde(rename = "settingsPath")]
    pub settings_path: String,
    #[serde(rename = "backupPath")]
    pub backup_path: String,
    #[serde(rename = "hookPath")]
    pub hook_path: String,
    #[serde(rename = "rateLimitsPath")]
    pub rate_limits_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupMeta {
    version: u32,
    #[serde(rename = "installedAt")]
    installed_at: String,
    #[serde(rename = "settingsExisted")]
    settings_existed: bool,
    #[serde(rename = "originalSettingsRaw")]
    original_settings_raw: Option<String>,
    #[serde(rename = "previousStatusLine")]
    previous_status_line: Option<Value>,
    #[serde(rename = "chainedCommand")]
    chained_command: Option<String>,
}

pub fn shell_quote_single(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '@'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn unquote_single_token(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return t[1..t.len() - 1].replace("'\\''", "'");
    }
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return t[1..t.len() - 1].replace("\\\"", "\"");
    }
    t.to_string()
}

pub fn extract_chained_command(command: &str) -> Option<String> {
    let idx = command.find(CHAIN_FLAG)?;
    let after = command[idx + CHAIN_FLAG.len()..].trim();
    if after.is_empty() {
        return None;
    }
    Some(unquote_single_token(after))
}

fn is_our_hook_command(command: &str, hook_path: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    let quoted = shell_quote_single(hook_path);
    trimmed == hook_path
        || trimmed == quoted
        || trimmed.starts_with(&format!("{hook_path} "))
        || trimmed.starts_with(&format!("{quoted} "))
        || trimmed.contains("claude-statusline-hook.sh")
}

pub fn resolve_statusline_paths(
    home_override: Option<&str>,
    config_dir_override: Option<&str>,
    hook_override: Option<&str>,
    env: &HashMap<String, String>,
    repo_root: &Path,
) -> StatuslinePaths {
    let home_dir = home_override
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(crate::real_os_home_dir)
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let config_dir = config_dir_override
        .map(PathBuf::from)
        .or_else(|| {
            env.get("CLAUDE_CONFIG_DIR")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home_dir.join(".claude"));

    let hook_path = hook_override
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("scripts").join("claude-statusline-hook.sh"));

    StatuslinePaths {
        home_dir: home_dir.to_string_lossy().into_owned(),
        config_dir: config_dir.to_string_lossy().into_owned(),
        settings_path: config_dir.join("settings.json").to_string_lossy().into_owned(),
        backup_path: config_dir.join(BACKUP_FILE_NAME).to_string_lossy().into_owned(),
        hook_path: hook_path.to_string_lossy().into_owned(),
        rate_limits_path: config_dir
            .join("codinghub-rate-limits.json")
            .to_string_lossy()
            .into_owned(),
    }
}

fn atomic_write(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, content.as_bytes()).map_err(|e| format!("写临时文件失败: {e}"))?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("原子替换文件失败: {e}")
    })?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    Ok(())
}

pub fn get_status(paths: &StatuslinePaths) -> Result<Value, String> {
    let settings_path = Path::new(&paths.settings_path);
    let backup_path = Path::new(&paths.backup_path);
    let rate_limits_path = Path::new(&paths.rate_limits_path);
    let hook_path = Path::new(&paths.hook_path);

    let settings_exists = settings_path.is_file();
    let backup_exists = backup_path.is_file();
    let rate_limits_exists = rate_limits_path.is_file();
    let hook_exists = hook_path.is_file();

    let mut current_command: Option<String> = None;
    let mut installed = false;
    let mut chained_command: Option<String> = None;

    if settings_exists {
        let raw = std::fs::read_to_string(settings_path)
            .map_err(|e| format!("读取 settings.json 失败: {e}"))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("解析 settings.json 失败: {e}"))?;
        if let Some(cmd) = parsed
            .get("statusLine")
            .and_then(|s| s.get("command"))
            .and_then(|v| v.as_str())
        {
            current_command = Some(cmd.to_string());
            if is_our_hook_command(cmd, &paths.hook_path) {
                installed = true;
                chained_command = extract_chained_command(cmd);
            }
        }
    }

    Ok(json!({
        "ok": true,
        "installed": installed,
        "settingsExists": settings_exists,
        "backupExists": backup_exists,
        "rateLimitsExists": rate_limits_exists,
        "hookExists": hook_exists,
        "currentCommand": current_command,
        "chainedCommand": chained_command,
        "paths": paths,
    }))
}

pub fn install(paths: &StatuslinePaths) -> Result<Value, String> {
    let settings_path = Path::new(&paths.settings_path);
    let backup_path = Path::new(&paths.backup_path);

    let settings_existed = settings_path.is_file();
    let original_raw = if settings_existed {
        Some(
            std::fs::read_to_string(settings_path)
                .map_err(|e| format!("读取 settings.json 失败: {e}"))?,
        )
    } else {
        None
    };

    let mut settings_obj: Map<String, Value> = match original_raw.as_deref() {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| format!("settings.json 语法损坏，拒绝修改: {e}"))?
            .as_object()
            .cloned()
            .ok_or_else(|| "settings.json 顶层必须是 JSON 对象".to_string())?,
        _ => Map::new(),
    };

    let previous_status_line = settings_obj.get("statusLine").cloned();
    let prev_cmd = previous_status_line
        .as_ref()
        .and_then(|v| v.get("command"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let chained_command = match prev_cmd.as_deref() {
        Some(cmd) if is_our_hook_command(cmd, &paths.hook_path) => extract_chained_command(cmd),
        Some(cmd) => Some(cmd.to_string()),
        None => None,
    };

    if !backup_path.is_file() {
        let meta = BackupMeta {
            version: BACKUP_META_VERSION,
            installed_at: chrono::Utc::now().to_rfc3339(),
            settings_existed,
            original_settings_raw: original_raw.clone(),
            previous_status_line,
            chained_command: chained_command.clone(),
        };
        let meta_str = format!(
            "{}\n",
            serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?
        );
        atomic_write(backup_path, &meta_str, 0o600)?;
    }

    let hook_quoted = shell_quote_single(&paths.hook_path);
    let new_command = match chained_command.as_deref() {
        Some(chain) => format!("{hook_quoted} {CHAIN_FLAG} {}", shell_quote_single(chain)),
        None => hook_quoted,
    };

    let prev_type_ok = settings_obj
        .get("statusLine")
        .and_then(|v| v.get("type"))
        .and_then(|v| v.as_str())
        == Some("command");
    let already_installed = settings_existed
        && prev_type_ok
        && prev_cmd.as_deref() == Some(new_command.as_str());
    let changed = !already_installed;

    if changed {
        settings_obj.insert(
            "statusLine".to_string(),
            json!({
                "type": "command",
                "command": new_command,
            }),
        );

        let out_str = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(settings_obj)).map_err(|e| e.to_string())?
        );
        atomic_write(settings_path, &out_str, 0o600)?;
    }

    Ok(json!({
        "ok": true,
        "action": "install",
        "installed": true,
        "changed": changed,
        "alreadyInstalled": already_installed,
        "command": new_command,
        "chainedCommand": chained_command,
        "paths": paths,
    }))
}

fn stable_json(value: &Value) -> String {
    match value {
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(stable_json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let pairs: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_default();
                    format!("{ks}:{}", stable_json(&map[k]))
                })
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
        _ => serde_json::to_string(value).unwrap_or_default(),
    }
}

pub fn uninstall(paths: &StatuslinePaths) -> Result<Value, String> {
    let settings_path = Path::new(&paths.settings_path);
    let backup_path = Path::new(&paths.backup_path);

    let mut restored = false;
    let mut removed_settings = false;
    let mut byte_exact_restore = false;
    let mut restored_from_backup = false;

    if backup_path.is_file() {
        let raw_meta = std::fs::read_to_string(backup_path)
            .map_err(|e| format!("读取备份文件失败: {e}"))?;
        let meta: BackupMeta = serde_json::from_str(&raw_meta)
            .map_err(|e| format!("解析备份文件失败: {e}"))?;

        let current_obj: Option<Map<String, Value>> = if settings_path.is_file() {
            std::fs::read_to_string(settings_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.as_object().cloned())
        } else {
            None
        };

        if !meta.settings_existed {
            // File was created by install: delete if user added no other keys, else only remove `statusLine`.
            if let Some(mut cur) = current_obj {
                let has_other_keys = cur.keys().any(|k| k != "statusLine");
                if !has_other_keys {
                    let _ = std::fs::remove_file(settings_path);
                    removed_settings = true;
                    restored = true;
                    restored_from_backup = true;
                } else {
                    cur.remove("statusLine");
                    let out_str = format!(
                        "{}\n",
                        serde_json::to_string_pretty(&Value::Object(cur))
                            .map_err(|e| e.to_string())?
                    );
                    atomic_write(settings_path, &out_str, 0o600)?;
                    restored = true;
                    restored_from_backup = true;
                }
            }
        } else if let Some(orig_raw) = meta.original_settings_raw.as_deref() {
            let backup_obj = serde_json::from_str::<Value>(orig_raw)
                .ok()
                .and_then(|v| v.as_object().cloned());
            let original_mode = if settings_path.is_file() {
                std::fs::metadata(settings_path)
                    .map(|m| m.permissions().mode() & 0o777)
                    .ok()
                    .filter(|m| *m != 0)
                    .unwrap_or(0o600)
            } else {
                0o600
            };

            let can_exact_restore = match (&backup_obj, &current_obj) {
                (Some(bak), Some(cur)) => {
                    let mut cur_wo = cur.clone();
                    let mut bak_wo = bak.clone();
                    cur_wo.remove("statusLine");
                    bak_wo.remove("statusLine");
                    stable_json(&Value::Object(cur_wo)) == stable_json(&Value::Object(bak_wo))
                }
                (_, None) if !settings_path.is_file() => true,
                _ => false,
            };

            if can_exact_restore {
                atomic_write(settings_path, orig_raw, original_mode)?;
                byte_exact_restore = true;
                restored = true;
                restored_from_backup = true;
            } else if let Some(mut cur) = current_obj {
                if let Some(prev_sl) = meta.previous_status_line {
                    cur.insert("statusLine".to_string(), prev_sl);
                } else {
                    cur.remove("statusLine");
                }
                let out_str = format!(
                    "{}\n",
                    serde_json::to_string_pretty(&Value::Object(cur))
                        .map_err(|e| e.to_string())?
                );
                atomic_write(settings_path, &out_str, original_mode)?;
                restored = true;
                restored_from_backup = true;
            }
        }

        let _ = std::fs::remove_file(backup_path);
    } else if settings_path.is_file() {
        // No backup meta: best-effort unwrap if currently wrapped by our hook.
        let raw = std::fs::read_to_string(settings_path)
            .map_err(|e| format!("读取 settings.json 失败: {e}"))?;
        if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&raw) {
            let cmd_opt = obj
                .get("statusLine")
                .and_then(|s| s.get("command"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if let Some(cmd) = cmd_opt
                && is_our_hook_command(&cmd, &paths.hook_path)
            {
                if let Some(chained) = extract_chained_command(&cmd) {
                    obj.insert(
                        "statusLine".to_string(),
                        json!({"type": "command", "command": chained}),
                    );
                } else {
                    obj.remove("statusLine");
                }
                let out_str = format!(
                    "{}\n",
                    serde_json::to_string_pretty(&Value::Object(obj))
                        .map_err(|e| e.to_string())?
                );
                atomic_write(settings_path, &out_str, 0o600)?;
                restored = true;
            }
        }
    }

    // Intentionally preserves `codinghub-rate-limits.json` per contract.
    let mut out = get_status(paths)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    out.insert("ok".to_string(), Value::Bool(true));
    out.insert("action".to_string(), Value::String("uninstall".to_string()));
    out.insert("restored".to_string(), Value::Bool(restored));
    out.insert("removedSettings".to_string(), Value::Bool(removed_settings));
    out.insert("byteExactRestore".to_string(), Value::Bool(byte_exact_restore));
    out.insert("restoredFromBackup".to_string(), Value::Bool(restored_from_backup));
    Ok(Value::Object(out))
}

/// CLI entrypoint for `codinghub-core claude-statusline <install|uninstall|status> [opts]`.
/// Exit codes: 0 ok, 1 runtime error, 2 unknown action/option.
pub fn run_cli(args: &[String], env: &HashMap<String, String>, repo_root: &Path) -> i32 {
    let mut action: Option<String> = None;
    let mut home_override: Option<String> = None;
    let mut config_dir_override: Option<String> = None;
    let mut hook_override: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--home" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("--home 缺少路径参数");
                    return 2;
                }
                home_override = Some(args[i].clone());
            }
            "--config-dir" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("--config-dir 缺少路径参数");
                    return 2;
                }
                config_dir_override = Some(args[i].clone());
            }
            "--hook" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("--hook 缺少路径参数");
                    return 2;
                }
                hook_override = Some(args[i].clone());
            }
            "--json" => {
                as_json = true;
            }
            other if other.starts_with('-') => {
                eprintln!("未知选项: {other}");
                return 2;
            }
            other => {
                if action.is_none() {
                    action = Some(other.to_string());
                } else {
                    eprintln!("多余参数: {other}");
                    return 2;
                }
            }
        }
        i += 1;
    }

    let act = action.as_deref().unwrap_or("status");
    if !matches!(act, "install" | "uninstall" | "status") {
        eprintln!("未知子命令: {act}（仅支持 install | uninstall | status）");
        return 2;
    }

    let paths = resolve_statusline_paths(
        home_override.as_deref(),
        config_dir_override.as_deref(),
        hook_override.as_deref(),
        env,
        repo_root,
    );

    let res = match act {
        "install" => install(&paths),
        "uninstall" => uninstall(&paths),
        "status" => get_status(&paths),
        _ => unreachable!(),
    };

    match res {
        Ok(val) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
                );
            } else {
                let installed = val.get("installed").and_then(|v| v.as_bool()).unwrap_or(false);
                println!(
                    "claude-statusline {act}: {}",
                    if installed { "installed" } else { "not installed" }
                );
            }
            0
        }
        Err(msg) => {
            if as_json {
                println!(
                    "{}",
                    json!({"ok": false, "error": msg})
                );
            } else {
                eprintln!("claude-statusline {act} 失败: {msg}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_chains_existing_statusline_and_uninstall_restores_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join(".claude");
        std::fs::create_dir_all(&cfg).unwrap();
        let orig = "{\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"/opt/herdr/bin/statusline-tee.sh\"\n  },\n  \"theme\": \"dark\"\n}\n";
        std::fs::write(cfg.join("settings.json"), orig).unwrap();
        std::fs::write(cfg.join("codinghub-rate-limits.json"), "{\"5h\":12}\n").unwrap();

        let env = HashMap::new();
        let paths = resolve_statusline_paths(
            Some(dir.path().to_str().unwrap()),
            Some(cfg.to_str().unwrap()),
            Some("/repo/scripts/claude-statusline-hook.sh"),
            &env,
            dir.path(),
        );

        let inst = install(&paths).unwrap();
        assert_eq!(inst["installed"], Value::Bool(true));
        assert_eq!(
            inst["chainedCommand"].as_str(),
            Some("/opt/herdr/bin/statusline-tee.sh")
        );

        let st = get_status(&paths).unwrap();
        assert_eq!(st["installed"], Value::Bool(true));
        assert_eq!(st["hookExists"], Value::Bool(false));

        let hook_file = dir.path().join("claude-statusline-hook.sh");
        std::fs::write(&hook_file, "#!/bin/sh\n").unwrap();
        let paths_with_hook = resolve_statusline_paths(
            Some(dir.path().to_str().unwrap()),
            Some(cfg.to_str().unwrap()),
            Some(hook_file.to_str().unwrap()),
            &env,
            dir.path(),
        );
        let st2 = get_status(&paths_with_hook).unwrap();
        assert_eq!(st2["hookExists"], Value::Bool(true));

        let un = uninstall(&paths).unwrap();
        assert_eq!(un["restored"], Value::Bool(true));
        assert_eq!(un["byteExactRestore"], Value::Bool(true));
        assert_eq!(un["removedSettings"], Value::Bool(false));
        assert_eq!(un["restoredFromBackup"], Value::Bool(true));
        let restored = std::fs::read_to_string(cfg.join("settings.json")).unwrap();
        assert_eq!(restored, orig);
        // Rate limits file must be preserved!
        assert!(cfg.join("codinghub-rate-limits.json").is_file());
    }

    #[test]
    fn uninstall_preserves_subsequent_user_edits_to_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join(".claude");
        std::fs::create_dir_all(&cfg).unwrap();
        let orig = "{\"theme\":\"dark\",\"statusLine\":{\"type\":\"command\",\"command\":\"/orig/hook.sh\"}}\n";
        std::fs::write(cfg.join("settings.json"), orig).unwrap();

        let env = HashMap::new();
        let paths = resolve_statusline_paths(
            Some(dir.path().to_str().unwrap()),
            Some(cfg.to_str().unwrap()),
            Some("/repo/scripts/claude-statusline-hook.sh"),
            &env,
            dir.path(),
        );
        install(&paths).unwrap();

        // User edits another key after install
        let cur_raw = std::fs::read_to_string(cfg.join("settings.json")).unwrap();
        let mut cur: Value = serde_json::from_str(&cur_raw).unwrap();
        cur["theme"] = json!("light");
        cur["newUserKey"] = json!(true);
        std::fs::write(
            cfg.join("settings.json"),
            serde_json::to_string_pretty(&cur).unwrap(),
        )
        .unwrap();

        let un = uninstall(&paths).unwrap();
        assert_eq!(un["restored"], Value::Bool(true));
        assert_eq!(un["byteExactRestore"], Value::Bool(false));
        assert_eq!(un["removedSettings"], Value::Bool(false));
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(cfg.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(after["theme"], json!("light"));
        assert_eq!(after["newUserKey"], json!(true));
        assert_eq!(after["statusLine"]["command"], json!("/orig/hook.sh"));
    }
}
