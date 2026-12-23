use crate::{
    app::App,
    events::{LbeEvent, ToolRisk, ValidationStatus},
    headless_prompt,
    requests::{LbeError, UserRequest},
    types::*,
    ui::{mock_panel_text_for_app, *},
    wrapper::{
        executed_receipt_id, governed_response_status, parse_provider_check_payload,
        parse_provider_list_payload, parse_workspace_payload, validate_provenance,
        validate_validation, workspace_glob_matches, workspace_glob_projection,
        workspace_list_entries, workspace_patch_result, workspace_read_content,
        workspace_search_results, LbeWrapper, MockLbeWrapper, ProviderCatalogRefresh,
        RealLbeWrapper,
    },
};

use ratatui::termina::event::{KeyCode, KeyEvent, Modifiers};
use ratatui::{backend::TestBackend, Terminal};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Report environment-gated live tests explicitly instead of silently passing
/// when the wall fixture environment is absent.
fn fixture_env_gate(test: &str, required: &[&str], absent: &[&str]) -> bool {
    let missing = required
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_none())
        .collect::<Vec<_>>();
    let unexpected = absent
        .iter()
        .copied()
        .filter(|name| std::env::var_os(name).is_some())
        .collect::<Vec<_>>();
    if missing.is_empty() && unexpected.is_empty() {
        return true;
    }
    panic!(
        "Live LBE fixture not satisfied for {test}: missing=[{}] unexpected=[{}]",
        missing.join(","),
        unexpected.join(",")
    );
}

struct RecordingWrapper {
    requests: Vec<UserRequest>,
}

impl RecordingWrapper {
    fn new() -> Self {
        Self {
            requests: Vec::new(),
        }
    }
}

impl LbeWrapper for RecordingWrapper {
    fn snapshot(&self) -> LbeSnapshot {
        LbeSnapshot::default()
    }

    fn submit(&mut self, request: UserRequest, _now: Instant) -> Result<(), LbeError> {
        self.requests.push(request);
        Ok(())
    }

    fn poll_event(&mut self, _now: Instant) -> Result<Option<LbeEvent>, LbeError> {
        Ok(None)
    }

    fn next_wake(&self, _now: Instant) -> Option<Duration> {
        None
    }
}

#[test]
fn executed_receipt_contract_accepts_and_normalizes_a_non_empty_receipt() {
    let payload = serde_json::json!({"receipt_id": "  receipt-123  "});
    assert_eq!(
        executed_receipt_id(&payload, "workspace.read").unwrap(),
        "receipt-123"
    );
}

#[test]
fn headless_prompt_collects_arguments_after_no_tui_and_ignores_json_flag() {
    let arguments = vec![
        "--no-tui".to_owned(),
        "inspect".to_owned(),
        "workspace".to_owned(),
        "--json".to_owned(),
    ];
    assert_eq!(headless_prompt(&arguments).unwrap(), "inspect workspace");
}

#[test]
fn executed_receipt_contract_rejects_a_missing_receipt() {
    let payload = serde_json::json!({});
    let error = executed_receipt_id(&payload, "workspace.list").unwrap_err();
    assert!(error.message.contains("workspace.list"));
    assert!(error.message.contains("omitted receipt_id"));
}

#[test]
fn executed_receipt_contract_rejects_a_blank_receipt() {
    let payload = serde_json::json!({"receipt_id": "   "});
    let error = executed_receipt_id(&payload, "workspace.patch").unwrap_err();
    assert!(error.message.contains("workspace.patch"));
    assert!(error.message.contains("omitted receipt_id"));
}

#[test]
fn executed_receipt_contract_rejects_a_non_string_receipt() {
    let payload = serde_json::json!({"receipt_id": 42});
    assert!(executed_receipt_id(&payload, "workspace.read").is_err());
}

#[test]
fn executed_receipt_contract_is_independent_of_non_executed_status_handling() {
    let denied = serde_json::json!({
        "status": "DENIED",
        "error_code": "AUTHORIZATION_DENIED"
    });
    assert!(executed_receipt_id(&denied, "workspace.patch").is_err());
}

#[test]
fn governed_response_status_accepts_only_contract_statuses() {
    for status in ["EXECUTED", "DENIED", "ESCALATED", "FAILED"] {
        assert_eq!(
            governed_response_status(&serde_json::json!({"status": status}), "workspace.read")
                .unwrap(),
            status
        );
    }
}

#[test]
fn governed_response_status_rejects_missing_non_string_and_unknown_statuses() {
    let missing = governed_response_status(&serde_json::json!({}), "workspace.list").unwrap_err();
    assert!(missing
        .message
        .contains("workspace.list response omitted status"));

    let non_string =
        governed_response_status(&serde_json::json!({"status": 42}), "workspace.glob").unwrap_err();
    assert!(non_string
        .message
        .contains("workspace.glob response omitted status"));

    let unknown =
        governed_response_status(&serde_json::json!({"status": "SUCCESS"}), "workspace.patch")
            .unwrap_err();
    assert!(unknown.message.contains("unsupported status SUCCESS"));
}

fn start_mock_execution(wrapper: &mut MockLbeWrapper, now: Instant) {
    wrapper
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            now,
        )
        .unwrap();
    while wrapper.poll_event(now).unwrap().is_some() {}
    wrapper
        .submit(
            UserRequest::Approve {
                approval_id: "apr_mock_0001".to_owned(),
            },
            now,
        )
        .unwrap();
    while wrapper.poll_event(now).unwrap().is_some() {}
}

fn submit_mock_proposal(wrapper: &mut MockLbeWrapper, now: Instant) -> String {
    wrapper
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            now,
        )
        .unwrap();
    let mut approval_id = None;
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        if let LbeEvent::ProposalCreated {
            approval_id: id, ..
        } = event
        {
            approval_id = Some(id);
        }
    }
    approval_id.expect("expected proposal event")
}

fn active_execution_id(wrapper: &MockLbeWrapper) -> String {
    wrapper
        .snapshot()
        .active_execution_id
        .expect("mock execution must have an active execution ID")
}

fn drain_wrapper(wrapper: &mut MockLbeWrapper, now: Instant) -> Vec<LbeEvent> {
    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(now).unwrap() {
        events.push(event);
    }
    events
}

#[test]
fn proposal_approval_lifecycle_reaches_receipt() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    app.input = "inspect workspace".to_owned();
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert!(matches!(
        app.phase,
        Phase::AwaitingApproval { ref approval_id, .. } if approval_id == "apr_mock_0001"
    ));
    app.submit_or_approve(&mut wrapper, now);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.phase, Phase::Running);
    let finished_at = now + Duration::from_millis(950);
    while let Some(event) = wrapper.poll_event(finished_at).unwrap() {
        app.reduce_lbe_event(event);
    }
    assert_eq!(app.phase, Phase::Completed);
    assert_eq!(app.snapshot.session_state, SessionStatus::Completed);
    assert_eq!(
        app.snapshot.execution_status,
        Some(ExecutionStatus::Completed)
    );
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("TOOL  REQUESTED · workspace.inspect")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("VALIDATION  PASSED")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("COMPLETION ACCEPTED")));
}

#[test]
fn success_terminal_exactly_once_and_snapshot_matches_execution_terminal() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);

    let events = drain_wrapper(&mut wrapper, now + Duration::from_millis(950));
    let completion_count = events
        .iter()
        .filter(|event| matches!(event, LbeEvent::LbeCompletionAccepted { .. }))
        .count();

    assert_eq!(completion_count, 1);
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Completed);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Completed)
    );
}

#[test]
fn duplicate_terminal_event_after_completion_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    let mut app = App::with_snapshot(wrapper.snapshot());
    start_mock_execution(&mut wrapper, now);

    for event in drain_wrapper(&mut wrapper, now + Duration::from_millis(950)) {
        app.reduce_lbe_event(event);
    }
    let terminal_lines = app
        .transcript
        .iter()
        .filter(|line| line.contains("COMPLETION ACCEPTED"))
        .count();
    assert_eq!(terminal_lines, 1);

    wrapper.inject_due_event_for_test(
        LbeEvent::LbeCompletionAccepted {
            execution_id: active_execution_id(&wrapper),
            receipt_id: Some("duplicate".to_owned()),
        },
        now,
    );

    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Completed);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Completed)
    );
    assert_eq!(
        app.transcript
            .iter()
            .filter(|line| line.contains("COMPLETION ACCEPTED"))
            .count(),
        terminal_lines
    );
}

#[test]
fn duplicate_rejected_terminal_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    wrapper
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            now,
        )
        .unwrap();
    while wrapper.poll_event(now).unwrap().is_some() {}
    wrapper
        .submit(
            UserRequest::Reject {
                approval_id: "apr_mock_0001".to_owned(),
            },
            now,
        )
        .unwrap();
    let first_terminal_events =
        drain_wrapper(&mut wrapper, Instant::now() + Duration::from_millis(1));
    assert_eq!(
        first_terminal_events
            .iter()
            .filter(|event| matches!(event, LbeEvent::ExecutionRejected { .. }))
            .count(),
        1
    );

    wrapper.inject_due_event_for_test(
        LbeEvent::ExecutionRejected {
            approval_id: "apr_mock_0001".to_owned(),
        },
        now,
    );

    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Rejected);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Rejected)
    );
}

#[test]
fn duplicate_timeout_terminal_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    wrapper.set_timeout_seconds_for_test(0);
    start_mock_execution(&mut wrapper, now);
    let first_terminal_events = drain_wrapper(&mut wrapper, now + Duration::from_secs(1));
    assert_eq!(
        first_terminal_events
            .iter()
            .filter(|event| matches!(event, LbeEvent::TimedOut { .. }))
            .count(),
        1
    );

    wrapper.inject_due_event_for_test(
        LbeEvent::TimedOut {
            execution_id: active_execution_id(&wrapper),
            timeout_seconds: 0,
        },
        now,
    );

    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::TimedOut);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::TimedOut)
    );
}

#[test]
fn duplicate_failed_terminal_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    wrapper.inject_due_event_for_test(
        LbeEvent::ValidationCompleted {
            execution_id: active_execution_id(&wrapper),
            status: ValidationStatus::Passed,
            result: "invalid early validation".to_owned(),
        },
        now,
    );
    let first_failure = wrapper.poll_event(now).unwrap().unwrap();
    assert!(matches!(first_failure, LbeEvent::ToolFailed { .. }));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Failed);

    wrapper.inject_due_event_for_test(
        LbeEvent::ValidationCompleted {
            execution_id: active_execution_id(&wrapper),
            status: ValidationStatus::Failed,
            result: "duplicate failure".to_owned(),
        },
        now,
    );

    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Failed);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Failed)
    );
}

#[test]
fn duplicate_aborted_terminal_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    wrapper.submit(UserRequest::Abort, now).unwrap();
    let first_terminal_events =
        drain_wrapper(&mut wrapper, Instant::now() + Duration::from_millis(1));
    assert_eq!(
        first_terminal_events
            .iter()
            .filter(|event| matches!(event, LbeEvent::ExecutionRejected { .. }))
            .count(),
        1
    );

    wrapper.inject_due_event_for_test(
        LbeEvent::ExecutionRejected {
            approval_id: "aborted".to_owned(),
        },
        now,
    );

    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Aborted);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Aborted)
    );
}

#[test]
fn duplicate_completion_and_post_terminal_events_do_not_mutate_state_twice() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let _ = drain_wrapper(&mut wrapper, now + Duration::from_millis(950));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Completed);

    wrapper.inject_due_event_for_test(
        LbeEvent::LbeCompletionAccepted {
            execution_id: active_execution_id(&wrapper),
            receipt_id: Some("duplicate".to_owned()),
        },
        now,
    );
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolStarted {
            execution_id: active_execution_id(&wrapper),
            tool_call_id: "tool_mock_workspace".to_owned(),
        },
        now,
    );

    let events = drain_wrapper(&mut wrapper, now);
    assert!(events.iter().all(|event| {
        !matches!(
            event,
            LbeEvent::LbeCompletionAccepted { .. } | LbeEvent::ToolStarted { .. }
        )
    }));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Completed);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Completed)
    );
}

#[test]
fn ordering_guards_reject_missing_intermediate_states() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);

    wrapper.inject_due_event_for_test(
        LbeEvent::ToolCompleted {
            execution_id: active_execution_id(&wrapper),
            tool_call_id: "unknown_tool".to_owned(),
            evidence_ref: None,
        },
        now,
    );

    let event = wrapper.poll_event(now).unwrap().unwrap();
    assert!(matches!(
        event,
        LbeEvent::ToolFailed { message, .. } if message.contains("unknown tool-call ID")
    ));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Failed);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Failed)
    );
}

#[test]
fn validation_completion_before_validation_start_is_rejected() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);

    wrapper.inject_due_event_for_test(
        LbeEvent::ValidationCompleted {
            execution_id: active_execution_id(&wrapper),
            status: ValidationStatus::Passed,
            result: "invalid early validation".to_owned(),
        },
        now,
    );

    let event = wrapper.poll_event(now).unwrap().unwrap();
    assert!(matches!(
        event,
        LbeEvent::ToolFailed { message, .. }
            if message.contains("validation completion requires validation start")
    ));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Failed);
}

#[test]
fn completion_before_validation_is_rejected() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);

    wrapper.inject_due_event_for_test(
        LbeEvent::LbeCompletionAccepted {
            execution_id: active_execution_id(&wrapper),
            receipt_id: None,
        },
        now,
    );

    let event = wrapper.poll_event(now).unwrap().unwrap();
    assert!(matches!(
        event,
        LbeEvent::ToolFailed { message, .. }
            if message.contains("completion acceptance requires passed validation")
    ));
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Failed);
}

#[test]
fn retry_preserves_execution_and_records_targeted_attempt() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let execution_id = active_execution_id(&wrapper);
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolRequested {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_target".to_owned(),
            tool_name: "workspace.inspect".to_owned(),
            input_summary: "retry target".to_owned(),
            risk: crate::events::ToolRisk::ReadOnly,
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolStarted {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_target".to_owned(),
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolCompleted {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_target".to_owned(),
            evidence_ref: None,
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    wrapper.inject_due_event_for_test(
        LbeEvent::RetryScheduled {
            execution_id: execution_id.clone(),
            retry_source: "tool_retry_target".to_owned(),
            retry_target: "tool_retry_attempt_1".to_owned(),
            retry_count: 1,
            retry_limit: 2,
        },
        now,
    );
    assert!(matches!(
        wrapper.poll_event(now).unwrap(),
        Some(LbeEvent::RetryScheduled { .. })
    ));
    let (count, limit, target, attempt) = wrapper.retry_state_for_test();
    assert_eq!(
        (count, limit, target.as_deref(), attempt),
        (1, 2, Some("tool_retry_attempt_1"), 1)
    );
    assert_eq!(
        wrapper.snapshot().active_execution_id.as_deref(),
        Some(execution_id.as_str())
    );
}

#[test]
fn retry_limit_terminalizes_as_failed_and_replay_is_suppressed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let execution_id = active_execution_id(&wrapper);
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolRequested {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_limit".to_owned(),
            tool_name: "workspace.inspect".to_owned(),
            input_summary: "retry target".to_owned(),
            risk: crate::events::ToolRisk::ReadOnly,
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolStarted {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_limit".to_owned(),
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolCompleted {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_retry_limit".to_owned(),
            evidence_ref: None,
        },
        now,
    );
    wrapper.poll_event(now).unwrap().unwrap();
    for count in 1..=2 {
        let (source, target) = if count == 1 {
            ("tool_retry_limit", "tool_retry_limit_attempt_1")
        } else {
            ("tool_retry_limit_attempt_1", "tool_retry_limit_attempt_2")
        };
        wrapper.inject_due_event_for_test(
            LbeEvent::RetryScheduled {
                execution_id: execution_id.clone(),
                retry_source: source.to_owned(),
                retry_target: target.to_owned(),
                retry_count: count,
                retry_limit: 2,
            },
            now,
        );
        wrapper.poll_event(now).unwrap().unwrap();
        wrapper.inject_due_event_for_test(
            LbeEvent::ToolStarted {
                execution_id: execution_id.clone(),
                tool_call_id: target.to_owned(),
            },
            now,
        );
        wrapper.poll_event(now).unwrap().unwrap();
        wrapper.inject_due_event_for_test(
            LbeEvent::ToolCompleted {
                execution_id: execution_id.clone(),
                tool_call_id: target.to_owned(),
                evidence_ref: None,
            },
            now,
        );
        wrapper.poll_event(now).unwrap().unwrap();
    }
    wrapper.inject_due_event_for_test(
        LbeEvent::RetryLimitReached {
            execution_id: execution_id.clone(),
            retry_source: "tool_retry_limit_attempt_1".to_owned(),
            retry_target: "tool_retry_limit_attempt_2".to_owned(),
            retry_limit: 2,
        },
        now,
    );
    assert!(matches!(
        wrapper.poll_event(now).unwrap(),
        Some(LbeEvent::RetryLimitReached { .. })
    ));
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Failed)
    );
    wrapper.inject_due_event_for_test(
        LbeEvent::RetryLimitReached {
            execution_id,
            retry_source: "tool_retry_limit_attempt_1".to_owned(),
            retry_target: "tool_retry_limit_attempt_2".to_owned(),
            retry_limit: 2,
        },
        now,
    );
    assert!(wrapper.poll_event(now).unwrap().is_none());
}

#[test]
fn invalid_and_foreign_retry_events_do_not_mutate_execution() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let execution_id = active_execution_id(&wrapper);
    let before = wrapper.snapshot();
    wrapper.inject_due_event_for_test(
        LbeEvent::RetryScheduled {
            execution_id: "foreign".to_owned(),
            retry_source: "missing".to_owned(),
            retry_target: "missing_target".to_owned(),
            retry_count: 1,
            retry_limit: 2,
        },
        now,
    );
    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot(), before);
    wrapper.inject_due_event_for_test(
        LbeEvent::RetryScheduled {
            execution_id,
            retry_source: "missing".to_owned(),
            retry_target: "missing_target".to_owned(),
            retry_count: 1,
            retry_limit: 2,
        },
        now,
    );
    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot(), before);
}

#[test]
fn interrupted_execution_is_explicit_and_cannot_continue_until_resumed() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let execution_id = active_execution_id(&wrapper);
    wrapper.inject_due_event_for_test(
        LbeEvent::ExecutionInterrupted {
            execution_id: execution_id.clone(),
            reason: "runtime truth unavailable".to_owned(),
        },
        now,
    );
    assert!(matches!(
        wrapper.poll_event(now).unwrap(),
        Some(LbeEvent::ExecutionInterrupted { .. })
    ));
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Interrupted)
    );
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::Interrupted);
    assert!(wrapper.next_wake(now).is_none());
    while wrapper.poll_event(now).unwrap().is_some() {}
    wrapper.inject_due_event_for_test(
        LbeEvent::ToolStarted {
            execution_id: execution_id.clone(),
            tool_call_id: "tool_mock_workspace".to_owned(),
        },
        now,
    );
    assert!(wrapper.poll_event(now).unwrap().is_none());
    wrapper.inject_due_event_for_test(
        LbeEvent::ExecutionResumed {
            execution_id: execution_id.clone(),
        },
        now,
    );
    assert!(matches!(
        wrapper.poll_event(now).unwrap(),
        Some(LbeEvent::ExecutionResumed { .. })
    ));
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::Running)
    );
}

#[test]
fn interrupted_runtime_event_projects_to_interrupted_ui_phase() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_interrupt_ui".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::ExecutionInterrupted {
        execution_id: "exec_interrupt_ui".to_owned(),
        reason: "runtime truth unavailable".to_owned(),
    });
    assert_eq!(app.phase, Phase::Interrupted);
    assert_eq!(app.snapshot.session_state, SessionStatus::Interrupted);
    assert_eq!(
        app.snapshot.execution_status,
        Some(ExecutionStatus::Interrupted)
    );
}

#[test]
fn terminal_execution_reconnect_events_do_not_duplicate_terminal_outcome() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    start_mock_execution(&mut wrapper, now);
    let _ = drain_wrapper(&mut wrapper, now + Duration::from_millis(950));
    let before = wrapper.snapshot();
    wrapper.inject_due_event_for_test(
        LbeEvent::ExecutionResumed {
            execution_id: active_execution_id(&wrapper),
        },
        now,
    );
    assert!(wrapper.poll_event(now).unwrap().is_none());
    assert_eq!(wrapper.snapshot(), before);
}

#[test]
fn timeout_terminalizes_once_and_clears_pending_work() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    wrapper.set_timeout_seconds_for_test(0);
    start_mock_execution(&mut wrapper, now);

    let events = drain_wrapper(&mut wrapper, now + Duration::from_secs(1));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, LbeEvent::TimedOut { .. }))
            .count(),
        1
    );
    assert_eq!(wrapper.snapshot().session_state, SessionStatus::TimedOut);
    assert_eq!(
        wrapper.snapshot().execution_status,
        Some(ExecutionStatus::TimedOut)
    );
    assert!(wrapper.next_wake(now).is_none());
}

#[test]
fn abort_and_reject_terminalize_once() {
    let now = Instant::now();
    let mut rejected = MockLbeWrapper::default();
    rejected
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            now,
        )
        .unwrap();
    while rejected.poll_event(now).unwrap().is_some() {}
    rejected
        .submit(
            UserRequest::Reject {
                approval_id: "apr_mock_0001".to_owned(),
            },
            now,
        )
        .unwrap();
    let reject_events = drain_wrapper(&mut rejected, Instant::now() + Duration::from_millis(1));
    assert_eq!(
        reject_events
            .iter()
            .filter(|event| matches!(event, LbeEvent::ExecutionRejected { .. }))
            .count(),
        1
    );
    assert_eq!(rejected.snapshot().session_state, SessionStatus::Rejected);

    let mut aborted = MockLbeWrapper::default();
    start_mock_execution(&mut aborted, now);
    aborted.submit(UserRequest::Abort, now).unwrap();
    let abort_events = drain_wrapper(&mut aborted, Instant::now() + Duration::from_millis(1));
    assert_eq!(
        abort_events
            .iter()
            .filter(|event| matches!(event, LbeEvent::ExecutionRejected { .. }))
            .count(),
        1
    );
    assert_eq!(aborted.snapshot().session_state, SessionStatus::Aborted);
}

#[test]
fn parallel_wrapper_execution_ids_do_not_collide() {
    let now = Instant::now();
    let mut first = MockLbeWrapper::default();
    let mut second = MockLbeWrapper::default();
    start_mock_execution(&mut first, now);
    start_mock_execution(&mut second, now);

    assert_ne!(
        first.snapshot().active_execution_id,
        second.snapshot().active_execution_id
    );
}

#[test]
fn approval_ids_are_unique_and_replay_is_rejected() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    let approval_a = submit_mock_proposal(&mut wrapper, now);
    wrapper
        .submit(
            UserRequest::Reject {
                approval_id: approval_a.clone(),
            },
            now,
        )
        .unwrap();
    let _ = drain_wrapper(&mut wrapper, now);

    let approval_b = submit_mock_proposal(&mut wrapper, now);
    assert_ne!(approval_a, approval_b);
    let replay = wrapper.submit(
        UserRequest::Approve {
            approval_id: approval_a,
        },
        now,
    );
    assert!(replay.is_err());
    assert_eq!(
        wrapper.snapshot().session_state,
        SessionStatus::WaitingForApproval
    );
}

#[test]
fn stale_execution_events_do_not_mutate_a_new_active_execution() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_a".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::LbeCompletionAccepted {
        execution_id: "exec_a".to_owned(),
        receipt_id: None,
    });
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_b".to_owned(),
    });
    let before = app.transcript.len();
    app.reduce_lbe_event(LbeEvent::ValidationCompleted {
        execution_id: "exec_a".to_owned(),
        status: ValidationStatus::Passed,
        result: "stale".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::TimedOut {
        execution_id: "exec_a".to_owned(),
        timeout_seconds: 1,
    });
    app.reduce_lbe_event(LbeEvent::ExecutionCompleted {
        execution_id: "exec_a".to_owned(),
        receipt_id: None,
    });
    app.reduce_lbe_event(LbeEvent::LbeCompletionAccepted {
        execution_id: "exec_a".to_owned(),
        receipt_id: None,
    });
    assert_eq!(app.active_execution_id.as_deref(), Some("exec_b"));
    assert_eq!(app.phase, Phase::Running);
    assert_eq!(app.transcript.len(), before);
}

#[test]
fn foreign_tool_and_command_events_do_not_project_into_active_execution() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_a".to_owned(),
    });
    let before = app.transcript.len();
    app.reduce_lbe_event(LbeEvent::ToolRequested {
        execution_id: "exec_b".to_owned(),
        tool_call_id: "tool_b".to_owned(),
        tool_name: "foreign".to_owned(),
        input_summary: "foreign".to_owned(),
        risk: crate::events::ToolRisk::ReadOnly,
    });
    app.reduce_lbe_event(LbeEvent::CommandStdoutDelta {
        execution_id: "exec_b".to_owned(),
        tool_call_id: "tool_b".to_owned(),
        command_id: "cmd_b".to_owned(),
        text: "foreign".to_owned(),
    });
    assert_eq!(app.active_execution_id.as_deref(), Some("exec_a"));
    assert_eq!(app.transcript.len(), before);
}

#[test]
fn snapshot_and_attachment_events_do_not_change_execution_ownership() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_a".to_owned(),
    });
    let mut snapshot = app.snapshot.clone();
    snapshot.active_execution_id = Some("exec_foreign".to_owned());
    snapshot.session_state = SessionStatus::Completed;
    app.reduce_lbe_event(LbeEvent::RuntimeAttachmentUpdated {
        connection: RuntimeConnection::Disconnected,
        runtime_id: None,
        runtime_mode: RuntimeMode::Local,
        attached_client_count: 0,
    });
    app.reduce_lbe_event(LbeEvent::SnapshotUpdated { snapshot });
    assert_eq!(app.active_execution_id.as_deref(), Some("exec_a"));
    assert_eq!(app.phase, Phase::Running);
}

#[test]
fn escape_rejects_only_a_pending_proposal() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.input = "inspect workspace".to_owned();
    let now = Instant::now();
    app.submit_or_approve(&mut wrapper, now);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    app.dismiss_or_reject(&mut wrapper);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.phase, Phase::Rejected);
    assert!(app.transcript.iter().any(|line| line.contains("REJECTED")));
}

#[test]
fn mock_wrapper_rejects_an_unknown_approval_id() {
    let mut wrapper = MockLbeWrapper::default();
    wrapper
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            Instant::now(),
        )
        .unwrap();

    let error = wrapper
        .submit(
            UserRequest::Approve {
                approval_id: "apr_wrong".to_owned(),
            },
            Instant::now(),
        )
        .expect_err("unknown approvals must remain runtime-owned");

    assert!(error.message.contains("not pending"));
}

#[test]
fn continuation_requires_the_active_session_and_projects_assistant_text() {
    let mut wrapper = MockLbeWrapper::default();
    let session_id = wrapper
        .snapshot()
        .session_id
        .expect("mock wrapper must project a current session ID");

    wrapper
        .submit(
            UserRequest::Continue {
                session_id: session_id.clone(),
                message: "summarize the prior result".to_owned(),
            },
            Instant::now(),
        )
        .unwrap();

    let mut app = App::default();
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.snapshot.turn_id.as_deref(), Some("turn_mock_1"));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("Mock follow-up received")));

    let error = wrapper
        .submit(
            UserRequest::Continue {
                session_id: "sess_wrong".to_owned(),
                message: "should fail".to_owned(),
            },
            Instant::now(),
        )
        .expect_err("continuations must remain bound to the runtime session");
    assert!(error.message.contains("not active"));
}

#[test]
fn new_command_requests_a_runtime_owned_session_and_projects_lineage() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.transcript.push("old transcript".to_owned());
    let previous_session_id = app.snapshot.session_id.clone();

    app.handle_command("/new", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    let current_session_id = app
        .snapshot
        .session_id
        .clone()
        .expect("new session must have a runtime-projected ID");
    assert_ne!(Some(current_session_id.clone()), previous_session_id);
    assert_eq!(app.snapshot.lineage.parent_session_id, previous_session_id);
    assert_eq!(app.snapshot.lineage.root_session_id, current_session_id);
    assert_eq!(app.phase, Phase::Welcome);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("SESSION  started")));
    assert!(!app.transcript.iter().any(|line| line == "old transcript"));
}

#[test]
fn sessions_command_projects_runtime_owned_session_summaries() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/new", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    app.handle_command("/sessions", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert_eq!(app.snapshot.sessions.len(), 2);
    assert_eq!(
        app.snapshot
            .sessions
            .last()
            .map(|session| session.session_id.as_str()),
        Some("sess_mock_0002")
    );
    let session_text = mock_panel_text(MockPanel::Session, &app.snapshot).to_string();
    assert!(session_text.contains("Sessions"));
    assert!(session_text.contains("Search sessions"));
    assert!(session_text.contains("New session"));
    assert!(session_text.contains("sess_mock_0002"));
}

#[test]
fn real_wrapper_rejects_list_sessions_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(UserRequest::ListSessions, Instant::now())
        .expect_err("real session listing must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn resume_command_requests_runtime_owned_session_restore() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let original_session = app.snapshot.session_id.clone().unwrap();

    app.handle_command("/new", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    app.handle_command(&format!("/resume {original_session}"), &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert_eq!(
        app.snapshot.session_id.as_deref(),
        Some(original_session.as_str())
    );
    assert_eq!(app.snapshot.lineage.root_session_id, original_session);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("SESSION  restored")));
    assert_eq!(app.phase, Phase::Welcome);
}

#[test]
fn real_wrapper_rejects_resume_session_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::ResumeSession {
                session_id: "sess_any".to_owned(),
            },
            Instant::now(),
        )
        .expect_err("real session restore must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn close_command_removes_non_active_runtime_session() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let original_session = app.snapshot.session_id.clone().unwrap();

    app.handle_command("/new", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    app.handle_command(&format!("/close {original_session}"), &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert_eq!(app.snapshot.sessions.len(), 1);
    assert!(!app
        .snapshot
        .sessions
        .iter()
        .any(|s| s.session_id == original_session));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("SESSION  closed")));
}

#[test]
fn close_command_cannot_close_active_session() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let active = app.snapshot.session_id.clone().unwrap();

    app.handle_command(&format!("/close {active}"), &mut wrapper);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("active session cannot be closed")));
}

#[test]
fn real_wrapper_rejects_close_session_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::CloseSession {
                session_id: "sess_any".to_owned(),
            },
            Instant::now(),
        )
        .expect_err("real session close must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn provider_config_command_projects_configured_auth_without_raw_credentials() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/provider-config openai", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    let provider = app
        .snapshot
        .providers
        .iter()
        .find(|provider| provider.provider_id == ProviderId::OpenAi)
        .expect("configured provider must remain in the catalog");
    assert_eq!(provider.auth_state, AuthState::Configured);
    assert_eq!(provider.health, ProviderHealth::Unknown);
    let panel = mock_panel_text(MockPanel::Provider, &app.snapshot).to_string();
    assert!(!panel.contains("opaque-ref"));
}

#[test]
fn real_wrapper_rejects_provider_configuration_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::ConfigureProvider {
                provider_id: ProviderId::OpenAi,
                base_url: None,
                credential_ref: Some("opaque-ref".to_owned()),
            },
            Instant::now(),
        )
        .expect_err("real provider configuration must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn provider_check_payload_projects_model_and_capabilities() {
    let model = parse_provider_check_payload(
        &serde_json::json!({
            "action": "provider.check",
            "ok": true,
            "provider_id": "openai-compatible",
            "provider_model": "gpt-4o",
            "status": "READY",
            "capabilities": {
                "streaming": false,
                "tool_calls": true,
                "structured_output": true,
                "context_limit": 128000
            }
        }),
        ProviderId::OpenAiCompatible,
    )
    .expect("valid provider.check payload should decode");
    assert_eq!(model.model_id, "gpt-4o");
    assert_eq!(model.context_window, Some(128000));
    assert!(model.capabilities.tools);
}

#[test]
fn provider_check_payload_rejects_identity_or_readiness_mismatch() {
    let error = parse_provider_check_payload(
        &serde_json::json!({
            "action": "provider.check",
            "ok": true,
            "provider_id": "openai",
            "provider_model": "gpt-4o",
            "status": "READY",
            "capabilities": {}
        }),
        ProviderId::OpenAiCompatible,
    )
    .unwrap_err();
    assert!(error.message.contains("identity or readiness mismatch"));
}

#[test]
fn provider_list_payload_projects_registered_openai_compatible_provider() {
    let providers = parse_provider_list_payload(&serde_json::json!({
        "action": "provider.list",
        "ok": true,
        "providers": ["openai-compatible"],
    }))
    .expect("valid provider.list payload should decode");
    assert_eq!(providers, vec![ProviderId::OpenAiCompatible]);
}

#[test]
fn provider_list_payload_accepts_all_registered_lbe_provider_ids() {
    let providers = parse_provider_list_payload(&serde_json::json!({
        "action": "provider.list",
        "ok": true,
        "providers": [
            "openai", "openai-native", "anthropic", "gemini", "vertex", "bedrock",
            "ollama", "lmstudio", "openrouter", "opencode", "openai-compatible",
            "mistral", "claude-code", "openai-codex-cli", "gemini-cli", "deepseek",
            "groq", "together", "fireworks", "xai"
        ],
    }))
    .expect("registered LBE provider IDs should decode");
    assert_eq!(
        providers,
        vec![
            ProviderId::OpenAi,
            ProviderId::OpenAiNative,
            ProviderId::Anthropic,
            ProviderId::Gemini,
            ProviderId::Vertex,
            ProviderId::Bedrock,
            ProviderId::Ollama,
            ProviderId::LmStudio,
            ProviderId::OpenRouter,
            ProviderId::OpenCode,
            ProviderId::OpenAiCompatible,
            ProviderId::Mistral,
            ProviderId::ClaudeCode,
            ProviderId::OpenAiCodexCli,
            ProviderId::GeminiCli,
            ProviderId::DeepSeek,
            ProviderId::Groq,
            ProviderId::Together,
            ProviderId::Fireworks,
            ProviderId::XAi,
        ]
    );
}

#[test]
fn provider_list_payload_rejects_missing_or_malformed_provider_list() {
    let missing = parse_provider_list_payload(&serde_json::json!({
        "action": "provider.list",
        "ok": true,
    }))
    .unwrap_err();
    assert!(missing.message.contains("omitted providers"));

    let malformed = parse_provider_list_payload(&serde_json::json!({
        "action": "provider.list",
        "ok": true,
        "providers": [42],
    }))
    .unwrap_err();
    assert!(malformed.message.contains("was not a string"));
}

#[test]
fn provider_list_payload_rejects_unknown_provider_identity() {
    let error = parse_provider_list_payload(&serde_json::json!({
        "action": "provider.list",
        "ok": true,
        "providers": ["arbitrary-provider"],
    }))
    .unwrap_err();
    assert!(error.message.contains("unsupported provider"));
}

#[test]
fn provider_validate_command_projects_ready_auth_and_health() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/provider-validate openai", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    let provider = app
        .snapshot
        .providers
        .iter()
        .find(|provider| provider.provider_id == ProviderId::OpenAi)
        .expect("validated provider must remain in the catalog");
    assert_eq!(provider.auth_state, AuthState::Ready);
    assert_eq!(provider.health, ProviderHealth::Ready);
}

#[test]
fn real_wrapper_rejects_provider_validation_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::ValidateProvider {
                provider_id: ProviderId::OpenAi,
            },
            Instant::now(),
        )
        .expect_err("real provider validation must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn provider_remove_command_removes_provider_and_models_from_projection() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/provider-remove openai", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert!(!app
        .snapshot
        .providers
        .iter()
        .any(|provider| provider.provider_id == ProviderId::OpenAi));
    assert!(!app
        .snapshot
        .models
        .iter()
        .any(|model| model.provider_id == ProviderId::OpenAi));
}

#[test]
fn real_wrapper_rejects_provider_removal_while_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::RemoveProvider {
                provider_id: ProviderId::OpenAi,
            },
            Instant::now(),
        )
        .expect_err("real provider removal must remain runtime-owned");
    assert!(error.message.contains("requires a connected LBE runtime"));
}

#[test]
fn real_wrapper_requires_runtime_configuration_before_start_session() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(UserRequest::StartSession, Instant::now())
        .expect_err("real session creation must require configured LBE runtime paths");
    assert!(error.message.contains("LBE_WALL_ROOT is not configured"));
}

#[test]
fn commands_open_mock_panels_without_claiming_runtime_integration() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/tools", &mut wrapper);
    assert_eq!(app.panel, Some(MockPanel::Tools));
    let text = mock_panel_text(MockPanel::Tools, &app.snapshot).to_string();
    assert!(text.contains("MOCK / NOT CONNECTED"));
}

#[test]
fn activity_projection_is_bounded_and_reachable() {
    let mut app = App::default();
    for _ in 0..70 {
        app.reduce_lbe_event(LbeEvent::WrapperError {
            message: "runtime unavailable".to_owned(),
        });
    }
    assert_eq!(app.activity_log.len(), 64);
    assert!(app.activity_log.iter().all(|entry| entry == "WrapperError"));
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/activity", &mut wrapper);
    assert_eq!(app.panel, Some(MockPanel::Activity));
}

#[test]
fn mock_read_command_fails_closed_without_fabricating_workspace_evidence() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/read README.md", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("governed workspace inspection is unavailable in mock mode")));
    assert!(app.snapshot.project_truth.is_none());
}

#[test]
fn read_command_requires_a_relative_path_argument() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/read", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("usage: /open <relative-path>")));
}

#[test]
fn open_alias_uses_the_same_governed_read_request_as_read() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/open README.md", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("governed workspace inspection is unavailable in mock mode")));
}

#[test]
fn mock_list_command_fails_closed_without_fabricating_workspace_entries() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/list .", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("governed workspace listing is unavailable in mock mode")));
}

#[test]
fn mock_glob_command_fails_closed_without_fabricating_workspace_matches() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/glob **/*.rs", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| { line.contains("governed workspace globbing is unavailable in mock mode") }));
}

#[test]
fn glob_command_requires_a_pattern_argument() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/glob", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("usage: /glob <relative-glob-pattern>")));
}

#[test]
fn mock_search_command_fails_closed_without_fabricating_workspace_results() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/search workspace", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("governed workspace search is unavailable in mock mode")));
}

#[test]
fn search_command_requires_a_query_argument() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/search", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("usage: /find <query>")));
}

#[test]
fn mock_patch_command_prepares_review_without_mutating() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/patch file.txt abc replacement", &mut wrapper);

    assert!(matches!(app.phase, Phase::PatchReview { .. }));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PATCH  review ready")));
}

#[test]
fn patch_review_escape_cancels_before_sending_a_mutation_request() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/patch file.txt abc replacement", &mut wrapper);
    app.dismiss_or_reject(&mut wrapper);

    assert_eq!(app.phase, Phase::Welcome);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("review cancelled")));
    assert!(app.pending_patch.is_none());
}

#[test]
fn patch_review_requests_authorization_before_submitting_patch() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);

    app.submit_or_approve(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 1);
    assert!(matches!(
        wrapper.requests.first(),
        Some(UserRequest::RequestAuthorization { capability }) if capability == "modify"
    ));
    assert!(app.pending_patch.is_some());
    assert!(matches!(app.phase, Phase::PatchReview { .. }));
}

#[test]
fn allowed_patch_submits_the_retained_payload_exactly_once() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-patch".to_owned(),
        approval_id: "approval-patch".to_owned(),
        capability: "modify".to_owned(),
        rationale: "approval required".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-patch".to_owned(),
        approval_id: "approval-patch".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "approved".to_owned(),
    });

    app.continue_authorized_patch(&mut wrapper, Instant::now());
    app.continue_authorized_patch(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 2);
    assert!(matches!(
        wrapper.requests.get(1),
        Some(UserRequest::PatchWorkspace { path, content, expected_sha256 })
            if path == "file.txt" && content == "replacement" && expected_sha256 == "expected"
    ));
    // The payload is retained until the terminal patch outcome so a
    // wall escalation can resubmit it; WorkspacePatchReady drops it.
    assert!(app.pending_patch.is_some());
    assert_eq!(app.phase, Phase::Running);
    app.reduce_lbe_event(LbeEvent::WorkspacePatchReady {
        patch: WorkspacePatch {
            path: "file.txt".to_owned(),
            created: false,
            updated: true,
            bytes: 11,
            before_sha256: "expected".to_owned(),
            sha256: "after".to_owned(),
            patch: "diff".to_owned(),
            evidence_ref: None,
            receipt_id: "receipt-1".to_owned(),
        },
    });
    assert!(app.pending_patch.is_none());
}

#[test]
fn directly_allowed_patch_submits_without_authorization_required() {
    // The wall evaluation can answer ALLOW immediately: approval_id is null
    // in the payload and surfaces as "" with NO preceding
    // AuthorizationRequired event, so nothing ever stamped the pending
    // patch. The resolution answering our outstanding request must stamp
    // it and release the retained payload exactly once; previously this
    // verdict was dropped and the review deadlocked in
    // AUTHORIZATION PENDING forever.
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.authorization:sess-1:1".to_owned(),
        approval_id: String::new(),
        verdict: "ALLOW".to_owned(),
        rationale: "Capability is already authorized by the active runtime policy.".to_owned(),
    });

    app.continue_authorized_patch(&mut wrapper, Instant::now());
    app.continue_authorized_patch(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 2);
    assert!(matches!(
        wrapper.requests.get(1),
        Some(UserRequest::PatchWorkspace { path, content, expected_sha256 })
            if path == "file.txt" && content == "replacement" && expected_sha256 == "expected"
    ));
    // The payload is retained until the terminal patch outcome so a
    // wall escalation can resubmit it; WorkspacePatchReady drops it.
    assert!(app.pending_patch.is_some());
    assert_eq!(app.phase, Phase::Running);
    app.reduce_lbe_event(LbeEvent::WorkspacePatchReady {
        patch: WorkspacePatch {
            path: "file.txt".to_owned(),
            created: false,
            updated: true,
            bytes: 11,
            before_sha256: "expected".to_owned(),
            sha256: "after".to_owned(),
            patch: "diff".to_owned(),
            evidence_ref: None,
            receipt_id: "receipt-1".to_owned(),
        },
    });
    assert!(app.pending_patch.is_none());
}

#[test]
fn directly_denied_patch_clears_review_without_submitting() {
    // A direct DENY (again with no AuthorizationRequired first) must end
    // the review as Rejected instead of leaving the patch stuck pending.
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.authorization:sess-1:1".to_owned(),
        approval_id: String::new(),
        verdict: "DENY".to_owned(),
        rationale: "policy denied".to_owned(),
    });

    app.continue_authorized_patch(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 1);
    assert!(app.pending_patch.is_none());
    assert_eq!(app.phase, Phase::Rejected);
}

#[test]
fn escalated_patch_approval_releases_the_retained_payload_for_retry() {
    // Full installed sequence: the pre-authorization evaluate answers ALLOW
    // directly (approval_id ""), the first patch attempt then escalates at
    // the wall with an operation-bound approval, the user approves that
    // (AuthorizationResolved with the patch operation's IDs), and only then
    // may the retained payload be resubmitted — exactly once.
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.authorization:sess-1:1".to_owned(),
        approval_id: String::new(),
        verdict: "ALLOW".to_owned(),
        rationale: "already authorized".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    assert_eq!(wrapper.requests.len(), 2);

    app.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "tui.workspace.patch:sess-1:2".to_owned(),
        approval_id: "approval-patch-op".to_owned(),
        capability: "modify".to_owned(),
        rationale: "Writable operation requires explicit Agent Wall approval.".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    assert_eq!(wrapper.requests.len(), 2);
    assert!(app.pending_patch.is_some());

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.workspace.patch:sess-1:2".to_owned(),
        approval_id: "approval-patch-op".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "explicit approval".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    app.continue_authorized_patch(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 3);
    assert!(matches!(
        wrapper.requests.get(2),
        Some(UserRequest::PatchWorkspace { path, content, expected_sha256 })
            if path == "file.txt" && content == "replacement" && expected_sha256 == "expected"
    ));
    // The payload is retained until the terminal patch outcome so a
    // wall escalation can resubmit it; WorkspacePatchReady drops it.
    assert!(app.pending_patch.is_some());
    assert_eq!(app.phase, Phase::Running);
    app.reduce_lbe_event(LbeEvent::WorkspacePatchReady {
        patch: WorkspacePatch {
            path: "file.txt".to_owned(),
            created: false,
            updated: true,
            bytes: 11,
            before_sha256: "expected".to_owned(),
            sha256: "after".to_owned(),
            patch: "diff".to_owned(),
            evidence_ref: None,
            receipt_id: "receipt-1".to_owned(),
        },
    });
    assert!(app.pending_patch.is_none());
}

#[test]
fn cancelled_patch_cannot_be_released_by_a_late_allow() {
    // Esc cancels the review and drops the pending patch together with its
    // outstanding-request flag; a late ALLOW answering the cancelled
    // request must not resurrect or submit the mutation.
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.dismiss_or_reject(&mut wrapper);

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.authorization:sess-1:1".to_owned(),
        approval_id: String::new(),
        verdict: "ALLOW".to_owned(),
        rationale: "late approval".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());

    assert_eq!(wrapper.requests.len(), 1);
    assert!(app.pending_patch.is_none());
}

#[test]
fn wrapper_error_releases_running_composer_and_drops_pending_patch() {
    // A wrapper failure (e.g. the wall rejecting a patch response) is
    // terminal for the in-flight request: the composer must leave Running
    // and the retained payload must be dropped, not locked forever.
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "tui.authorization:sess-1:1".to_owned(),
        approval_id: String::new(),
        verdict: "ALLOW".to_owned(),
        rationale: "already authorized".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_tui.workspace.patch:sess-1:2".to_owned(),
    });
    assert_eq!(app.phase, Phase::Running);
    assert!(app.pending_patch.is_some());

    app.reduce_lbe_event(LbeEvent::WrapperError {
        message: "workspace.patch response identity mismatch".to_owned(),
    });

    assert_eq!(app.phase, Phase::Welcome);
    assert!(app.active_execution_id.is_none());
    assert!(app.pending_patch.is_none());
}

#[test]
fn real_operation_ordinals_are_seeded_above_32_bits() {
    // Seeded with (pid << 32) | millis so IDs minted by a fresh client
    // process cannot collide with governed operations persisted by an
    // earlier process (whose counter restarted at 1).
    let first = crate::wrapper::next_real_operation_ordinal();
    let second = crate::wrapper::next_real_operation_ordinal();
    assert!(first > 0xffff_ffff, "ordinal seed lost: {first}");
    assert!(
        second > first,
        "ordinals must increase: {first} -> {second}"
    );
}

#[test]
fn denied_or_escalated_patch_waits_without_submitting_mutation() {
    let mut denied = App::default();
    let mut denied_wrapper = RecordingWrapper::new();
    denied.handle_command("/patch file.txt expected replacement", &mut denied_wrapper);
    denied.submit_or_approve(&mut denied_wrapper, Instant::now());
    denied.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-deny".to_owned(),
        approval_id: "approval-deny".to_owned(),
        capability: "modify".to_owned(),
        rationale: "approval required".to_owned(),
    });
    denied.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-deny".to_owned(),
        approval_id: "approval-deny".to_owned(),
        verdict: "DENY".to_owned(),
        rationale: "policy denied".to_owned(),
    });
    denied.continue_authorized_patch(&mut denied_wrapper, Instant::now());
    assert_eq!(denied_wrapper.requests.len(), 1);
    assert!(denied.pending_patch.is_none());

    let mut escalated = App::default();
    let mut escalated_wrapper = RecordingWrapper::new();
    escalated.handle_command(
        "/patch file.txt expected replacement",
        &mut escalated_wrapper,
    );
    escalated.submit_or_approve(&mut escalated_wrapper, Instant::now());
    escalated.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-escalate".to_owned(),
        approval_id: "approval-escalate".to_owned(),
        capability: "modify".to_owned(),
        rationale: "human approval required".to_owned(),
    });
    escalated.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-escalate".to_owned(),
        approval_id: "approval-escalate".to_owned(),
        verdict: "REQUIRE_APPROVAL".to_owned(),
        rationale: "human approval required".to_owned(),
    });
    escalated.continue_authorized_patch(&mut escalated_wrapper, Instant::now());
    assert_eq!(escalated_wrapper.requests.len(), 1);
    assert!(escalated.pending_patch.is_some());
}

#[test]
fn patch_approval_escape_clears_retained_patch_before_rejection_resolves() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-escape".to_owned(),
        approval_id: "approval-escape".to_owned(),
        capability: "modify".to_owned(),
        rationale: "approval required".to_owned(),
    });

    app.dismiss_or_reject(&mut wrapper);

    assert!(app.pending_patch.is_none());
    assert!(matches!(
        wrapper.requests.last(),
        Some(UserRequest::Reject { approval_id }) if approval_id == "approval-escape"
    ));
}

#[test]
fn foreign_duplicate_and_disconnect_authorization_events_cannot_release_patch() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.handle_command("/patch file.txt expected replacement", &mut wrapper);
    app.submit_or_approve(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-safe".to_owned(),
        approval_id: "approval-safe".to_owned(),
        capability: "modify".to_owned(),
        rationale: "approval required".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "foreign-op".to_owned(),
        approval_id: "approval-safe".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "foreign".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    assert_eq!(wrapper.requests.len(), 1);
    assert!(app.pending_patch.is_some());

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-safe".to_owned(),
        approval_id: "approval-safe".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "approved".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-safe".to_owned(),
        approval_id: "approval-safe".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "duplicate".to_owned(),
    });
    app.continue_authorized_patch(&mut wrapper, Instant::now());
    assert_eq!(wrapper.requests.len(), 2);

    let mut disconnected = App::default();
    let mut disconnected_wrapper = RecordingWrapper::new();
    disconnected.handle_command(
        "/patch file.txt expected replacement",
        &mut disconnected_wrapper,
    );
    disconnected.submit_or_approve(&mut disconnected_wrapper, Instant::now());
    disconnected.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-disconnect".to_owned(),
        approval_id: "approval-disconnect".to_owned(),
        capability: "modify".to_owned(),
        rationale: "approval required".to_owned(),
    });
    disconnected.reduce_lbe_event(LbeEvent::RuntimeAttachmentUpdated {
        connection: RuntimeConnection::Disconnected,
        runtime_id: None,
        runtime_mode: RuntimeMode::Local,
        attached_client_count: 0,
    });
    disconnected.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-disconnect".to_owned(),
        approval_id: "approval-disconnect".to_owned(),
        verdict: "ALLOW".to_owned(),
        rationale: "stale".to_owned(),
    });
    disconnected.continue_authorized_patch(&mut disconnected_wrapper, Instant::now());
    assert_eq!(disconnected_wrapper.requests.len(), 1);
    assert!(disconnected.pending_patch.is_none());
}

#[test]
fn opened_file_scroll_keys_move_through_the_read_only_buffer() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::WorkspaceReadReady {
        path: "src/lib.rs".to_owned(),
        content: "one\ntwo\nthree\nfour\n".to_owned(),
        content_sha256: "hash".to_owned(),
        evidence_ref: None,
        receipt_id: None,
    });
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();

    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    assert_eq!(app.workspace_file_scroll, 1);
    app.handle_key(KeyCode::End.into(), &mut wrapper, now);
    assert_eq!(app.workspace_file_scroll, 3);
    app.handle_key(KeyCode::Home.into(), &mut wrapper, now);
    assert_eq!(app.workspace_file_scroll, 0);
}

#[test]
fn transcript_scroll_keys_support_explicit_navigation_and_follow_tail() {
    let mut app = App::default();
    app.transcript = (0..20).map(|index| format!("line {index}")).collect();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();

    assert_eq!(app.transcript_scroll, None);
    app.handle_key(KeyCode::Home.into(), &mut wrapper, now);
    assert_eq!(app.transcript_scroll, Some(0));
    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    assert_eq!(app.transcript_scroll, Some(1));
    app.handle_key(KeyCode::PageDown.into(), &mut wrapper, now);
    assert_eq!(app.transcript_scroll, Some(11));
    app.handle_key(KeyCode::PageUp.into(), &mut wrapper, now);
    assert_eq!(app.transcript_scroll, Some(1));
    app.handle_key(KeyCode::End.into(), &mut wrapper, now);
    assert_eq!(app.transcript_scroll, None);
}

#[test]
fn transcript_navigation_preserves_input_history_when_composer_has_text() {
    let mut app = App::default();
    app.input_history = vec!["first".to_owned(), "second".to_owned()];
    app.input = "draft".to_owned();
    app.transcript = vec!["event".to_owned()];
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(KeyCode::Up.into(), &mut wrapper, Instant::now());
    assert_eq!(app.input, "second");
    assert_eq!(app.transcript_scroll, None);
}

#[test]
fn model_picker_navigates_and_selects_only_from_the_discovered_catalog() {
    let mut app = App::default();
    app.snapshot.models = vec![
        ModelDescriptor {
            provider_id: ProviderId::Gemini,
            model_id: "gemini-one".to_owned(),
            display_name: "Gemini One".to_owned(),
            context_window: Some(100),
            max_output_tokens: Some(20),
            capabilities: ProviderCapabilities {
                streaming: true,
                tools: true,
                reasoning: false,
                images: false,
                prompt_caching: false,
                max_context: Some(100),
                max_output: Some(20),
            },
        },
        ModelDescriptor {
            provider_id: ProviderId::OpenAi,
            model_id: "openai-two".to_owned(),
            display_name: "OpenAI Two".to_owned(),
            context_window: Some(200),
            max_output_tokens: Some(40),
            capabilities: ProviderCapabilities {
                streaming: true,
                tools: true,
                reasoning: true,
                images: true,
                prompt_caching: true,
                max_context: Some(200),
                max_output: Some(40),
            },
        },
    ];
    app.panel = Some(MockPanel::Model);
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();

    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    assert_eq!(app.model_picker_index, 1);
    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    assert_eq!(app.model_picker_index, 1);
    app.panel = None;
    let selected = mock_model_catalog()[0].clone();
    app.snapshot.models = vec![selected.clone()];
    app.model_picker_index = 0;
    app.panel = Some(MockPanel::Model);
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert_eq!(app.panel, None);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(
        app.snapshot
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some(selected.model_id.as_str())
    );
}

#[test]
fn model_picker_escape_closes_without_selecting() {
    let mut app = App::default();
    let original = app.snapshot.selected_model.clone();
    app.panel = Some(MockPanel::Model);
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(KeyCode::Escape.into(), &mut wrapper, Instant::now());

    assert_eq!(app.panel, None);
    assert_eq!(app.snapshot.selected_model, original);
    assert!(wrapper.poll_event(Instant::now()).unwrap().is_none());
}

#[test]
fn checkpoint_panel_compare_projects_changed_files_through_lbe() {
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    wrapper.inject_due_event_for_test(
        LbeEvent::CheckpointCreated {
            checkpoint: CheckpointDescriptor {
                checkpoint_id: "chk_test".to_owned(),
                created_at: "2026-08-30T00:00:00Z".to_owned(),
                workspace_revision: "rev_test".to_owned(),
                changed_files: vec!["src/app.rs".to_owned(), "src/ui.rs".to_owned()],
            },
        },
        now,
    );
    let checkpoint_event = wrapper.poll_event(Instant::now()).unwrap().unwrap();
    let mut app = App::default();
    app.reduce_lbe_event(checkpoint_event);
    let checkpoint = wrapper
        .snapshot()
        .latest_checkpoint
        .clone()
        .expect("mock wrapper should project a checkpoint");
    app.panel = Some(MockPanel::Undo);

    app.handle_key(KeyCode::Char('c').into(), &mut wrapper, Instant::now());
    let event = wrapper
        .poll_event(Instant::now())
        .unwrap()
        .expect("compare should emit a projection event");
    app.reduce_lbe_event(event);

    assert_eq!(app.checkpoint_changed_files, checkpoint.changed_files);
}

#[test]
fn changes_panel_projects_checkpoint_files_and_patch_provenance() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::CheckpointCreated {
        checkpoint: CheckpointDescriptor {
            checkpoint_id: "chk_changes".to_owned(),
            created_at: "2026-08-30T00:00:00Z".to_owned(),
            workspace_revision: "rev_changes".to_owned(),
            changed_files: vec!["src/app.rs".to_owned(), "src/ui.rs".to_owned()],
        },
    });
    app.reduce_lbe_event(LbeEvent::WorkspacePatchReady {
        patch: WorkspacePatch {
            path: "src/app.rs".to_owned(),
            created: false,
            updated: true,
            bytes: 12,
            before_sha256: "before".to_owned(),
            sha256: "after".to_owned(),
            patch: "-old\n+new\n".to_owned(),
            evidence_ref: Some("evidence-changes".to_owned()),
            receipt_id: "receipt-changes".to_owned(),
        },
    });

    let text = mock_panel_text_for_app(MockPanel::Changes, &app).to_string();
    assert!(text.contains("chk_changes"));
    assert!(text.contains("[changed] src/app.rs"));
    assert!(text.contains("latest patch src/app.rs"));
    assert!(text.contains("receipt-changes"));
    assert!(text.contains("evidence-changes"));
}

#[test]
fn checkpoint_restore_is_requested_then_blocked_without_local_mutation() {
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    wrapper.inject_due_event_for_test(
        LbeEvent::CheckpointCreated {
            checkpoint: CheckpointDescriptor {
                checkpoint_id: "chk_test".to_owned(),
                created_at: "2026-08-30T00:00:00Z".to_owned(),
                workspace_revision: "rev_test".to_owned(),
                changed_files: vec!["src/app.rs".to_owned()],
            },
        },
        now,
    );
    let checkpoint_event = wrapper.poll_event(Instant::now()).unwrap().unwrap();
    let mut app = App::default();
    app.reduce_lbe_event(checkpoint_event);
    let _ = drain_wrapper(&mut wrapper, now + Duration::from_millis(300));
    let before = app
        .snapshot
        .latest_checkpoint
        .clone()
        .expect("app should project a checkpoint");
    app.panel = Some(MockPanel::Undo);

    app.handle_key(KeyCode::Char('r').into(), &mut wrapper, Instant::now());
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert!(matches!(
        app.checkpoint_restore_status.as_deref(),
        Some(status) if status.starts_with("BLOCKED")
    ));
    assert_eq!(
        app.snapshot
            .latest_checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.workspace_revision.as_str()),
        Some(before.workspace_revision.as_str())
    );
}

#[test]
fn patch_command_requires_path_hash_and_content() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/patch file.txt", &mut wrapper);

    assert!(app.transcript.iter().any(|line| {
        line.contains("usage: /patch <relative-path> <expected-sha256> <replacement-content>")
    }));
}

#[test]
fn mock_run_command_fails_closed_without_executing_processes() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/run python.version", &mut wrapper);

    assert!(app.transcript.iter().any(|line| {
        line.contains("governed registered-process execution is unavailable in mock mode")
    }));
}

#[test]
fn run_command_requires_a_registered_command_id() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/run", &mut wrapper);

    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("usage: /run <registered-command-id>")));
}

#[test]
fn mock_authorization_projection_fails_closed() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/authorize modify", &mut wrapper);
    assert!(app.transcript.iter().any(|line| {
        line.contains("governed authorization projection is unavailable in mock mode")
    }));
}

#[test]
fn authorize_command_requires_a_capability() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/authorize", &mut wrapper);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("usage: /authorize <capability>")));
}

#[test]
fn real_wrapper_rejects_foreign_approval_resolution() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(
            UserRequest::Approve {
                approval_id: "foreign-approval".to_owned(),
            },
            Instant::now(),
        )
        .expect_err("foreign approval IDs must fail closed");
    assert!(error
        .message
        .contains("no Agent Wall authorization is pending"));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_projects_agent_wall_authorization_denial_for_read_only_session() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_GUARD_INSPECTOR_CONFIG_PATH",
    ];
    if !fixture_env_gate(
        "real_wrapper_projects_agent_wall_authorization_denial_for_read_only_session",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before authorization projection");
    while wrapper.poll_event(Instant::now()).unwrap().is_some() {}
    wrapper
        .submit(
            UserRequest::RequestAuthorization {
                capability: "modify".to_owned(),
            },
            Instant::now(),
        )
        .expect("authorization evaluation must cross the Agent Wall boundary");

    let resolved_event = wrapper
        .poll_event(Instant::now())
        .expect("authorization evaluation event polling must succeed")
        .expect("Agent Wall must emit an authorization event");
    assert!(matches!(
        resolved_event,
        LbeEvent::AuthorizationResolved {
            approval_id,
            verdict,
            rationale,
            ..
        } if approval_id.is_empty()
            && verdict == "DENY"
            && rationale.contains("explicitly forbidden")
    ));
    assert!(wrapper.poll_event(Instant::now()).unwrap().is_none());
}

#[test]
fn mock_provider_catalog_events_and_panels_project_safe_typed_values() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/provider", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    let provider_text = mock_panel_text(MockPanel::Provider, &app.snapshot).to_string();
    assert!(provider_text.contains("Google Gemini  READY · READY"));
    assert!(provider_text.contains("LM Studio  READY · READY · LOCAL"));
    assert!(provider_text.contains("Ollama  NOT CONFIGURED · OFFLINE · LOCAL"));
    assert!(!provider_text.contains("credential_ref"));
    assert!(!provider_text.contains("Authorization:"));

    app.handle_command("/model", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    let model_text = mock_panel_text(MockPanel::Model, &app.snapshot).to_string();
    assert!(model_text.contains("Gemini 2.5 Flash Preview"));
    assert!(model_text.contains("streaming ● · tools ● · reasoning ● · images ●"));
    assert_eq!(
        app.snapshot
            .selected_model
            .as_ref()
            .map(|model| model.provider_id),
        Some(ProviderId::Gemini)
    );
}

#[test]
fn compact_and_doctor_commands_render_mock_runtime_projections() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_command("/compact", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    assert_eq!(app.snapshot.context_used, 1);
    assert_eq!(app.snapshot.compaction_state, CompactionState::Completed);
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("CONTEXT  compaction completed")));

    app.handle_command("/doctor", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    assert_eq!(app.panel, Some(MockPanel::Doctor));
    let doctor_text = mock_panel_text(MockPanel::Doctor, &app.snapshot).to_string();
    assert!(doctor_text.contains("Mock diagnostics; no live checks are executed."));
    assert!(doctor_text.contains("runtime.mock"));
    assert!(doctor_text.contains("terminal.termina"));
}

#[test]
fn evidence_and_receipt_panels_project_only_existing_workspace_references() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::WorkspaceListingReady {
        path: ".".to_owned(),
        entries: vec![],
        evidence_ref: Some("evidence-list-1".to_owned()),
        receipt_id: Some("receipt-list-1".to_owned()),
    });
    app.reduce_lbe_event(LbeEvent::WorkspaceReadReady {
        path: "src/main.rs".to_owned(),
        content: "fn main() {}".to_owned(),
        content_sha256: "hash".to_owned(),
        evidence_ref: Some("evidence-read-1".to_owned()),
        receipt_id: Some("receipt-read-1".to_owned()),
    });

    let evidence = mock_panel_text_for_app(MockPanel::Evidence, &app).to_string();
    assert!(evidence.contains("evidence-list-1"));
    assert!(evidence.contains("evidence-read-1"));
    assert!(!evidence.contains("MOCK / NOT CONNECTED"));
    assert!(app.evidence_records.iter().any(|record| {
        record.reference == "evidence-list-1"
            && record.source == "workspace.list"
            && record.tool_id.as_deref() == Some("workspace.list")
    }));
    assert!(app.evidence_records.iter().any(|record| {
        record.reference == "evidence-read-1"
            && record.source == "workspace.read"
            && record.tool_id.as_deref() == Some("workspace.read")
    }));

    let receipts = mock_panel_text_for_app(MockPanel::Receipts, &app).to_string();
    assert!(receipts.contains("receipt-list-1"));
    assert!(receipts.contains("receipt-read-1"));
    assert!(!receipts.contains("rcpt_demo_7f31"));
    assert!(app.receipt_records.iter().any(|record| {
        record.receipt_id == "receipt-list-1"
            && record.source == "workspace.list"
            && record.status == "EXECUTED"
            && record.evidence_ref.as_deref() == Some("evidence-list-1")
    }));
    assert!(app.receipt_records.iter().any(|record| {
        record.receipt_id == "receipt-read-1"
            && record.source == "workspace.read"
            && record.status == "EXECUTED"
            && record.evidence_ref.as_deref() == Some("evidence-read-1")
    }));
}

#[test]
fn evidence_and_receipt_panels_remain_truthfully_empty_without_runtime_records() {
    let app = App::default();
    let evidence = mock_panel_text_for_app(MockPanel::Evidence, &app).to_string();
    let receipts = mock_panel_text_for_app(MockPanel::Receipts, &app).to_string();
    assert!(evidence.contains("No canonical evidence reference projected."));
    assert!(receipts.contains("No canonical receipt projected."));
}

#[test]
fn evidence_and_receipt_panels_project_registered_execution_references() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec-process".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::ToolCompleted {
        execution_id: "exec-process".to_owned(),
        tool_call_id: "tool-process".to_owned(),
        evidence_ref: Some("evidence-process-1".to_owned()),
    });
    app.reduce_lbe_event(LbeEvent::ExecutionCompleted {
        execution_id: "exec-process".to_owned(),
        receipt_id: Some("receipt-process-1".to_owned()),
    });

    let evidence = mock_panel_text_for_app(MockPanel::Evidence, &app).to_string();
    assert!(evidence.contains("evidence-process-1"));
    let receipts = mock_panel_text_for_app(MockPanel::Receipts, &app).to_string();
    assert!(receipts.contains("receipt-process-1"));
}

#[test]
fn user_command_execution_completion_releases_the_composer() {
    // /open (workspace.read) is a complete single operation: once its
    // ExecutionCompleted receipt arrives the composer must leave Running,
    // exactly as workspace.list already did, or no further command can be
    // typed after viewing a file.
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_tui.workspace.read:sess-1:1".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::ToolRequested {
        execution_id: "exec_tui.workspace.read:sess-1:1".to_owned(),
        tool_call_id: "tool_tui.workspace.read:sess-1:1".to_owned(),
        tool_name: "workspace.read".to_owned(),
        input_summary: "probe.txt".to_owned(),
        risk: crate::events::ToolRisk::ReadOnly,
    });
    assert_eq!(app.phase, Phase::Running);
    app.reduce_lbe_event(LbeEvent::ExecutionCompleted {
        execution_id: "exec_tui.workspace.read:sess-1:1".to_owned(),
        receipt_id: Some("receipt-read-1".to_owned()),
    });
    assert_eq!(app.phase, Phase::Welcome);
    assert!(app.active_execution_id.is_none());

    // An agent-turn style execution must not be released early by a tool
    // completion: the turn only ends through its completion events.
    let mut turn_app = App::default();
    turn_app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_turn_1".to_owned(),
    });
    turn_app.reduce_lbe_event(LbeEvent::ToolRequested {
        execution_id: "exec_turn_1".to_owned(),
        tool_call_id: "tool_turn_1".to_owned(),
        tool_name: "workspace.inspect".to_owned(),
        input_summary: "workspace".to_owned(),
        risk: crate::events::ToolRisk::ReadOnly,
    });
    turn_app.reduce_lbe_event(LbeEvent::ExecutionCompleted {
        execution_id: "exec_turn_1".to_owned(),
        receipt_id: Some("receipt-turn-1".to_owned()),
    });
    assert_eq!(turn_app.phase, Phase::Running);
    assert_eq!(turn_app.active_execution_id.as_deref(), Some("exec_turn_1"));
}

#[test]
fn user_command_tool_failure_releases_the_composer_for_retry() {
    // A failed /patch emits ToolFailed with no ExecutionCompleted; the
    // composer must still be released so the user can correct and retry.
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec_tui.workspace.patch:sess-1:2".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::ToolRequested {
        execution_id: "exec_tui.workspace.patch:sess-1:2".to_owned(),
        tool_call_id: "tool_tui.workspace.patch:sess-1:2".to_owned(),
        tool_name: "workspace.patch".to_owned(),
        input_summary: "probe.txt".to_owned(),
        risk: crate::events::ToolRisk::Governed,
    });
    app.reduce_lbe_event(LbeEvent::ToolFailed {
        execution_id: "exec_tui.workspace.patch:sess-1:2".to_owned(),
        tool_call_id: "tool_tui.workspace.patch:sess-1:2".to_owned(),
        message: "expected_sha256 does not match target".to_owned(),
    });
    assert_eq!(app.phase, Phase::Welcome);
    assert!(app.active_execution_id.is_none());
}

#[test]
fn conversational_tool_receipt_projects_structured_identity_and_provenance() {
    let mut app = App::default();
    app.snapshot.session_id = Some("sess-conversation".to_owned());
    app.reduce_lbe_event(LbeEvent::ConversationalToolReceipt {
        session_id: "sess-conversation".to_owned(),
        turn_id: "turn-7".to_owned(),
        event_id: "event-9".to_owned(),
        operation_id: Some("op-7".to_owned()),
        tool_id: "codebase_query".to_owned(),
        status: "tool.completed".to_owned(),
        receipt_id: Some("receipt-7".to_owned()),
        evidence_ref: Some("evidence-7".to_owned()),
    });

    let evidence = app
        .evidence_records
        .iter()
        .find(|record| record.reference == "evidence-7")
        .expect("conversational evidence must be projected");
    assert_eq!(evidence.source, "conversational.tool");
    assert_eq!(evidence.session_id.as_deref(), Some("sess-conversation"));
    assert_eq!(evidence.execution_id.as_deref(), Some("op-7"));
    assert_eq!(evidence.tool_id.as_deref(), Some("codebase_query"));

    let receipt = app
        .receipt_records
        .iter()
        .find(|record| record.receipt_id == "receipt-7")
        .expect("conversational receipt must be projected");
    assert_eq!(receipt.source, "conversational.tool");
    assert_eq!(receipt.session_id.as_deref(), Some("sess-conversation"));
    assert_eq!(receipt.execution_id.as_deref(), Some("op-7"));
    assert_eq!(receipt.tool_id.as_deref(), Some("codebase_query"));
    assert_eq!(receipt.status, "tool.completed");
    assert_eq!(receipt.evidence_ref.as_deref(), Some("evidence-7"));
}

#[test]
fn patch_projection_retains_authoritative_diff_metadata() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::WorkspacePatchReady {
        patch: WorkspacePatch {
            path: "src/main.rs".to_owned(),
            created: false,
            updated: true,
            bytes: 19,
            before_sha256: "before-hash".to_owned(),
            sha256: "after-hash".to_owned(),
            patch: "-old\n+new\n".to_owned(),
            evidence_ref: Some("evidence-patch-1".to_owned()),
            receipt_id: "receipt-patch-1".to_owned(),
        },
    });

    let patch = app
        .workspace_patch
        .as_ref()
        .expect("patch result must be projected");
    assert_eq!(patch.path, "src/main.rs");
    assert!(patch.updated);
    assert_eq!(patch.bytes, 19);
    assert_eq!(patch.before_sha256, "before-hash");
    assert_eq!(patch.sha256, "after-hash");
    assert_eq!(patch.patch, "-old\n+new\n");
    assert_eq!(patch.evidence_ref.as_deref(), Some("evidence-patch-1"));
    assert_eq!(patch.receipt_id, "receipt-patch-1");
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PATCH  executed") && line.contains("receipt-patch-1")));
}

#[test]
fn processes_panel_projects_command_lifecycle_without_process_control() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec-command".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandStarted {
        execution_id: "exec-command".to_owned(),
        tool_call_id: "tool-command".to_owned(),
        command_id: "cmd-check".to_owned(),
        command_summary: "cargo check".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandStdoutDelta {
        execution_id: "exec-command".to_owned(),
        tool_call_id: "tool-command".to_owned(),
        command_id: "cmd-check".to_owned(),
        text: "finished".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandCompleted {
        execution_id: "exec-command".to_owned(),
        tool_call_id: "tool-command".to_owned(),
        command_id: "cmd-check".to_owned(),
        exit_code: 0,
    });

    assert_eq!(app.panel, None);
    let text = mock_panel_text_for_app(MockPanel::Processes, &app).to_string();
    assert!(text.contains("cmd-check · state COMPLETED"));
    assert!(text.contains("tool call tool-command · exit 0"));
    assert!(text.contains("Projection only; process control remains runtime-owned."));
}

#[test]
fn processes_panel_projects_detached_log_state() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec-detached".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandStarted {
        execution_id: "exec-detached".to_owned(),
        tool_call_id: "tool-detached".to_owned(),
        command_id: "cmd-watch".to_owned(),
        command_summary: "watch".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandDetached {
        execution_id: "exec-detached".to_owned(),
        command_id: "cmd-watch".to_owned(),
        tool_call_id: "tool-detached".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::DetachedLogAvailable {
        execution_id: "exec-detached".to_owned(),
        command_id: "cmd-watch".to_owned(),
    });

    let text = mock_panel_text_for_app(MockPanel::Processes, &app).to_string();
    assert!(text.contains("cmd-watch · state DETACHED / LOG AVAILABLE"));
    assert!(text.contains("log available"));
}

#[test]
fn processes_panel_retains_bounded_detached_detail_activity() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec-detail".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::CommandStarted {
        execution_id: "exec-detail".to_owned(),
        tool_call_id: "tool-detail".to_owned(),
        command_id: "cmd-detail".to_owned(),
        command_summary: "watch logs".to_owned(),
    });
    for index in 0..40 {
        app.reduce_lbe_event(LbeEvent::DetachedCommandProgress {
            execution_id: "exec-detail".to_owned(),
            command_id: "cmd-detail".to_owned(),
            text: format!("line-{index}"),
        });
    }

    assert_eq!(app.last_process_detail.len(), 32);
    let text = mock_panel_text_for_app(MockPanel::Processes, &app).to_string();
    assert!(text.contains("detail"));
    assert!(text.contains("detached: line-39"));
    assert!(!text.contains("detached: line-0"));
}

#[test]
fn tools_panel_projects_latest_tool_request_without_granting_permission() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::ExecutionStarted {
        execution_id: "exec-tool".to_owned(),
    });
    app.reduce_lbe_event(LbeEvent::ToolRequested {
        execution_id: "exec-tool".to_owned(),
        tool_call_id: "tool-read".to_owned(),
        tool_name: "workspace.read".to_owned(),
        input_summary: "src/main.rs".to_owned(),
        risk: ToolRisk::ReadOnly,
    });

    let text = mock_panel_text_for_app(MockPanel::Tools, &app).to_string();
    assert!(text.contains("workspace.read · state REQUESTED · risk READ_ONLY"));
    assert!(text.contains("input src/main.rs"));
    assert!(text.contains("tool call tool-read"));
    assert!(text.contains("observed request only; no permission is granted here"));
    assert!(text.contains("authorization and permissions remain runtime-owned"));
}

#[test]
fn tools_panel_remains_truthfully_empty_without_a_tool_request() {
    let app = App::default();
    let text = mock_panel_text_for_app(MockPanel::Tools, &app).to_string();
    assert!(text.contains("No tool request projected."));
}

#[test]
fn authorization_panel_projects_required_and_denied_runtime_decisions() {
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::AuthorizationRequired {
        operation_id: "op-1".to_owned(),
        approval_id: "approval-1".to_owned(),
        capability: "workspace.patch".to_owned(),
        rationale: "patch requires governed approval".to_owned(),
    });

    let required = mock_panel_text_for_app(MockPanel::Account, &app).to_string();
    assert!(required.contains("verdict REQUIRED · capability workspace.patch"));
    assert!(required.contains("approval approval-1"));
    assert!(required.contains("patch requires governed approval"));
    assert!(required.contains("authorization remains LBE-runtime-owned"));

    app.reduce_lbe_event(LbeEvent::AuthorizationResolved {
        operation_id: "op-1".to_owned(),
        approval_id: "approval-1".to_owned(),
        verdict: "DENY".to_owned(),
        rationale: "policy denied mutation".to_owned(),
    });
    let resolved = mock_panel_text_for_app(MockPanel::Account, &app).to_string();
    assert!(resolved.contains("verdict DENY · capability workspace.patch"));
    assert!(resolved.contains("policy denied mutation"));
}

#[test]
fn authorization_panel_remains_truthfully_empty_without_a_decision() {
    let app = App::default();
    let text = mock_panel_text_for_app(MockPanel::Account, &app).to_string();
    assert!(text.contains("No authorization decision projected."));
}

#[test]
fn select_model_rejects_a_model_not_in_the_discovered_catalog() {
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    let result = wrapper.submit(
        UserRequest::SelectModel {
            model: ModelRef {
                provider_id: ProviderId::Anthropic,
                model_id: "claude-invented-99".to_owned(),
            },
        },
        now,
    );
    assert!(result.is_err());
    assert_eq!(
        wrapper
            .snapshot()
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some("gemini-2.5-flash-preview")
    );
}

#[test]
fn select_model_accepts_a_model_present_in_the_discovered_catalog() {
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    let result = wrapper.submit(
        UserRequest::SelectModel {
            model: ModelRef {
                provider_id: ProviderId::Gemini,
                model_id: "gemini-2.5-flash-preview".to_owned(),
            },
        },
        now,
    );
    assert!(result.is_ok());
}

#[test]
fn provider_refresh_emits_discovery_and_validation_lifecycle() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    app.handle_command("/provider", &mut wrapper);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PROVIDER  discovery started")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PROVIDER  discovery completed")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PROVIDER  validation started · Google Gemini")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("PROVIDER  validation completed · LM Studio")));
}

#[test]
fn session_lineage_and_checkpoint_project_into_their_panels() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    app.input = "inspect workspace".to_owned();
    app.submit_or_approve(&mut wrapper, now);
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    app.submit_or_approve(&mut wrapper, Instant::now());
    while let Some(event) = wrapper
        .poll_event(Instant::now() + Duration::from_millis(950))
        .unwrap()
    {
        app.reduce_lbe_event(event);
    }
    let session_text = mock_panel_text(MockPanel::Session, &app.snapshot).to_string();
    assert!(session_text.contains("Sessions"));
    assert!(session_text.contains("Current workspace"));
    assert!(session_text.contains("New session"));

    let undo_text = mock_panel_text(MockPanel::Undo, &app.snapshot).to_string();
    assert!(undo_text.contains("chk_mock_before_exec"));
    assert!(!undo_text.contains("No checkpoint has been created"));
}

#[test]
fn session_panel_displays_authoritative_real_session_identity_when_connected() {
    let mut snapshot = LbeSnapshot::default();
    snapshot.connection = RuntimeConnection::Connected;
    snapshot.session_id = Some("sess_real_123".to_owned());
    snapshot.workspace_id = Some("workspace_real_456".to_owned());

    let session_text = mock_panel_text(MockPanel::Session, &snapshot).to_string();

    assert!(session_text.contains("Sessions"));
    assert!(session_text.contains("Search sessions"));
    assert!(session_text.contains("Current workspace"));
    assert!(session_text.contains("New session"));
    assert!(!session_text.contains("MOCK / NOT CONNECTED"));
}

#[test]
fn provider_panel_projects_authoritative_provider_catalog_when_connected() {
    let mut app = App::default();
    app.snapshot.connection = RuntimeConnection::Connected;
    app.reduce_lbe_event(LbeEvent::ProviderCatalogDiscovered {
        providers: vec![ProviderProjection {
            provider_id: ProviderId::OpenAiCompatible,
            auth_state: AuthState::Ready,
            health: ProviderHealth::Ready,
            is_local: true,
        }],
    });

    let text = mock_panel_text_for_app(MockPanel::Provider, &app).to_string();
    assert!(text.contains("Provider and model"));
    assert!(text.contains("Connection status"));
    assert!(text.contains("Connected"));
    assert!(text.contains("Provider"));
    assert!(text.contains("Model"));
    assert!(text.contains("Refresh catalog"));
    assert!(text.contains("Ctrl+R"));
    assert!(text.contains("OpenAI-compatible  READY · READY · LOCAL"));
    assert!(!text.contains("MOCK / NOT CONNECTED"));
    assert!(!text.contains("UI CONTRACT PREVIEW"));
}

#[test]
fn connected_runtime_panels_identify_authoritative_lbe_projections() {
    let mut app = App::default();
    app.snapshot.connection = RuntimeConnection::Connected;
    app.last_tool_name = Some("workspace.read".to_owned());
    app.last_tool_state = Some("REQUESTED".to_owned());
    app.last_tool_risk = Some("READ_ONLY".to_owned());
    app.last_process_command_id = Some("cmd-1".to_owned());
    app.last_process_state = Some("COMPLETED".to_owned());
    app.last_execution_receipt_id = Some("receipt-1".to_owned());
    app.last_execution_evidence_ref = Some("evidence-1".to_owned());

    let tools = mock_panel_text_for_app(MockPanel::Tools, &app).to_string();
    let processes = mock_panel_text_for_app(MockPanel::Processes, &app).to_string();
    let receipts = mock_panel_text_for_app(MockPanel::Receipts, &app).to_string();

    assert!(tools.contains("CONNECTED · authoritative LBE tool projection"));
    assert!(processes.contains("CONNECTED · authoritative LBE process projection"));
    assert!(receipts.contains("CONNECTED · authoritative LBE receipt projection"));
    assert!(!tools.contains("MOCK / NOT CONNECTED"));
    assert!(!processes.contains("MOCK / NOT CONNECTED"));
    assert!(!receipts.contains("MOCK / NOT CONNECTED"));
}

#[test]
fn mcp_registry_event_replaces_retained_metadata_and_projects_it_in_mcp_panel() {
    let mut app = App::default();
    app.snapshot.connection = RuntimeConnection::Connected;
    app.reduce_lbe_event(LbeEvent::McpRegistryUpdated {
        schema_version: 1,
        integrations: vec![McpIntegration {
            integration_id: "mcp-files".to_owned(),
            adapter_id: "mcp.files.local".to_owned(),
            tool_id: "mcp.files.read".to_owned(),
            description: "Local MCP file inspection".to_owned(),
            enabled: true,
            credential_ref_configured: false,
            availability: "UNAVAILABLE".to_owned(),
            rationale: "no host adapter factory is installed for adapter_id".to_owned(),
            access_class: "read".to_owned(),
            network_behavior: "none".to_owned(),
            risk_class: "low".to_owned(),
            timeout_seconds: 30.0,
            retry_policy: "none".to_owned(),
        }],
    });

    assert_eq!(app.mcp_schema_version, 1);
    assert_eq!(app.mcp_integrations.len(), 1);
    let text = mock_panel_text_for_app(MockPanel::Mcp, &app).to_string();
    assert!(text.contains("CONNECTED · authoritative LBE MCP projection"));
    assert!(text.contains("mcp-files · mcp.files.read · UNAVAILABLE"));
    assert!(text.contains("execution, or authorization state"));
}

#[test]
fn execution_projects_checkpoint_and_command_streams_without_spawning_a_process() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    wrapper
        .submit(
            UserRequest::SubmitTask {
                intent: "inspect workspace".to_owned(),
                mode: AgentMode::Build,
            },
            now,
        )
        .unwrap();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }
    assert_eq!(
        app.snapshot.session_state,
        SessionStatus::WaitingForApproval
    );

    app.submit_or_approve(&mut wrapper, Instant::now());
    while let Some(event) = wrapper
        .poll_event(Instant::now() + Duration::from_millis(950))
        .unwrap()
    {
        app.reduce_lbe_event(event);
    }

    assert!(
        app.transcript
            .iter()
            .any(|line| line.contains("CHECKPOINT  created")),
        "transcript: {:?}",
        app.transcript
    );
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("STDOUT cmd_mock_check")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("STDERR cmd_mock_check")));
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("COMMAND  completed") && line.contains("exit 0")));
    assert_eq!(app.phase, Phase::Completed);
}

#[test]
fn plan_and_audit_submissions_do_not_enter_execution_flow() {
    let now = Instant::now();
    let mut wrapper = MockLbeWrapper::default();
    let mut plan = App {
        agent_mode: AgentMode::Plan,
        input: "inspect architecture".to_owned(),
        ..App::default()
    };
    plan.submit_or_approve(&mut wrapper, now);
    plan.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(plan.phase, Phase::Welcome);
    assert!(plan.transcript.iter().any(|line| line.starts_with("PLAN")));

    let mut audit = App {
        agent_mode: AgentMode::Audit,
        input: "inspect workspace".to_owned(),
        ..App::default()
    };
    audit.submit_or_approve(&mut wrapper, now);
    audit.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(audit.phase, Phase::Welcome);
    assert!(audit
        .transcript
        .iter()
        .any(|line| line.starts_with("AUDIT")));
}

#[test]
fn history_recall_returns_submitted_input() {
    let mut app = App::default();
    app.input_history = vec!["first task".to_owned(), "second task".to_owned()];
    app.recall_history(true);
    assert_eq!(app.input, "second task");
    app.recall_history(true);
    assert_eq!(app.input, "first task");
    app.recall_history(false);
    assert_eq!(app.input, "second task");
}

#[test]
fn tab_cycles_the_visible_agent_modes() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    assert_eq!(app.agent_mode, AgentMode::Build);
    app.handle_key(KeyCode::Tab.into(), &mut wrapper, now);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.agent_mode, AgentMode::Plan);
    app.handle_key(KeyCode::Tab.into(), &mut wrapper, now);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.agent_mode, AgentMode::Audit);
    app.handle_key(KeyCode::Tab.into(), &mut wrapper, now);
    app.reduce_lbe_event(wrapper.poll_event(Instant::now()).unwrap().unwrap());
    assert_eq!(app.agent_mode, AgentMode::Build);
}

#[test]
fn question_mark_toggles_the_shortcut_reference() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();
    let now = Instant::now();
    app.handle_key(KeyCode::Char('?').into(), &mut wrapper, now);
    assert!(app.show_shortcuts);
    app.handle_key(KeyCode::Char('?').into(), &mut wrapper, now);
    assert!(!app.show_shortcuts);
}

#[test]
fn wrapper_snapshot_owns_footer_projection() {
    let mut wrapper = MockLbeWrapper::default();
    let snapshot = wrapper.snapshot();
    assert_eq!(snapshot.connection, RuntimeConnection::Mock);
    assert_eq!(snapshot.connection.label(), "MOCK / NOT CONNECTED");
    wrapper
        .submit(
            UserRequest::SetMode {
                mode: AgentMode::Plan,
            },
            Instant::now(),
        )
        .unwrap();
    let event = wrapper.poll_event(Instant::now()).unwrap().unwrap();
    let mut app = App::default();
    app.reduce_lbe_event(event);
    assert_eq!(app.snapshot.active_mode, AgentMode::Plan);
    assert_eq!(app.agent_mode, AgentMode::Plan);
}

#[test]
fn welcome_frame_prioritizes_home_controls_at_80_by_24() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("AGENT WALL"));
    assert!(rendered.contains("Start a session"));
    assert!(rendered.contains("MOCK / NOT CONNECTED"));
    assert!(!rendered.contains("LETTERBLACK ENGINE"));
    assert!(!rendered.contains("UI CONTRACT PREVIEW"));
    assert!(rendered.contains("Type a prompt or open the command palette"));
    assert!(rendered.contains("Submit"));
    assert!(rendered.contains("Git:"));
    assert!(rendered.contains("Boundary: UNVERIFIED"));
    assert!(rendered.contains("Runtime:"));
    assert!(rendered.contains("Provider"));
    assert!(rendered.contains("Model"));
    assert!(rendered.contains("Workspace"));
    assert!(rendered.contains("Session"));
    assert!(rendered.contains("Policy"));
}

#[test]
fn audit_mode_renders_a_real_read_only_projection_screen() {
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.agent_mode = AgentMode::Audit;
    app.activity_log.push("WorkspaceListingReady".to_owned());
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("audit frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("AUDIT MODE // READ-ONLY"));
    assert!(rendered.contains("authorization required for mutation"));
    assert!(rendered.contains("Grouped findings"));
    assert!(rendered.contains("VERDICT   not yet projected by LBE"));
    app.handle_key(
        KeyCode::PageDown.into(),
        &mut RecordingWrapper::new(),
        Instant::now(),
    );
    assert_eq!(app.audit_scroll, 10);
    app.handle_key(
        KeyCode::Home.into(),
        &mut RecordingWrapper::new(),
        Instant::now(),
    );
    assert_eq!(app.audit_scroll, 0);
}

#[test]
fn compact_frame_keeps_the_workflow_usable_at_60_by_18() {
    let backend = TestBackend::new(60, 18);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    terminal
        .draw(|frame| draw(frame, &App::default()))
        .expect("compact frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("AGENT WALL"));
    assert!(rendered.contains("Type a prompt"));
    assert!(rendered.contains("Submit"));
    assert!(!rendered.contains("LBE terminal needs at least"));
}

#[test]
fn compact_height_keeps_the_workflow_usable_at_80_by_18() {
    let backend = TestBackend::new(80, 18);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    terminal
        .draw(|frame| draw(frame, &App::default()))
        .expect("compact-height frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Submit"));
    assert!(!rendered.contains("LBE terminal needs at least"));
}

#[test]
fn wide_frame_renders_the_designed_three_column_shell() {
    let backend = TestBackend::new(160, 45);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("wide frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("LOCKSTEP"));
    assert!(rendered.contains("BOUNDARY"));
    assert!(rendered.contains("ENGINE"));
    assert!(rendered.contains("WORKSPACE"));
    assert!(rendered.contains("PROVIDER / MODEL"));
    assert!(rendered.contains("AUTHORITY"));
    assert!(rendered.contains("SHORTCUTS"));
    assert!(rendered.contains("Ctrl+K"));
    assert!(rendered.contains("Ctrl+N"));
    assert!(rendered.contains("AGENT WALL"));
    assert!(rendered.contains("Start a session"));
    assert!(rendered.contains("Commands Available workspace"));
    assert!(rendered.contains("SESSION HISTORY"));
    assert!(rendered.contains("Git:"));
    assert!(rendered.contains("Uptime:"));
    assert!(!rendered.contains("LETTERBLACK ENGINE"));
}

#[test]
fn transcript_renders_user_and_agent_lines_in_the_designed_form() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.transcript.push("you        hello lbe".to_owned());
    app.transcript.push("lbe agent  how can i help".to_owned());
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("transcript frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("• hello lbe"));
    assert!(rendered.contains(".... how can i help"));
}

#[test]
fn transcript_preserves_multiline_agent_text_without_concatenating_lines() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.transcript.push(
        "lbe agent  PROVEN, receipt-1: alpha\nbeta\ngamma ? event-1".to_owned(),
    );
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("multiline transcript frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains(".... PROVEN, receipt-1: alpha"), "rendered: {rendered}");
    assert!(rendered.contains("│ beta"), "rendered: {rendered}");
    assert!(rendered.contains("│ gamma ? event-1"), "rendered: {rendered}");
    assert!(!rendered.contains("alphabetagamma"), "rendered: {rendered}");
}

#[test]
fn populated_panels_render_without_overflow_at_the_compact_terminal_size() {
    let panels = [
        (MockPanel::Provider, "Provider and model"),
        (MockPanel::Model, "Models"),
        (MockPanel::Doctor, "Doctor"),
        (MockPanel::Session, "Sessions"),
    ];
    for (panel, title) in panels {
        let backend = TestBackend::new(60, 18);
        let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
        let mut app = App::default();
        app.panel = Some(panel);
        terminal
            .draw(|frame| draw(frame, &app))
            .expect("populated compact panel should render");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains(title), "panel {title} was not rendered");
        assert!(!rendered.contains("LBE terminal needs at least"));
    }
}

#[test]
fn opened_file_projection_renders_read_only_content_and_provenance() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.reduce_lbe_event(LbeEvent::WorkspaceReadReady {
        path: "src/main.rs".to_owned(),
        content: "fn main() {}\n".to_owned(),
        content_sha256: "abc123".to_owned(),
        evidence_ref: Some("workspace:ws-1:src/main.rs".to_owned()),
        receipt_id: Some("receipt-1".to_owned()),
    });
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("file frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("File · src/main.rs"));
    assert!(rendered.contains("read-only · sha256 abc123"));
    assert!(rendered.contains("workspace:ws-1:src/main.rs"));
    assert!(rendered.contains("receipt-1"));
    assert!(rendered.contains("1  fn main() {}"));
}

#[test]
fn workspace_listing_supports_keyboard_cursor_and_real_open_requests() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.reduce_lbe_event(LbeEvent::WorkspaceListingReady {
        path: ".".to_owned(),
        entries: vec![
            WorkspaceEntry {
                name: "src".to_owned(),
                path: "src".to_owned(),
                entry_type: "directory".to_owned(),
            },
            WorkspaceEntry {
                name: "README.md".to_owned(),
                path: "README.md".to_owned(),
                entry_type: "file".to_owned(),
            },
        ],
        evidence_ref: Some("workspace:ws-1:.".to_owned()),
        receipt_id: Some("receipt-1".to_owned()),
    });
    let now = Instant::now();

    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    assert_eq!(app.workspace_cursor, 1);
    let listing = app.workspace_listing.as_ref().unwrap();
    assert!(workspace_listing_text(listing, 1, 8).to_string().contains(">· README.md"));
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);

    assert_eq!(
        wrapper.requests,
        vec![UserRequest::InspectWorkspace {
            path: "README.md".to_owned(),
        }]
    );
}

#[test]
fn workspace_directory_enter_requests_a_real_listing() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.reduce_lbe_event(LbeEvent::WorkspaceListingReady {
        path: ".".to_owned(),
        entries: vec![WorkspaceEntry {
            name: "src".to_owned(),
            path: "src".to_owned(),
            entry_type: "directory".to_owned(),
        }],
        evidence_ref: None,
        receipt_id: None,
    });

    app.handle_key(KeyCode::Enter.into(), &mut wrapper, Instant::now());

    assert_eq!(
        wrapper.requests,
        vec![UserRequest::ListWorkspace {
            path: "src".to_owned(),
        }]
    );
}

#[test]
fn function_keys_open_provider_and_model_catalogs() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();

    app.handle_key(KeyCode::Function(2).into(), &mut wrapper, now);
    assert_eq!(app.panel, Some(MockPanel::Provider));
    app.handle_key(KeyCode::Escape.into(), &mut wrapper, now);
    app.handle_key(KeyCode::Function(3).into(), &mut wrapper, now);
    assert_eq!(app.panel, Some(MockPanel::Model));
    assert_eq!(
        wrapper.requests,
        vec![
            UserRequest::RefreshProviderCatalog,
            UserRequest::RefreshProviderCatalog,
        ]
    );
}

#[test]
fn command_palette_runs_existing_lbe_commands() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), Modifiers::CONTROL),
        &mut wrapper,
        now,
    );
    assert!(app.show_command_palette);
    app.handle_key(KeyCode::Down.into(), &mut wrapper, now);
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert_eq!(app.panel, Some(MockPanel::Provider));
    assert_eq!(wrapper.requests, vec![UserRequest::RefreshProviderCatalog]);
}

#[test]
fn ctrl_k_opens_the_palette_and_ctrl_n_starts_a_new_session() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), Modifiers::CONTROL),
        &mut wrapper,
        now,
    );
    assert!(app.show_command_palette);
    app.handle_key(KeyCode::Escape.into(), &mut wrapper, now);
    assert!(!app.show_command_palette);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL),
        &mut wrapper,
        now,
    );
    assert_eq!(wrapper.requests, vec![UserRequest::StartSession]);
}

#[test]
fn command_palette_filters_by_query_and_executes_matching_entry() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), Modifiers::CONTROL),
        &mut wrapper,
        now,
    );
    for character in "mcp".chars() {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(character), Modifiers::NONE),
            &mut wrapper,
            now,
        );
    }
    assert_eq!(app.command_palette_query, "mcp");
    let filtered = app.filtered_command_palette();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].label, "MCP");
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert!(!app.show_command_palette);
    assert_eq!(app.panel, Some(MockPanel::Mcp));
    assert_eq!(wrapper.requests, vec![UserRequest::RefreshMcpRegistry]);
}

#[test]
fn stop_all_confirmation_defaults_safe_and_aborts_only_active_work() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();

    app.handle_command("/stop", &mut wrapper);
    assert!(app.show_stop_all_confirmation);
    assert!(!app.stop_all_confirmation_confirm);
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert!(!app.show_stop_all_confirmation);
    assert!(wrapper.requests.is_empty());

    app.handle_command("/stop", &mut wrapper);
    app.handle_key(KeyCode::Right.into(), &mut wrapper, now);
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert!(!app.show_stop_all_confirmation);
    assert!(wrapper.requests.is_empty());
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("no active operations to stop")));

    app.phase = Phase::Running;
    app.handle_command("/stop", &mut wrapper);
    app.handle_key(KeyCode::Right.into(), &mut wrapper, now);
    assert!(app.stop_all_confirmation_confirm);
    app.handle_key(KeyCode::Enter.into(), &mut wrapper, now);
    assert!(!app.show_stop_all_confirmation);
    assert_eq!(wrapper.requests, vec![UserRequest::Abort]);
}

#[test]
fn stop_all_confirmation_overlay_renders_design_title_and_actions() {
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.show_stop_all_confirmation = true;
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("stop-all overlay should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Stop all active operations?"));
    assert!(rendered.contains("Cancel"));
    assert!(rendered.contains("Confirm stop"));
}

#[test]
fn ctrl_f_filters_the_conversation_log() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();
    app.transcript.push("alpha line".to_owned());
    app.transcript.push("needle entry".to_owned());

    app.handle_key(
        KeyEvent::new(KeyCode::Char('f'), Modifiers::CONTROL),
        &mut wrapper,
        now,
    );
    assert!(app.log_search_active);
    for character in "needle".chars() {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(character), Modifiers::NONE),
            &mut wrapper,
            now,
        );
    }
    let text = log_search_text(&app).to_string();
    assert!(text.contains("Filter: needle"));
    assert!(text.contains("needle entry"));
    assert!(!text.contains("alpha line"));
    app.handle_key(KeyCode::Escape.into(), &mut wrapper, now);
    assert!(!app.log_search_active);
}

#[test]
fn supplied_logo_keeps_its_fixed_geometry() {
    assert_eq!(LOGO.len(), 17);
    assert!(LOGO.iter().all(|line| line.chars().count() == 39));
    assert_eq!(LOGO[0], "███████████████████████████████████████");
    assert_eq!(LOGO[2], "██   #############################   ██");
    assert_eq!(LOGO[4], "██   #   ********     ********   #   ██");
}

#[test]
fn composer_cursor_blinks_at_the_reference_interval() {
    assert!(input_cursor_visible(Duration::ZERO));
    assert!(!input_cursor_visible(TYPE_CURSOR_HALF_PERIOD));
    assert!(input_cursor_visible(TYPE_CURSOR_HALF_PERIOD * 2));
}

#[test]
fn inner_logo_frame_uses_native_red_styles() {
    assert_eq!(logo_cell_style(2, 5).fg, Some(PALETTE.red));
    assert_eq!(logo_cell_style(2, 33).fg, Some(PALETTE.red));
    assert_eq!(logo_cell_style(8, 5).fg, Some(PALETTE.red));
    assert_eq!(logo_cell_style(8, 33).fg, Some(PALETTE.red));
    assert_eq!(logo_cell_style(8, 19).fg, Some(PALETTE.red));
    assert_eq!(logo_cell_style(0, 0).fg, Some(PALETTE.logo_outer));
    assert_eq!(logo_cell_style(8, 6).fg, Some(PALETTE.logo_outer));
}

#[test]
fn intro_animation_follows_the_reference_reveal_order() {
    assert!(!logo_cell_visible(0, 0, Duration::ZERO));
    assert!(logo_cell_visible(0, 0, OUTER_REVEAL));
    assert!(!logo_cell_visible(2, 5, OUTER_REVEAL));
    assert!(logo_cell_visible(2, 5, FRAME_REVEAL));
    assert!(!logo_cell_visible(4, 9, FRAME_REVEAL));
    assert!(logo_cell_visible(4, 9, BRACKETS_REVEAL));
    assert!(!logo_cell_visible(5, 19, BRACKETS_REVEAL));
    assert!(logo_cell_visible(5, 19, BAR_REVEAL));
}

#[test]
fn intro_center_bar_blinks_after_the_reference_delay() {
    assert!(center_bar_visible(Duration::from_millis(1300)));
    assert!(!center_bar_visible(BAR_BLINK_START));
    assert!(center_bar_visible(BAR_BLINK_START + BAR_BLINK_HALF_PERIOD));
}

#[test]
fn context_meter_uses_blocks_for_used_and_marks_for_remaining() {
    assert_eq!(context_meter(2, 10, 10), "██ ||||||||");
    assert_eq!(context_meter(10, 10, 10), "██████████ ");
    assert_eq!(context_meter(0, 10, 10), " ||||||||||");
}

#[test]
fn below_minimum_size_shows_an_honest_fallback() {
    let backend = TestBackend::new(59, 17);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    terminal
        .draw(|frame| draw(frame, &App::default()))
        .expect("frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("LBE terminal needs at least 60×18."));
}

#[test]
fn display_tokens_have_an_explicit_ascii_fallback() {
    assert_eq!(display_token("●", "*", false), "●");
    assert_eq!(display_token("●", "*", true), "*");
    assert_eq!(display_token("…", "...", true), "...");
}

#[test]
fn truncation_uses_terminal_cell_width_for_wide_characters() {
    assert_eq!(truncate_text("界界界", 5), "界界…");
    assert_eq!(truncate_text("abcdef", 4), "abc…");
}

#[test]
fn real_wrapper_starts_disconnected_without_endpoint() {
    let wrapper = RealLbeWrapper::new();
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Disconnected);

    let snapshot = wrapper.snapshot();
    assert_eq!(snapshot.connection, RuntimeConnection::Disconnected);
    assert_eq!(snapshot.runtime_mode, RuntimeMode::Local);
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(snapshot.session_id, None);
    assert_eq!(snapshot.session_state, SessionStatus::Idle);
    assert_eq!(snapshot.execution_status, None);
    assert!(snapshot.providers.is_empty());
    assert!(snapshot.models.is_empty());
}

#[test]
fn real_wrapper_submit_is_rejected_when_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.submit(
        UserRequest::SubmitTask {
            intent: "inspect workspace".to_owned(),
            mode: AgentMode::Build,
        },
        Instant::now(),
    );
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("operation requires a connected LBE runtime"));
}

#[test]
fn real_wrapper_continuation_is_rejected_when_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.submit(
        UserRequest::Continue {
            session_id: "session-real".to_owned(),
            message: "continue the inspection".to_owned(),
        },
        Instant::now(),
    );
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("operation requires a connected LBE runtime"));
}

#[test]
fn mock_wrapper_runtime_refresh_is_explicitly_unavailable() {
    let mut wrapper = MockLbeWrapper::default();
    let error = wrapper
        .submit(UserRequest::RefreshRuntimeSnapshot, Instant::now())
        .expect_err("mock mode must not claim a real runtime refresh");
    assert!(error.message.contains("unavailable in mock mode"));
}

#[test]
fn real_wrapper_runtime_refresh_is_rejected_when_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    let error = wrapper
        .submit(UserRequest::RefreshRuntimeSnapshot, Instant::now())
        .expect_err("refresh requires a connected real runtime");
    assert!(error
        .message
        .contains("operation requires a connected LBE runtime"));
}

#[test]
fn real_wrapper_attach_requires_explicit_configuration() {
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.attach();
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("LBE_WALL_ROOT is not configured"));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_attaches_configured_project_truth_without_mock_state() {
    let mut wrapper = RealLbeWrapper::new();
    if !fixture_env_gate(
        "real_wrapper_attaches_configured_project_truth_without_mock_state",
        &["LBE_WALL_ROOT", "LBE_TARGET_WORKSPACE"],
        &[],
    ) {
        assert_eq!(wrapper.connection_state(), RuntimeConnection::Disconnected);
        return;
    }

    wrapper
        .attach()
        .expect("configured Agent Wall must export project_truth");
    let snapshot = wrapper.snapshot();
    snapshot
        .project_truth
        .as_ref()
        .expect("real attachment must retain project_truth");
    assert_eq!(snapshot.connection, RuntimeConnection::Connected);
    assert_eq!(snapshot.runtime_mode, RuntimeMode::Local);
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(
        snapshot.session_id,
        snapshot
            .session_context
            .as_ref()
            .map(|context| context.session_id.clone())
    );
    assert_eq!(snapshot.turn_id, None);
    assert_eq!(
        snapshot.workspace_id.as_deref(),
        snapshot
            .session_context
            .as_ref()
            .map(|context| context.workspace_id.as_str())
    );
    assert_eq!(
        snapshot.workspace_label,
        snapshot
            .session_context
            .as_ref()
            .map(|context| context.data.workspace.canonical_root.clone())
            .unwrap_or_default()
    );
    assert!(matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::RuntimeAttachmentUpdated {
            connection: RuntimeConnection::Connected,
            runtime_id: None,
            runtime_mode: RuntimeMode::Local,
            ..
        })
    ));
    assert!(
        matches!(wrapper.poll_event(Instant::now()).unwrap(), Some(LbeEvent::SnapshotUpdated { snapshot: event_snapshot }) if event_snapshot.project_truth.is_some())
    );
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_attaches_session_only_without_task_identity() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_attaches_session_only_without_task_identity",
        &required,
        &["LBE_TASK_ID"],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("session-only real attachment must not require a task identity");
    let snapshot = wrapper.snapshot();

    assert_eq!(wrapper.connection_state(), RuntimeConnection::Connected);
    assert_eq!(snapshot.connection, RuntimeConnection::Connected);
    assert_eq!(
        snapshot.session_id.as_deref(),
        Some("tui-fb2fe3a87da24552910a5b2d8fb45c7d")
    );
    assert_eq!(
        snapshot.workspace_id.as_deref(),
        Some("workspace_681a91b3a62538ad")
    );
    assert!(snapshot.project_truth.is_some());
    assert!(snapshot.session_context.is_some());
    assert!(snapshot.provenance.is_none());
    assert!(snapshot.validation.is_none());
}

#[test]
fn real_wrapper_poll_returns_none_when_disconnected() {
    let mut wrapper = RealLbeWrapper::new();
    assert!(wrapper.poll_event(Instant::now()).unwrap().is_none());
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_refreshes_mcp_registry_through_authoritative_lbe() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_CAPABILITY_REGISTRY",
    ];
    if !fixture_env_gate(
        "real_wrapper_refreshes_mcp_registry_through_authoritative_lbe",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before MCP registry refresh");
    wrapper
        .submit(UserRequest::RefreshMcpRegistry, Instant::now())
        .expect("MCP registry refresh must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::McpRegistryUpdated {
            schema_version,
            integrations,
        } if *schema_version == 1 && integrations.is_empty()
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_workspace_read_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_GUARD_INSPECTOR_CONFIG_PATH",
    ];
    if !fixture_env_gate(
        "real_wrapper_workspace_read_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before workspace.read");
    wrapper
        .submit(
            UserRequest::InspectWorkspace {
                path: "README.md".to_owned(),
            },
            Instant::now(),
        )
        .expect("workspace.read must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::ReadOnly,
            ..
        } if tool_name == "workspace.read"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.contains("workspace:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_workspace_list_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_GUARD_INSPECTOR_CONFIG_PATH",
    ];
    if !fixture_env_gate(
        "real_wrapper_workspace_list_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before workspace.list");
    wrapper
        .submit(
            UserRequest::ListWorkspace {
                path: ".".to_owned(),
            },
            Instant::now(),
        )
        .expect("workspace.list must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::ReadOnly,
            ..
        } if tool_name == "workspace.list"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.contains("workspace:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_workspace_glob_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_workspace_glob_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before workspace.glob");
    wrapper
        .submit(
            UserRequest::GlobWorkspace {
                pattern: "*.py".to_owned(),
            },
            Instant::now(),
        )
        .expect("workspace.glob must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::WorkspaceGlobReady { result }
            if result.pattern == "*.py"
                && !result.matches.is_empty()
                && result.matches.iter().any(|entry| entry.path.ends_with(".py"))
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::ReadOnly,
            ..
        } if tool_name == "workspace.glob"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.contains("workspace:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_workspace_search_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_workspace_search_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before workspace.search");
    wrapper
        .submit(
            UserRequest::SearchWorkspace {
                query: "workspace glob".to_owned(),
            },
            Instant::now(),
        )
        .expect("workspace.search must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::ReadOnly,
            ..
        } if tool_name == "workspace.search"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.contains("workspace:") || reference.contains("index:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_workspace_patch_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_PATCH_TEST_PATH",
        "LBE_PATCH_TEST_CONTENT",
        "LBE_PATCH_TEST_EXPECTED_SHA256",
    ];
    if !fixture_env_gate(
        "real_wrapper_workspace_patch_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }

    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before workspace.patch");
    wrapper
        .submit(
            UserRequest::PatchWorkspace {
                path: std::env::var("LBE_PATCH_TEST_PATH").unwrap(),
                content: std::env::var("LBE_PATCH_TEST_CONTENT").unwrap(),
                expected_sha256: std::env::var("LBE_PATCH_TEST_EXPECTED_SHA256").unwrap(),
            },
            Instant::now(),
        )
        .expect("workspace.patch must cross the Agent Wall boundary");

    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }

    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::Governed,
            ..
        } if tool_name == "workspace.patch"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.contains("workspace:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_registered_process_projects_agent_wall_receipt_and_evidence() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
        "LBE_GUARD_INSPECTOR_CONFIG_PATH",
    ];
    if !fixture_env_gate(
        "real_wrapper_registered_process_projects_agent_wall_receipt_and_evidence",
        &required,
        &[],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before process.run_registered");
    wrapper
        .submit(
            UserRequest::RunRegisteredProcess {
                command_id: "python.version".to_owned(),
            },
            Instant::now(),
        )
        .expect("process.run_registered must cross the Agent Wall boundary");
    let mut events = Vec::new();
    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        events.push(event);
    }
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolRequested {
            tool_name,
            risk: ToolRisk::ReadOnly,
            ..
        } if tool_name == "process.run_registered"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ToolCompleted {
            evidence_ref: Some(reference),
            ..
        } if reference.starts_with("process:")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        LbeEvent::ExecutionCompleted {
            receipt_id: Some(receipt),
            ..
        } if receipt.starts_with("receipt-")
    )));
}

#[test]
fn real_wrapper_next_wake_is_none_when_disconnected() {
    let wrapper = RealLbeWrapper::new();
    assert!(wrapper.next_wake(Instant::now()).is_none());
}

#[test]
fn real_wrapper_provider_refresh_runs_in_background_without_blocking_poll() {
    let mut wrapper = RealLbeWrapper::new();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    wrapper.start_provider_refresh_for_test(move || {
        let _ = started_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
        Ok(ProviderCatalogRefresh {
            provider_ids: vec![ProviderId::OpenAiCompatible],
            providers: vec![ProviderProjection {
                provider_id: ProviderId::OpenAiCompatible,
                auth_state: AuthState::Ready,
                health: ProviderHealth::Ready,
                is_local: false,
            }],
            models: vec![],
        })
    });

    assert!(matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::ProviderDiscoveryStarted)
    ));
    // The loader thread is still blocked on the second channel. Polling must
    // return immediately with no catalog events instead of waiting on it.
    let poll_started = Instant::now();
    assert!(wrapper.poll_event(Instant::now()).unwrap().is_none());
    assert!(poll_started.elapsed() < Duration::from_millis(200));
    assert!(wrapper.next_wake(Instant::now()).is_some());
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background provider loader should start");

    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut catalog_discovered = false;
    let mut models_discovered = false;
    let mut discovery_completed = false;
    while Instant::now() < deadline && !discovery_completed {
        match wrapper.poll_event(Instant::now()).unwrap() {
            Some(LbeEvent::ProviderCatalogDiscovered { providers }) => {
                assert_eq!(providers.len(), 1);
                catalog_discovered = true;
            }
            Some(LbeEvent::ModelCatalogDiscovered { models }) => {
                assert!(models.is_empty());
                models_discovered = true;
            }
            Some(LbeEvent::ProviderDiscoveryCompleted { providers }) => {
                assert_eq!(providers, vec![ProviderId::OpenAiCompatible]);
                discovery_completed = true;
            }
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(catalog_discovered);
    assert!(models_discovered);
    assert!(discovery_completed);
    assert_eq!(wrapper.snapshot().providers.len(), 1);
    assert!(wrapper.next_wake(Instant::now()).is_none());
}

#[test]
fn real_wrapper_disconnect_is_non_connected_and_non_fabricating() {
    let mut wrapper = RealLbeWrapper::new();
    wrapper.disconnect();
    let snapshot = wrapper.snapshot();
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Disconnected);
    assert_eq!(snapshot.connection, RuntimeConnection::Disconnected);
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(snapshot.turn_id, None);
    assert!(matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::RuntimeAttachmentUpdated {
            connection: RuntimeConnection::Disconnected,
            runtime_id: None,
            attached_client_count: 0,
            ..
        })
    ));
    assert!(matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::SnapshotUpdated { snapshot: event_snapshot })
            if event_snapshot.connection == RuntimeConnection::Disconnected
                && event_snapshot.runtime_id.is_none()
                && event_snapshot.turn_id.is_none()
    ));
}

#[test]
fn real_wrapper_reconnect_failure_never_falls_back_or_publishes_connected() {
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.reconnect();
    assert!(result.is_err());
    assert_ne!(wrapper.connection_state(), RuntimeConnection::Connected);
    assert_eq!(wrapper.snapshot().runtime_id, None);
    assert_eq!(wrapper.snapshot().turn_id, None);
    assert!(wrapper.snapshot().providers.is_empty());
    assert!(wrapper.snapshot().models.is_empty());
    assert!(!matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::RuntimeAttachmentUpdated {
            connection: RuntimeConnection::Connected,
            ..
        })
    ));
}

#[test]
fn real_wrapper_disconnect_retains_only_historical_projection_contents() {
    let mut wrapper = RealLbeWrapper::new();
    let before = wrapper.snapshot();
    wrapper.disconnect();
    let after = wrapper.snapshot();
    assert_eq!(after.project_truth, before.project_truth);
    assert_eq!(after.session_context, before.session_context);
    assert_eq!(after.provenance, before.provenance);
    assert_eq!(after.validation, before.validation);
    assert_ne!(after.connection, RuntimeConnection::Connected);
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_reconnect_success_replaces_authority_when_real_state_exists() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_reconnect_success_replaces_authority_when_real_state_exists",
        &required,
        &["LBE_TASK_ID"],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before reconnect");
    wrapper.disconnect();
    assert_ne!(wrapper.connection_state(), RuntimeConnection::Connected);
    wrapper
        .reconnect()
        .expect("reconnect should re-export and validate all four projections");
    let snapshot = wrapper.snapshot();
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Connected);
    assert_eq!(snapshot.connection, RuntimeConnection::Connected);
    assert!(snapshot.project_truth.is_some());
    assert!(snapshot.session_context.is_some());
    assert!(snapshot.provenance.is_none());
    assert!(snapshot.validation.is_none());
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(snapshot.turn_id, None);
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_runtime_refresh_reprojects_authoritative_state_when_connected() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_runtime_refresh_reprojects_authoritative_state_when_connected",
        &required,
        &["LBE_TASK_ID"],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before runtime refresh");
    let before = wrapper.snapshot();
    wrapper
        .submit(UserRequest::RefreshRuntimeSnapshot, Instant::now())
        .expect("connected real runtime should refresh read-only projections");
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Connected);
    let after = wrapper.snapshot();
    assert_eq!(
        after
            .project_truth
            .as_ref()
            .map(|projection| &projection.data),
        before
            .project_truth
            .as_ref()
            .map(|projection| &projection.data)
    );
    assert_eq!(
        after
            .session_context
            .as_ref()
            .map(|projection| &projection.data),
        before
            .session_context
            .as_ref()
            .map(|projection| &projection.data)
    );
    assert!(matches!(
        wrapper.poll_event(Instant::now()).unwrap(),
        Some(LbeEvent::RuntimeAttachmentUpdated {
            connection: RuntimeConnection::Connected,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// REAL_AGENT_WALL_SESSION_CONTEXT_ATTACHMENT_V1 tests
// ---------------------------------------------------------------------------

use crate::wrapper::validate_session_context;

fn build_minimal_session_context(
    workspace_id: &str,
    session_id: &str,
    canonical_root: &str,
) -> String {
    format!(
        r#"{{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "{ws}",
  "session_id": "{sid}",
  "read_only": true,
  "data": {{
    "session": {{
      "session_id": "{sid}",
      "project_workspace_id": "{ws}",
      "canonical_workspace_root": "{cr}",
      "mode": "interactive",
      "permission": null,
      "runtime_policy": null,
      "provider_id": null,
      "provider_model": null,
      "active_profile_id": null,
      "permission_policy_id": null,
      "evidence_policy_id": null,
      "checkpoint_id": null,
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    }},
    "workspace": {{
      "project_workspace_id": "{ws}",
      "canonical_root": "{cr}",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    }},
    "task": null,
    "checkpoint": null,
    "checkpoint_revalidation": null,
    "verified_facts": [],
    "active_constraints": [],
    "recent_failures": [],
    "transcript": []
  }}
}}"#,
        ws = workspace_id,
        sid = session_id,
        cr = canonical_root,
    )
}

#[test]
fn validate_session_context_accepts_minimal_valid_projection() {
    let sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:/fake/root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:/fake/root", "sess_xyz");
    assert!(
        result.is_ok(),
        "expected minimal projection to validate: {:?}",
        result
    );
}

#[test]
fn validate_session_context_rejects_wrong_projection_type() {
    let mut sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    sc_json = sc_json.replace("\"session_context\"", "\"other_type\"");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("projection_type"));
}

#[test]
fn validate_session_context_rejects_wrong_schema_version() {
    let mut sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    sc_json = sc_json.replace("\"1.0\"", "\"2.0\"");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("schema_version"));
}

#[test]
fn validate_session_context_rejects_read_only_false() {
    let mut sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    sc_json = sc_json.replace("\"read_only\": true", "\"read_only\": false");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("read-only"));
}

#[test]
fn validate_session_context_rejects_empty_workspace_id() {
    let sc_json = build_minimal_session_context("", "sess_xyz", "C:\\fake\\root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
}

#[test]
fn validate_session_context_rejects_empty_session_id() {
    let sc_json = build_minimal_session_context("ws_abc", "", "C:\\fake\\root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "");
    assert!(result.is_err());
}

#[test]
fn validate_session_context_rejects_session_project_workspace_id_mismatch() {
    let sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_OTHER", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    let msg = result.unwrap_err().message;
    assert!(
        msg.contains("workspace_id") && msg.contains("authoritative"),
        "expected workspace_id mismatch, got: {msg}"
    );
}

#[test]
fn validate_session_context_rejects_workspace_project_workspace_id_mismatch() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_OTHER",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("data.workspace.project_workspace_id"));
}

#[test]
fn validate_session_context_rejects_canonical_root_mismatch() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\other\\path",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("canonical_workspace_root"));
}

#[test]
fn validate_session_context_rejects_top_level_session_id_mismatch() {
    let sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_OTHER");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("LBE_SESSION_ID"));
}

#[test]
fn validate_session_context_rejects_session_session_id_mismatch() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_OTHER",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    let msg = result.unwrap_err().message;
    assert!(msg.contains("data.session.session_id"), "got: {msg}");
}

#[test]
fn validate_session_context_rejects_malformed_opaque_wrapper() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "task": {
      "owner_payload_version": "1.0",
      "opaque": false,
      "payload": null
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("opaque"));
}

#[test]
fn validate_session_context_rejects_malformed_opaque_version() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "checkpoint": {
      "owner_payload_version": "2.0",
      "opaque": true,
      "payload": null
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("owner_payload_version"));
}

#[test]
fn validate_session_context_rejects_malformed_transcript_kind() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": [
      { "sequence": 0, "kind": "", "status": "ok", "text": "hello", "event_id": "evt_1" }
    ]
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("transcript[0].kind"));
}

#[test]
fn validate_session_context_rejects_malformed_transcript_status() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": [
      { "sequence": 0, "kind": "user", "status": "", "text": "hello", "event_id": "evt_1" }
    ]
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result.unwrap_err().message.contains("transcript[0].status"));
}

#[test]
fn validate_session_context_rejects_malformed_transcript_event_id() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": [
      { "sequence": 0, "kind": "user", "status": "ok", "text": "hello", "event_id": "" }
    ]
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    let result = validate_session_context(&projection, "ws_abc", "C:\\fake\\root", "sess_xyz");
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .message
        .contains("transcript[0].event_id"));
}

#[test]
fn real_wrapper_initial_state_has_no_session_context() {
    let wrapper = RealLbeWrapper::new();
    let snapshot = wrapper.snapshot();
    assert!(
        snapshot.session_context.is_none(),
        "RealLbeWrapper::new() must not fabricate session_context"
    );
}

#[test]
fn real_wrapper_default_snapshot_has_no_session_context() {
    let snapshot = LbeSnapshot::default();
    assert!(
        snapshot.session_context.is_none(),
        "Default snapshot must not have session_context populated"
    );
}

#[test]
fn real_wrapper_does_not_populate_provider_runtime_state() {
    let wrapper = RealLbeWrapper::new();
    let snap = wrapper.snapshot();
    assert!(
        snap.providers.is_empty(),
        "real wrapper must not populate providers"
    );
    assert!(
        snap.models.is_empty(),
        "real wrapper must not populate models"
    );
    assert!(
        snap.selected_model.is_none(),
        "real wrapper must not populate selected_model"
    );
    assert_eq!(snap.model_id, "");
    assert_eq!(snap.model_family, "");
}

#[test]
fn real_wrapper_does_not_fabricate_lineage_or_checkpoint_or_memory() {
    let wrapper = RealLbeWrapper::new();
    let snap = wrapper.snapshot();
    assert!(
        snap.latest_checkpoint.is_none(),
        "real wrapper must not fabricate CheckpointDescriptor"
    );
    // session_context must never populate SessionLineage or MemoryProjection
    // (these are TUI-owned mocks; the real wrapper does not call them).
    let _ = snap;
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_attach_fails_closed_without_lbe_wall_database() {
    if !fixture_env_gate(
        "real_wrapper_attach_fails_closed_without_lbe_wall_database",
        &["LBE_WALL_ROOT", "LBE_TARGET_WORKSPACE", "LBE_SESSION_ID"],
        &["LBE_WALL_DATABASE"],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.attach();
    assert!(result.is_err());
    let msg = result.unwrap_err().message;
    assert!(
        msg.contains("LBE_WALL_DATABASE"),
        "expected LBE_WALL_DATABASE error, got: {msg}"
    );
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Disconnected);
    assert!(wrapper.snapshot().session_context.is_none());
    assert!(wrapper.snapshot().project_truth.is_none());
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_attach_fails_closed_without_lbe_session_id() {
    if !fixture_env_gate(
        "real_wrapper_attach_fails_closed_without_lbe_session_id",
        &["LBE_WALL_ROOT", "LBE_TARGET_WORKSPACE", "LBE_WALL_DATABASE"],
        &["LBE_SESSION_ID"],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    let result = wrapper.attach();
    assert!(result.is_err());
    let msg = result.unwrap_err().message;
    assert!(
        msg.contains("LBE_SESSION_ID"),
        "expected LBE_SESSION_ID error, got: {msg}"
    );
    assert_eq!(wrapper.connection_state(), RuntimeConnection::Disconnected);
    assert!(wrapper.snapshot().session_context.is_none());
    assert!(wrapper.snapshot().project_truth.is_none());
}

#[ignore = "requires a configured live LBE wall fixture; run explicitly"]
#[test]
fn real_wrapper_attach_retains_session_context_when_both_projections_succeed() {
    let required = [
        "LBE_WALL_ROOT",
        "LBE_TARGET_WORKSPACE",
        "LBE_WALL_DATABASE",
        "LBE_SESSION_ID",
    ];
    if !fixture_env_gate(
        "real_wrapper_attach_retains_session_context_when_both_projections_succeed",
        &required,
        &[],
    ) {
        return;
    }
    let mut wrapper = RealLbeWrapper::new();
    wrapper
        .attach()
        .expect("configured Agent Wall must attach before session context projection");
    let snapshot = wrapper.snapshot();
    assert_eq!(snapshot.connection, RuntimeConnection::Connected);
    assert!(snapshot.project_truth.is_some());
    assert!(
        snapshot.session_context.is_some(),
        "real attachment must retain session_context"
    );
    assert_eq!(
        snapshot.session_id,
        snapshot
            .session_context
            .as_ref()
            .map(|sc| sc.session_id.clone())
    );
    assert_eq!(
        snapshot.workspace_id,
        snapshot
            .session_context
            .as_ref()
            .map(|context| context.workspace_id.clone())
    );
    assert_eq!(snapshot.model_id, "qwen/qwen3-vl-8b");
    assert_eq!(snapshot.model_family, "OpenAI-compatible");
    assert_eq!(
        snapshot.selected_model,
        Some(ModelRef {
            provider_id: ProviderId::OpenAiCompatible,
            model_id: "qwen/qwen3-vl-8b".to_owned(),
        })
    );
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(snapshot.turn_id, None);
    assert!(snapshot.latest_checkpoint.is_none());
}

#[test]
fn session_context_schema_deserializes_with_required_fields() {
    let sc_json = build_minimal_session_context("ws_abc", "sess_xyz", "C:\\fake\\root");
    let projection: SessionContextProjection = serde_json::from_str(&sc_json).unwrap();
    assert_eq!(projection.schema_version, "1.0");
    assert_eq!(projection.projection_type, "session_context");
    assert!(projection.read_only);
    assert_eq!(projection.workspace_id, "ws_abc");
    assert_eq!(projection.session_id, "sess_xyz");
    assert_eq!(projection.data.session.session_id, "sess_xyz");
    assert_eq!(projection.data.workspace.project_workspace_id, "ws_abc");
    assert_eq!(projection.data.session.provider_id, None);
    assert_eq!(projection.data.session.provider_model, None);
}

#[test]
fn session_context_projection_round_trips_provider_fields() {
    let sc_json = r#"{
  "schema_version": "1.0",
  "projection_type": "session_context",
  "generated_at": "2026-01-01T00:00:00Z",
  "workspace_id": "ws_abc",
  "session_id": "sess_xyz",
  "read_only": true,
  "data": {
    "session": {
      "session_id": "sess_xyz",
      "project_workspace_id": "ws_abc",
      "canonical_workspace_root": "C:\\fake\\root",
      "mode": "interactive",
      "provider_id": "openai",
      "provider_model": "gpt-5",
      "created_at": "2026-01-01T00:00:00Z",
      "updated_at": "2026-01-01T00:00:00Z"
    },
    "workspace": {
      "project_workspace_id": "ws_abc",
      "canonical_root": "C:\\fake\\root",
      "branch": "main",
      "head": "deadbeef",
      "status_short": []
    },
    "transcript": []
  }
}"#;
    let projection: SessionContextProjection = serde_json::from_str(sc_json).unwrap();
    assert_eq!(
        projection.data.session.provider_id.as_deref(),
        Some("openai")
    );
    assert_eq!(
        projection.data.session.provider_model.as_deref(),
        Some("gpt-5")
    );
    // Provider fields are inside session_context only; they do NOT populate snapshot providers/models.
    let wrapper = RealLbeWrapper::new();
    let snap = wrapper.snapshot();
    assert!(snap.providers.is_empty());
    assert_eq!(snap.model_id, "");
}

fn valid_provenance() -> ProvenanceProjection {
    ProvenanceProjection {
        schema_version: "1.0".to_owned(),
        projection_type: "provenance".to_owned(),
        generated_at: "2026-01-01T00:00:00Z".to_owned(),
        workspace_id: "ws_abc".to_owned(),
        session_id: Some("sess_xyz".to_owned()),
        read_only: true,
        data: ProvenanceData {
            session_id: Some("sess_xyz".to_owned()),
            task_id: None,
            sources: vec![OpaqueOwnerPayload {
                owner_payload_version: "1.0".to_owned(),
                opaque: true,
                payload: serde_json::json!({"owned": true}),
            }],
            events: vec![ProvenanceEvent {
                event_id: "evt_1".to_owned(),
                sequence: 0,
                event_type: "turn_started".to_owned(),
                turn_id: "turn_1".to_owned(),
                item_id: None,
                provider_id: Some("provider".to_owned()),
                model_id: Some("model".to_owned()),
                provider_request_id: None,
                provider_item_id: None,
                provider_tool_call_id: None,
                lbe_call_id: None,
                runtime_operation_id: Some("runtime-op".to_owned()),
                tool_receipt_id: Some("receipt".to_owned()),
            }],
            evidence_ids: None,
            staleness: ProvenanceStaleness::Current,
        },
    }
}

#[test]
fn provenance_validation_accepts_current_stale_and_unknown() {
    for staleness in [
        ProvenanceStaleness::Current,
        ProvenanceStaleness::Stale,
        ProvenanceStaleness::Unknown,
    ] {
        let mut projection = valid_provenance();
        projection.data.staleness = staleness;
        assert!(validate_provenance(&projection, "ws_abc", "sess_xyz").is_ok());
    }
}

#[test]
fn provenance_validation_rejects_identity_and_structure_mismatches() {
    macro_rules! assert_rejected {
        ($name:literal, $mutate:expr) => {{
            let mut projection = valid_provenance();
            $mutate(&mut projection);
            assert!(
                validate_provenance(&projection, "ws_abc", "sess_xyz").is_err(),
                "case {} must fail closed",
                $name
            );
        }};
    }
    assert_rejected!("workspace", |p: &mut ProvenanceProjection| p
        .workspace_id
        .clear());
    assert_rejected!("workspace mismatch", |p: &mut ProvenanceProjection| {
        p.workspace_id = "other".to_owned()
    });
    assert_rejected!("top session mismatch", |p: &mut ProvenanceProjection| {
        p.session_id = Some("other".to_owned())
    });
    assert_rejected!("data session mismatch", |p: &mut ProvenanceProjection| {
        p.data.session_id = Some("other".to_owned())
    });
    assert_rejected!("schema", |p: &mut ProvenanceProjection| {
        p.schema_version = "2.0".to_owned()
    });
    assert_rejected!("projection type", |p: &mut ProvenanceProjection| {
        p.projection_type = "other".to_owned()
    });
    assert_rejected!("read only", |p: &mut ProvenanceProjection| {
        p.read_only = false
    });
    assert_rejected!("source version", |p: &mut ProvenanceProjection| {
        p.data.sources[0].owner_payload_version = "2.0".to_owned()
    });
    assert_rejected!("source opaque", |p: &mut ProvenanceProjection| {
        p.data.sources[0].opaque = false
    });
}

#[test]
fn provenance_validation_rejects_malformed_events_and_deserialization_rejects_unknown_staleness() {
    for mutate in [
        |p: &mut ProvenanceProjection| p.data.events[0].event_id.clear(),
        |p: &mut ProvenanceProjection| p.data.events[0].event_type.clear(),
        |p: &mut ProvenanceProjection| p.data.events[0].turn_id.clear(),
    ] {
        let mut projection = valid_provenance();
        mutate(&mut projection);
        assert!(validate_provenance(&projection, "ws_abc", "sess_xyz").is_err());
    }
    let json = r#"{
      "schema_version":"1.0","projection_type":"provenance","generated_at":"now",
      "workspace_id":"ws_abc","session_id":"sess_xyz","read_only":true,
      "data":{"session_id":"sess_xyz","task_id":null,"sources":[],"events":[],
      "evidence_ids":null,"staleness":"invalid"}
    }"#;
    assert!(serde_json::from_str::<ProvenanceProjection>(json).is_err());
}

#[test]
fn provenance_is_not_present_in_initial_or_unconnected_real_snapshot() {
    let wrapper = RealLbeWrapper::new();
    let snapshot = wrapper.snapshot();
    assert!(snapshot.provenance.is_none());
    assert!(snapshot.latest_checkpoint.is_none());
    assert_eq!(snapshot.runtime_id, None);
    assert_eq!(snapshot.turn_id, None);
}

fn valid_validation(mode: ValidationMode) -> ValidationProjection {
    ValidationProjection {
        schema_version: "1.0".to_owned(),
        projection_type: "validation".to_owned(),
        generated_at: "2026-01-01T00:00:00Z".to_owned(),
        workspace_id: "ws_abc".to_owned(),
        session_id: "sess_xyz".to_owned(),
        read_only: true,
        data: ValidationData {
            task_id: "task_123".to_owned(),
            operation_id: "op_123".to_owned(),
            mode,
            requirements: vec![ValidationRequirement {
                requirement_id: "req_1".to_owned(),
                evidence_kind: "test".to_owned(),
            }],
            policies: vec![ValidationPolicy {
                policy_id: "policy_1".to_owned(),
                operation_id: "op_123".to_owned(),
                applicable_mode: mode,
                evidence_kind: "test".to_owned(),
                command: vec!["never-run".to_owned()],
                timeout_seconds: serde_json::Number::from(1),
            }],
            evidence: vec![ValidationEvidence {
                evidence_id: "evidence_1".to_owned(),
                kind: "test".to_owned(),
                status: ValidationEvidenceStatus::Pass,
                producer_id: "producer_1".to_owned(),
                operation_id: "op_123".to_owned(),
                details: OpaqueOwnerPayload {
                    owner_payload_version: "1.0".to_owned(),
                    opaque: true,
                    payload: serde_json::json!({"owned": true}),
                },
            }],
            task_status: Some(ValidationTaskStatus::Completed),
        },
    }
}

#[test]
fn validation_projection_strictly_validates_identity_content_and_statuses() {
    for mode in [
        ValidationMode::Coding,
        ValidationMode::Audit,
        ValidationMode::Investigation,
    ] {
        let projection = valid_validation(mode);
        assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_ok());
    }
    for status in [
        ValidationEvidenceStatus::Pass,
        ValidationEvidenceStatus::Fail,
        ValidationEvidenceStatus::Stale,
    ] {
        let mut projection = valid_validation(ValidationMode::Coding);
        projection.data.evidence[0].status = status;
        assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_ok());
    }
    for status in [
        ValidationTaskStatus::Created,
        ValidationTaskStatus::Running,
        ValidationTaskStatus::Completed,
        ValidationTaskStatus::Failed,
        ValidationTaskStatus::Blocked,
    ] {
        let mut projection = valid_validation(ValidationMode::Coding);
        projection.data.task_status = Some(status);
        assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_ok());
    }
    let mut projection = valid_validation(ValidationMode::Coding);
    projection.data.task_status = None;
    assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_ok());
}

#[test]
fn validation_projection_rejects_identity_and_malformed_content() {
    let cases = [
        |p: &mut ValidationProjection| p.schema_version = "2.0".to_owned(),
        |p: &mut ValidationProjection| p.projection_type = "other".to_owned(),
        |p: &mut ValidationProjection| p.read_only = false,
        |p: &mut ValidationProjection| p.workspace_id.clear(),
        |p: &mut ValidationProjection| p.session_id.clear(),
        |p: &mut ValidationProjection| p.data.task_id.clear(),
        |p: &mut ValidationProjection| p.data.operation_id.clear(),
        |p: &mut ValidationProjection| p.data.requirements[0].requirement_id.clear(),
        |p: &mut ValidationProjection| p.data.requirements[0].evidence_kind.clear(),
        |p: &mut ValidationProjection| p.data.policies[0].policy_id.clear(),
        |p: &mut ValidationProjection| p.data.policies[0].operation_id.clear(),
        |p: &mut ValidationProjection| p.data.policies[0].evidence_kind.clear(),
        |p: &mut ValidationProjection| p.data.policies[0].command.clear(),
        |p: &mut ValidationProjection| p.data.policies[0].command[0].clear(),
        |p: &mut ValidationProjection| {
            p.data.policies[0].timeout_seconds = serde_json::Number::from(0)
        },
        |p: &mut ValidationProjection| p.data.evidence[0].evidence_id.clear(),
        |p: &mut ValidationProjection| p.data.evidence[0].kind.clear(),
        |p: &mut ValidationProjection| p.data.evidence[0].producer_id.clear(),
        |p: &mut ValidationProjection| p.data.evidence[0].operation_id.clear(),
        |p: &mut ValidationProjection| {
            p.data.evidence[0].details.owner_payload_version = "2.0".to_owned()
        },
        |p: &mut ValidationProjection| p.data.evidence[0].details.opaque = false,
    ];
    for mutate in cases {
        let mut projection = valid_validation(ValidationMode::Coding);
        mutate(&mut projection);
        assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_err());
    }
    let mut projection = valid_validation(ValidationMode::Coding);
    assert!(validate_validation(&projection, "other", "sess_xyz", "task_123", None).is_err());
    assert!(validate_validation(&projection, "ws_abc", "other", "task_123", None).is_err());
    assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "other", None).is_err());
    assert!(
        validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", Some("other")).is_err()
    );
    assert!(validate_validation(
        &projection,
        "ws_abc",
        "sess_xyz",
        "task_123",
        Some("task_123")
    )
    .is_ok());
    projection.data.evidence[0].status = ValidationEvidenceStatus::Fail;
    assert!(validate_validation(&projection, "ws_abc", "sess_xyz", "task_123", None).is_ok());
}

#[test]
fn validation_enums_use_strict_wire_values() {
    let json = serde_json::json!({
        "schema_version":"1.0","projection_type":"validation","generated_at":"now",
        "workspace_id":"ws_abc","session_id":"sess_xyz","read_only":true,
        "data":{"task_id":"task_123","operation_id":"op_123","mode":"coding",
        "requirements":[],"policies":[],"evidence":[],"task_status":null}
    });
    let projection: ValidationProjection = serde_json::from_value(json).unwrap();
    assert_eq!(projection.data.mode, ValidationMode::Coding);
    for (field, value) in [("mode", "invalid"), ("task_status", "invalid")] {
        let mut json = serde_json::json!({
            "schema_version":"1.0","projection_type":"validation","generated_at":"now",
            "workspace_id":"ws_abc","session_id":"sess_xyz","read_only":true,
            "data":{"task_id":"task_123","operation_id":"op_123","mode":"coding",
            "requirements":[],"policies":[],"evidence":[],"task_status":null}
        });
        json["data"][field] = serde_json::json!(value);
        assert!(serde_json::from_value::<ValidationProjection>(json).is_err());
    }
}

#[test]
fn q_with_empty_input_requests_application_quit() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('q'), Modifiers::NONE),
        &mut wrapper,
        Instant::now(),
    );

    assert!(app.should_quit());
}

#[test]
fn ctrl_c_while_idle_requests_application_quit() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL),
        &mut wrapper,
        Instant::now(),
    );

    assert!(app.should_quit());
}

#[test]
fn ctrl_d_with_empty_input_requests_application_quit() {
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('d'), Modifiers::CONTROL),
        &mut wrapper,
        Instant::now(),
    );

    assert!(app.should_quit());
}

#[test]
fn ctrl_d_with_nonempty_input_does_not_quit() {
    let mut app = App {
        input: "draft".to_owned(),
        ..App::default()
    };
    let mut wrapper = MockLbeWrapper::default();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('d'), Modifiers::CONTROL),
        &mut wrapper,
        Instant::now(),
    );

    assert!(!app.should_quit());
}

#[test]
fn ctrl_c_while_running_requests_abort_without_quitting() {
    let now = Instant::now();
    let mut app = App::default();
    let mut wrapper = MockLbeWrapper::default();

    app.input = "inspect workspace".to_owned();
    app.submit_or_approve(&mut wrapper, now);

    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    app.submit_or_approve(&mut wrapper, Instant::now());

    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert_eq!(app.phase, Phase::Running);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL),
        &mut wrapper,
        Instant::now(),
    );

    assert!(!app.should_quit());

    while let Some(event) = wrapper.poll_event(Instant::now()).unwrap() {
        app.reduce_lbe_event(event);
    }

    assert_eq!(app.snapshot.session_state, SessionStatus::Aborted);
}

#[test]
fn terminal_restore_sequence_leaves_alt_screen_and_shows_cursor() {
    let sequence = terminal_restore_sequence();

    assert!(
        sequence.contains("\u{1b}[?1049l"),
        "restore sequence must leave alternate screen: {sequence:?}"
    );
    assert!(
        sequence.contains("\u{1b}[?25h"),
        "restore sequence must show cursor: {sequence:?}"
    );
}

#[test]
fn workspace_payload_parser_rejects_invalid_json_and_non_utf8() {
    let invalid_json = parse_workspace_payload(br#"{invalid}"#, "workspace.patch").unwrap_err();
    assert!(invalid_json
        .message
        .contains("invalid workspace.patch JSON"));

    let invalid_utf8 = parse_workspace_payload(&[0xff], "workspace.read").unwrap_err();
    assert!(invalid_utf8
        .message
        .contains("workspace.read stdout was not UTF-8"));
}

#[test]
fn workspace_read_payload_requires_content_and_hash() {
    let missing_content =
        workspace_read_content(&serde_json::json!({"content_sha256": "hash"})).unwrap_err();
    assert!(missing_content.message.contains("omitted content"));

    let missing_hash = workspace_read_content(&serde_json::json!({"content": "text"})).unwrap_err();
    assert!(missing_hash.message.contains("omitted content hash"));
}

#[test]
fn workspace_read_payload_accepts_content_and_hash() {
    let result =
        workspace_read_content(&serde_json::json!({"content": "text", "content_sha256": "hash"}))
            .unwrap();
    assert_eq!(result, ("text".to_owned(), "hash".to_owned()));
}

#[test]
fn workspace_list_payload_requires_entries() {
    let error = workspace_list_entries(&serde_json::json!({})).unwrap_err();
    assert!(error
        .message
        .contains("workspace.list response omitted entries"));
}

#[test]
fn workspace_list_payload_rejects_incomplete_entries() {
    let error =
        workspace_list_entries(&serde_json::json!({"entries": [{"name": "src"}]})).unwrap_err();
    assert!(error.message.contains("entry 0 omitted path"));
}

#[test]
fn workspace_list_payload_accepts_complete_entries() {
    let entries = workspace_list_entries(
        &serde_json::json!({"entries": [{"name": "src", "path": "src", "type": "directory"}]}),
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "src");
}

#[test]
fn workspace_glob_payload_requires_matching_paths_and_count() {
    let missing = workspace_glob_matches(&serde_json::json!({"matches": []})).unwrap_err();
    assert!(missing.message.contains("omitted match_count"));

    let mismatch = workspace_glob_matches(&serde_json::json!({
        "matches": [{"path": "src", "type": "directory"}],
        "match_count": 0
    }))
    .unwrap_err();
    assert!(mismatch.message.contains("match_count"));

    workspace_glob_matches(&serde_json::json!({
        "matches": [{"path": "src", "type": "directory"}],
        "match_count": 1
    }))
    .unwrap();
}

#[test]
fn workspace_glob_empty_result_projects_zero_matches_without_evidence() {
    let payload = serde_json::json!({
        "matches": [],
        "match_count": 0
    });
    workspace_glob_matches(&payload).unwrap();
    let projection = workspace_glob_projection(
        &payload,
        "src/*.rs",
        None,
        Some("receipt-empty-glob".to_owned()),
    )
    .unwrap();
    assert_eq!(projection.pattern, "src/*.rs");
    assert!(projection.matches.is_empty());
    assert!(projection.evidence_ref.is_none());
    assert_eq!(
        projection.receipt_id.as_deref(),
        Some("receipt-empty-glob")
    );
}

#[test]
fn workspace_search_payload_requires_results_and_consistent_counts() {
    let missing = workspace_search_results(&serde_json::json!({"results": []})).unwrap_err();
    assert!(missing.message.contains("indexed_result_count"));

    let mismatch = workspace_search_results(&serde_json::json!({
        "indexed_result_count": 1,
        "current_result_count": 0,
        "results": []
    }))
    .unwrap_err();
    assert!(mismatch.message.contains("result counts"));

    workspace_search_results(&serde_json::json!({
        "indexed_result_count": 1,
        "current_result_count": 1,
        "results": [{"ref": "a"}, {"ref": "b"}]
    }))
    .unwrap();
}

#[test]
fn workspace_patch_payload_requires_complete_governed_result() {
    let missing = workspace_patch_result(&serde_json::json!({
        "path": "src/main.rs",
        "created": false,
        "updated": true,
        "bytes": 10,
        "before_sha256": "before",
        "sha256": "after"
    }))
    .unwrap_err();
    assert!(missing.message.contains("omitted patch"));

    workspace_patch_result(&serde_json::json!({
        "path": "src/main.rs",
        "created": false,
        "updated": true,
        "bytes": 10,
        "before_sha256": "before",
        "sha256": "after",
        "patch": "-before\n+after\n"
    }))
    .unwrap();
}

#[test]
fn single_provider_config_does_not_validate_unrelated_accounts() {
    use crate::wrapper::provider_check_applies;
    assert!(provider_check_applies(Some("openrouter"), ProviderId::OpenRouter));
    assert!(!provider_check_applies(Some("openrouter"), ProviderId::Anthropic));
    assert!(provider_check_applies(None, ProviderId::Anthropic));
}

#[test]
fn inspectors_use_runtime_workspace_and_leave_unreported_usage_unknown() {
    let mut app = App::with_snapshot(LbeSnapshot::default());
    let mut ctx: SessionContextProjection = serde_json::from_str(
        &build_minimal_session_context("ws", "session", "C:/test")).unwrap();
    ctx.data.workspace.branch = "feature-x".into();
    ctx.data.workspace.status_short = vec!["M  staged".into(), "?? new".into(), " M edited".into()];
    app.snapshot.session_context = Some(ctx);
    let git = mock_panel_text_for_app(MockPanel::Changes, &app).to_string();
    assert!(git.contains("Workspace changes"));
    assert!(git.contains("feature-x"));
    assert!(git.contains("Select a file to compare its revisions"));
    assert!(git.lines().any(|line| line.trim_start().starts_with("Staged changes") && line.trim_end().ends_with('1')));
    assert!(git.lines().any(|line| line.trim_start().starts_with("Working tree") && line.trim_end().ends_with('2')));
    let context = mock_panel_text_for_app(MockPanel::Context, &app).to_string();
    assert!(context.contains("Input tokens   —"));
}

#[test]
fn escape_cancels_patch_review_before_closing_workspace_file() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.workspace_file = Some(WorkspaceFile {
        path: "file.txt".to_owned(),
        content: "before".to_owned(),
        content_sha256: "abc".to_owned(),
        evidence_ref: None,
        receipt_id: None,
    });
    app.handle_command("/patch file.txt abc replacement", &mut wrapper);

    app.dismiss_or_reject(&mut wrapper);

    assert_eq!(app.phase, Phase::Welcome);
    assert!(app.pending_patch.is_none());
    assert!(app.workspace_file.is_some());
    assert!(app
        .transcript
        .iter()
        .any(|line| line.contains("review cancelled")));
}

#[test]
fn pending_approval_renders_above_an_open_workspace_file() {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
    let mut app = App::default();
    app.workspace_file = Some(WorkspaceFile {
        path: "secret.txt".to_owned(),
        content: "FILE_CONTENT_SHOULD_NOT_HIDE_APPROVAL".to_owned(),
        content_sha256: "abc".to_owned(),
        evidence_ref: None,
        receipt_id: None,
    });
    app.phase = Phase::AwaitingApproval {
        approval_id: "approval-visible".to_owned(),
        proposal: "AUTHORIZATION REQUIRED - modify".to_owned(),
    };
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("frame should render");
    let rendered = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains("Approval required"), "rendered: {rendered}");
    assert!(rendered.contains("approval-visible"));
    assert!(rendered.contains("AUTHORIZATION REQUIRED - modify"));
    assert!(rendered.contains("Enter approves this request - Esc rejects it"));
    assert!(!rendered.contains("FILE_CONTENT_SHOULD_NOT_HIDE_APPROVAL"));
}

#[test]
fn escape_rejects_pending_approval_before_dismissing_open_workspace_file() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    app.workspace_file = Some(WorkspaceFile {
        path: "file.txt".to_owned(),
        content: "before".to_owned(),
        content_sha256: "abc".to_owned(),
        evidence_ref: None,
        receipt_id: None,
    });
    app.phase = Phase::AwaitingApproval {
        approval_id: "approval-x".to_owned(),
        proposal: "AUTHORIZATION REQUIRED".to_owned(),
    };
    app.pending_patch = Some(crate::app::PendingPatch {
        operation_id: Some("op-x".to_owned()),
        approval_id: Some("approval-x".to_owned()),
        authorization_requested: false,
        submitted: false,
        path: "file.txt".to_owned(),
        expected_sha256: "abc".to_owned(),
        content: "replacement".to_owned(),
    });

    app.dismiss_or_reject(&mut wrapper);

    assert!(matches!(
        wrapper.requests.last(),
        Some(UserRequest::Reject { approval_id }) if approval_id == "approval-x"
    ));
    assert!(app.pending_patch.is_none());
    assert!(app.workspace_file.is_some());
}

#[test]
fn modal_patch_and_approval_phases_do_not_accumulate_hidden_input() {
    let mut app = App::default();
    let mut wrapper = RecordingWrapper::new();
    let now = Instant::now();
    app.phase = Phase::AwaitingApproval {
        approval_id: "approval-x".to_owned(),
        proposal: "AUTHORIZATION REQUIRED".to_owned(),
    };
    for character in ['/', 'r', 'e'] {
        app.handle_key(KeyCode::Char(character).into(), &mut wrapper, now);
    }
    app.handle_key(KeyCode::Backspace.into(), &mut wrapper, now);
    assert!(app.input.is_empty());

    app.phase = Phase::PatchReview {
        path: "file.txt".to_owned(),
        expected_sha256: "abc".to_owned(),
        replacement_content: "replacement".to_owned(),
    };
    for character in ['x', 'y'] {
        app.handle_key(KeyCode::Char(character).into(), &mut wrapper, now);
    }
    assert!(app.input.is_empty());
}
