//! Single-active-coordinator lease enforcement (FORGE-060).
//!
//! Uses the existing FS coordination store primitives (advisory lock,
//! atomic temp+fsync+rename, revision-checked checkpoints). No distributed
//! consensus/transaction. All mutating coordination writes are fenced by
//! `owner_id + lease_epoch` and lease expiry. Stale takeover requires expiry
//! plus conservative reconciliation; ambiguous side effects become `Blocked`,
//! never auto-dispatched.

use uuid::Uuid;

use forge_core::{SessionId, SessionLifecycle, WorkflowLifecycle};

use crate::coordination_state::{
    CoordinationState, CoordinationStateStoreError, CoordinatorLease, CoordinatorLeaseStore,
    LeaseError, LeaseStatus,
};
use crate::coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseConfig {
    pub ttl_ms: u64,
    pub heartbeat_interval_ms: u64,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            ttl_ms: 30_000,
            heartbeat_interval_ms: 5_000,
        }
    }
}

impl LeaseConfig {
    pub fn validate(&self) -> Result<(), LeaseError> {
        if self.ttl_ms == 0
            || self.heartbeat_interval_ms == 0
            || self.heartbeat_interval_ms > self.ttl_ms
        {
            return Err(LeaseError::Invalid(
                "require 0 < heartbeat_interval_ms <= ttl_ms".into(),
            ));
        }
        Ok(())
    }
}

/// Local coordinator mode. On heartbeat renewal failure the owner drains and
/// stops mutating actions; only read-only inspection remains allowed locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorMode {
    Active,
    Draining,
}

#[derive(Debug, Clone)]
pub struct LeaseGuard {
    pub lease: CoordinatorLease,
    pub config: LeaseConfig,
    pub mode: CoordinatorMode,
}

impl LeaseGuard {
    pub fn can_mutate(&self, now_unix_ms: u64) -> bool {
        self.mode == CoordinatorMode::Active
            && self.lease.status == LeaseStatus::Active
            && self.lease.is_active_at(now_unix_ms)
    }

    pub fn fence(&self, now_unix_ms: u64) -> Result<(), LeaseError> {
        if self.mode != CoordinatorMode::Active {
            return Err(LeaseError::Invalid(
                "coordinator is draining; mutating writes denied".into(),
            ));
        }
        LeaseProtocol::fence_mutation(
            &self.lease,
            self.lease.owner_id,
            self.lease.lease_epoch,
            now_unix_ms,
        )
    }

    pub fn should_renew(&self, now_unix_ms: u64) -> bool {
        now_unix_ms.saturating_sub(self.lease.last_heartbeat_unix_ms)
            >= self.config.heartbeat_interval_ms
    }

    /// Renew heartbeat. Any fencing/expiry/storage error forces local drain.
    pub fn renew_heartbeat<S: CoordinatorLeaseStore>(
        &mut self,
        store: &S,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        let renewed = store.renew_lease(
            &self.lease.session_id,
            self.lease.owner_id,
            self.lease.lease_epoch,
            self.config.ttl_ms,
            now_unix_ms,
        );
        match renewed {
            Ok(lease) => {
                self.lease = lease;
                Ok(())
            }
            Err(e) => {
                self.mode = CoordinatorMode::Draining;
                Err(e)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeoverOutcome {
    pub lease: CoordinatorLease,
    pub state: Option<CoordinationState>,
    pub reconciliation_kind: CoordinationCheckpointKind,
    pub blocked: bool,
    pub cancel_applied: bool,
}

pub struct LeaseProtocol;

impl LeaseProtocol {
    pub fn fence_mutation(
        lease: &CoordinatorLease,
        owner_id: Uuid,
        lease_epoch: u64,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        lease.validate()?;
        if lease.owner_id != owner_id || lease.lease_epoch != lease_epoch {
            return Err(LeaseError::Fenced {
                expected_owner: owner_id,
                expected_epoch: lease_epoch,
                found_owner: Some(lease.owner_id),
                found_epoch: Some(lease.lease_epoch),
            });
        }
        if !lease.is_active_at(now_unix_ms) {
            return Err(LeaseError::LeaseExpired);
        }
        Ok(())
    }

    /// Acquire the initial lease for a session. Fails if an active lease exists.
    pub fn acquire<S: CoordinatorLeaseStore>(
        store: &S,
        session_id: &SessionId,
        owner_id: Uuid,
        config: LeaseConfig,
        now_unix_ms: u64,
    ) -> Result<LeaseGuard, LeaseError> {
        config.validate()?;
        let lease = store.acquire_lease(session_id, owner_id, 1, config.ttl_ms, now_unix_ms)?;
        Ok(LeaseGuard {
            lease,
            config,
            mode: CoordinatorMode::Active,
        })
    }

    /// Fenced checkpoint write: checks local mode and expiry, re-reads the
    /// persisted lease to fence stale/forged ownership, and records lease
    /// metadata in the redacted context before persisting.
    pub fn fenced_checkpoint<S: CoordinationCheckpointStore + CoordinatorLeaseStore>(
        store: &S,
        guard: &LeaseGuard,
        mut state: CoordinationState,
        kind: CoordinationCheckpointKind,
        now_unix_ms: u64,
    ) -> Result<CoordinationState, LeaseError> {
        guard.fence(now_unix_ms)?;
        Self::fence_against_persisted_lease(store, guard, now_unix_ms)?;
        if state.session_id != guard.lease.session_id {
            return Err(LeaseError::Invalid(
                "checkpoint state session_id does not match lease".into(),
            ));
        }
        state
            .context
            .entries
            .insert("lease.owner_id".into(), guard.lease.owner_id.to_string());
        state
            .context
            .entries
            .insert("lease.epoch".into(), guard.lease.lease_epoch.to_string());
        let expected = Some(state.revision);
        let checkpoint_ts = now_unix_ms.max(state.created_at_unix_ms);
        let cp = CoordinationCheckpointRecord::new(kind, state, checkpoint_ts);
        store.save_checkpoint_and_state(&cp, expected)?;
        Ok(cp.state)
    }

    fn fence_against_persisted_lease<S: CoordinatorLeaseStore>(
        store: &S,
        guard: &LeaseGuard,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        match store.load_lease(&guard.lease.session_id)? {
            Some(persisted) => LeaseProtocol::fence_mutation(
                &persisted,
                guard.lease.owner_id,
                guard.lease.lease_epoch,
                now_unix_ms,
            ),
            None => Err(LeaseError::Fenced {
                expected_owner: guard.lease.owner_id,
                expected_epoch: guard.lease.lease_epoch,
                found_owner: None,
                found_epoch: None,
            }),
        }
    }

    /// Persist a cancellation request, fenced by the active lease.
    pub fn request_cancel<S: CoordinationCheckpointStore + CoordinatorLeaseStore>(
        store: &S,
        guard: &LeaseGuard,
        mut state: CoordinationState,
        now_unix_ms: u64,
    ) -> Result<CoordinationState, LeaseError> {
        guard.fence(now_unix_ms)?;
        Self::fence_against_persisted_lease(store, guard, now_unix_ms)?;
        state
            .context
            .entries
            .insert("cancel_requested".into(), "true".into());
        Self::fenced_checkpoint(
            store,
            guard,
            state,
            CoordinationCheckpointKind::Recovery,
            now_unix_ms,
        )
    }

    /// Explicit takeover after lease expiry. Acquires a new lease epoch, loads
    /// the latest durable state/checkpoint, reconciles conservatively (Blocked
    /// when side effects or state durability are ambiguous), and applies a
    /// persisted cancellation request if present.
    pub fn takeover_after_expiry<C, L>(
        checkpoint_store: &C,
        lease_store: &L,
        session_id: &SessionId,
        coordination_id: Uuid,
        new_owner_id: Uuid,
        config: LeaseConfig,
        now_unix_ms: u64,
    ) -> Result<TakeoverOutcome, LeaseError>
    where
        C: CoordinationCheckpointStore + CoordinatorLeaseStore,
        L: CoordinatorLeaseStore,
    {
        config.validate()?;
        let existing = lease_store.load_lease(session_id)?;
        let next_epoch = match &existing {
            Some(cur) => {
                if cur.is_active_at(now_unix_ms) {
                    return Err(LeaseError::LeaseStillActive);
                }
                cur.lease_epoch.saturating_add(1)
            }
            None => 1,
        };
        // Atomic CAS under store lock re-checks expiry/epoch.
        let lease = lease_store.acquire_lease(
            session_id,
            new_owner_id,
            next_epoch,
            config.ttl_ms,
            now_unix_ms,
        )?;
        let guard = LeaseGuard {
            lease: lease.clone(),
            config,
            mode: CoordinatorMode::Active,
        };

        let (state, recovered_from_checkpoint) =
            Self::load_latest_state(checkpoint_store, coordination_id, session_id)?;
        let Some(mut state) = state else {
            return Ok(TakeoverOutcome {
                lease,
                state: None,
                reconciliation_kind: CoordinationCheckpointKind::Recovery,
                blocked: false,
                cancel_applied: false,
            });
        };

        let cancel_requested = state
            .context
            .entries
            .get("cancel_requested")
            .is_some_and(|v| v == "true");
        let blocked = recovered_from_checkpoint || Self::has_ambiguous_side_effect(&state);

        let (kind, cancel_applied) = if cancel_requested
            && !state.session_lifecycle.is_terminal()
            && !state.workflow_lifecycle.is_terminal()
        {
            state.session_lifecycle = SessionLifecycle::Cancelled;
            state.workflow_lifecycle = WorkflowLifecycle::Cancelled;
            (CoordinationCheckpointKind::Terminal, true)
        } else if blocked
            && state.session_lifecycle != SessionLifecycle::Blocked
            && !state.session_lifecycle.is_terminal()
        {
            state.session_lifecycle = SessionLifecycle::Blocked;
            state.workflow_lifecycle = WorkflowLifecycle::Blocked;
            (CoordinationCheckpointKind::Blocked, false)
        } else {
            (CoordinationCheckpointKind::Recovery, false)
        };
        state.context.entries.insert(
            "takeover.reason".into(),
            "lease_expiry_reconciliation".into(),
        );
        let state =
            Self::reconciliation_checkpoint(checkpoint_store, &guard, state, kind, now_unix_ms)?;
        Ok(TakeoverOutcome {
            lease,
            state: Some(state),
            reconciliation_kind: kind,
            blocked,
            cancel_applied,
        })
    }

    /// Reconciliation write for takeover. If primary `state.json` is corrupt
    /// or unreadable, persist only the immutable checkpoint snapshot (never
    /// overwrite uncertain primary state, never dispatch).
    fn reconciliation_checkpoint<S: CoordinationCheckpointStore + CoordinatorLeaseStore>(
        store: &S,
        guard: &LeaseGuard,
        mut state: CoordinationState,
        kind: CoordinationCheckpointKind,
        now_unix_ms: u64,
    ) -> Result<CoordinationState, LeaseError> {
        guard.fence(now_unix_ms)?;
        Self::fence_against_persisted_lease(store, guard, now_unix_ms)?;
        if state.session_id != guard.lease.session_id {
            return Err(LeaseError::Invalid(
                "checkpoint state session_id does not match lease".into(),
            ));
        }
        state
            .context
            .entries
            .insert("lease.owner_id".into(), guard.lease.owner_id.to_string());
        state
            .context
            .entries
            .insert("lease.epoch".into(), guard.lease.lease_epoch.to_string());
        let expected = Some(state.revision);
        let checkpoint_ts = now_unix_ms.max(state.created_at_unix_ms);
        let cp = CoordinationCheckpointRecord::new(kind, state, checkpoint_ts);
        match store.save_checkpoint_and_state(&cp, expected) {
            Ok(()) => Ok(cp.state),
            Err(CoordinationStateStoreError::Decode { .. })
            | Err(CoordinationStateStoreError::InvalidLayout(_)) => {
                store.save_checkpoint(&cp)?;
                Ok(cp.state)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Loads primary `state.json`; on missing/corrupt/invalid primary state,
    /// falls back conservatively to the newest valid immutable checkpoint.
    fn load_latest_state<C: CoordinationCheckpointStore>(
        store: &C,
        coordination_id: Uuid,
        session_id: &SessionId,
    ) -> Result<(Option<CoordinationState>, bool), LeaseError> {
        match store.load_state(coordination_id) {
            Ok(s) if &s.session_id == session_id && s.validate().is_ok() => {
                return Ok((Some(s), false));
            }
            _ => {}
        }
        let mut checkpoints = store.list_checkpoints(coordination_id)?;
        checkpoints.sort_by(|a, b| {
            (b.created_at_unix_ms, b.state.revision).cmp(&(a.created_at_unix_ms, a.state.revision))
        });
        for cp in checkpoints {
            if cp.validate().is_ok() && &cp.state.session_id == session_id {
                return Ok((Some(cp.state), true));
            }
        }
        Ok((None, false))
    }

    fn has_ambiguous_side_effect(state: &CoordinationState) -> bool {
        if state
            .context
            .entries
            .get("hitl.pending_request_id")
            .is_some_and(|v| !v.is_empty())
        {
            return true;
        }
        if state
            .context
            .entries
            .get("link.reconciliation")
            .is_some_and(|v| !v.is_empty())
        {
            return true;
        }
        state.context.entries.get("link.state").is_some_and(|v| {
            v.contains("DispatchedSideEffectPossible") || v.contains("NeedsReconciliation")
        })
    }
}
