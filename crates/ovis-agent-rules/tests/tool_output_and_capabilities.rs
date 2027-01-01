use ovis_agent_rules::capabilities::{
    herdr_capabilities, herdr_core_capabilities, runtime_identity, HerdrCoreLayout,
    RuntimeIdentity, RuntimeState,
};
use ovis_agent_rules::tool_output::{trim_output, ToolPart, TOOL_OUTPUT_CHARS, WHOLE_OUTPUT_CHARS};
use serde_json::json;

#[test]
fn trim_output_respects_default_and_goal_tool_limits() {
    let mut bash = ToolPart {
        name: "Bash".into(),
        output: String::new(),
        output_ref: None,
        output_size: None,
    };
    let short = "a".repeat(TOOL_OUTPUT_CHARS);
    trim_output(&mut bash, &short, "ref1", None);
    assert_eq!(bash.output, short);
    assert_eq!(bash.output_ref, None);
    assert_eq!(bash.output_size, None);

    let long = "b".repeat(TOOL_OUTPUT_CHARS + 1);
    trim_output(&mut bash, &long, "ref2", None);
    assert_eq!(
        bash.output,
        format!("{}\n… trimmed", "b".repeat(TOOL_OUTPUT_CHARS))
    );
    assert_eq!(bash.output_ref.as_deref(), Some("ref2"));
    assert_eq!(bash.output_size, Some(TOOL_OUTPUT_CHARS + 1));

    let mut goal = ToolPart {
        name: "create_goal".into(),
        output: String::new(),
        output_ref: None,
        output_size: None,
    };
    let goal_text = "g".repeat(12_000);
    trim_output(&mut goal, &goal_text, "ref3", None);
    assert_eq!(goal.output, goal_text);
    assert_eq!(goal.output_ref, None);

    let huge_goal = "h".repeat(WHOLE_OUTPUT_CHARS + 5);
    trim_output(&mut goal, &huge_goal, "ref4", Some(20_000));
    assert_eq!(
        goal.output,
        format!("{}\n… trimmed", "h".repeat(WHOLE_OUTPUT_CHARS))
    );
    assert_eq!(goal.output_ref.as_deref(), Some("ref4"));
    assert_eq!(goal.output_size, Some(20_000));
}

#[test]
fn capabilities_state_and_runtime_identity() {
    let mut state = RuntimeState::new();
    assert_eq!(state.capabilities(), herdr_capabilities());
    state.serve_runtime(Some(herdr_core_capabilities()));
    assert_eq!(state.capabilities(), herdr_core_capabilities());
    state.serve_runtime(None);
    assert_eq!(state.capabilities(), herdr_capabilities());

    assert_eq!(runtime_identity(None), RuntimeIdentity::default());
    assert_eq!(
        runtime_identity(Some(&json!({"runtime": "herdr"}))),
        RuntimeIdentity::default()
    );
    assert_eq!(
        runtime_identity(Some(&json!({
            "runtime": "herdr-core",
            "layout": { "rename": true, "split": "yes", "move": true, "worktrees": false },
            "restore_screen": true
        }))),
        RuntimeIdentity {
            runtime: Some("herdr-core".into()),
            layout: Some(HerdrCoreLayout {
                rename: true,
                split: false,
                move_: true,
                arrange: false,
                worktrees: false,
            }),
            restore_screen: Some(true),
        }
    );
}
