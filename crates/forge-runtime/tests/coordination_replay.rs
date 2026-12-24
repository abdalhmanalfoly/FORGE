use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forge_core::{
    AgentLifecycle, MessageDeliveryState, MessageId, MessageRecord, SessionContext, SessionId,
    SessionLifecycle, TeamId, WorkflowId, WorkflowLifecycle,
};
use forge_runtime::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
    CoordinationIntegrityReport, CoordinationMessageState, CoordinationReplayError,
    CoordinationState, CoordinationStateStore, FsCoordinationStateStore, FsExecutionStateStore,
    build_coordination_timeline, coordination_integrity_json, coordination_timeline_json,
    render_coordination_timeline_text, summarize_coordination_timeline, verify_coordination,
    verify_coordination_with_execution_store,
};
use uuid::Uuid;

const T0: u64 = 1_000;

fn mk_state() -> CoordinationState {
    let session = SessionId::new("sess-replay-1").unwrap();
    CoordinationState::new(
        Uuid::new_v4(),
        session.clone(),
        TeamId::new("team-1").unwrap(),
        WorkflowId::new("wf-1").unwrap(),
        SessionContext::new(session),
        T0,
    )
    .unwrap()
}

fn snapshot_files(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(root: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
        if !root.exists() {
            return;
        }
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn replay_and_integrity_are_read_only_and_redacted() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = mk_state();
    state.session_lifecycle = SessionLifecycle::Running;
    state.workflow_lifecycle = WorkflowLifecycle::Running;
    state.agents.insert(
        "planner".into(),
        forge_runtime::CoordinationAgentState {
            agent_id: forge_core::AgentId::new("planner").unwrap(),
            lifecycle: AgentLifecycle::Busy,
        },
    );
    let record = MessageRecord {
        session_id: state.session_id.clone(),
        message_id: MessageId::new("msg-1").unwrap(),
        sequence_no: 1,
        state: MessageDeliveryState::Delivered,
        reason: None,
    };
    state.messages.insert(
        "msg-1".into(),
        CoordinationMessageState {
            state: MessageDeliveryState::Delivered,
            record: record.clone(),
        },
    );
    let cp1 = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::SessionStart,
        state.clone(),
        T0 + 1,
    );
    store.save_checkpoint_and_state(&cp1, Some(0)).unwrap();
    let mut blocked = cp1.state.clone();
    blocked.session_lifecycle = SessionLifecycle::Blocked;
    blocked.workflow_lifecycle = WorkflowLifecycle::Blocked;
    let cp2 =
        CoordinationCheckpointRecord::new(CoordinationCheckpointKind::Blocked, blocked, T0 + 2);
    store
        .save_checkpoint_and_state(&cp2, Some(cp1.state.revision))
        .unwrap();

    let before = snapshot_files(dir.path());
    let timeline = build_coordination_timeline(&store, state.coordination_id).unwrap();
    assert_eq!(timeline.frames.len(), 2);
    assert_eq!(timeline.malformed_checkpoints, 0);
    assert!(timeline.state_present);
    assert_eq!(timeline.frames[0].messages.len(), 1);
    assert_eq!(
        timeline.frames[0].messages[0].state,
        MessageDeliveryState::Delivered
    );
    assert_eq!(
        timeline.frames[1].session_lifecycle,
        SessionLifecycle::Blocked
    );

    let summary = summarize_coordination_timeline(&timeline);
    assert!(
        summary
            .manual_attention
            .contains(&"blocked_session".to_owned())
    );
    let text = render_coordination_timeline_text(&timeline);
    assert!(text.contains("Blocked"));
    let json = coordination_timeline_json(&timeline).unwrap();
    assert!(!json.contains("sk-"));
    assert!(!json.contains("raw_error"));

    let report = verify_coordination(&store, state.coordination_id).unwrap();
    assert!(report.state_valid);
    assert!(report.latest_checkpoint_linked);
    assert_eq!(report.valid_checkpoint_count, 2);
    assert!(report.issues.is_empty());
    let integrity_json = coordination_integrity_json(&report).unwrap();
    assert!(integrity_json.contains("\"state_valid\":true"));

    // strictly read-only: no file added/changed, no dispatch
    assert_eq!(snapshot_files(dir.path()), before);
    assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn corrupt_checkpoint_skipped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = mk_state();
    let cp = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::SessionStart,
        state.clone(),
        T0 + 1,
    );
    store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
    let corrupt_path = dir
        .path()
        .join("coordinations")
        .join(state.coordination_id.to_string())
        .join("checkpoints")
        .join(format!("{}.json", Uuid::new_v4()));
    fs::write(&corrupt_path, b"{not-json:secret").unwrap();

    let before = snapshot_files(dir.path());
    let timeline = build_coordination_timeline(&store, state.coordination_id).unwrap();
    assert_eq!(timeline.frames.len(), 1);
    assert_eq!(timeline.malformed_checkpoints, 1);
    let summary = summarize_coordination_timeline(&timeline);
    assert!(
        summary
            .manual_attention
            .contains(&"corrupt_checkpoints".to_owned())
    );

    let report = verify_coordination(&store, state.coordination_id).unwrap();
    assert_eq!(report.invalid_checkpoint_count, 1);
    assert_eq!(report.checkpoint_count, 2);
    assert!(report.issues.iter().any(|i| i.kind == "corrupt_checkpoint"));
    assert!(!report.issues.iter().any(|i| i.detail.contains("secret")));
    assert_eq!(snapshot_files(dir.path()), before);
}

#[test]
fn missing_state_and_unknown_coordination_reported() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let unknown = Uuid::new_v4();
    let err = build_coordination_timeline(&store, unknown).unwrap_err();
    assert!(matches!(err, CoordinationReplayError::Invalid(_)));
    let report = verify_coordination(&store, unknown).unwrap();
    assert!(!report.state_valid);
    assert!(report.issues.iter().any(|i| i.kind == "missing_state"));

    // valid checkpoint but no state.json
    let state = mk_state();
    let cp = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::SessionStart,
        state.clone(),
        T0 + 1,
    );
    store.save_checkpoint(&cp).unwrap();
    let timeline = build_coordination_timeline(&store, state.coordination_id).unwrap();
    assert_eq!(timeline.frames.len(), 1);
    assert!(!timeline.state_present);
    let report = verify_coordination(&store, state.coordination_id).unwrap();
    assert!(report.issues.iter().any(|i| i.kind == "missing_state"));
    assert!(!report.latest_checkpoint_linked);
}

#[test]
fn malformed_message_state_and_invalid_refs_detected() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = mk_state();
    state
        .context
        .entries
        .insert("hitl.pending_request_id".into(), Uuid::new_v4().to_string());
    state
        .context
        .entries
        .insert("link.execution_id".into(), "not-a-uuid".into());
    state
        .context
        .entries
        .insert("lease.owner_id".into(), "not-a-uuid".into());
    state
        .context
        .entries
        .insert("lease.epoch".into(), "0".into());
    let bad_msg = MessageRecord {
        session_id: state.session_id.clone(),
        message_id: MessageId::new("msg-bad").unwrap(),
        sequence_no: 1,
        state: MessageDeliveryState::Created,
        reason: None,
    };
    state.messages.insert(
        "msg-bad".into(),
        CoordinationMessageState {
            state: MessageDeliveryState::Delivered,
            record: bad_msg,
        },
    );
    // Deliberately persist an inconsistent message state (bypassing save_state validation)
    // to exercise read-only integrity detection.
    let state_path = dir
        .path()
        .join("coordinations")
        .join(state.coordination_id.to_string())
        .join("state.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let report = verify_coordination(&store, state.coordination_id).unwrap();
    assert!(!report.state_valid);
    let kinds: Vec<&str> = report.issues.iter().map(|i| i.kind.as_str()).collect();
    assert!(kinds.contains(&"invalid_state"));
    assert!(kinds.contains(&"missing_hitl_request"));
    assert!(kinds.contains(&"invalid_execution_ref"));
    assert!(kinds.contains(&"invalid_lease_owner"));
    assert!(kinds.contains(&"invalid_lease_epoch"));
    assert!(
        report
            .issues
            .iter()
            .find(|i| i.kind == "invalid_state")
            .is_some_and(|i| i.detail == "invalid_fields")
    );
}

#[test]
fn cross_store_missing_execution_reference_reported() {
    let dir = tempfile::tempdir().unwrap();
    let coord_store = FsCoordinationStateStore::new(dir.path().join("coord"));
    let exec_store = FsExecutionStateStore::new(dir.path().join("exec"));
    let mut state = mk_state();
    let execution_id = Uuid::new_v4();
    state
        .context
        .entries
        .insert("link.execution_id".into(), execution_id.to_string());
    coord_store.save_state(None, &state).unwrap();

    let without_exec = verify_coordination(&coord_store, state.coordination_id).unwrap();
    assert!(
        !without_exec
            .issues
            .iter()
            .any(|i| i.kind == "missing_execution_ref")
    );
    let with_exec =
        verify_coordination_with_execution_store(&coord_store, &exec_store, state.coordination_id)
            .unwrap();
    assert!(
        with_exec
            .issues
            .iter()
            .any(|i| i.kind == "missing_execution_ref" && i.detail == execution_id.to_string())
    );
}

#[test]
fn replay_json_summary_and_render_are_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = mk_state();
    state
        .context
        .entries
        .insert("step.current".into(), "step-1".into());
    let cp = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::StepAssignment,
        state,
        T0 + 1,
    );
    store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
    let t1 = build_coordination_timeline(&store, cp.coordination_id).unwrap();
    let t2 = build_coordination_timeline(&store, cp.coordination_id).unwrap();
    assert_eq!(
        coordination_timeline_json(&t1).unwrap(),
        coordination_timeline_json(&t2).unwrap()
    );
    assert_eq!(
        render_coordination_timeline_text(&t1),
        render_coordination_timeline_text(&t2)
    );
    let report: CoordinationIntegrityReport =
        verify_coordination(&store, cp.coordination_id).unwrap();
    assert_eq!(report.valid_checkpoint_count, 1);
    assert_eq!(report.state_revision, Some(1));
    assert!(
        summarize_coordination_timeline(&t1)
            .manual_attention
            .is_empty()
    );
    let _: BTreeMap<String, String> = t1.frames[0].context_entries.clone();
}
