//! S2 tests for `plugin_ovis` parsing and `sync_ovis_service_on_startup_inner`.
use codinghub_webd::plugin_registry::{
    OvisBootSyncOutcome, parse_plugin_ovis_enabled, sync_ovis_service_on_startup_inner,
};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn write_mock_systemctl(path: &Path, log_path: &Path) {
    let script = format!(
        "#!/usr/bin/env bash\n\
         d=\"${{CODINGHUB_MOCK_DEPTH:-0}}\"\n\
         if [ \"$d\" -gt 3 ]; then exit 99; fi\n\
         export CODINGHUB_MOCK_DEPTH=$((d + 1))\n\
         printf '%s\\n' \"$*\" >> \"{}\"\n\
         exit 0\n",
        log_path.display()
    );
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn parse_plugin_ovis_handles_truthy_falsy_comments_and_last_wins() {
    assert!(!parse_plugin_ovis_enabled(""));
    assert!(!parse_plugin_ovis_enabled("# plugin_ovis=1\nplugin_other=1\n"));
    assert!(parse_plugin_ovis_enabled("plugin_ovis=1 # enabled\n"));
    assert!(parse_plugin_ovis_enabled("plugin_ovis = true\n"));
    assert!(!parse_plugin_ovis_enabled("plugin_ovis=1\nplugin_ovis=0\n"));
    assert!(!parse_plugin_ovis_enabled("plugin_ovis=true\nplugin_ovis=false\n"));
    assert!(parse_plugin_ovis_enabled("plugin_ovis=0\nplugin_ovis=1\n"));
}

#[tokio::test]
async fn sync_ovis_service_respects_switch_and_test_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let plugins_dir = tmp.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let mock_sc = tmp.path().join("mock-systemctl");
    let log_file = tmp.path().join("systemctl.log");
    write_mock_systemctl(&mock_sc, &log_file);

    let base_env = HashMap::from([(
        "CODINGHUB_SYSTEMCTL_BIN".to_string(),
        mock_sc.to_string_lossy().into_owned(),
    )]);

    // 1) Missing plugins.conf -> skipped, systemctl never called
    assert_eq!(
        sync_ovis_service_on_startup_inner(&plugins_dir, &base_env).await,
        OvisBootSyncOutcome::Skipped("plugin_ovis_disabled")
    );
    assert!(!log_file.exists());

    // 2) plugin_ovis=0 -> skipped, systemctl never called
    std::fs::write(plugins_dir.join("plugins.conf"), "plugin_ovis=0\n").unwrap();
    assert_eq!(
        sync_ovis_service_on_startup_inner(&plugins_dir, &base_env).await,
        OvisBootSyncOutcome::Skipped("plugin_ovis_disabled")
    );
    assert!(!log_file.exists());

    // 3) plugin_ovis=1 with CODINGHUB_TEST=1 -> skipped
    std::fs::write(plugins_dir.join("plugins.conf"), "plugin_ovis=1\n").unwrap();
    let mut test_env = base_env.clone();
    test_env.insert("CODINGHUB_TEST".into(), "1".into());
    assert_eq!(
        sync_ovis_service_on_startup_inner(&plugins_dir, &test_env).await,
        OvisBootSyncOutcome::Skipped("test_or_dry_run")
    );
    assert!(!log_file.exists());

    // 4) plugin_ovis=1 without test guards -> calls `systemctl --user start ovis.service`
    assert_eq!(
        sync_ovis_service_on_startup_inner(&plugins_dir, &base_env).await,
        OvisBootSyncOutcome::Started
    );
    let logged = std::fs::read_to_string(&log_file).unwrap();
    assert_eq!(logged.trim(), "--user start ovis.service");
}
