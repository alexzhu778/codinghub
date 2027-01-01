//! Integration test for Rust `codinghub scaffold` (init / --sync --prune-scripts --apply / toolbox sentinel).
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

#[test]
fn scaffold_subcommand_init_sync_prune_and_toolbox_sentinel() {
    let (bin, dir) = (env!("CARGO_BIN_EXE_codinghub"), tempfile::tempdir().unwrap());
    let (iso_home, fake_hc) = (dir.path().join("home"), dir.path().join("fake-hc"));
    std::fs::create_dir_all(&iso_home).unwrap();
    std::fs::write(&fake_hc, "#!/bin/sh\nif [ \"$1\" = \"ls\" ]; then printf '{\"terminals\":[{\"address\":\"t1\",\"name\":\"t1\",\"agent\":\"claude-code\",\"state\":\"live\",\"cwd\":\"/work/demo\",\"labels\":{}}]}\\n'; elif [ \"$1\" = \"get\" ]; then printf '{\"address\":\"t1\",\"name\":\"t1\",\"agent\":\"claude-code\",\"state\":\"live\",\"cwd\":\"/work/demo\",\"foreground\":{\"argv\":[\"claude\",\"--resume\",\"sid-1\"]},\"labels\":{\"herdr.space\":\"main\"}}\\n'; fi\n").unwrap();
    std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let deploy_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let run = |args: &[&str], reg: &Path| Command::new(bin).arg("scaffold").args(args).env("CODINGHUB_TEST", "1").env("CODINGHUB_DEPLOY_ROOT", deploy_root).env("HOME", &iso_home).env("HC_BIN", &fake_hc).env("CODINGHUB_PROJECTS_FILE", reg).output().expect("spawn");
    let (rs_dir, rs_reg) = (dir.path().join("rs"), dir.path().join("rs.json"));
    let rs_s = rs_dir.to_str().unwrap();
    let (rs_dry, rs_init) = (run(&["--dir", rs_s, "--mode", "M", "--leader", "t1"], &rs_reg), run(&["--dir", rs_s, "--mode", "M", "--leader", "t1", "--apply"], &rs_reg));
    assert!(rs_dry.status.success() && rs_init.status.success() && String::from_utf8_lossy(&rs_init.stdout).contains("回读校验：✓ 全过"));
    for rel in ["AGENTS.md", "CLAUDE.md", "ledger/roster.md", ".gitignore", "repo", ".agents/skills/codinghub-leader/SKILL.md"] { assert!(rs_dir.join(rel).exists(), "missing {rel}"); }
    std::fs::create_dir_all(rs_dir.join("scripts")).unwrap();
    std::fs::write(rs_dir.join("scripts/mail.mjs"), "// tb\n").unwrap(); std::fs::write(rs_dir.join("scripts/custom.sh"), "#!/bin/sh\necho keep\n").unwrap();
    let rs_sync = run(&["--sync", "--prune-scripts", "--dir", rs_s, "--apply"], &rs_reg);
    assert!(rs_sync.status.success() && !rs_dir.join("scripts/mail.mjs").exists() && rs_dir.join("scripts/custom.sh").exists());
    let fake_tb = dir.path().join("fake-toolbox");
    std::fs::create_dir_all(fake_tb.join("initializer/templates")).unwrap(); std::fs::create_dir_all(fake_tb.join("ledger")).unwrap(); std::fs::write(fake_tb.join("ledger/roster.md"), "mode: M\n").unwrap();
    let sent = run(&["--sync", "--dir", fake_tb.to_str().unwrap()], &rs_reg);
    assert_eq!(sent.status.code(), Some(3)); assert!(String::from_utf8_lossy(&sent.stderr).contains("initializer/templates"));
}

#[test]
fn i539_scaffold_rejects_kimi_formal_seat() {
    let (bin, dir) = (env!("CARGO_BIN_EXE_codinghub"), tempfile::tempdir().unwrap());
    let (iso_home, fake_hc) = (dir.path().join("home"), dir.path().join("fake-hc"));
    std::fs::create_dir_all(&iso_home).unwrap();
    std::fs::write(&fake_hc, "#!/bin/sh\nif [ \"$1\" = \"ls\" ]; then printf '{\"terminals\":[{\"address\":\"t1\",\"name\":\"t1\",\"agent\":\"kimi-code\",\"state\":\"live\",\"cwd\":\"/work/demo\",\"labels\":{}}]}\\n'; fi\n").unwrap();
    std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let deploy_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let out = Command::new(bin).args(["scaffold", "--dir", dir.path().join("p").to_str().unwrap(), "--mode", "M", "--leader", "t1"]).env("CODINGHUB_TEST", "1").env("CODINGHUB_DEPLOY_ROOT", deploy_root).env("HOME", &iso_home).env("HC_BIN", &fake_hc).env("CODINGHUB_PROJECTS_FILE", dir.path().join("reg.json")).output().expect("spawn");
    assert!(!out.status.success(), "expected kimi seat rejected, stdout: {}", String::from_utf8_lossy(&out.stdout));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("D-141") && err.contains("kimi"), "stderr: {err}");
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let to = dst.join(entry.file_name());
        if ty.is_dir() { copy_dir_all(&entry.path(), &to); } else { std::fs::copy(entry.path(), &to).unwrap(); }
    }
}

#[test]
fn s229_s6_standalone_codinghub_scaffold_resolves_prefix_share_and_guards_g074() {
    let (bin, dir) = (env!("CARGO_BIN_EXE_codinghub"), tempfile::tempdir().unwrap());
    let repo_tpl = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().join("initializer/templates");
    let prefix = dir.path().join("prefix");
    let bin_dir = prefix.join("bin");
    let share_tpl = prefix.join("share/codinghub/initializer/templates");
    let empty_home = dir.path().join("empty-home");
    let empty_cwd = dir.path().join("empty-cwd");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&empty_home).unwrap();
    std::fs::create_dir_all(&empty_cwd).unwrap();
    copy_dir_all(&repo_tpl, &share_tpl);
    let standalone = bin_dir.join("codinghub-scaffold");
    std::fs::copy(bin, &standalone).unwrap();
    std::fs::set_permissions(&standalone, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1) Prefix sibling share/codinghub/initializer/templates works under clean env -i
    let proj = dir.path().join("proj-prefix");
    let ok = Command::new(&standalone)
        .env_clear()
        .env("HOME", &empty_home)
        .env("PATH", "/usr/bin:/bin")
        .env("CODINGHUB_TEST", "1")
        .current_dir(&empty_cwd)
        .args(["--dir", proj.to_str().unwrap(), "--mode", "M", "--leader", "t1", "--skip-registry", "--apply"])
        .output().expect("spawn");
    assert!(ok.status.success(), "prefix share failed: stdout={} stderr={}", String::from_utf8_lossy(&ok.stdout), String::from_utf8_lossy(&ok.stderr));
    assert!(proj.join("AGENTS.md").exists() && proj.join("ledger/roster.md").exists());

    // 2) Explicit bogus CODINGHUB_DEPLOY_ROOT MUST fail with exit 4 (no fallback to prefix/XDG, G-074)
    let proj_bad = dir.path().join("proj-g074");
    let bad = Command::new(&standalone)
        .env_clear()
        .env("HOME", &empty_home)
        .env("PATH", "/usr/bin:/bin")
        .env("CODINGHUB_TEST", "1")
        .env("CODINGHUB_DEPLOY_ROOT", dir.path().join("no-such-deploy-root"))
        .current_dir(&empty_cwd)
        .args(["--dir", proj_bad.to_str().unwrap(), "--mode", "M", "--leader", "t1", "--skip-registry"])
        .output().expect("spawn");
    assert_eq!(bad.status.code(), Some(4), "G-074 violation: expected exit 4, got {:?}, stdout={}", bad.status.code(), String::from_utf8_lossy(&bad.stdout));

    // 3) XDG_DATA_HOME fallback works when standalone binary has no sibling share/
    let iso_bin_dir = dir.path().join("iso-bin");
    std::fs::create_dir_all(&iso_bin_dir).unwrap();
    let iso_bin = iso_bin_dir.join("codinghub-scaffold");
    std::fs::copy(bin, &iso_bin).unwrap();
    std::fs::set_permissions(&iso_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let xdg_data = dir.path().join("xdg-data");
    copy_dir_all(&repo_tpl, &xdg_data.join("codinghub/initializer/templates"));
    let proj_xdg = dir.path().join("proj-xdg");
    let xdg_ok = Command::new(&iso_bin)
        .env_clear()
        .env("HOME", &empty_home)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("PATH", "/usr/bin:/bin")
        .env("CODINGHUB_TEST", "1")
        .current_dir(&empty_cwd)
        .args(["--dir", proj_xdg.to_str().unwrap(), "--mode", "M", "--leader", "t1", "--skip-registry"])
        .output().expect("spawn");
    assert!(xdg_ok.status.success(), "XDG fallback failed: stderr={}", String::from_utf8_lossy(&xdg_ok.stderr));
}
