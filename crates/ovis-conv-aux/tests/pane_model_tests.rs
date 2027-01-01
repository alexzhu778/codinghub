use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::pane_model::{
    ModelChangeTarget, ModelControl, PaneModelChoice, PaneModelEffort, PaneModelRequest,
    PaneModelSelection, PaneModelSources, PaneModelState, PaneModelVia, change_applied,
    handle_pane_model_request,
};
use serde_json::json;

struct MockModelControl {
    state: Option<PaneModelState>,
    fail_change: Option<String>,
    after_state: Option<Option<PaneModelState>>,
    read_count: usize,
}

impl ModelControl for MockModelControl {
    fn read(&mut self) -> ovis_conv_aux::Result<Option<PaneModelState>> {
        self.read_count += 1;
        if self.read_count > 1
            && let Some(ref after) = self.after_state
        {
            return Ok(after.clone());
        }
        Ok(self.state.clone())
    }

    fn change(&mut self, target: &ModelChangeTarget) -> ovis_conv_aux::Result<()> {
        if let Some(ref msg) = self.fail_change {
            return Err(ConvAuxError::ModelChangeFailed(msg.clone()));
        }
        if let Some(ref mut st) = self.state {
            match target {
                ModelChangeTarget::Model { model } => st.current.model = Some(model.clone()),
                ModelChangeTarget::Effort { effort } => st.current.effort = Some(effort.clone()),
            }
        }
        Ok(())
    }
}

struct MockSources {
    read_only: bool,
    control: Option<MockModelControl>,
    in_terminal: Option<String>,
}

impl PaneModelSources for MockSources {
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn control(
        &mut self,
        _pane_id: &str,
    ) -> ovis_conv_aux::Result<Option<Box<dyn ModelControl + '_>>> {
        Ok(self
            .control
            .as_mut()
            .map(|c| Box::new(RefControl(c)) as Box<dyn ModelControl + '_>))
    }
    fn in_terminal(&mut self, _pane_id: &str) -> Option<String> {
        self.in_terminal.clone()
    }
}

struct RefControl<'a>(&'a mut MockModelControl);

impl ModelControl for RefControl<'_> {
    fn read(&mut self) -> ovis_conv_aux::Result<Option<PaneModelState>> {
        self.0.read()
    }
    fn change(&mut self, target: &ModelChangeTarget) -> ovis_conv_aux::Result<()> {
        self.0.change(target)
    }
}

fn sample_state() -> PaneModelState {
    PaneModelState {
        via: PaneModelVia::Codex,
        models: vec![
            PaneModelChoice {
                id: "gpt-5".to_string(),
                label: "GPT-5".to_string(),
            },
            PaneModelChoice {
                id: "gpt-5-mini".to_string(),
                label: "GPT-5 Mini".to_string(),
            },
        ],
        efforts: vec![
            PaneModelEffort {
                id: "low".to_string(),
                label: "Low".to_string(),
                default: None,
            },
            PaneModelEffort {
                id: "high".to_string(),
                label: "High".to_string(),
                default: Some(true),
            },
        ],
        current: PaneModelSelection {
            model: Some("gpt-5".to_string()),
            effort: Some("high".to_string()),
        },
    }
}

#[test]
fn ignores_other_pathnames_and_validates_get_query() {
    let mut sources = MockSources {
        read_only: false,
        control: None,
        in_terminal: None,
    };
    let other = PaneModelRequest {
        method: "GET".to_string(),
        pathname: "/api/other".to_string(),
        pane_id_query: Some("p1".to_string()),
        body: None,
    };
    assert!(handle_pane_model_request(&other, &mut sources).is_none());

    let missing_q = PaneModelRequest {
        method: "GET".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: None,
    };
    let resp = handle_pane_model_request(&missing_q, &mut sources).expect("resp");
    assert_eq!(resp.status, 400);
    assert_eq!(resp.body["error"]["code"], "missing_pane_id");
}

#[test]
fn get_returns_200_state_or_404_no_control_or_model_in_terminal() {
    let mut sources = MockSources {
        read_only: false,
        control: Some(MockModelControl {
            state: Some(sample_state()),
            fail_change: None,
            after_state: None,
            read_count: 0,
        }),
        in_terminal: None,
    };
    let req = PaneModelRequest {
        method: "GET".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: Some("p1".to_string()),
        body: None,
    };
    let ok = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body["via"], "codex");

    sources.control = None;
    let no_ctl = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(no_ctl.status, 404);
    assert_eq!(no_ctl.body["error"]["code"], "no_model_control");

    sources.in_terminal = Some("Use /model in terminal".to_string());
    let in_term = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(in_term.status, 404);
    assert_eq!(in_term.body["error"]["code"], "model_in_terminal");
    assert_eq!(in_term.body["error"]["message"], "Use /model in terminal");
}

#[test]
fn post_enforces_read_only_and_body_validation() {
    let mut sources = MockSources {
        read_only: true,
        control: None,
        in_terminal: None,
    };
    let req = PaneModelRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: Some(json!({"pane_id": "p1", "model": "gpt-5"})),
    };
    let ro = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(ro.status, 403);
    assert_eq!(ro.body["error"]["code"], "read_only");

    sources.read_only = false;
    let both = PaneModelRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: Some(json!({"pane_id": "p1", "model": "gpt-5", "effort": "low"})),
    };
    let bad = handle_pane_model_request(&both, &mut sources).expect("resp");
    assert_eq!(bad.status, 400);
    assert_eq!(bad.body["error"]["code"], "invalid_model_change");

    let put = PaneModelRequest {
        method: "PUT".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: None,
    };
    let method = handle_pane_model_request(&put, &mut sources).expect("resp");
    assert_eq!(method.status, 400);
    assert_eq!(method.body["error"]["code"], "method_not_allowed");
}

#[test]
fn post_rejects_unoffered_choice_and_applies_valid_change() {
    let mut sources = MockSources {
        read_only: false,
        control: Some(MockModelControl {
            state: Some(sample_state()),
            fail_change: None,
            after_state: None,
            read_count: 0,
        }),
        in_terminal: None,
    };
    let bad_choice = PaneModelRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: Some(json!({"pane_id": "p1", "model": "unknown-model"})),
    };
    let r1 = handle_pane_model_request(&bad_choice, &mut sources).expect("resp");
    assert_eq!(r1.status, 400);
    assert_eq!(r1.body["error"]["code"], "invalid_model_choice");

    let good = PaneModelRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: Some(json!({"pane_id": "p1", "model": "gpt-5-mini"})),
    };
    let r2 = handle_pane_model_request(&good, &mut sources).expect("resp");
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body["applied"], true);
    assert_eq!(r2.body["current"]["model"], "gpt-5-mini");
}

#[test]
fn post_returns_409_on_model_change_failed_or_missing_after_state() {
    let mut sources = MockSources {
        read_only: false,
        control: Some(MockModelControl {
            state: Some(sample_state()),
            fail_change: Some("busy".to_string()),
            after_state: None,
            read_count: 0,
        }),
        in_terminal: None,
    };
    let req = PaneModelRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/model".to_string(),
        pane_id_query: None,
        body: Some(json!({"pane_id": "p1", "effort": "low"})),
    };
    let r1 = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(r1.status, 409);
    assert_eq!(r1.body["error"]["code"], "model_change_failed");

    sources.control = Some(MockModelControl {
        state: Some(sample_state()),
        fail_change: None,
        after_state: Some(None),
        read_count: 0,
    });
    let r2 = handle_pane_model_request(&req, &mut sources).expect("resp");
    assert_eq!(r2.status, 409);
    assert_eq!(r2.body["error"]["code"], "model_change_failed");
}

#[test]
fn change_applied_detects_clamped_or_unchanged_values() {
    let st = sample_state();
    assert!(change_applied(
        &st,
        &ModelChangeTarget::Model {
            model: "gpt-5".to_string()
        }
    ));
    assert!(!change_applied(
        &st,
        &ModelChangeTarget::Model {
            model: "gpt-5-mini".to_string()
        }
    ));
    assert!(change_applied(
        &st,
        &ModelChangeTarget::Effort {
            effort: "high".to_string()
        }
    ));
    assert!(!change_applied(
        &st,
        &ModelChangeTarget::Effort {
            effort: "low".to_string()
        }
    ));
}
