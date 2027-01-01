//! `codinghub scaffold` subcommand (thin wrapper over `codinghub-scaffold`).
use crate::util::{env_nonempty, home_dir};
use codinghub_scaffold::{RosterMember, ScaffoldOptions, SyncItemKind, apply_plan, apply_sync_plan, build_plan, build_sync_plan, is_test_mode, validate_tree};
use serde_json::Value;
use std::{collections::HashMap, path::{Path, PathBuf}, process::Command};
const BUNDLED_ENGINES_JSON: &str = include_str!("../../../scripts/engines.json");
fn engine_is_non_seat(eng: &str) -> bool {
    let w = eng.trim();
    if w.is_empty() { return false; }
    serde_json::from_str::<Value>(BUNDLED_ENGINES_JSON).ok().and_then(|d| d.get("engines")?.as_object().cloned()).is_some_and(|m| m.iter().find(|(id, s)| id.eq_ignore_ascii_case(w) || s.get("hcAgent").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case(w)) || ["aliases", "hcAgentAliases"].iter().any(|k| s.get(*k).and_then(Value::as_array).is_some_and(|arr| arr.iter().any(|v| v.as_str().is_some_and(|a| a.eq_ignore_ascii_case(w)))))).is_some_and(|(_, s)| s.get("seat").and_then(Value::as_bool) == Some(false)))
}
fn resolve_templates(explicit: Option<PathBuf>, env: &HashMap<String, String>, cwd: &Path) -> Result<PathBuf, String> {
    if let Some(p) = explicit { return Ok(p); }
    if let Some(p) = env_nonempty(env, "CODINGHUB_TEMPLATES_DIR") { return Ok(PathBuf::from(p)); }
    if let Some(r) = env_nonempty(env, "CODINGHUB_DEPLOY_ROOT") {
        let p = Path::new(r).join("initializer/templates");
        return if p.exists() { Ok(p) } else { Err(format!("CODINGHUB_DEPLOY_ROOT 未找到模板目录：{}", p.display())) };
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for b in [std::fs::canonicalize(&exe).ok(), Some(exe)].into_iter().flatten() {
            for a in b.ancestors().skip(1) {
                cands.push(a.join("initializer/templates"));
                cands.push(a.join("share/codinghub/initializer/templates"));
            }
        }
    }
    cands.push(cwd.join("initializer/templates"));
    let xdg_data = env_nonempty(env, "XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home_dir(env).join(".local/share"));
    cands.push(xdg_data.join("codinghub/initializer/templates"));
    cands.into_iter().find(|p| p.exists()).ok_or_else(|| "未找到模板目录 initializer/templates（可用 --templates 或 CODINGHUB_TEMPLATES_DIR 指定）".into())
}
fn resolve_members(wanted: &[(&str, &str, String)], env: &HashMap<String, String>) -> Result<Vec<RosterMember>, String> {
    for (n, _, t) in wanted { if t.is_empty() || t == "—" { return Err(format!("缺少 {n} 的 hc 终端名")); } }
    let (hc_bin, strict) = match env_nonempty(env, "HC_BIN") {
        Some(b) => (Some(PathBuf::from(b)), true),
        None => { let h = home_dir(env); (env.get("PATH").into_iter().flat_map(std::env::split_paths).map(|d| d.join("hc")).chain([h.join(".local/bin/hc"), h.join(".local/bin/herdr-core")]).find(|p| p.is_file()), false) }
    };
    let ls = hc_bin.as_ref().and_then(|b| Command::new(b).arg("ls").envs(env).output().ok());
    let Some((bin, out)) = hc_bin.zip(ls).filter(|(_, o)| o.status.success()) else { return if strict { Err("hc 会话发现失败".into()) } else { Ok(wanted.iter().map(|(n, p, t)| RosterMember::new(n, p, "claude", t, "—", "", "", "local", "🟢", "")).collect()) }; };
    let parsed: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let mut by_name: HashMap<String, (&str, &str)> = HashMap::new();
    for t in parsed["terminals"].as_array().into_iter().flatten() {
        if !matches!(t["state"].as_str(), None | Some("" | "live")) { continue; }
        let Some(name) = t["name"].as_str().or_else(|| t["address"].as_str()) else { continue };
        let eng = match t["agent"].as_str().or_else(|| t["engine"].as_str()).unwrap_or("") { "claude-code" => "claude", "antigravity" => "agy", "kimi-code" | "kimi-cli" => "kimi", s => s };
        if !eng.is_empty() { by_name.insert(name.into(), (eng, t["cwd"].as_str().unwrap_or(""))); }
    }
    wanted.iter().map(|(name, pos, term)| {
        let &(eng, cwd) = by_name.get(term).ok_or_else(|| format!("hc 无终端 \"{term}\"（职位 {pos}）"))?;
        if engine_is_non_seat(eng) { return Err(format!("引擎 \"{eng}\" 不能作为正式席位（终端 \"{term}\"，职位 {pos}：缺少专属投递通道，按 D-141 禁止作正席）")); }
        let g = Command::new(&bin).args(["get", term]).envs(env).output().ok().filter(|o| o.status.success()).and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok()).unwrap_or(Value::Null);
        let space = g.pointer("/labels/herdr.space").and_then(Value::as_str).unwrap_or("");
        let argv_id = g.pointer("/foreground/argv").and_then(Value::as_array).and_then(|a| a.windows(2).find_map(|w| matches!(w[0].as_str(), Some("--resume" | "-r" | "resume" | "--session" | "-s")).then(|| w[1].as_str().filter(|s| !s.is_empty() && !s.starts_with('-'))).flatten().map(str::to_string)));
        let (nid, note) = match argv_id { Some(id) => (id, "id 反查：argv直提"), None => ("?".into(), "") };
        Ok(RosterMember::new(name, pos, eng, term, &nid, cwd, space, "local", "🟢", note))
    }).collect()
}
fn run_inner(args: &[String], env: &HashMap<String, String>, cwd: &Path) -> Result<i32, (i32, String)> {
    let (mut f, mut apply, mut sync, mut prune, mut skip_reg, mut i) = (HashMap::<String, String>::new(), false, false, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--apply" => apply = true, "--sync" => sync = true, "--prune-scripts" => prune = true, "--skip-registry" => skip_reg = true,
            "-h" | "--help" => { println!("Usage: codinghub scaffold --dir <path> [--mode M|S] [--leader <term>] [--sync] [--prune-scripts] [--apply]"); return Ok(0); }
            s if s.starts_with("--") => { let (k, v) = match s[2..].split_once('=') { Some((k, v)) => (k.into(), v.into()), None => { i += 1; (s[2..].into(), args.get(i).cloned().ok_or_else(|| (2, format!("缺少 {s} 参数值")))?) } }; f.insert(k, v); }
            a => return Err((2, format!("未知参数：{a}"))),
        }
        i += 1;
    }
    let dir = PathBuf::from(f.get("dir").filter(|s| !s.is_empty()).ok_or((2, "缺少 --dir".into()))?);
    let (tpl, scripts_src) = (resolve_templates(f.get("templates").map(PathBuf::from), env, cwd).map_err(|e| (4, e))?, f.get("scripts-src").map(PathBuf::from));
    if sync {
        let mut sp = build_sync_plan(&dir, &tpl, scripts_src.as_deref(), prune).map_err(|e| (4, e.to_string()))?;
        (sp.backup_dir, sp.agents_source) = (f.get("backup-dir").map(PathBuf::from), f.get("agents-source").map(PathBuf::from));
        if sp.missing { return Err((3, sp.reason.unwrap_or_default())); }
        println!("同步计划（mode {}，{} 项，不动 ledger/ 与 work/）：", sp.mode, sp.items.len());
        for it in &sp.items { println!("  {}{}", it.path, if it.kind == SyncItemKind::PruneScripts { "  # 清退工具箱脚本（保留业务脚本）" } else { "" }); }
        if !apply { println!("\n（干跑——加 --apply 覆盖同步）"); return Ok(0); }
        let updated = apply_sync_plan(&mut sp, &dir).map_err(|e| (4, e.to_string()))?;
        if let Some(p) = &sp.pruned { println!("清退 scripts/：删除工具箱脚本 {} 个，保留业务脚本 {} 个{}", p.removed_files.len(), p.kept_foreign_files.len(), if p.removed_dir { "，目录已移除" } else { "" }); }
        println!("\n✓ 已同步 {} 项", updated.len());
        return Ok(0);
    }
    let mode = f.get("mode").map(|s| s.to_uppercase()).unwrap_or_else(|| "M".into());
    if dir.join("ledger").exists() { return Err((3, "保护门：目标已有 ledger/（已初始化项目）——拒绝覆盖。人工处理后再来。".into())); }
    let g2 = |a: &str, b: &str| f.get(a).or_else(|| f.get(b)).cloned();
    let (leader, agent) = (g2("leader", "leader-term"), f.get("agent").cloned());
    let legacy_s = mode == "S" && agent.is_some() && leader.is_none();
    let mut wanted = if legacy_s { vec![("agent", "agent", agent.unwrap_or_default())] } else { vec![("leader", "leader", leader.unwrap_or_default())] };
    if !legacy_s { for (n, p, v) in [("architect", "architect", g2("architect", "architect-term")), ("supervisor", "supervisor", g2("supervisor", "supervisor-term")), ("supervisor2", "supervisor", f.get("supervisor2").cloned()), ("supervisor3", "supervisor", f.get("supervisor3").cloned()), ("verifier", "verifier", g2("verifier", "verifier-term"))] { if let Some(t) = v.filter(|s| !s.is_empty()) { wanted.push((n, p, t)); } } }
    let map_err = |msg: String| (if msg.contains("缺少") || msg.contains("--") { 2 } else { 4 }, msg);
    let mut opts = ScaffoldOptions::new(dir.clone(), tpl);
    (opts.mode, opts.legacy_single_agent, opts.full_access, opts.verifier_mode) = (mode, legacy_s, f.get("full-access").map(|s| s != "false").unwrap_or(true), f.get("verifier-mode").cloned());
    (opts.scripts_src, opts.backup_dir, opts.agents_source, opts.registry_path) = (scripts_src, f.get("backup-dir").map(PathBuf::from), f.get("agents-source").map(PathBuf::from), f.get("registry-path").map(PathBuf::from));
    opts.skip_registry = skip_reg || (is_test_mode() && opts.registry_path.is_none() && env_nonempty(env, "CODINGHUB_PROJECTS_FILE").is_none());
    opts.members = resolve_members(&wanted, env).map_err(map_err)?;
    let plan = build_plan(&opts).map_err(|e| map_err(e.to_string()))?;
    if plan.is_unsafe { return Err((3, format!("保护门：{}", plan.reason.unwrap_or_default()))); }
    let lineup: Vec<String> = plan.members.iter().filter(|m| !m.name.is_empty() && m.name != "human").map(|m| format!("{}({})@{}", m.name, m.position, m.hc_term.as_deref().filter(|s| !s.is_empty()).unwrap_or("—"))).collect();
    println!("计划（mode {}，{} 项）：\n席位阵容：{}", plan.mode, plan.files.len(), if lineup.is_empty() { "（无）".into() } else { lineup.join(" · ") });
    for pf in &plan.files { println!("  {}{}", pf.path, if pf.note.is_empty() { String::new() } else { format!("  # {}", pf.note) }); }
    if !apply { println!("\n（干跑——加 --apply 落盘）"); return Ok(0); }
    std::fs::create_dir_all(&dir).map_err(|e| (4, e.to_string()))?;
    let (made, v) = (apply_plan(&plan, &dir).map_err(|e| (4, e.to_string()))?, validate_tree(&dir, &plan.mode).map_err(|e| (4, e.to_string()))?);
    println!("\n已落盘 {} 项；回读校验：{}", made.len(), if v.ok { "✓ 全过".into() } else { format!("✗ {{\"missing\":{:?},\"modeOk\":{}}}", v.missing, v.mode_ok) });
    Ok(if v.ok { 0 } else { 4 })
}
/// Runs `codinghub scaffold` (or `codinghub-scaffold` multi-call) CLI.
pub fn run_scaffold_cli(args: &[String], env: &HashMap<String, String>, cwd: &Path) -> i32 { match run_inner(args, env, cwd) { Ok(c) => c, Err((c, m)) => { eprintln!("✗ {m}"); c } } }
