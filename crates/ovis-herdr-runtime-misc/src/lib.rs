#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! `ovis-herdr-runtime-misc`: 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime.ts`,
//! `resume-report.ts`, `terminal-env.ts`, `machine-bridge.ts`, `machine-scope.ts` (plus
//! `runtime-choice.ts` and `runtime-file.ts`).
//!
//! Pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`), with `codexResumeArgv` decoupled via [`ConversationReaders`].

pub mod error;
pub mod machine_bridge;
pub mod machine_scope;
pub mod resume_report;
pub mod runtime;
pub mod runtime_choice;
pub mod runtime_file;
pub mod terminal_env;

pub use error::RuntimeMiscError;
pub use machine_bridge::{
    build_machine_bridge_command, build_machine_bridge_env, list_hc_machines, parse_hc_machines,
    start_machine_bridge, HcMachine, MachineBridge, MachineBridgeEndpoint, MachineBridgeLaunchSpec,
    MachineBridgeLauncher, MachineBridgeSpawnOutcome, MachineListClient,
    LOGOUT_WARNING_MIN_VERSION, READY_MS, STOP_MS,
};
pub use machine_scope::{
    EventLineFilter, MachineScope, MachineScopedConnection, ScopedHcBackend, ScopedOpenResult,
};
pub use ovis_herdr_adapter_events::EVENT_LINE_BYTES;
pub use ovis_herdr_core_proto::{LogoutWarning, Platform};
pub use resume_report::{
    agent_resume, is_linux_pts_path, normalize_darwin_tty, platform_processes, resume_report,
    write_tty, AgentResume, ConversationReaders, FrontedTerminal, LinuxResumeProcesses,
    PlatformProcessesKind, ResumeHcClient, ResumeProcesses, ResumeReport, ResumeReportPayload,
    ResumeReports, ResumeTerminal, LOOKUP_MS, MAX_ARGV, MAX_REPORT_BYTES,
    RESUME_REPORT_MIN_VERSION, RESUME_SWEEP_MS,
};
pub use runtime::{
    CoreIdentity, HcMachineConfig, HerdrCoreRuntime, RealRuntimeFs, RuntimeFs, StartedRuntime,
    HC_MOVED, REACHED_TIMEOUT_MS, RECOVERY_GAP_MS, REMOTE_HC_TIMEOUT_MS,
};
pub use runtime_choice::{
    choose_runtime, environment_runtime, platform_label, runtime_lock, runtime_traces, serves_core,
    ChooseOptions, HerdrRuntimeFacts, RuntimeChoice, RuntimeFallback, RuntimeLock, RuntimeService,
    RuntimeServiceOptions, RuntimeSource, RuntimeTraces, SwitchAnswer, TraceOptions, TuiFacts,
};
pub use runtime_file::{
    read_saved_runtime, restore_runtime, runtime_file, save_runtime, RuntimeName, SavedRuntime,
};
pub use terminal_env::{
    core_env_fix, core_environment, core_start_env, current_platform, env_after_command, env_block,
    fix_core_environment, for_core, is_server_env, login_terminal_env, read_linux_process_env,
    read_terminal_env, server_restart_params, terminal_colour_env, with_shell_hook,
    with_terminal_command, write_shell_hooks, EnvMap, LoginEnvProbe, LoginEnvProbeResult,
    ReadTerminalEnvResult, TerminalEnvHcClient, TerminalEnvOptions, TerminalEnvProvider,
    UserTerminalEnvCache, BASH_HOOK, DEFAULT_LOGIN_PROBE_TIMEOUT_MS, INSTALLER_MARK,
    RESTART_ENVIRONMENT, ZSH_HOOK,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub mod _readme_doctest {}
