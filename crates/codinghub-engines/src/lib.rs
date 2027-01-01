pub mod capabilities;
pub mod mail_inject;
pub mod resume_runtime;
pub mod spec;
pub mod sqlite_ro;

pub use capabilities::{
    build_engine_capabilities_summary, engine_uses_watch_idle_correction, find_engine_capability,
    load_engine_capabilities, EngineCapability, EngineCapabilitySummary, CORE_CAPABILITIES,
    CORE_PROTOCOL_VERSION,
};
pub use mail_inject::{
    assemble_mail_channel_inject, build_agy_watch_restart_args, resolve_mail_inject_context,
    resolve_panel_mail_inject, MailInjectContext, MailInjectFile, MailInjectOptions,
    MailInjectPlan,
};
pub use sqlite_ro::open_sqlite_readonly;
pub use resume_runtime::{
    apply_resume_runtime_to_tokens, build_model_effort_args, extract_screen_model_effort,
    extract_session_runtime_config, normalize_model_compare_key, normalize_screen_model_id,
    resolve_omp_config_path, resolve_panel_resume_runtime, resolve_resume_runtime_config,
    strip_model_effort_args, tokenize_argv, validate_engine_effort, ResumeRuntimeProbe,
    ResumeRuntimeResult, SessionRuntimeConfig,
};
pub use spec::{
    launch_prompt_cli_tokens, load_raw_engines_json, parse_launch_prompt_spec,
    resolve_engines_json_path, resolve_launch_prompt_spec, resolve_scripts_dir,
    strip_launch_prompt_args, LaunchPromptMode, LaunchPromptSpec,
    AGENT_PANEL_ENGINES_JSON_ENV, BUNDLED_ENGINES_JSON, ENGINES_JSON_ENV,
};
