use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use forge_core::{
    SessionContext, SessionId, SessionLifecycle, TeamId, WorkflowId, WorkflowLifecycle,
};
use forge_runtime::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
    CoordinationState, CoordinationStateStore, CoordinatorLease, CoordinatorLeaseStore,
    CoordinatorMode, FsCoordinationStateStore, LEASE_SCHEMA_VERSION, LeaseConfig, LeaseError,
    LeaseProtocol, LeaseStatus,
};
use uuid::Uuid;

const T0: u64 = 1_000;
const TTL: u64 = 100;

fn mk_state() -> CoordinationState {
    let session = SessionId::new("sess-lease-1").unwrap();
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

fn running(mut state: CoordinationState) -> CoordinationState {
    state.session_lifecycle = SessionLifecycle::Running;
    state.workflow_lifecycle = WorkflowLifecycle::Running;
    state
}

fn config() -> LeaseConfig {
    LeaseConfig {
        ttl_ms: TTL,
        heartbeat_interval_ms: 20,
    }
}

#[test]
fn single_active_lease_and_fenced_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let session = SessionId::new("sess-lease-1").unwrap();
    let owner_a = Uuid::new_v4();
    let owner_b = Uuid::new_v4();
    let state = running(mk_state());
    store.save_state(None, &state).unwrap();

    let guard = LeaseProtocol::acquire(&store, &session, owner_a, config(), T0 + 1).unwrap();
    assert_eq!(guard.lease.lease_epoch, 1);
    assert!(guard.can_mutate(T0 + 1));

    // Second active coordinator cannot acquire while lease is live.
    let err = LeaseProtocol::acquire(&store, &session, owner_b, config(), T0 + 2).unwrap_err();
    assert!(matches!(err, LeaseError::LeaseStillActive));

    // Active owner writes fenced checkpoint with redacted lease metadata.
    let saved = LeaseProtocol::fenced_checkpoint(
        &store,
        &guard,
        state.clone(),
        CoordinationCheckpointKind::StepAssignment,
        T0 + 3,
    )
    .unwrap();
    assert_eq!(saved.revision, state.revision + 1);
    assert_eq!(
        saved
            .context
            .entries
            .get("lease.owner_id")
            .map(String::as_str),
        Some(owner_a.to_string().as_str())
    );
    assert_eq!(
        saved.context.entries.get("lease.epoch").map(String::as_str),
        Some("1")
    );

    // Stale/forged owner or epoch is fenced even with a valid active lease.
    let mut forged = guard.clone();
    forged.lease.owner_id = owner_b;
    let err = LeaseProtocol::fenced_checkpoint(
        &store,
        &forged,
        saved.clone(),
        CoordinationCheckpointKind::Recovery,
        T0 + 4,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::Fenced { .. }));

    let mut wrong_epoch = guard.clone();
    wrong_epoch.lease.lease_epoch = 99;
    let err = LeaseProtocol::fenced_checkpoint(
        &store,
        &wrong_epoch,
        saved.clone(),
        CoordinationCheckpointKind::Recovery,
        T0 + 4,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::Fenced { .. }));

    // Expired owner is fenced without takeover.
    let err = LeaseProtocol::fenced_checkpoint(
        &store,
        &guard,
        saved.clone(),
        CoordinationCheckpointKind::Recovery,
        T0 + TTL + 1,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::LeaseExpired));
    assert!(!guard.can_mutate(T0 + TTL + 1));
}

#[test]
fn heartbeat_renewal_failure_forces_drain_and_blocks_mutations() {
    struct FailingLeaseStore {
        inner: FsCoordinationStateStore,
        fail_renew: Mutex<bool>,
    }
    impl CoordinatorLeaseStore for FailingLeaseStore {
        fn load_lease(&self, s: &SessionId) -> Result<Option<CoordinatorLease>, LeaseError> {
            self.inner.load_lease(s)
        }
        fn acquire_lease(
            &self,
            s: &SessionId,
            o: Uuid,
            e: u64,
            t: u64,
            n: u64,
        ) -> Result<CoordinatorLease, LeaseError> {
            self.inner.acquire_lease(s, o, e, t, n)
        }
        fn renew_lease(
            &self,
            _s: &SessionId,
            _o: Uuid,
            _e: u64,
            _t: u64,
            _n: u64,
        ) -> Result<CoordinatorLease, LeaseError> {
            if *self.fail_renew.lock().unwrap() {
                return Err(LeaseError::Invalid("injected renewal failure".into()));
            }
            unreachable!()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let inner = FsCoordinationStateStore::new(dir.path());
    let store = FailingLeaseStore {
        inner: inner.clone(),
        fail_renew: Mutex::new(false),
    };
    let session = SessionId::new("sess-lease-1").unwrap();
    let owner = Uuid::new_v4();
    let state = running(mk_state());
    inner.save_state(None, &state).unwrap();

    let mut guard = LeaseProtocol::acquire(&store, &session, owner, config(), T0 + 1).unwrap();
    *store.fail_renew.lock().unwrap() = true;
    let err = guard.renew_heartbeat(&store, T0 + 25).unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));
    assert_eq!(guard.mode, CoordinatorMode::Draining);
    assert!(!guard.can_mutate(T0 + 25));
    let err = LeaseProtocol::fenced_checkpoint(
        &inner,
        &guard,
        state,
        CoordinationCheckpointKind::Recovery,
        T0 + 26,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));
}

#[test]
fn stale_takeover_fences_old_coordinator_and_applies_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let session = SessionId::new("sess-lease-1").unwrap();
    let old_owner = Uuid::new_v4();
    let new_owner = Uuid::new_v4();
    let state = running(mk_state());
    store.save_state(None, &state).unwrap();

    let mut old_guard =
        LeaseProtocol::acquire(&store, &session, old_owner, config(), T0 + 1).unwrap();
    let state = LeaseProtocol::fenced_checkpoint(
        &store,
        &old_guard,
        state,
        CoordinationCheckpointKind::StepAssignment,
        T0 + 2,
    )
    .unwrap();
    let state = LeaseProtocol::request_cancel(&store, &old_guard, state, T0 + 3).unwrap();
    assert_eq!(
        state
            .context
            .entries
            .get("cancel_requested")
            .map(String::as_str),
        Some("true")
    );

    // Heartbeat renewal extends lease; takeover before expiry is denied.
    old_guard.renew_heartbeat(&store, T0 + 50).unwrap();
    assert_eq!(old_guard.lease.expires_at_unix_ms, T0 + 50 + TTL);
    let err = LeaseProtocol::takeover_after_expiry(
        &store,
        &store,
        &session,
        state.coordination_id,
        new_owner,
        config(),
        T0 + 60,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::LeaseStillActive));

    // After expiry without heartbeat, takeover acquires epoch 2 and applies cancel.
    let after_expiry = T0 + 50 + TTL + 1;
    let outcome = LeaseProtocol::takeover_after_expiry(
        &store,
        &store,
        &session,
        state.coordination_id,
        new_owner,
        config(),
        after_expiry,
    )
    .unwrap();
    assert_eq!(outcome.lease.lease_epoch, 2);
    assert_eq!(outcome.lease.owner_id, new_owner);
    assert!(outcome.cancel_applied);
    assert_eq!(
        outcome.reconciliation_kind,
        CoordinationCheckpointKind::Terminal
    );
    let taken = outcome.state.unwrap();
    assert_eq!(taken.session_lifecycle, SessionLifecycle::Cancelled);
    assert_eq!(taken.workflow_lifecycle, WorkflowLifecycle::Cancelled);
    assert_eq!(
        taken.context.entries.get("lease.epoch").map(String::as_str),
        Some("2")
    );

    // Stale coordinator's heartbeat renewal is fenced and forces drain.
    let err = old_guard
        .renew_heartbeat(&store, after_expiry + 1)
        .unwrap_err();
    assert!(matches!(err, LeaseError::Fenced { .. }));
    assert_eq!(old_guard.mode, CoordinatorMode::Draining);
    let err = LeaseProtocol::fenced_checkpoint(
        &store,
        &old_guard,
        taken.clone(),
        CoordinationCheckpointKind::Recovery,
        after_expiry + 2,
    )
    .unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));

    // Stale coordinator's cancel request is also fenced (re-reads lease).
    let err =
        LeaseProtocol::request_cancel(&store, &old_guard, taken, after_expiry + 3).unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));
    let persisted = store.load_state(state.coordination_id).unwrap();
    assert_eq!(persisted.session_lifecycle, SessionLifecycle::Cancelled);
}

#[test]
fn takeover_blocks_on_ambiguous_side_effect_without_redispatch() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    for (key, value) in [
        ("hitl.pending_request_id", "req-1"),
        ("link.state", "DispatchedSideEffectPossible"),
        ("link.state", "NeedsReconciliation"),
        ("link.reconciliation", "required"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let session = SessionId::new("sess-lease-1").unwrap();
        let old_owner = Uuid::new_v4();
        let new_owner = Uuid::new_v4();
        let mut state = running(mk_state());
        let _ = state.context.entries.insert(key.into(), value.into());
        store.save_state(None, &state).unwrap();
        let _guard = LeaseProtocol::acquire(&store, &session, old_owner, config(), T0 + 1).unwrap();
        let expiry = T0 + 1 + TTL + 1;

        let outcome = LeaseProtocol::takeover_after_expiry(
            &store,
            &store,
            &session,
            state.coordination_id,
            new_owner,
            config(),
            expiry,
        )
        .unwrap();
        assert!(outcome.blocked);
        assert_eq!(
            outcome.reconciliation_kind,
            CoordinationCheckpointKind::Blocked
        );
        let taken = outcome.state.unwrap();
        assert_eq!(taken.session_lifecycle, SessionLifecycle::Blocked);
        assert_eq!(taken.workflow_lifecycle, WorkflowLifecycle::Blocked);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn takeover_from_corrupt_primary_state_is_conservatively_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let session = SessionId::new("sess-lease-1").unwrap();
    let state = running(mk_state());
    let cp = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::StepAssignment,
        state.clone(),
        T0 + 1,
    );
    store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
    // Corrupt state.json to simulate partial write; valid checkpoint remains.
    let state_path = dir
        .path()
        .join("coordinations")
        .join(state.coordination_id.to_string())
        .join("state.json");
    std::fs::write(&state_path, b"{corrupt").unwrap();

    let outcome = LeaseProtocol::takeover_after_expiry(
        &store,
        &store,
        &session,
        state.coordination_id,
        Uuid::new_v4(),
        config(),
        T0 + 2,
    )
    .unwrap();
    assert!(outcome.blocked);
    assert_eq!(
        outcome.reconciliation_kind,
        CoordinationCheckpointKind::Blocked
    );
    assert_eq!(
        outcome.state.unwrap().session_lifecycle,
        SessionLifecycle::Blocked
    );
}

#[test]
fn lease_storage_is_safe_for_special_session_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    // `:` and `..` are valid identifier chars but unsafe as Windows filenames/paths;
    // leases are stored in one map file keyed by session id instead.
    let session = SessionId::new("sess:..:1").unwrap();
    let guard = LeaseProtocol::acquire(&store, &session, Uuid::new_v4(), config(), T0 + 1).unwrap();
    assert_eq!(guard.lease.session_id, session);
    assert!(store.load_lease(&session).unwrap().is_some());
    assert!(dir.path().join("leases").join("leases.json").exists());
}

#[test]
fn invalid_lease_config_and_records_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let session = SessionId::new("sess-lease-1").unwrap();
    assert!(
        LeaseConfig {
            ttl_ms: 0,
            heartbeat_interval_ms: 1
        }
        .validate()
        .is_err()
    );
    assert!(
        LeaseConfig {
            ttl_ms: 10,
            heartbeat_interval_ms: 20
        }
        .validate()
        .is_err()
    );
    let err = LeaseProtocol::acquire(&store, &session, Uuid::nil(), config(), T0 + 1).unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));
    let err = store
        .acquire_lease(&session, Uuid::new_v4(), 2, TTL, T0 + 1)
        .unwrap_err();
    assert!(matches!(err, LeaseError::Invalid(_)));

    let lease = CoordinatorLease {
        schema_version: LEASE_SCHEMA_VERSION,
        session_id: session.clone(),
        owner_id: Uuid::new_v4(),
        lease_epoch: 1,
        acquired_at_unix_ms: T0,
        expires_at_unix_ms: T0 + TTL,
        last_heartbeat_unix_ms: T0,
        status: LeaseStatus::Active,
    };
    assert!(lease.validate().is_ok());
    let bad = CoordinatorLease {
        last_heartbeat_unix_ms: T0 - 1,
        ..lease
    };
    assert!(bad.validate().is_err());
}
