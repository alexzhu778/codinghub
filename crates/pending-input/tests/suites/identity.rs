use pending_input::{same_pending_identity, PendingIdentity};

fn base_identity() -> PendingIdentity {
    PendingIdentity {
        agent: Some("claude".to_owned()),
        terminal_id: "t1".to_owned(),
        session: None,
        process_pid: Some(12),
        process_birth: Some(100_000),
        omo_session: None,
        claude_session: None,
        pi_session: None,
    }
}

#[test]
fn refuses_known_process_birth_native_session_and_omo_session_replacements_regression_540() {
    let identity = base_identity();
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            process_pid: Some(13),
            ..identity.clone()
        },
        None,
    ));
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            process_birth: Some(110_000),
            ..identity.clone()
        },
        None,
    ));
    assert!(!same_pending_identity(
        &PendingIdentity {
            session: Some("old".to_owned()),
            ..identity.clone()
        },
        &PendingIdentity {
            session: Some("new".to_owned()),
            ..identity.clone()
        },
        None,
    ));
    assert!(!same_pending_identity(
        &PendingIdentity {
            omo_session: Some("old".to_owned()),
            ..identity.clone()
        },
        &PendingIdentity {
            omo_session: Some("new".to_owned()),
            ..identity.clone()
        },
        None,
    ));
}

#[test]
fn refuses_a_hookless_claudes_session_switched_by_clear_or_resume_in_the_same_process_regression_540(
) {
    let identity = base_identity();
    assert!(!same_pending_identity(
        &PendingIdentity {
            claude_session: Some("before-clear".to_owned()),
            ..identity.clone()
        },
        &PendingIdentity {
            claude_session: Some("after-clear".to_owned()),
            ..identity.clone()
        },
        None,
    ));
    assert!(same_pending_identity(
        &PendingIdentity {
            claude_session: Some("same".to_owned()),
            ..identity.clone()
        },
        &PendingIdentity {
            claude_session: Some("same".to_owned()),
            ..identity.clone()
        },
        None,
    ));
    assert!(same_pending_identity(
        &PendingIdentity {
            claude_session: None,
            ..identity.clone()
        },
        &PendingIdentity {
            claude_session: Some("learned".to_owned()),
            ..identity.clone()
        },
        None,
    ));
    assert!(same_pending_identity(
        &PendingIdentity {
            claude_session: Some("known".to_owned()),
            ..identity.clone()
        },
        &PendingIdentity {
            claude_session: None,
            ..identity.clone()
        },
        None,
    ));
}

#[test]
fn permits_identity_parts_that_were_unknown_on_either_read_control_540() {
    let identity = base_identity();
    let unknown = PendingIdentity::new(Some("claude".to_owned()), "t1", None);
    let known = PendingIdentity {
        session: Some("native".to_owned()),
        omo_session: Some("omo".to_owned()),
        ..identity.clone()
    };
    assert!(same_pending_identity(&unknown, &known, None));
    assert!(same_pending_identity(&known, &unknown, None));
    assert!(same_pending_identity(&identity, &identity.clone(), None));
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            terminal_id: "t2".to_owned(),
            ..identity.clone()
        },
        None,
    ));
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            agent: None,
            ..identity.clone()
        },
        None,
    ));
}

#[test]
fn refuses_a_known_start_of_the_same_pid_that_can_no_longer_be_read_and_keeps_every_other_unknown_part_permitted(
) {
    let identity = base_identity();
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            process_birth: None,
            ..identity.clone()
        },
        None,
    ));
    assert!(same_pending_identity(
        &identity,
        &PendingIdentity {
            process_pid: None,
            process_birth: None,
            ..identity.clone()
        },
        None,
    ));
    assert!(same_pending_identity(
        &PendingIdentity {
            process_birth: None,
            ..identity.clone()
        },
        &identity,
        None,
    ));
}

#[test]
fn tolerates_only_the_existing_macos_birth_precision_control_540() {
    let identity = base_identity();
    assert!(same_pending_identity(
        &identity,
        &PendingIdentity {
            process_birth: Some(101_000),
            ..identity.clone()
        },
        Some("darwin"),
    ));
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            process_birth: Some(101_001),
            ..identity.clone()
        },
        Some("darwin"),
    ));
    assert!(!same_pending_identity(
        &identity,
        &PendingIdentity {
            process_birth: Some(101_000),
            ..identity.clone()
        },
        Some("linux"),
    ));
}
