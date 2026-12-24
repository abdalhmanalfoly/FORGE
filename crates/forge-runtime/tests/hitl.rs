use forge_core::{SessionContext, SessionId, TeamId, WorkflowId};
use forge_runtime::{
    ApprovalDecisionKind, ApprovalRequestRecord, ApprovalRequestStatus, ChildDispatchState,
    ChildExecutionLinkRecord, ChildExecutionStatusRef, CoordinationCheckpointRecord,
    CoordinationCheckpointStore, CoordinationState, CoordinationStateStore,
    CoordinationStateStoreError, FsCoordinationStateStore, HitlError, HitlProtocol,
    LINK_SCHEMA_VERSION, guard_dispatch_eligibility,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const T0: u64 = 100;

fn mk_state() -> CoordinationState {
    let session = SessionId::new("sess-1").unwrap();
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

fn running_state() -> CoordinationState {
    let mut state = mk_state();
    state.session_lifecycle = forge_core::SessionLifecycle::Running;
    state.workflow_lifecycle = forge_core::WorkflowLifecycle::Running;
    state
}

fn not_dispatched_link(state: &CoordinationState) -> ChildExecutionLinkRecord {
    ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-1",
        "idem-1",
    )
}

fn pending_request(
    state: &CoordinationState,
    link: Option<ChildExecutionLinkRecord>,
) -> ApprovalRequestRecord {
    let action_id = link
        .as_ref()
        .map(|l| l.action_id.clone())
        .unwrap_or_else(|| "act-1".into());
    let idempotency_key = link
        .as_ref()
        .map(|l| l.idempotency_key.clone())
        .unwrap_or_else(|| "idem-1".into());
    ApprovalRequestRecord::new_pending(
        state.coordination_id,
        state.session_id.as_str(),
        Some("agent-1".into()),
        "step-1",
        action_id,
        idempotency_key,
        "policy_requires_approval",
        T0 + 1,
        link,
    )
    .unwrap()
}

fn approve(
    store: &FsCoordinationStateStore,
    state: CoordinationState,
    req: ApprovalRequestRecord,
) -> (ApprovalRequestRecord, CoordinationState) {
    let suspended = HitlProtocol::suspend_for_approval(store, state, req, T0 + 2).unwrap();
    let decided = HitlProtocol::decide(
        store,
        suspended.state.clone(),
        suspended.request.request_id,
        ApprovalDecisionKind::Approved,
        suspended.state.revision,
        T0 + 3,
    )
    .unwrap();
    (decided.request, decided.state)
}

#[test]
fn approval_request_persists_and_suspends() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running_state();
    store.save_state(None, &state).unwrap();
    let req = pending_request(&state, Some(not_dispatched_link(&state)));
    let out = HitlProtocol::suspend_for_approval(&store, state.clone(), req, T0 + 2).unwrap();
    assert_eq!(
        out.state.session_lifecycle,
        forge_core::SessionLifecycle::WaitingForHuman
    );
    assert_eq!(
        out.state.workflow_lifecycle,
        forge_core::WorkflowLifecycle::WaitingForHuman
    );
    let loaded = store.load_state(state.coordination_id).unwrap();
    assert_eq!(
        loaded.session_lifecycle,
        forge_core::SessionLifecycle::WaitingForHuman
    );
    let raw = loaded
        .context
        .entries
        .get(&format!("hitl.request.{}", out.request.request_id))
        .unwrap();
    let persisted: ApprovalRequestRecord = serde_json::from_str(raw).unwrap();
    assert_eq!(persisted.status, ApprovalRequestStatus::Pending);
}

#[test]
fn approve_then_resume_allows_only_when_not_dispatched() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running_state();
    store.save_state(None, &state).unwrap();
    let (req, decided) = approve(
        &store,
        state.clone(),
        pending_request(&state, Some(not_dispatched_link(&state))),
    );
    assert_eq!(req.status, ApprovalRequestStatus::Approved);
    assert_eq!(
        decided.session_lifecycle,
        forge_core::SessionLifecycle::WaitingForHuman
    );
    let rev = decided.revision;
    let resumed =
        HitlProtocol::resume_after_approval(&store, decided, req.request_id, rev, T0 + 4, None)
            .unwrap();
    assert!(resumed.may_dispatch);
    assert_eq!(
        resumed.state.session_lifecycle,
        forge_core::SessionLifecycle::Running
    );
    // repeated resume cannot produce a second authorization
    let rev2 = resumed.state.revision;
    let req_id = req.request_id;
    let err =
        HitlProtocol::resume_after_approval(&store, resumed.state, req_id, rev2, T0 + 5, None)
            .unwrap_err();
    assert!(matches!(err, HitlError::Invalid(_)));
}

#[test]
fn reject_expire_cancel_prevent_execution() {
    for (decision, expected_status) in [
        (
            ApprovalDecisionKind::Rejected,
            forge_core::SessionLifecycle::Failed,
        ),
        (
            ApprovalDecisionKind::Expired,
            forge_core::SessionLifecycle::Failed,
        ),
        (
            ApprovalDecisionKind::Cancelled,
            forge_core::SessionLifecycle::Cancelled,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let state = running_state();
        store.save_state(None, &state).unwrap();
        let req = pending_request(&state, Some(not_dispatched_link(&state)));
        let suspended = HitlProtocol::suspend_for_approval(&store, state, req, T0 + 2).unwrap();
        let decided = HitlProtocol::decide(
            &store,
            suspended.state.clone(),
            suspended.request.request_id,
            decision,
            suspended.state.revision,
            T0 + 3,
        )
        .unwrap();
        assert_eq!(decided.state.session_lifecycle, expected_status);
        let rev = decided.state.revision;
        let err = HitlProtocol::resume_after_approval(
            &store,
            decided.state,
            decided.request.request_id,
            rev,
            T0 + 4,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, HitlError::ResumeNotApproved));
    }
}

#[test]
fn duplicate_and_stale_decisions_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running_state();
    store.save_state(None, &state).unwrap();
    let req = pending_request(&state, Some(not_dispatched_link(&state)));
    let suspended = HitlProtocol::suspend_for_approval(&store, state, req, T0 + 2).unwrap();
    let decided = HitlProtocol::decide(
        &store,
        suspended.state.clone(),
        suspended.request.request_id,
        ApprovalDecisionKind::Approved,
        suspended.state.revision,
        T0 + 3,
    )
    .unwrap();
    let dup = HitlProtocol::decide(
        &store,
        decided.state.clone(),
        decided.request.request_id,
        ApprovalDecisionKind::Rejected,
        decided.state.revision,
        T0 + 4,
    )
    .unwrap_err();
    assert!(matches!(dup, HitlError::AlreadyDecided(_)));
    let stale = HitlProtocol::decide(
        &store,
        decided.state.clone(),
        decided.request.request_id,
        ApprovalDecisionKind::Approved,
        suspended.state.revision,
        T0 + 5,
    )
    .unwrap_err();
    assert!(matches!(stale, HitlError::Conflict));
}

#[test]
fn resume_refuses_completed_uncertain_dispatched_ambiguous_missing_without_redispatch() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let base = mk_state();
    let cases = vec![
        ChildExecutionLinkRecord {
            schema_version: LINK_SCHEMA_VERSION,
            coordination_id: base.coordination_id,
            session_id: base.session_id.as_str().to_owned(),
            action_id: "act-c".into(),
            idempotency_key: "idem-c".into(),
            dispatch_state: ChildDispatchState::LinkedCompleted,
            execution_id: Some(Uuid::new_v4()),
            execution_status: ChildExecutionStatusRef::Completed,
            requested_checkpoint_id: Some(Uuid::new_v4()),
            linked_checkpoint_id: Some(Uuid::new_v4()),
            reconciliation_reason: None,
        },
        ChildExecutionLinkRecord {
            schema_version: LINK_SCHEMA_VERSION,
            coordination_id: base.coordination_id,
            session_id: base.session_id.as_str().to_owned(),
            action_id: "act-u".into(),
            idempotency_key: "idem-u".into(),
            dispatch_state: ChildDispatchState::DispatchedSideEffectPossible,
            execution_id: Some(Uuid::new_v4()),
            execution_status: ChildExecutionStatusRef::Unknown,
            requested_checkpoint_id: Some(Uuid::new_v4()),
            linked_checkpoint_id: None,
            reconciliation_reason: None,
        },
        ChildExecutionLinkRecord {
            schema_version: LINK_SCHEMA_VERSION,
            coordination_id: base.coordination_id,
            session_id: base.session_id.as_str().to_owned(),
            action_id: "act-r".into(),
            idempotency_key: "idem-r".into(),
            dispatch_state: ChildDispatchState::NeedsReconciliation,
            execution_id: Some(Uuid::new_v4()),
            execution_status: ChildExecutionStatusRef::Unknown,
            requested_checkpoint_id: Some(Uuid::new_v4()),
            linked_checkpoint_id: Some(Uuid::new_v4()),
            reconciliation_reason: Some("ambiguous".into()),
        },
    ];

    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    for mut link in cases {
        let state = running_state();
        store.save_state(None, &state).unwrap();
        link.coordination_id = state.coordination_id;
        link.session_id = state.session_id.as_str().to_owned();
        let req = pending_request(&state, Some(link));
        let (approved, decided) = approve(&store, state, req);
        let rev = decided.revision;
        let err = HitlProtocol::resume_after_approval(
            &store,
            decided,
            approved.request_id,
            rev,
            T0 + 4,
            Some(ChildExecutionStatusRef::Completed),
        )
        .unwrap_err();
        assert!(matches!(err, HitlError::UnsafeToDispatch));
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn missing_link_or_missing_execution_record_denied() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    // Missing link evidence is not proof of not-dispatched
    let state = running_state();
    store.save_state(None, &state).unwrap();
    let (req, decided) = approve(&store, state.clone(), pending_request(&state, None));
    let rev = decided.revision;
    let err =
        HitlProtocol::resume_after_approval(&store, decided, req.request_id, rev, T0 + 4, None)
            .unwrap_err();
    assert!(matches!(err, HitlError::UnsafeToDispatch));

    // Dispatched link + missing execution record => reconciliation, never redispatch
    let state2 = running_state();
    store.save_state(None, &state2).unwrap();
    let mut link = not_dispatched_link(&state2);
    link.dispatch_state = ChildDispatchState::DispatchedSideEffectPossible;
    link.execution_id = Some(Uuid::new_v4());
    link.execution_status = ChildExecutionStatusRef::Unknown;
    let (req2, decided2) = approve(&store, state2.clone(), pending_request(&state2, Some(link)));
    let rev2 = decided2.revision;
    let err =
        HitlProtocol::resume_after_approval(&store, decided2, req2.request_id, rev2, T0 + 4, None)
            .unwrap_err();
    assert!(matches!(err, HitlError::UnsafeToDispatch));
}

#[test]
fn suspend_requires_running_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = mk_state(); // Pending
    store.save_state(None, &state).unwrap();
    let req = pending_request(&state, Some(not_dispatched_link(&state)));
    let err = HitlProtocol::suspend_for_approval(&store, state, req, T0 + 2).unwrap_err();
    assert!(matches!(err, HitlError::Invalid(_)));
}

#[test]
fn rejects_free_form_sensitive_reason() {
    let state = mk_state();
    let err = ApprovalRequestRecord::new_pending(
        state.coordination_id,
        state.session_id.as_str(),
        Some("agent-1".into()),
        "step-1",
        "act-1",
        "idem-1",
        "secret token sk-1234 raw output",
        T0 + 1,
        Some(not_dispatched_link(&state)),
    )
    .unwrap_err();
    assert!(matches!(err, HitlError::Invalid(_)));
}

#[test]
fn dispatch_guard_allows_only_positive_not_dispatched() {
    let state = mk_state();
    let link = not_dispatched_link(&state);
    assert!(guard_dispatch_eligibility(Some(&link), None).is_ok());
    assert!(
        guard_dispatch_eligibility(Some(&link), Some(ChildExecutionStatusRef::Completed)).is_err()
    );
    assert!(guard_dispatch_eligibility(None, None).is_err());
    let mut uncertain = link.clone();
    uncertain.execution_status = ChildExecutionStatusRef::Unknown;
    assert!(guard_dispatch_eligibility(Some(&uncertain), None).is_err());
}

#[derive(Debug)]
struct FailingHitlStore {
    inner: FsCoordinationStateStore,
    fail: Mutex<bool>,
}
impl CoordinationStateStore for FailingHitlStore {
    fn save_state(
        &self,
        expected_revision: Option<u64>,
        state: &CoordinationState,
    ) -> Result<(), CoordinationStateStoreError> {
        self.inner.save_state(expected_revision, state)
    }
    fn load_state(
        &self,
        coordination_id: Uuid,
    ) -> Result<CoordinationState, CoordinationStateStoreError> {
        self.inner.load_state(coordination_id)
    }
    fn list_states(&self) -> Result<Vec<CoordinationState>, CoordinationStateStoreError> {
        self.inner.list_states()
    }
}
impl CoordinationCheckpointStore for FailingHitlStore {
    fn save_checkpoint(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
    ) -> Result<(), CoordinationStateStoreError> {
        self.inner.save_checkpoint(checkpoint)
    }
    fn load_checkpoint(
        &self,
        coordination_id: Uuid,
        checkpoint_id: Uuid,
    ) -> Result<CoordinationCheckpointRecord, CoordinationStateStoreError> {
        self.inner.load_checkpoint(coordination_id, checkpoint_id)
    }
    fn list_checkpoints(
        &self,
        coordination_id: Uuid,
    ) -> Result<Vec<CoordinationCheckpointRecord>, CoordinationStateStoreError> {
        self.inner.list_checkpoints(coordination_id)
    }
    fn save_checkpoint_and_state(
        &self,
        checkpoint: &CoordinationCheckpointRecord,
        expected_state_revision: Option<u64>,
    ) -> Result<(), CoordinationStateStoreError> {
        if *self.fail.lock().unwrap() {
            return Err(CoordinationStateStoreError::InvalidLayout(
                "injected".into(),
            ));
        }
        self.inner
            .save_checkpoint_and_state(checkpoint, expected_state_revision)
    }
}

#[test]
fn checkpoint_failure_leaves_conservative_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = FailingHitlStore {
        inner: FsCoordinationStateStore::new(dir.path()),
        fail: Mutex::new(false),
    };
    let state = running_state();
    store.inner.save_state(None, &state).unwrap();
    let req = pending_request(&state, Some(not_dispatched_link(&state)));

    // failure during suspension: state remains Running, no pending request
    *store.fail.lock().unwrap() = true;
    let err =
        HitlProtocol::suspend_for_approval(&store, state.clone(), req.clone(), T0 + 2).unwrap_err();
    assert!(matches!(err, HitlError::Store(_)));
    let loaded = store.inner.load_state(state.coordination_id).unwrap();
    assert_eq!(
        loaded.session_lifecycle,
        forge_core::SessionLifecycle::Running
    );
    assert!(
        !loaded
            .context
            .entries
            .contains_key("hitl.pending_request_id")
    );

    // failure during decision: approval is NOT claimed, state remains WaitingForHuman
    *store.fail.lock().unwrap() = false;
    let suspended = HitlProtocol::suspend_for_approval(&store, state.clone(), req, T0 + 3).unwrap();
    *store.fail.lock().unwrap() = true;
    let err = HitlProtocol::decide(
        &store,
        suspended.state.clone(),
        suspended.request.request_id,
        ApprovalDecisionKind::Approved,
        suspended.state.revision,
        T0 + 4,
    )
    .unwrap_err();
    assert!(matches!(err, HitlError::Store(_)));
    let loaded = store.inner.load_state(state.coordination_id).unwrap();
    assert_eq!(
        loaded.session_lifecycle,
        forge_core::SessionLifecycle::WaitingForHuman
    );
    assert!(!loaded.context.entries.contains_key("hitl.last_decision"));

    // failure during resume: state stays WaitingForHuman, no resume authorization
    *store.fail.lock().unwrap() = false;
    let decided = HitlProtocol::decide(
        &store,
        suspended.state.clone(),
        suspended.request.request_id,
        ApprovalDecisionKind::Approved,
        suspended.state.revision,
        T0 + 5,
    )
    .unwrap();
    *store.fail.lock().unwrap() = true;
    let rev = decided.state.revision;
    let err = HitlProtocol::resume_after_approval(
        &store,
        decided.state,
        decided.request.request_id,
        rev,
        T0 + 6,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, HitlError::Store(_)));
    let loaded = store.inner.load_state(state.coordination_id).unwrap();
    assert_eq!(
        loaded.session_lifecycle,
        forge_core::SessionLifecycle::WaitingForHuman
    );
}

#[test]
fn cross_store_resume_blocks_uncertain_or_completed_execution() {
    use forge_core::{Operation, Task};
    use forge_runtime::state::{ExecutionState, OperationRunStatus};
    use forge_runtime::store::{ExecutionStateStore, FsExecutionStateStore};

    for status in [
        OperationRunStatus::Uncertain,
        OperationRunStatus::Succeeded,
        OperationRunStatus::Running,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let coord_store = FsCoordinationStateStore::new(dir.path().join("coord"));
        let exec_store = FsExecutionStateStore::new(dir.path().join("exec"));
        let state = running_state();
        coord_store.save_state(None, &state).unwrap();

        let mut link = not_dispatched_link(&state);
        link.execution_id = Some(Uuid::new_v4());
        link.dispatch_state = ChildDispatchState::DispatchedSideEffectPossible;
        link.execution_status = ChildExecutionStatusRef::Unknown;
        let task = Task::new(
            "child",
            vec![Operation::new("shell.exec", serde_json::json!({}))],
        );
        let mut exec_state = ExecutionState::new(&task, &Default::default(), T0 + 1);
        exec_state.execution_id = link.execution_id.unwrap();
        exec_state.operations[0].status = status;
        exec_state.lifecycle = forge_runtime::ExecutionLifecycle::Running;
        exec_store.save_state(None, &exec_state).unwrap();

        let (req, decided) = approve(
            &coord_store,
            state.clone(),
            pending_request(&state, Some(link)),
        );
        let rev = decided.revision;
        let err = forge_runtime::resume_with_execution_store(
            &coord_store,
            &exec_store,
            decided,
            req.request_id,
            rev,
            T0 + 4,
        )
        .unwrap_err();
        assert!(matches!(err, HitlError::UnsafeToDispatch));
    }
}

#[test]
fn cross_store_resume_allows_when_link_not_dispatched_and_no_execution_record() {
    use forge_core::{Operation, Task};
    use forge_runtime::store::{ExecutionStateStore, FsExecutionStateStore};

    let dir = tempfile::tempdir().unwrap();
    let coord_store = FsCoordinationStateStore::new(dir.path().join("coord"));
    let exec_store = FsExecutionStateStore::new(dir.path().join("exec"));
    let state = running_state();
    coord_store.save_state(None, &state).unwrap();
    // unrelated execution record must not block a positively-not-dispatched action
    let task = Task::new(
        "other",
        vec![Operation::new("fs.read", serde_json::json!({}))],
    );
    let other = forge_runtime::state::ExecutionState::new(&task, &Default::default(), T0 + 1);
    exec_store.save_state(None, &other).unwrap();

    let (req, decided) = approve(
        &coord_store,
        state.clone(),
        pending_request(&state, Some(not_dispatched_link(&state))),
    );
    let rev = decided.revision;
    let out = forge_runtime::resume_with_execution_store(
        &coord_store,
        &exec_store,
        decided,
        req.request_id,
        rev,
        T0 + 4,
    )
    .unwrap();
    assert!(out.may_dispatch);
}
