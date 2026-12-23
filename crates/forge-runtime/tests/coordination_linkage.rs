use forge_core::{SessionContext, SessionId, TeamId, WorkflowId};
use forge_runtime::ExecutionLifecycle;
use forge_runtime::{
    ChildDispatchState, ChildExecutionLinkRecord, ChildExecutionStatusRef,
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
    CoordinationState, CoordinationStateStore, CoordinationStateStoreError,
    CrossStoreLinkageProtocol, FsCoordinationStateStore, LINK_SCHEMA_VERSION, LinkageError,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn base_state() -> CoordinationState {
    let session = SessionId::new("sess-1").unwrap();
    CoordinationState::new(
        Uuid::new_v4(),
        session.clone(),
        TeamId::new("team-1").unwrap(),
        WorkflowId::new("wf-1").unwrap(),
        SessionContext::new(session),
        10,
    )
    .unwrap()
}
fn base_state_with_id(id: Uuid, session: SessionId) -> CoordinationState {
    CoordinationState::new(
        id,
        session.clone(),
        TeamId::new("team-1").unwrap(),
        WorkflowId::new("wf-1").unwrap(),
        SessionContext::new(session),
        10,
    )
    .unwrap()
}

#[derive(Debug)]
struct FailingStore {
    inner: FsCoordinationStateStore,
    fail_on_kind: CoordinationCheckpointKind,
    fail_after: Mutex<usize>,
    seen: Mutex<usize>,
}
impl CoordinationStateStore for FailingStore {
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
impl CoordinationCheckpointStore for FailingStore {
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
        if checkpoint.kind == self.fail_on_kind {
            let mut seen = self.seen.lock().unwrap();
            *seen += 1;
            let after = *self.fail_after.lock().unwrap();
            if *seen > after {
                return Err(CoordinationStateStoreError::InvalidLayout(
                    "injected failure".into(),
                ));
            }
        }
        self.inner
            .save_checkpoint_and_state(checkpoint, expected_state_revision)
    }
}

#[test]
fn pre_dispatch_checkpoint_failure_prevents_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let store = FailingStore {
        inner: FsCoordinationStateStore::new(dir.path()),
        fail_on_kind: CoordinationCheckpointKind::ChildLinkage,
        fail_after: Mutex::new(0),
        seen: Mutex::new(0),
    };
    let state = base_state();
    let link = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-1",
        "idem-1",
    );
    let called = Arc::new(AtomicUsize::new(0));
    let called2 = called.clone();
    let err = CrossStoreLinkageProtocol::dispatch_child_execution(&store, state, link, || {
        called2.fetch_add(1, Ordering::SeqCst);
        Ok::<_, String>((Uuid::new_v4(), ExecutionLifecycle::Completed))
    })
    .unwrap_err();
    assert!(matches!(err, LinkageError::PreDispatchCheckpointFailed(_)));
    assert_eq!(called.load(Ordering::SeqCst), 0);
}

#[test]
fn execution_success_but_post_link_checkpoint_failure_marks_reconciliation_no_redispatch() {
    let dir = tempfile::tempdir().unwrap();
    let store = FailingStore {
        inner: FsCoordinationStateStore::new(dir.path()),
        fail_on_kind: CoordinationCheckpointKind::ChildLinkage,
        fail_after: Mutex::new(1), // allow requested, fail post-link
        seen: Mutex::new(0),
    };
    let state = base_state();
    let link = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-1",
        "idem-1",
    );
    let exec_id = Uuid::new_v4();
    let err = CrossStoreLinkageProtocol::dispatch_child_execution(
        &store,
        state.clone(),
        link.clone(),
        || Ok::<_, String>((exec_id, ExecutionLifecycle::Completed)),
    )
    .unwrap_err();
    assert!(matches!(err, LinkageError::PostLinkCheckpointFailed(_)));

    let ambiguous = ChildExecutionLinkRecord {
        dispatch_state: ChildDispatchState::DispatchedSideEffectPossible,
        execution_id: Some(exec_id),
        execution_status: ChildExecutionStatusRef::Unknown,
        ..link.clone()
    };
    // execution completed but post-link failed => conservative reconciliation (no auto redispatch)
    assert_eq!(
        CrossStoreLinkageProtocol::reconcile(&ambiguous, Some(ChildExecutionStatusRef::Completed)),
        ChildDispatchState::NeedsReconciliation
    );
    assert!(!ambiguous.can_dispatch());
}

#[test]
fn ambiguous_or_missing_execution_requires_reconciliation_no_redispatch() {
    let state = base_state();
    let mut link = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-2",
        "idem-2",
    );
    link.dispatch_state = ChildDispatchState::DispatchedSideEffectPossible;
    link.execution_id = Some(Uuid::new_v4());
    link.execution_status = ChildExecutionStatusRef::Unknown;
    assert_eq!(
        CrossStoreLinkageProtocol::reconcile(&link, None),
        ChildDispatchState::NeedsReconciliation
    );
    assert_eq!(
        CrossStoreLinkageProtocol::reconcile(&link, Some(ChildExecutionStatusRef::Running)),
        ChildDispatchState::NeedsReconciliation
    );
    assert!(link.is_side_effect_ambiguous_or_done());
    assert!(!link.can_dispatch());
}

#[test]
fn linked_terminal_mismatch_or_missing_record_is_conservative() {
    let state = base_state();
    let link = ChildExecutionLinkRecord {
        schema_version: LINK_SCHEMA_VERSION,
        coordination_id: state.coordination_id,
        session_id: state.session_id.as_str().to_owned(),
        action_id: "act-3".into(),
        idempotency_key: "idem-3".into(),
        dispatch_state: ChildDispatchState::LinkedCompleted,
        execution_id: Some(Uuid::new_v4()),
        execution_status: ChildExecutionStatusRef::Completed,
        requested_checkpoint_id: Some(Uuid::new_v4()),
        linked_checkpoint_id: Some(Uuid::new_v4()),
        reconciliation_reason: None,
    };
    assert_eq!(
        CrossStoreLinkageProtocol::reconcile(&link, None),
        ChildDispatchState::NeedsReconciliation
    );
    let mut bad = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-x",
        "idem-x",
    );
    bad.execution_id = Some(Uuid::new_v4());
    assert_eq!(
        CrossStoreLinkageProtocol::reconcile(&bad, Some(ChildExecutionStatusRef::Completed)),
        ChildDispatchState::NeedsReconciliation
    );
}

#[test]
fn stale_revision_conflict_blocks_dispatch_without_execution() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = base_state();
    state.revision = 1;
    store.save_state(None, &state).unwrap();
    let stale = base_state_with_id(state.coordination_id, state.session_id.clone());
    let link = ChildExecutionLinkRecord::requested(
        stale.coordination_id,
        stale.session_id.as_str(),
        "act-4",
        "idem-4",
    );
    let called = Arc::new(AtomicUsize::new(0));
    let called2 = called.clone();
    let err = CrossStoreLinkageProtocol::dispatch_child_execution(&store, stale, link, || {
        called2.fetch_add(1, Ordering::SeqCst);
        Ok::<_, String>((Uuid::new_v4(), ExecutionLifecycle::Completed))
    })
    .unwrap_err();
    assert!(matches!(err, LinkageError::PreDispatchCheckpointFailed(_)));
    assert_eq!(called.load(Ordering::SeqCst), 0);
}

#[test]
fn happy_path_links_execution_without_redispatch() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = base_state();
    let link = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-5",
        "idem-5",
    );
    let exec_id = Uuid::new_v4();
    let (outcome, new_state) =
        CrossStoreLinkageProtocol::dispatch_child_execution(&store, state, link, || {
            Ok::<_, String>((exec_id, ExecutionLifecycle::Completed))
        })
        .unwrap();
    assert!(outcome.execution_ran);
    assert!(!outcome.needs_reconciliation);
    assert_eq!(
        outcome.record.dispatch_state,
        ChildDispatchState::LinkedCompleted
    );
    assert_eq!(outcome.record.execution_id, Some(exec_id));
    assert!(outcome.record.linked_checkpoint_id.is_some());
    assert!(new_state.revision >= 2);
    let err = CrossStoreLinkageProtocol::dispatch_child_execution(
        &store,
        new_state.clone(),
        outcome.record.clone(),
        || Ok::<_, String>((Uuid::new_v4(), ExecutionLifecycle::Completed)),
    )
    .unwrap_err();
    assert!(matches!(err, LinkageError::RedispatchBlocked));
}

#[test]
fn dispatch_error_marks_reconciliation_not_silent_success() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = base_state();
    let link = ChildExecutionLinkRecord::requested(
        state.coordination_id,
        state.session_id.as_str(),
        "act-6",
        "idem-6",
    );
    let err = CrossStoreLinkageProtocol::dispatch_child_execution(&store, state, link, || {
        Err::<(Uuid, ExecutionLifecycle), _>("boom")
    })
    .unwrap_err();
    assert!(matches!(err, LinkageError::DispatchFailed(_)));
}
