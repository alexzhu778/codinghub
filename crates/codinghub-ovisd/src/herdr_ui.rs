//! 1:1 Rust port of Ovis v0.5.16 `server/herdr-ui.ts` + `shared/herdr-keys.ts` (`resolveHerdrKeys`).

use ovis_config_readers::herdr_sidebar::herdr_config_path;
use ovis_config_readers::toml_parser::parse_toml;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const HERDR_PREFIX_ACTIONS: &[&str] = &[
    "help",
    "settings",
    "workspace_picker",
    "goto",
    "new_workspace",
    "previous_workspace",
    "next_workspace",
    "new_tab",
    "rename_tab",
    "previous_tab",
    "next_tab",
    "switch_tab",
    "split_vertical",
    "split_horizontal",
    "zoom",
    "toggle_sidebar",
];

const FIELDS: &[(&str, &str)] = &[
    ("help", "prefix+?"),
    ("settings", "prefix+s"),
    ("new_workspace", "prefix+shift+n"),
    ("new_worktree", "prefix+shift+g"),
    ("open_worktree", ""),
    ("remove_worktree", ""),
    ("rename_workspace", "prefix+shift+w"),
    ("close_workspace", "prefix+shift+d"),
    ("workspace_picker", "prefix+w"),
    ("goto", "prefix+g"),
    ("detach", "prefix+q"),
    ("reload_config", "prefix+shift+r"),
    ("open_notification_target", "prefix+o"),
    ("previous_workspace", ""),
    ("next_workspace", ""),
    ("previous_agent", ""),
    ("next_agent", ""),
    ("focus_agent", ""),
    ("new_tab", "prefix+c"),
    ("rename_tab", "prefix+shift+t"),
    ("previous_tab", "prefix+p"),
    ("next_tab", "prefix+n"),
    ("move_tab_previous", ""),
    ("move_tab_next", ""),
    ("switch_tab", "prefix+1..9"),
    ("switch_workspace", ""),
    ("close_tab", "prefix+shift+x"),
    ("rename_pane", "prefix+shift+p"),
    ("edit_scrollback", "prefix+e"),
    ("clear_pane", ""),
    ("copy_mode", "prefix+["),
    ("focus_pane_left", "prefix+h"),
    ("focus_pane_down", "prefix+j"),
    ("focus_pane_up", "prefix+k"),
    ("focus_pane_right", "prefix+l"),
    ("swap_pane_left", "prefix+shift+h"),
    ("swap_pane_down", "prefix+shift+j"),
    ("swap_pane_up", "prefix+shift+k"),
    ("swap_pane_right", "prefix+shift+l"),
    ("last_pane", ""),
    ("cycle_pane_next", "prefix+tab"),
    ("cycle_pane_previous", "prefix+shift+tab"),
    ("split_vertical", "prefix+v"),
    ("split_horizontal", "prefix+minus"),
    ("close_pane", "prefix+x"),
    ("zoom", "prefix+z"),
    ("resize_mode", "prefix+r"),
    ("resize_pane_left", ""),
    ("resize_pane_down", ""),
    ("resize_pane_up", ""),
    ("resize_pane_right", ""),
    ("toggle_sidebar", "prefix+b"),
];

const DEFAULT_PREFIX: &str = "ctrl+b";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HerdrKeys {
    pub prefix: String,
    pub prefixes: Vec<String>,
    pub bindings: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HerdrUiConfig {
    pub copy_on_select: bool,
    pub keys: HerdrKeys,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    hyper: bool,
    key: String,
}

#[derive(Debug, Clone)]
struct ParsedBinding {
    prefixed: bool,
    range: bool,
    chord: Chord,
}

#[derive(Debug, Clone)]
struct KeptBinding {
    text: String,
    prefixed: bool,
    range: bool,
    chords: Vec<Chord>,
}

fn indexed_key(field: &str) -> Option<&'static str> {
    match field {
        "focus_agent" => Some("agents"),
        "switch_tab" => Some("tabs"),
        "switch_workspace" => Some("workspaces"),
        _ => None,
    }
}

fn named_key(lower: &str) -> Option<&'static str> {
    match lower {
        "space" | " " => Some(" "),
        "enter" | "return" => Some("Enter"),
        "esc" | "escape" => Some("Escape"),
        "tab" => Some("Tab"),
        "backspace" | "bs" => Some("Backspace"),
        "left" => Some("ArrowLeft"),
        "right" => Some("ArrowRight"),
        "up" => Some("ArrowUp"),
        "down" => Some("ArrowDown"),
        "minus" => Some("-"),
        "comma" => Some(","),
        "period" => Some("."),
        "slash" => Some("/"),
        "backslash" => Some("\\"),
        "quote" => Some("'"),
        "double_quote" | "double-quote" => Some("\""),
        "semicolon" => Some(";"),
        "colon" => Some(":"),
        "percent" => Some("%"),
        "ampersand" => Some("&"),
        "backtick" => Some("`"),
        "plus" => Some("+"),
        _ => None,
    }
}

fn apply_modifier(part_lower: &str, chord: &mut Chord) -> bool {
    match part_lower {
        "ctrl" | "control" => {
            chord.ctrl = true;
            true
        }
        "shift" => {
            chord.shift = true;
            true
        }
        "alt" | "option" | "meta" => {
            chord.alt = true;
            true
        }
        "cmd" | "command" | "super" => {
            chord.meta = true;
            true
        }
        "hyper" => {
            chord.hyper = true;
            true
        }
        _ => false,
    }
}

fn parse_herdr_binding(raw: &str) -> Option<ParsedBinding> {
    let trimmed = raw.trim();
    let (prefixed, body) = match trimmed.strip_prefix("prefix+") {
        Some(rest) => (true, rest.trim()),
        None => (false, trimmed),
    };
    let mut chord = Chord {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
        hyper: false,
        key: String::new(),
    };

    if body == "+" || body.ends_with("++") {
        if body != "+" {
            for part in body[..body.len() - 2].split('+') {
                if !apply_modifier(&part.trim().to_ascii_lowercase(), &mut chord) {
                    return None;
                }
            }
        }
        chord.key = "+".to_string();
        return Some(ParsedBinding {
            prefixed,
            range: false,
            chord,
        });
    }

    let parts: Vec<&str> = body.split('+').map(|p| p.trim()).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }

    let mut key: Option<&str> = None;
    let mut range = false;
    for part in parts {
        let lower = part.to_ascii_lowercase();
        if apply_modifier(&lower, &mut chord) {
            continue;
        }
        if part == "1..9" && !range && key.is_none() {
            range = true;
        } else if key.is_some() || range {
            return None;
        } else {
            key = Some(part);
        }
    }

    if range {
        return Some(ParsedBinding {
            prefixed,
            range: true,
            chord,
        });
    }
    let key = key?;
    let lower = key.to_ascii_lowercase();
    if let Some(named) = named_key(&lower) {
        chord.key = named.to_string();
        return Some(ParsedBinding {
            prefixed,
            range: false,
            chord,
        });
    }
    if key.chars().count() == 1 {
        let ch = key.chars().next()?;
        if ch.is_ascii_uppercase() {
            chord.shift = true;
            chord.key = ch.to_ascii_lowercase().to_string();
        } else {
            chord.key = key.to_string();
        }
        return Some(ParsedBinding {
            prefixed,
            range: false,
            chord,
        });
    }
    if let Some(num_str) = lower.strip_prefix('f') {
        if !num_str.is_empty() && num_str.len() <= 3 && num_str.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(n) = num_str.parse::<u16>() {
                if n <= 255 {
                    chord.key = format!("F{n}");
                    return Some(ParsedBinding {
                        prefixed,
                        range: false,
                        chord,
                    });
                }
            }
        }
    }
    None
}

fn chord_id(c: &Chord) -> String {
    format!(
        "{}{}{}{}{}:{}",
        u8::from(c.ctrl),
        u8::from(c.alt),
        u8::from(c.shift),
        u8::from(c.meta),
        u8::from(c.hyper),
        c.key
    )
}

fn types_text(c: &Chord) -> bool {
    !c.ctrl && !c.alt && !c.meta && c.key.chars().count() == 1
}

fn binding_values(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(item.as_str()?.to_string());
            }
            Some(out)
        }
        _ => None,
    }
}

pub fn resolve_herdr_keys(keys: Option<&Value>) -> HerdrKeys {
    let mut user = match keys.and_then(Value::as_object) {
        Some(obj) => obj.clone(),
        None => Map::new(),
    };
    if !user.contains_key("zoom") {
        if let Some(fs) = user.get("fullscreen").cloned() {
            user.insert("zoom".to_string(), fs);
        }
    }

    let indexed_obj = match user.get("indexed") {
        None => Some(Map::new()),
        Some(Value::Object(m)) if m.values().all(|v| v.is_string()) => Some(m.clone()),
        _ => None,
    };
    let commands_arr = match user.get("command") {
        None => Some(Vec::new()),
        Some(Value::Array(a)) if a.iter().all(|v| v.is_object()) => Some(a.clone()),
        _ => None,
    };

    let mut well_typed = indexed_obj.is_some() && commands_arr.is_some();
    if well_typed {
        for field in ["prefix", "extra_prefixes"]
            .into_iter()
            .chain(FIELDS.iter().map(|(f, _)| *f))
        {
            if let Some(val) = user.get(field) {
                if binding_values(val).is_none() {
                    well_typed = false;
                    break;
                }
            }
        }
    }
    if !well_typed {
        return resolve_herdr_keys(None);
    }

    let indexed = indexed_obj.unwrap_or_default();
    let commands = commands_arr.unwrap_or_default();

    let mut prefixes: Vec<(String, Chord)> = Vec::new();
    let mut prefix_ids: HashSet<String> = HashSet::new();

    for field in ["prefix", "extra_prefixes"] {
        if let Some(vals) = user.get(field).and_then(binding_values) {
            for raw in vals {
                let Some(parsed) = parse_herdr_binding(&raw) else {
                    continue;
                };
                if parsed.prefixed || parsed.range {
                    continue;
                }
                let id = chord_id(&parsed.chord);
                if prefix_ids.insert(id) {
                    prefixes.push((raw.trim().to_string(), parsed.chord));
                }
            }
        }
    }

    if prefixes.is_empty() {
        if let Some(def) = parse_herdr_binding(DEFAULT_PREFIX) {
            prefix_ids.insert(chord_id(&def.chord));
            prefixes.push((DEFAULT_PREFIX.to_string(), def.chord));
        }
    }

    let mut taken_after_prefix: HashMap<String, String> = HashMap::new();
    let mut taken_direct: HashMap<String, String> = HashMap::new();
    let mut kept: HashMap<&'static str, Vec<KeptBinding>> =
        FIELDS.iter().map(|(f, _)| (*f, Vec::new())).collect();

    let mut register = |field: &str, values: &[String]| {
        let is_indexed = indexed_key(field).is_some();
        for raw in values {
            if raw.trim().is_empty() {
                continue;
            }
            let Some(binding) = parse_herdr_binding(raw) else {
                continue;
            };
            if binding.range && !is_indexed {
                continue;
            }
            let items: Vec<Chord> = if binding.range {
                (1..=9)
                    .map(|d| {
                        let mut c = binding.chord.clone();
                        c.key = d.to_string();
                        c
                    })
                    .collect()
            } else {
                vec![binding.chord.clone()]
            };
            if !binding.prefixed && items.iter().any(types_text) {
                continue;
            }
            let taken = if binding.prefixed {
                &mut taken_after_prefix
            } else {
                &mut taken_direct
            };
            let mut chords = Vec::new();
            for item in items {
                if is_indexed
                    && !(item.key.len() == 1
                        && matches!(item.key.as_bytes()[0], b'1'..=b'9'))
                {
                    continue;
                }
                let id = chord_id(&item);
                if prefix_ids.contains(&id) || taken.contains_key(&id) {
                    continue;
                }
                taken.insert(id, field.to_string());
                chords.push(item);
            }
            if field != "command" && !chords.is_empty() {
                if let Some(slot) = kept.get_mut(field) {
                    slot.push(KeptBinding {
                        text: raw.trim().to_string(),
                        prefixed: binding.prefixed,
                        range: binding.range,
                        chords,
                    });
                }
            }
        }
    };

    for pass_user in [true, false] {
        for &(field, def_val) in FIELDS {
            let written = user.contains_key(field);
            if written != pass_user {
                continue;
            }
            if !pass_user {
                if let Some(idx_name) = indexed_key(field) {
                    if indexed
                        .get(idx_name)
                        .and_then(Value::as_str)
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                    {
                        continue;
                    }
                }
            }
            let vals = if written {
                user.get(field).and_then(binding_values).unwrap_or_default()
            } else {
                vec![def_val.to_string()]
            };
            register(field, &vals);
        }

        if pass_user {
            for cmd in &commands {
                if let Some(obj) = cmd.as_object() {
                    let has_cmd = obj
                        .get("command")
                        .and_then(Value::as_str)
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    if !has_cmd {
                        continue;
                    }
                    if let Some(vals) = obj.get("key").and_then(binding_values) {
                        register("command", &vals);
                    }
                }
            }
        }
    }

    let mut bindings = Map::new();
    for &action in HERDR_PREFIX_ACTIONS {
        let mut arr = Vec::new();
        if let Some(list) = kept.get(action) {
            for b in list.iter().filter(|b| b.prefixed) {
                if b.range && b.chords.len() < 9 {
                    for c in &b.chords {
                        arr.push(Value::String(b.text.replace("1..9", &c.key)));
                    }
                } else {
                    arr.push(Value::String(b.text.clone()));
                }
            }
        }
        bindings.insert(action.to_string(), Value::Array(arr));
    }

    let prefix_texts: Vec<String> = prefixes.into_iter().map(|(t, _)| t).collect();
    HerdrKeys {
        prefix: prefix_texts
            .first()
            .cloned()
            .unwrap_or_else(|| DEFAULT_PREFIX.to_string()),
        prefixes: prefix_texts,
        bindings,
    }
}

/// Read `[ui] copy_on_select` and `[keys]` from herdr's TOML config file.
pub fn read_herdr_ui(explicit_path: Option<&Path>) -> HerdrUiConfig {
    let path = explicit_path.map(Path::to_path_buf).unwrap_or_else(|| {
        let env: HashMap<String, String> = std::env::vars().collect();
        let home = env.get("HOME").cloned().unwrap_or_else(|| "/".to_string());
        let platform = if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(target_os = "windows") {
            "win32"
        } else {
            "linux"
        };
        std::path::PathBuf::from(herdr_config_path(&env, platform, &home))
    });

    let parsed = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| {
            let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
            parse_toml(trimmed).ok()
        });

    let copy_on_select = parsed
        .as_ref()
        .and_then(|v| v.get("ui"))
        .and_then(|v| v.get("copy_on_select"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let keys_val = parsed.as_ref().and_then(|v| v.get("keys"));
    let keys = resolve_herdr_keys(keys_val);

    HerdrUiConfig {
        copy_on_select,
        keys,
    }
}
