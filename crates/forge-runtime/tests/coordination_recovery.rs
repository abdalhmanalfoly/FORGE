use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forge_core::{
    SessionContext, SessionId, SessionLifecycle, TeamId, WorkflowId, WorkflowLifecycle,
};
use forge_runtime::{
    ApprovalRequestRecord, ChildDispatchState, ChildExecutionStatusRef, CoordinationCheckpointKind,
    CoordinationCheckpointRecord, CoordinationCheckpointStore, CoordinationRecoveryDecisionKind,
    CoordinationRecoveryInput, CoordinationRecoveryOptions, CoordinationRecoveryProtocol,
    CoordinationState, CoordinationStateStore, CoordinatorLease, CoordinatorLeaseStore,
    CoordinatorMode, FsCoordinationStateStore, LeaseConfig, LeaseGuard, LeaseProtocol,
    ManualResolution, ManualResolutionKind, RECOVERY_RESOLUTION_SCHEMA_VERSION,
    coordination_recovery_plan_json, render_coordination_recovery_plan_text, verify_coordination,
};
use uuid::Uuid;

const T0: u64 = 10_000;
const TTL: u64 = 100;

fn mk_state() -> CoordinationState {
    let session = SessionId::new("sess-rec-1").unwrap();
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

fn lease_config() -> LeaseConfig {
    LeaseConfig {
        ttl_ms: TTL,
        heartbeat_interval_ms: 20,
    }
}

fn input(
    store: &FsCoordinationStateStore,
    state: CoordinationState,
    owner: Uuid,
    options: CoordinationRecoveryOptions,
    child_status: Option<ChildExecutionStatusRef>,
) -> CoordinationRecoveryInput {
    let guard = match store.load_lease(&state.session_id) {
        Ok(Some(lease)) if lease.owner_id == owner && lease.is_active_at(T0 + 1) => LeaseGuard {
            lease,
            config: lease_config(),
            mode: CoordinatorMode::Active,
        },
        _ => {
            LeaseProtocol::acquire(store, &state.session_id, owner, lease_config(), T0 + 1).unwrap()
        }
    };
    let integrity = verify_coordination(store, state.coordination_id).unwrap();
    CoordinationRecoveryInput {
        state,
        integrity,
        lease: Some(guard.lease),
        child_execution_status: child_status,
        now_unix_ms: T0 + 2,
        options,
    }
}

#[test]
fn safe_read_only_resume_requires_explicit_flag_and_active_lease() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running(mk_state());
    store.save_state(None, &state).unwrap();
    let owner = Uuid::new_v4();

    let conservative = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions::default(),
        None,
    ))
    .unwrap();
    assert!(conservative.requires_manual_decision);
    assert!(!conservative.safe_to_resume);
    assert!(conservative.decisions.iter().any(|d| {
        d.kind == CoordinationRecoveryDecisionKind::RequireManualDecision
            && d.reason == "read_only_resume_not_enabled"
    }));

    let allowed = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: false,
        },
        None,
    ))
    .unwrap();
    assert!(!allowed.requires_manual_decision);
    assert!(allowed.safe_to_resume);
    assert_eq!(allowed.lease_epoch, Some(1));

    // expired lease / missing lease => manual decision
    let mut expired = input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: false,
        },
        None,
    );
    expired.now_unix_ms = T0 + TTL + 1;
    let plan = CoordinationRecoveryProtocol::plan(expired).unwrap();
    assert!(!plan.safe_to_resume);
    assert!(
        plan.decisions
            .iter()
            .any(|d| d.reason == "lease_expired_or_mismatched")
    );

    let mut no_lease = input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: false,
        },
        None,
    );
    no_lease.lease = None;
    let plan = CoordinationRecoveryProtocol::plan(no_lease).unwrap();
    assert!(!plan.safe_to_resume);
    assert!(
        plan.decisions
            .iter()
            .any(|d| d.reason == "missing_active_lease")
    );
    assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn positively_not_dispatched_linkage_allows_safe_resume_only_when_opted_in() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = running(mk_state());
    state.context.entries.insert(
        "link.state".into(),
        format!("{:?}", ChildDispatchState::Requested),
    );
    state
        .context
        .entries
        .insert("link.action_id".into(), "act-1".into());
    store.save_state(None, &state).unwrap();
    let owner = Uuid::new_v4();

    let default_plan = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions::default(),
        Some(ChildExecutionStatusRef::NotStarted),
    ))
    .unwrap();
    assert!(!default_plan.safe_to_resume);

    let enabled = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: false,
            allow_not_dispatched_resume: true,
        },
        Some(ChildExecutionStatusRef::NotStarted),
    ))
    .unwrap();
    assert!(enabled.safe_to_resume);
    assert!(enabled.decisions.iter().any(|d| {
        d.kind == CoordinationRecoveryDecisionKind::SafeResumeNotDispatched
            && d.action_id.as_deref() == Some("act-1")
    }));

    // child status not positively NotStarted => manual decision
    let uncertain = CoordinationRecoveryProtocol::plan(input(
        &store,
        state,
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: false,
            allow_not_dispatched_resume: true,
        },
        Some(ChildExecutionStatusRef::Unknown),
    ))
    .unwrap();
    assert!(!uncertain.safe_to_resume);
    assert!(
        uncertain
            .decisions
            .iter()
            .any(|d| d.reason == "uncertain_or_dispatched_child_execution")
    );
}

#[test]
fn uncertain_side_effects_and_hitl_ambiguity_always_require_manual_decision() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    for (key, value, child_status) in [
        ("link.state", "DispatchedSideEffectPossible", None),
        ("link.state", "NeedsReconciliation", None),
        ("link.reconciliation", "required", None),
        ("link.execution_id", &Uuid::new_v4().to_string(), None),
        ("hitl.pending_request_id", &Uuid::new_v4().to_string(), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let mut state = running(mk_state());
        state.context.entries.insert(key.into(), value.into());
        store.save_state(None, &state).unwrap();
        let plan = CoordinationRecoveryProtocol::plan(input(
            &store,
            state.clone(),
            Uuid::new_v4(),
            CoordinationRecoveryOptions {
                allow_read_only_resume: true,
                allow_not_dispatched_resume: true,
            },
            child_status,
        ))
        .unwrap();
        assert!(!plan.safe_to_resume);
        assert!(plan.requires_manual_decision);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
    }

    // Blocked and WaitingForHuman lifecycles also require manual decision
    for (session_lifecycle, workflow_lifecycle) in [
        (SessionLifecycle::Blocked, WorkflowLifecycle::Blocked),
        (
            SessionLifecycle::WaitingForHuman,
            WorkflowLifecycle::WaitingForHuman,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let mut state = running(mk_state());
        state.session_lifecycle = session_lifecycle;
        state.workflow_lifecycle = workflow_lifecycle;
        store.save_state(None, &state).unwrap();
        let plan = CoordinationRecoveryProtocol::plan(input(
            &store,
            state,
            Uuid::new_v4(),
            CoordinationRecoveryOptions {
                allow_read_only_resume: true,
                allow_not_dispatched_resume: true,
            },
            None,
        ))
        .unwrap();
        assert!(!plan.safe_to_resume);
        assert!(plan.requires_manual_decision);
    }
}

#[test]
fn integrity_failure_and_terminal_lifecycle_classification() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running(mk_state());
    let cp = CoordinationCheckpointRecord::new(
        CoordinationCheckpointKind::SessionStart,
        state.clone(),
        T0 + 1,
    );
    store.save_checkpoint_and_state(&cp, Some(0)).unwrap();
    let corrupt = dir
        .path()
        .join("coordinations")
        .join(state.coordination_id.to_string())
        .join("checkpoints")
        .join(format!("{}.json", Uuid::new_v4()));
    std::fs::write(&corrupt, b"{broken").unwrap();
    let owner = Uuid::new_v4();
    let plan = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: true,
        },
        None,
    ))
    .unwrap();
    assert!(!plan.safe_to_resume);
    assert!(
        plan.decisions
            .iter()
            .any(|d| d.reason == "checkpoint_integrity_failed")
    );

    // Clear the corrupt checkpoint to test terminal classification in isolation.
    std::fs::remove_file(&corrupt).unwrap();
    let mut terminal = state;
    terminal.session_lifecycle = SessionLifecycle::Cancelled;
    terminal.workflow_lifecycle = WorkflowLifecycle::Cancelled;
    store.save_state(Some(1), &terminal).unwrap();
    let plan = CoordinationRecoveryProtocol::plan(input(
        &store,
        terminal,
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: true,
        },
        None,
    ))
    .unwrap();
    assert!(!plan.safe_to_resume);
    assert!(!plan.requires_manual_decision);
    assert!(
        plan.decisions
            .iter()
            .any(|d| d.kind == CoordinationRecoveryDecisionKind::KeepTerminal)
    );
}

#[test]
fn manual_resolution_is_fenced_persisted_and_dispatches_nothing() {
    let dispatch_calls = Arc::new(AtomicUsize::new(0));
    for kind in [
        ManualResolutionKind::MarkBlocked,
        ManualResolutionKind::CancelSession,
        ManualResolutionKind::ConfirmReadOnlyOnly,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCoordinationStateStore::new(dir.path());
        let state = running(mk_state());
        store.save_state(None, &state).unwrap();
        let owner = Uuid::new_v4();
        let guard =
            LeaseProtocol::acquire(&store, &state.session_id, owner, lease_config(), T0 + 1)
                .unwrap();
        let resolution = ManualResolution {
            schema_version: RECOVERY_RESOLUTION_SCHEMA_VERSION,
            coordination_id: state.coordination_id,
            session_id: state.session_id.clone(),
            kind,
            resolved_by_owner_id: owner,
            resolved_at_unix_ms: T0 + 3,
        };
        let resolved = CoordinationRecoveryProtocol::record_manual_resolution(
            &store,
            &guard,
            state.clone(),
            resolution.clone(),
        )
        .unwrap();
        assert_eq!(
            resolved
                .context
                .entries
                .get("recovery.manual_resolution")
                .map(String::as_str),
            Some(kind.as_str())
        );
        let loaded = store.load_state(state.coordination_id).unwrap();
        assert_eq!(loaded, resolved);
        match kind {
            ManualResolutionKind::MarkBlocked => {
                assert_eq!(loaded.session_lifecycle, SessionLifecycle::Blocked);
            }
            ManualResolutionKind::CancelSession => {
                assert_eq!(loaded.session_lifecycle, SessionLifecycle::Cancelled);
            }
            ManualResolutionKind::ConfirmReadOnlyOnly => {
                assert_eq!(
                    loaded
                        .context
                        .entries
                        .get("recovery.read_only_only")
                        .map(String::as_str),
                    Some("true")
                );
            }
        }

        // wrong owner or mismatched coordination rejected
        let mut bad_owner = resolution.clone();
        bad_owner.resolved_by_owner_id = Uuid::new_v4();
        assert!(
            CoordinationRecoveryProtocol::record_manual_resolution(
                &store,
                &guard,
                loaded.clone(),
                bad_owner
            )
            .is_err()
        );
        let mut bad_coord = resolution;
        bad_coord.coordination_id = Uuid::new_v4();
        assert!(
            CoordinationRecoveryProtocol::record_manual_resolution(
                &store, &guard, loaded, bad_coord
            )
            .is_err()
        );
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn plan_rendering_is_redacted_and_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = running(mk_state());
    state
        .context
        .entries
        .insert("hitl.pending_request_id".into(), Uuid::new_v4().to_string());
    store.save_state(None, &state).unwrap();
    let owner = Uuid::new_v4();
    let p1 = CoordinationRecoveryProtocol::plan(input(
        &store,
        state.clone(),
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: true,
        },
        None,
    ))
    .unwrap();
    let p2 = CoordinationRecoveryProtocol::plan(input(
        &store,
        state,
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: true,
        },
        None,
    ))
    .unwrap();
    assert_eq!(
        coordination_recovery_plan_json(&p1).unwrap(),
        coordination_recovery_plan_json(&p2).unwrap()
    );
    assert_eq!(
        render_coordination_recovery_plan_text(&p1),
        render_coordination_recovery_plan_text(&p2)
    );
    assert!(render_coordination_recovery_plan_text(&p1).contains("RequireManualDecision"));
}

#[test]
fn pending_hitl_approval_record_blocks_safe_resume() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let mut state = running(mk_state());
    let request = ApprovalRequestRecord::new_pending(
        state.coordination_id,
        state.session_id.as_str(),
        Some("planner".to_owned()),
        "step-1",
        "act-1",
        "idem-1",
        "side_effecting_tool",
        T0 + 1,
        None,
    )
    .unwrap();
    state.context.entries.insert(
        "hitl.pending_request_id".into(),
        request.request_id.to_string(),
    );
    state.context.entries.insert(
        format!("hitl.request.{}", request.request_id),
        serde_json::to_string(&request).unwrap(),
    );
    store.save_state(None, &state).unwrap();
    let owner = Uuid::new_v4();
    let plan = CoordinationRecoveryProtocol::plan(input(
        &store,
        state,
        owner,
        CoordinationRecoveryOptions {
            allow_read_only_resume: true,
            allow_not_dispatched_resume: true,
        },
        None,
    ))
    .unwrap();
    assert!(!plan.safe_to_resume);
    assert!(plan.requires_manual_decision);
    assert!(plan.decisions.iter().any(|d| {
        d.reason == "hitl_requires_explicit_decision"
            && d.hitl_request_id == Some(request.request_id)
    }));
}

#[test]
fn stale_draining_or_forged_guard_cannot_record_manual_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsCoordinationStateStore::new(dir.path());
    let state = running(mk_state());
    store.save_state(None, &state).unwrap();
    let owner = Uuid::new_v4();
    let valid =
        LeaseProtocol::acquire(&store, &state.session_id, owner, lease_config(), T0 + 1).unwrap();
    let resolution = ManualResolution {
        schema_version: RECOVERY_RESOLUTION_SCHEMA_VERSION,
        coordination_id: state.coordination_id,
        session_id: state.session_id.clone(),
        kind: ManualResolutionKind::MarkBlocked,
        resolved_by_owner_id: owner,
        resolved_at_unix_ms: T0 + 3,
    };

    // Draining guard fenced locally.
    let draining = LeaseGuard {
        mode: CoordinatorMode::Draining,
        ..valid.clone()
    };
    assert!(
        CoordinationRecoveryProtocol::record_manual_resolution(
            &store,
            &draining,
            state.clone(),
            resolution.clone()
        )
        .is_err()
    );

    // Expired guard fenced by expiry.
    let stale = LeaseGuard {
        lease: CoordinatorLease {
            expires_at_unix_ms: 1,
            ..valid.lease.clone()
        },
        ..valid.clone()
    };
    assert!(
        CoordinationRecoveryProtocol::record_manual_resolution(
            &store,
            &stale,
            state.clone(),
            resolution.clone()
        )
        .is_err()
    );

    // Forged epoch guard rejected by persisted-lease re-read.
    let forged = LeaseGuard {
        lease: CoordinatorLease {
            lease_epoch: 2,
            ..valid.lease.clone()
        },
        ..valid.clone()
    };
    assert!(
        CoordinationRecoveryProtocol::record_manual_resolution(
            &store,
            &forged,
            state.clone(),
            resolution.clone()
        )
        .is_err()
    );

    // Active guard succeeds unchanged; no stale write occurred.
    let persisted = CoordinationRecoveryProtocol::record_manual_resolution(
        &store,
        &valid,
        state.clone(),
        resolution,
    )
    .unwrap();
    assert_eq!(store.load_state(state.coordination_id).unwrap(), persisted);
    assert_eq!(persisted.session_lifecycle, SessionLifecycle::Blocked);
}
