use codinghub_engines::mail_inject::{assemble_mail_channel_inject, MailInjectOptions};
use std::path::Path;

fn assert_clean(label: &str, raw: &str, ws: Option<&str>) {
    let s = ws.map_or_else(|| raw.to_string(), |w| raw.replace("$CODINGHUB_WATCH_SCRIPT", w).replace("${CODINGHUB_WATCH_SCRIPT}", w));
    assert!(!s.replace("ext-inbox.mjs", "").contains(".mjs"), "{label}: .mjs in {raw}");
    for (i, _) in s.match_indices("node ") {
        let tok = s[i + 5..].trim_start().split(|c: char| c.is_whitespace() || matches!(c, '。' | '，' | ';' | ')' | '}')).next().unwrap_or("").trim_matches(|c| matches!(c, '"' | '\'' | '\\'));
        assert!(!tok.ends_with(".sh"), "{label}: invokes node on .sh ({tok}) in {raw}");
    }
}

#[test]
fn six_engines_x_three_launch_paths_never_emit_node_sh_or_retired_mjs() {
    let tmp = tempfile::tempdir().unwrap();
    let (proj, home) = (tmp.path().join("proj"), tmp.path().join("home"));
    std::fs::create_dir_all(proj.join("ledger")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(proj.join("ledger/roster.md"), "| leader | leader | agy | t1 |\n").unwrap();
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    for engine in ["claude", "codex", "agy", "pi", "omp", "opencode"] {
        for launch in ["panel", "revive", "rotate"] {
            let opts = MailInjectOptions {
                seat_key: Some("leader".into()), project_root: Some(proj.clone()), cwd: Some(proj.clone()),
                pane_wrapped: true, engines_json_override: Some(scripts.join("engines.json")),
                scripts_dir_override: Some(scripts.clone()), data_dir: Some(tmp.path().to_path_buf()), user_home: Some(home.clone()),
            };
            let p = assemble_mail_channel_inject(engine, launch, &opts).unwrap();
            let ws = p.env.get("CODINGHUB_WATCH_SCRIPT").map(String::as_str);
            for (k, v) in p.argv.iter().map(|x| ("argv", x.as_str())).chain(p.restart_argv.iter().map(|x| ("restartArgv", x.as_str())))
                .chain(p.env.values().map(|x| ("env", x.as_str()))).chain(p.files.iter().map(|f| ("file", f.content.as_str())))
            { assert_clean(&format!("{engine}/{launch}/{k}"), v, ws); }
        }
    }
    // I-610: codex pane-wrapped launches never inject --remote; unwrapped ones do.
    for launch in ["revive", "rotate"] {
        let wrapped = MailInjectOptions {
            seat_key: Some("leader".into()), project_root: Some(proj.clone()), cwd: Some(proj.clone()),
            pane_wrapped: true, engines_json_override: Some(scripts.join("engines.json")),
            scripts_dir_override: Some(scripts.clone()), data_dir: Some(tmp.path().to_path_buf()), user_home: Some(home.clone()),
        };
        let p = assemble_mail_channel_inject("codex", launch, &wrapped).unwrap();
        assert!(!p.argv.iter().any(|t| t == "--remote" || t.starts_with("--remote=")),
            "{launch} pane_wrapped: {:?}", p.argv);
        let mut unwrapped = wrapped.clone();
        unwrapped.pane_wrapped = false;
        let q = assemble_mail_channel_inject("codex", launch, &unwrapped).unwrap();
        assert!(q.argv.iter().any(|t| t == "--remote" || t.starts_with("--remote=")),
            "{launch} unwrapped: {:?}", q.argv);
    }
}
