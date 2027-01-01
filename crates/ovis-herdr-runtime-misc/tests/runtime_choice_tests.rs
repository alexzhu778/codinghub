//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime-choice.test.ts`.

use std::path::Path;

use ovis_herdr_core_proto::Platform;
use ovis_herdr_env::discovery::{FoundHc, HerdrCoreFacts};
use ovis_herdr_runtime_misc::{
    choose_runtime, read_saved_runtime, restore_runtime, runtime_lock, runtime_traces,
    save_runtime, ChooseOptions, EnvMap, RuntimeLock, RuntimeName, RuntimeService,
    RuntimeServiceOptions, RuntimeSource, SavedRuntime, SwitchAnswer, TraceOptions,
};
use tempfile::TempDir;

fn touch(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, "").unwrap();
}

fn scratch() -> (TempDir, String, std::path::PathBuf, EnvMap) {
    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let state = root.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    let mut env = EnvMap::new();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    env.insert(
        "PATH".into(),
        root.path().join("empty").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".into(),
        home.join(".config").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_RUNTIME_DIR".into(),
        root.path().join("run").to_string_lossy().into_owned(),
    );
    env.insert("HC_SESSION".into(), "test".into());
    (root, home.to_string_lossy().into_owned(), state, env)
}

fn stand_in_core() -> FoundHc {
    FoundHc {
        bin: "/stand-in/herdr-core".into(),
        version: "0.1.17".into(),
        instead_of: None,
    }
}

#[test]
fn reads_pc_traces_from_files_alone() {
    let (root, home, _state, env) = scratch();
    let app_dir = root.path().join("Applications");
    let opts = TraceOptions {
        env: env.clone(),
        home: home.clone(),
        platform: Platform::Darwin,
        platform_name: None,
        system_app_dirs: Some(vec![app_dir.to_string_lossy().into_owned()]),
    };
    let t = runtime_traces(&opts);
    assert!(!t.tui_installed && !t.tui_running && !t.app_installed && !t.core_running);

    std::fs::create_dir_all(app_dir.join("Herdr.app")).unwrap();
    assert!(runtime_traces(&opts).app_installed);
    std::fs::remove_dir_all(&app_dir).unwrap();

    let sock = Path::new(&home).join(".config/herdr/herdr.sock");
    touch(&sock);
    let mut with_stale = env.clone();
    with_stale.insert(
        "HERDR_SOCKET".into(),
        root.path().join("gone.sock").to_string_lossy().into_owned(),
    );
    assert!(
        runtime_traces(&TraceOptions {
            env: with_stale,
            home: home.clone(),
            platform: Platform::Linux,
            platform_name: None,
            system_app_dirs: None,
        })
        .tui_running
    );
    std::fs::remove_file(&sock).unwrap();

    touch(&Path::new(&home).join(".config/herdr/config.toml"));
    touch(&sock);
    std::fs::create_dir_all(Path::new(&home).join(".local/share/herdr-app")).unwrap();
    touch(&root.path().join("run/herdr-core/test.sock"));
    let all = runtime_traces(&TraceOptions {
        env,
        home,
        platform: Platform::Linux,
        platform_name: None,
        system_app_dirs: None,
    });
    assert!(all.tui_installed && all.tui_running && all.app_installed && all.core_running);
}

#[test]
fn reads_herdr_traces_where_herdr_keeps_them_on_windows() {
    let (root, home, _state, env) = scratch();
    let app_data = root.path().join("Roaming");
    let local_app_data = root.path().join("Local");
    let mut windows = env;
    windows.insert("XDG_CONFIG_HOME".into(), String::new());
    windows.insert("APPDATA".into(), app_data.to_string_lossy().into_owned());
    windows.insert(
        "LOCALAPPDATA".into(),
        local_app_data.to_string_lossy().into_owned(),
    );

    let t = runtime_traces(&TraceOptions {
        env: windows.clone(),
        home: home.clone(),
        platform: Platform::Win32,
        platform_name: None,
        system_app_dirs: None,
    });
    assert!(!t.tui_installed && !t.tui_running);

    touch(&local_app_data.join("Programs/Herdr/bin/herdr.exe"));
    assert!(
        runtime_traces(&TraceOptions {
            env: windows.clone(),
            home: home.clone(),
            platform: Platform::Win32,
            platform_name: None,
            system_app_dirs: None,
        })
        .tui_installed
    );
    std::fs::remove_dir_all(local_app_data.join("Programs")).unwrap();

    touch(&app_data.join("herdr/config.toml"));
    touch(&app_data.join("herdr/herdr.sock"));
    let both = runtime_traces(&TraceOptions {
        env: windows.clone(),
        home: home.clone(),
        platform: Platform::Win32,
        platform_name: None,
        system_app_dirs: None,
    });
    assert!(both.tui_installed && both.tui_running);

    std::fs::remove_file(app_data.join("herdr/config.toml")).unwrap();
    let mut with_xdg = windows;
    with_xdg.insert(
        "XDG_CONFIG_HOME".into(),
        root.path().join("xdg").to_string_lossy().into_owned(),
    );
    let sock_only = runtime_traces(&TraceOptions {
        env: with_xdg,
        home,
        platform: Platform::Win32,
        platform_name: None,
        system_app_dirs: None,
    });
    assert!(!sock_only.tui_installed && sock_only.tui_running);
}

#[test]
fn finds_herdr_exe_on_windows_mixed_case_path() {
    let (root, home, _state, mut env) = scratch();
    env.shift_remove("PATH");
    env.insert("XDG_CONFIG_HOME".into(), String::new());
    env.insert(
        "APPDATA".into(),
        root.path().join("Roaming").to_string_lossy().into_owned(),
    );
    env.insert(
        "LOCALAPPDATA".into(),
        root.path().join("Local").to_string_lossy().into_owned(),
    );
    touch(&root.path().join("tools/herdr.exe"));
    env.insert(
        "Path".into(),
        format!(
            "{};{}",
            root.path().join("empty").display(),
            root.path().join("tools").display()
        ),
    );
    assert!(
        runtime_traces(&TraceOptions {
            env,
            home,
            platform: Platform::Win32,
            platform_name: None,
            system_app_dirs: None,
        })
        .tui_installed
    );
}

#[test]
fn keeps_herdr_wherever_tui_left_trace_without_looking_for_hc() {
    let (root, home, state, env) = scratch();
    std::fs::create_dir_all(Path::new(&home).join(".local/share/herdr-app")).unwrap();
    touch(&root.path().join("run/herdr-core/test.sock"));
    let mut looked = 0usize;

    for trace in [
        Path::new(&home).join(".config/herdr/config.toml"),
        Path::new(&home).join(".local/bin/herdr"),
        Path::new(&home).join(".config/herdr/herdr.sock"),
    ] {
        touch(&trace);
        let choice = choose_runtime(
            &ChooseOptions {
                state_dir: state.clone(),
                port: 7,
                trace: TraceOptions {
                    env: env.clone(),
                    home: home.clone(),
                    platform: Platform::Linux,
                    platform_name: None,
                    system_app_dirs: None,
                },
            },
            || {
                looked += 1;
                Some(stand_in_core())
            },
        )
        .unwrap();
        assert_eq!(choice.runtime, RuntimeName::Herdr);
        assert_eq!(choice.source, RuntimeSource::Detected);
        std::fs::remove_file(&trace).unwrap();
    }

    let opt_herdr = root.path().join("opt/herdr");
    touch(&opt_herdr);
    let mut env_bin = env.clone();
    env_bin.insert(
        "OVIS_HERDR_BIN".into(),
        opt_herdr.to_string_lossy().into_owned(),
    );
    assert_eq!(
        choose_runtime(
            &ChooseOptions {
                state_dir: state.clone(),
                port: 7,
                trace: TraceOptions {
                    env: env_bin,
                    home: home.clone(),
                    platform: Platform::Linux,
                    platform_name: None,
                    system_app_dirs: None,
                },
            },
            || {
                looked += 1;
                Some(stand_in_core())
            },
        )
        .unwrap()
        .runtime,
        RuntimeName::Herdr
    );

    let custom_cfg = root.path().join("etc/herdr.toml");
    touch(&custom_cfg);
    let mut env_cfg = env.clone();
    env_cfg.insert(
        "HERDR_CONFIG_PATH".into(),
        custom_cfg.to_string_lossy().into_owned(),
    );
    assert_eq!(
        choose_runtime(
            &ChooseOptions {
                state_dir: state,
                port: 7,
                trace: TraceOptions {
                    env: env_cfg,
                    home,
                    platform: Platform::Linux,
                    platform_name: None,
                    system_app_dirs: None,
                },
            },
            || {
                looked += 1;
                Some(stand_in_core())
            },
        )
        .unwrap()
        .runtime,
        RuntimeName::Herdr
    );
    assert_eq!(looked, 0);
}

#[test]
fn chooses_herdr_core_with_no_tui_verified_hc_and_app_or_running_core() {
    let (root, home, state, env) = scratch();
    let mut looked = 0usize;
    let opts = ChooseOptions {
        state_dir: state,
        port: 7,
        trace: TraceOptions {
            env,
            home: home.clone(),
            platform: Platform::Linux,
            platform_name: None,
            system_app_dirs: None,
        },
    };
    assert_eq!(
        choose_runtime(&opts, || {
            looked += 1;
            Some(stand_in_core())
        })
        .unwrap()
        .runtime,
        RuntimeName::Herdr
    );
    assert_eq!(looked, 0);

    std::fs::create_dir_all(Path::new(&home).join(".local/share/herdr-app")).unwrap();
    let c = choose_runtime(&opts, || Some(stand_in_core())).unwrap();
    assert_eq!(c.runtime, RuntimeName::HerdrCore);
    assert_eq!(c.source, RuntimeSource::Detected);
    assert_eq!(
        choose_runtime(&opts, || None).unwrap().runtime,
        RuntimeName::Herdr
    );

    std::fs::remove_dir_all(Path::new(&home).join(".local/share/herdr-app")).unwrap();
    touch(&root.path().join("run/herdr-core/test.sock"));
    assert_eq!(
        choose_runtime(&opts, || Some(stand_in_core()))
            .unwrap()
            .runtime,
        RuntimeName::HerdrCore
    );
}

#[test]
fn never_auto_chooses_herdr_core_on_windows_or_unsupported_os_and_honors_saved_on_windows() {
    let (_root, home, state, env) = scratch();
    std::fs::create_dir_all(Path::new(&home).join(".local/share/herdr-app")).unwrap();

    for (plat, name) in [
        (Platform::Win32, None),
        (Platform::Linux, Some("freebsd".to_owned())),
    ] {
        let c = choose_runtime(
            &ChooseOptions {
                state_dir: state.clone(),
                port: 7,
                trace: TraceOptions {
                    env: env.clone(),
                    home: home.clone(),
                    platform: plat,
                    platform_name: name,
                    system_app_dirs: None,
                },
            },
            || Some(stand_in_core()),
        )
        .unwrap();
        assert_eq!(c.runtime, RuntimeName::Herdr);
        assert_eq!(c.source, RuntimeSource::Detected);
    }

    save_runtime(
        &state,
        7,
        &SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: None,
            id: None,
            previous_detected: None,
        },
    )
    .unwrap();
    // FreeBSD ignores saved herdr-core
    let fbsd = choose_runtime(
        &ChooseOptions {
            state_dir: state.clone(),
            port: 7,
            trace: TraceOptions {
                env: env.clone(),
                home: home.clone(),
                platform: Platform::Linux,
                platform_name: Some("freebsd".into()),
                system_app_dirs: None,
            },
        },
        || Some(stand_in_core()),
    )
    .unwrap();
    assert_eq!(fbsd.runtime, RuntimeName::Herdr);

    // Windows honors saved choice
    for rt in [RuntimeName::HerdrCore, RuntimeName::Herdr] {
        save_runtime(
            &state,
            7,
            &SavedRuntime {
                runtime: rt,
                previous: None,
                id: None,
                previous_detected: None,
            },
        )
        .unwrap();
        let win = choose_runtime(
            &ChooseOptions {
                state_dir: state.clone(),
                port: 7,
                trace: TraceOptions {
                    env: env.clone(),
                    home: home.clone(),
                    platform: Platform::Win32,
                    platform_name: None,
                    system_app_dirs: None,
                },
            },
            || Some(stand_in_core()),
        )
        .unwrap();
        assert_eq!(win.runtime, rt);
        assert_eq!(win.source, RuntimeSource::Saved);
    }
}

#[test]
fn precedence_env_then_saved_then_detected_and_alt_runtime_handling() {
    let (_root, home, state, env) = scratch();
    touch(&Path::new(&home).join(".config/herdr/config.toml"));
    save_runtime(
        &state,
        7,
        &SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: Some(RuntimeName::Herdr),
            id: None,
            previous_detected: None,
        },
    )
    .unwrap();

    let saved = choose_runtime(
        &ChooseOptions {
            state_dir: state.clone(),
            port: 7,
            trace: TraceOptions {
                env: env.clone(),
                home: home.clone(),
                platform: Platform::Linux,
                platform_name: None,
                system_app_dirs: None,
            },
        },
        || Some(stand_in_core()),
    )
    .unwrap();
    assert_eq!(saved.runtime, RuntimeName::HerdrCore);
    assert_eq!(saved.source, RuntimeSource::Saved);

    let mut env_herdr = env.clone();
    env_herdr.insert("OVIS_RUNTIME".into(), "herdr".into());
    let from_env = choose_runtime(
        &ChooseOptions {
            state_dir: state.clone(),
            port: 7,
            trace: TraceOptions {
                env: env_herdr,
                home: home.clone(),
                platform: Platform::Linux,
                platform_name: None,
                system_app_dirs: None,
            },
        },
        || Some(stand_in_core()),
    )
    .unwrap();
    assert_eq!(from_env.runtime, RuntimeName::Herdr);
    assert_eq!(from_env.source, RuntimeSource::Env);

    let mut env_bad = env.clone();
    env_bad.insert("OVIS_RUNTIME".into(), "tmux".into());
    let err = choose_runtime(
        &ChooseOptions {
            state_dir: state.clone(),
            port: 7,
            trace: TraceOptions {
                env: env_bad,
                home: home.clone(),
                platform: Platform::Linux,
                platform_name: None,
                system_app_dirs: None,
            },
        },
        || Some(stand_in_core()),
    )
    .unwrap_err();
    assert!(err.to_string().contains("OVIS_RUNTIME=tmux"));

    // Corrupt JSON falls back to detected
    std::fs::write(state.join("runtime-7.json"), "{ not json").unwrap();
    let fallback = choose_runtime(
        &ChooseOptions {
            state_dir: state,
            port: 7,
            trace: TraceOptions {
                env,
                home,
                platform: Platform::Linux,
                platform_name: None,
                system_app_dirs: None,
            },
        },
        || Some(stand_in_core()),
    )
    .unwrap();
    assert_eq!(fallback.runtime, RuntimeName::Herdr);
    assert_eq!(fallback.source, RuntimeSource::Detected);
}

#[test]
fn runtime_lock_handles_launcher_env_platform_and_desktop() {
    let mut env = EnvMap::new();
    env.insert("OVIS_MANAGED".into(), "1".into());
    assert_eq!(
        runtime_lock(&env, "linux", None, true).unwrap(),
        Some(RuntimeLock::Unmanaged)
    );
    env.insert("OVIS_RUNTIME_SWITCH".into(), "1".into());
    assert_eq!(runtime_lock(&env, "linux", None, true).unwrap(), None);
    assert_eq!(
        runtime_lock(&env, "linux", None, false).unwrap(),
        Some(RuntimeLock::Unmanaged)
    );

    let mut env_rt = EnvMap::new();
    env_rt.insert("OVIS_RUNTIME".into(), "herdr-core".into());
    assert_eq!(
        runtime_lock(&env_rt, "linux", Some(true), true).unwrap(),
        Some(RuntimeLock::Env)
    );
    assert_eq!(
        runtime_lock(&EnvMap::new(), "linux", Some(false), true).unwrap(),
        Some(RuntimeLock::Unmanaged)
    );
    assert_eq!(
        runtime_lock(&EnvMap::new(), "freebsd", Some(true), true).unwrap(),
        Some(RuntimeLock::Platform)
    );
    assert_eq!(
        runtime_lock(&EnvMap::new(), "darwin", Some(true), true).unwrap(),
        None
    );
    assert_eq!(
        runtime_lock(&EnvMap::new(), "win32", Some(true), true).unwrap(),
        None
    );

    for rt in [None, Some("herdr"), Some("herdr-core")] {
        let mut d = EnvMap::new();
        d.insert("OVIS_DESKTOP_APP".into(), "1".into());
        if let Some(r) = rt {
            d.insert("OVIS_RUNTIME".into(), r.into());
        }
        assert_eq!(
            runtime_lock(&d, "linux", Some(true), true).unwrap(),
            Some(RuntimeLock::Desktop)
        );
    }
}

#[test]
fn runtime_service_switches_locks_rejects_unaccepted_and_restores_by_id() {
    let (_root, home, state, env) = scratch();
    touch(&Path::new(&home).join(".config/herdr/config.toml"));
    let mut restarts = Vec::new();
    let mut service = RuntimeService::new(RuntimeServiceOptions {
        state_dir: state.clone(),
        port: 7,
        serving: RuntimeName::Herdr,
        source: RuntimeSource::Detected,
        fallback: None,
        trace: TraceOptions {
            env: env.clone(),
            home: home.clone(),
            platform: Platform::Linux,
            platform_name: None,
            system_app_dirs: Some(vec![]),
        },
        managed: Some(true),
        ipc: true,
    });

    let no_core = HerdrCoreFacts {
        version: None,
        session: Some("test".into()),
        running: false,
        bundled_unused: None,
    };
    let f = service.facts(Some(&no_core)).unwrap();
    assert_eq!(f.switch_to, None);
    assert_eq!(f.locked, None);
    assert!(matches!(
        service.request("herdr-core", Some(&no_core), None, |id| restarts.push(id.to_owned())).unwrap(),
        SwitchAnswer::Err { status: 409, ref code, .. } if code == "runtime_unavailable"
    ));
    assert!(matches!(
        service
            .request("tmux", Some(&no_core), None, |id| restarts
                .push(id.to_owned()))
            .unwrap(),
        SwitchAnswer::Err { status: 400, .. }
    ));

    let has_core = HerdrCoreFacts {
        version: Some("0.1.17".into()),
        session: Some("test".into()),
        running: false,
        bundled_unused: None,
    };
    assert_eq!(
        service.facts(Some(&has_core)).unwrap().switch_to,
        Some(RuntimeName::HerdrCore)
    );
    // alt-runtime refused as unavailable
    assert!(matches!(
        service.request("alt-runtime", Some(&has_core), None, |id| restarts.push(id.to_owned())).unwrap(),
        SwitchAnswer::Err { status: 409, ref code, .. } if code == "runtime_unavailable"
    ));
    // unaccepted start -> runtime_switching
    assert!(matches!(
        service.request("herdr-core", Some(&has_core), Some(false), |id| restarts.push(id.to_owned())).unwrap(),
        SwitchAnswer::Err { status: 409, ref code, .. } if code == "runtime_switching"
    ));

    assert_eq!(
        service
            .request("herdr-core", Some(&has_core), Some(true), |id| restarts
                .push(id.to_owned()))
            .unwrap(),
        SwitchAnswer::ok()
    );
    assert_eq!(restarts.len(), 1);
    assert!(service.switching(Some(true)));
    let saved = read_saved_runtime(&state, 7).unwrap();
    assert_eq!(saved.runtime, RuntimeName::HerdrCore);
    assert_eq!(saved.previous, Some(RuntimeName::Herdr));
    assert_eq!(saved.id.as_deref(), Some(restarts[0].as_str()));
    assert_eq!(saved.previous_detected, Some(true));

    // Second switch while restarting is refused
    assert!(matches!(
        service.request("herdr-core", Some(&has_core), Some(true), |id| restarts.push(id.to_owned())).unwrap(),
        SwitchAnswer::Err { status: 409, ref code, .. } if code == "runtime_switching"
    ));

    // Rollback of previous_detected deletes runtime-7.json
    assert!(restore_runtime(&state, 7, &restarts[0]).unwrap());
    assert!(read_saved_runtime(&state, 7).is_none());

    // Rollback only matches exact ID
    save_runtime(
        &state,
        7,
        &SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: Some(RuntimeName::Herdr),
            id: Some("first".into()),
            previous_detected: None,
        },
    )
    .unwrap();
    save_runtime(
        &state,
        7,
        &SavedRuntime {
            runtime: RuntimeName::Herdr,
            previous: Some(RuntimeName::HerdrCore),
            id: Some("second".into()),
            previous_detected: None,
        },
    )
    .unwrap();
    assert!(!restore_runtime(&state, 7, "first").unwrap());
    assert!(restore_runtime(&state, 7, "second").unwrap());
    assert_eq!(
        read_saved_runtime(&state, 7),
        Some(SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: None,
            id: None,
            previous_detected: None,
        })
    );
}

#[cfg(unix)]
#[test]
fn save_runtime_writes_through_no_preplaced_symlink() {
    let (root, _home, state, _env) = scratch();
    std::fs::create_dir_all(&state).unwrap();
    let victim = root.path().join("victim");
    std::fs::write(&victim, "kept").unwrap();
    for pid in [std::process::id(), 1, 2] {
        let link = state.join(format!("runtime-7.json.{pid}.tmp"));
        std::os::unix::fs::symlink(&victim, &link).unwrap();
    }
    save_runtime(
        &state,
        7,
        &SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: Some(RuntimeName::Herdr),
            id: None,
            previous_detected: None,
        },
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
    assert_eq!(
        read_saved_runtime(&state, 7),
        Some(SavedRuntime {
            runtime: RuntimeName::HerdrCore,
            previous: Some(RuntimeName::Herdr),
            id: None,
            previous_detected: None,
        })
    );
}
