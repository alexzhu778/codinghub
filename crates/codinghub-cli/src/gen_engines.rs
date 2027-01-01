//! Engine registry generator (`codinghub gen-engines [--check] [--out <path>] [--agents-dir <dir>]`).
//! Replaces `scripts/config/{gen-engines,validate-agents,toml}.mjs` using workspace `toml_edit`.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, TableLike, Value as TomlValue};

fn toml_value_to_json(v: &TomlValue) -> Value {
    match v {
        TomlValue::String(s) => Value::String(s.value().clone()),
        TomlValue::Integer(n) => json!(*n.value()),
        TomlValue::Float(f) => json!(*f.value()),
        TomlValue::Boolean(b) => Value::Bool(*b.value()),
        TomlValue::Datetime(dt) => Value::String(dt.value().to_string()),
        TomlValue::Array(arr) => Value::Array(arr.iter().map(toml_value_to_json).collect()),
        TomlValue::InlineTable(tbl) => {
            let mut m = Map::new();
            for (k, val) in tbl.iter() {
                m.insert(k.to_string(), toml_value_to_json(val));
            }
            Value::Object(m)
        }
    }
}

fn toml_item_to_json(item: &Item) -> Option<Value> {
    match item {
        Item::None => None,
        Item::Value(v) => Some(toml_value_to_json(v)),
        Item::Table(t) => Some(Value::Object(table_like_to_json(t))),
        Item::ArrayOfTables(arr) => Some(Value::Array(
            arr.iter().map(|t| Value::Object(table_like_to_json(t))).collect(),
        )),
    }
}

fn table_like_to_json(tbl: &dyn TableLike) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, item) in tbl.iter() {
        if let Some(v) = toml_item_to_json(item) {
            m.insert(k.to_string(), v);
        }
    }
    m
}

fn parse_toml_doc(src: &str) -> Result<Map<String, Value>, String> {
    let doc = src.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    Ok(table_like_to_json(doc.as_table()))
}

fn render_ordered_engines_json(entries: &[(String, Value)]) -> String {
    let mut out = String::from("{\n  \"schemaVersion\": 1,\n  \"engines\": {\n");
    for (idx, (id, eng)) in entries.iter().enumerate() {
        let pretty = serde_json::to_string_pretty(eng).unwrap_or_default();
        let indented = pretty.replace('\n', "\n    ");
        let comma = if idx + 1 < entries.len() { "," } else { "" };
        out.push_str(&format!("    {}: {indented}{comma}\n", serde_json::to_string(id).unwrap()));
    }
    out.push_str("  }\n}\n");
    out
}

fn extract_existing_engine_order(raw: &str) -> Vec<String> {
    let mut order = Vec::new();
    let Some(idx) = raw.find("\"engines\"") else { return order };
    let mut depth = 0i32;
    let mut in_engines = false;
    for line in raw[idx..].lines() {
        let t = line.trim();
        if !in_engines {
            if t.contains('{') { in_engines = true; depth = 1; }
            continue;
        }
        if depth == 1 && t.starts_with('"')
            && let Some(end) = t[1..].find('"')
        {
            order.push(t[1..1 + end].to_string());
        }
        for ch in t.chars() {
            match ch { '{' => depth += 1, '}' => depth -= 1, _ => {} }
        }
        if depth <= 0 { break; }
    }
    order
}

fn find_repo_root(cwd: &Path) -> PathBuf {
    let mut cur = cwd.to_path_buf();
    loop {
        if cur.join("config/agents").is_dir() { return cur; }
        if !cur.pop() { return cwd.to_path_buf(); }
    }
}

pub fn run_gen_engines(args: &[String], cwd: &Path) -> i32 {
    let (mut check, mut out_arg, mut agents_arg) = (false, None, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--check" => check = true,
            "--out" => { i += 1; out_arg = args.get(i).cloned(); if out_arg.is_none() { eprintln!("gen-engines: --out 缺少路径"); return 1; } }
            "--agents-dir" => { i += 1; agents_arg = args.get(i).cloned(); if agents_arg.is_none() { eprintln!("gen-engines: --agents-dir 缺少路径"); return 1; } }
            "-h" | "--help" => { println!("用法：codinghub gen-engines [--check] [--out <path>] [--agents-dir <dir>]"); return 0; }
            other => { eprintln!("gen-engines: 未知选项 {other}"); return 1; }
        }
        i += 1;
    }
    let root = find_repo_root(cwd);
    let agents_dir = agents_arg.map(|p| cwd.join(p)).unwrap_or_else(|| root.join("config/agents"));
    let out_path = out_arg.map(|p| cwd.join(p)).unwrap_or_else(|| root.join("scripts/engines.json"));

    let Ok(rd) = fs::read_dir(&agents_dir) else { eprintln!("gen-engines: agents 目录不存在：{}", agents_dir.display()); return 1; };
    let mut files: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".toml") && n != "_sample.toml").collect();
    files.sort();
    if files.is_empty() { eprintln!("gen-engines: agents 目录里没有 *.toml"); return 1; }

    let mut entries: Vec<(i64, String, Value)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut seen_orders: HashMap<i64, String> = HashMap::new();
    for file in &files {
        let stem = file.trim_end_matches(".toml");
        let raw = match fs::read_to_string(agents_dir.join(file)) { Ok(s) => s, Err(e) => { problems.push(format!("{file}: {e}")); continue; } };
        let doc = match parse_toml_doc(&raw) { Ok(d) => d, Err(e) => { problems.push(format!("{file}: {e}")); continue; } };
        if doc.get("schema_version").and_then(Value::as_i64) != Some(1) {
            problems.push(format!("{file}: schema_version 必须为 1"));
        }
        let Some(ident) = doc.get("identity").and_then(Value::as_object) else { problems.push(format!("{file}: 缺少 [identity] 节")); continue; };
        if ident.get("id").and_then(Value::as_str) != Some(stem) {
            problems.push(format!("{file}: [identity].id 必须等于文件名 ({stem})"));
        }
        let order = ident.get("registry_order");
        if let Some(eng) = doc.get("engine") {
            let Some(ord) = order.and_then(Value::as_i64).filter(|&n| n >= 1) else {
                problems.push(format!("{file}: 有 [engine] 就必须写正整数 [identity].registry_order")); continue;
            };
            if let Some(prev) = seen_orders.insert(ord, file.clone()) {
                problems.push(format!("{file}: registry_order {ord} 与 {prev} 重复")); continue;
            }
            if let Some(ap) = eng.get("activityProbe") {
                let tier = ap.get("tier").and_then(Value::as_str);
                if !matches!(tier, Some("certified" | "degraded")) {
                    problems.push(format!("{file}: [engine.activityProbe].tier 必须为 certified 或 degraded")); continue;
                }
                if ap.get("limitation").is_some_and(|v| !v.is_string()) {
                    problems.push(format!("{file}: [engine.activityProbe].limitation 必须是字符串")); continue;
                }
            }
            entries.push((ord, stem.to_string(), eng.clone()));
        } else if order.is_some() {
            problems.push(format!("{file}: 没有 [engine] 节却写了 registry_order"));
        }
    }
    if !problems.is_empty() {
        eprintln!("gen-engines: agent 定义校验失败：\n  - {}", problems.join("\n  - "));
        return 1;
    }
    entries.sort_by_key(|(ord, _, _)| *ord);
    let ordered: Vec<(String, Value)> = entries.into_iter().map(|(_, id, v)| (id, v)).collect();
    let rendered = render_ordered_engines_json(&ordered);
    if !check {
        if let Err(e) = fs::write(&out_path, &rendered) { eprintln!("gen-engines: 写入失败：{e}"); return 1; }
        println!("engines.json 写入：{}（{} 家）", out_path.display(), ordered.len());
        return 0;
    }
    let Ok(existing_raw) = fs::read_to_string(&out_path) else {
        eprintln!("gen-engines: --check 找不到现有文件：{}", out_path.display()); return 1;
    };
    let Ok(existing_val) = serde_json::from_str::<Value>(&existing_raw) else {
        eprintln!("gen-engines: --check 现有文件不是合法 JSON"); return 1;
    };
    let expected_val: Value = serde_json::from_str(&rendered).unwrap();
    let expected_order: Vec<String> = ordered.iter().map(|(k, _)| k.clone()).collect();
    let existing_order = extract_existing_engine_order(&existing_raw);
    let norm_same = existing_val == expected_val;
    let order_same = existing_order == expected_order;
    if norm_same && order_same {
        println!("engines.json 与 TOML 一致");
        return 0;
    }
    if !norm_same {
        let mut diffs = BTreeMap::new();
        if let (Some(a), Some(b)) = (expected_val["engines"].as_object(), existing_val["engines"].as_object()) {
            for k in a.keys().chain(b.keys()) {
                if a.get(k) != b.get(k) { diffs.insert(k.clone(), ()); }
            }
        }
        eprintln!("gen-engines: --check 失败，engines.json 与 TOML 内容不一致（差异引擎：{:?}）", diffs.keys().collect::<Vec<_>>());
    } else {
        eprintln!("gen-engines: --check 失败，engines 顺序不一致（期望 {:?}，实际 {:?}）", expected_order, existing_order);
    }
    1
}
