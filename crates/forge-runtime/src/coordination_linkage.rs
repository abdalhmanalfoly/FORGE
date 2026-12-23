//! Cross-store linkage protocol (FORGE-056).
//!
//! Coordinates references between CoordinationStateStore and ExecutionStateStore
//! without distributed transactions. CoordinationStore is source of truth for
//! coordination/session lifecycle; ExecutionStore is source of truth for tool
//! execution state. Link records contain IDs/status refs only (no tool I/O/secrets).
//!
//! Write order (side-effecting child dispatch):
//! 1. Persist coordination "requested" checkpoint/link record (durable) -> if fails, NO dispatch.
//! 2. Execute via existing engine (ExecutionStore owns execution checkpoints).
//! 3. Persist coordination "linked/terminal/blocked" checkpoint -> if fails, mark NeedsReconciliation
//!    (caller must persist blocked state when possible); NEVER redispatch side effect.
//!
//! No exactly-once or distributed transaction guarantees.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::coordination_state::{
    CoordinationState, CoordinationStateError, CoordinationStateStoreError,
};
use crate::coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointStore,
    FsCoordinationStateStore,
};
use crate::state::ExecutionLifecycle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildDispatchState {
    /// Coordination intent recorded; execution not started.
    Requested,
    /// Execution was invoked; side effect may have happened (ambiguous until linked).
    DispatchedSideEffectPossible,
    /// Execution completed and coordination link recorded.
    LinkedCompleted,
    /// Execution failed/cancelled terminally and coordination link recorded.
    LinkedTerminal,
    /// Linkage ambiguous/partial-write; requires reconciliation. Never redispatch.
    NeedsReconciliation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildExecutionStatusRef {
    NotStarted,
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unknown,
}

impl From<ExecutionLifecycle> for ChildExecutionStatusRef {
    fn from(v: ExecutionLifecycle) -> Self {
        match v {
            ExecutionLifecycle::Pending => Self::Pending,
            ExecutionLifecycle::Running => Self::Running,
            ExecutionLifecycle::Completed => Self::Completed,
            ExecutionLifecycle::Failed => Self::Failed,
            ExecutionLifecycle::Cancelled => Self::Cancelled,
            ExecutionLifecycle::Interrupted => Self::Interrupted,
        }
    }
}

/// Redacted cross-store reference. No tool inputs/outputs/secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildExecutionLinkRecord {
    pub schema_version: u32,
    pub coordination_id: Uuid,
    pub session_id: String,
    pub action_id: String,
    pub idempotency_key: String,
    pub dispatch_state: ChildDispatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<Uuid>,
    pub execution_status: ChildExecutionStatusRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_checkpoint_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_checkpoint_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_reason: Option<String>,
}

pub const LINK_SCHEMA_VERSION: u32 = 1;

impl ChildExecutionLinkRecord {
    pub fn requested(
        coordination_id: Uuid,
        session_id: impl Into<String>,
        action_id: impl Into<String>,
        idempotency_key: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: LINK_SCHEMA_VERSION,
            coordination_id,
            session_id: session_id.into(),
            action_id: action_id.into(),
            idempotency_key: idempotency_key.into(),
            dispatch_state: ChildDispatchState::Requested,
            execution_id: None,
            execution_status: ChildExecutionStatusRef::NotStarted,
            requested_checkpoint_id: None,
            linked_checkpoint_id: None,
            reconciliation_reason: None,
        }
    }

    pub fn validate(&self) -> Result<(), CoordinationStateError> {
        if self.schema_version != LINK_SCHEMA_VERSION {
            return Err(CoordinationStateError::Invalid(format!(
                "unsupported link schema version {}",
                self.schema_version
            )));
        }
        if self.coordination_id.is_nil() {
            return Err(CoordinationStateError::Invalid(
                "coordination_id must not be nil".into(),
            ));
        }
        if self.session_id.trim().is_empty()
            || self.action_id.trim().is_empty()
            || self.idempotency_key.trim().is_empty()
        {
            return Err(CoordinationStateError::Invalid(
                "session_id/action_id/idempotency_key must not be empty".into(),
            ));
        }
        match self.dispatch_state {
            ChildDispatchState::Requested => {
                if self.execution_id.is_some() {
                    return Err(CoordinationStateError::Invalid(
                        "requested link must not have execution_id".into(),
                    ));
                }
            }
            ChildDispatchState::DispatchedSideEffectPossible => {
                if self.execution_id.is_none() {
                    return Err(CoordinationStateError::Invalid(
                        "dispatched link missing execution_id".into(),
                    ));
                }
            }
            ChildDispatchState::LinkedCompleted | ChildDispatchState::LinkedTerminal => {
                if self.execution_id.is_none() {
                    return Err(CoordinationStateError::Invalid(
                        "linked record missing execution_id".into(),
                    ));
                }
                if self.linked_checkpoint_id.is_none() {
                    return Err(CoordinationStateError::Invalid(
                        "linked record missing linked_checkpoint_id".into(),
                    ));
                }
            }
            ChildDispatchState::NeedsReconciliation => {
                if self
                    .reconciliation_reason
                    .as_deref()
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(CoordinationStateError::Invalid(
                        "reconciliation record missing reason".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn can_dispatch(&self) -> bool {
        matches!(self.dispatch_state, ChildDispatchState::Requested) && self.execution_id.is_none()
    }

    pub fn is_side_effect_ambiguous_or_done(&self) -> bool {
        matches!(
            self.dispatch_state,
            ChildDispatchState::DispatchedSideEffectPossible
                | ChildDispatchState::LinkedCompleted
                | ChildDispatchState::LinkedTerminal
                | ChildDispatchState::NeedsReconciliation
        )
    }
}

#[derive(Debug, Error)]
pub enum LinkageError {
    #[error("coordination store error: {0}")]
    Store(#[from] CoordinationStateStoreError),
    #[error("coordination state error: {0}")]
    State(#[from] CoordinationStateError),
    #[error("pre-dispatch checkpoint failed; execution was not started: {0}")]
    PreDispatchCheckpointFailed(String),
    #[error("execution dispatch failed after requested checkpoint: {0}")]
    DispatchFailed(String),
    #[error(
        "post-execution linkage checkpoint failed; reconciliation required (execution may have side effects): {0}"
    )]
    PostLinkCheckpointFailed(String),
    #[error("redispatch blocked: action may already have side effects or is ambiguous")]
    RedispatchBlocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkageOutcome {
    pub record: ChildExecutionLinkRecord,
    pub execution_ran: bool,
    pub needs_reconciliation: bool,
}

/// Deterministic protocol helper. Uses closures for failure injection/tests.
pub struct CrossStoreLinkageProtocol;

impl CrossStoreLinkageProtocol {
    /// Enforces: requested checkpoint -> execute -> linked checkpoint.
    /// Never redispatches when record is ambiguous/done.
    pub fn dispatch_child_execution<S, F, E>(
        store: &S,
        mut coord_state: CoordinationState,
        mut link: ChildExecutionLinkRecord,
        mut run_execution: F,
    ) -> Result<(LinkageOutcome, CoordinationState), LinkageError>
    where
        S: CoordinationCheckpointStore,
        F: FnMut() -> Result<(Uuid, ExecutionLifecycle), E>,
        E: std::fmt::Display,
    {
        link.validate()?;
        if !link.can_dispatch() {
            return Err(LinkageError::RedispatchBlocked);
        }
        if coord_state.coordination_id != link.coordination_id {
            return Err(
                CoordinationStateError::Invalid("coordination/link id mismatch".into()).into(),
            );
        }

        // 1) durable requested checkpoint BEFORE dispatch
        let _ = coord_state
            .context
            .entries
            .insert("link.action_id".into(), link.action_id.clone());
        let _ = coord_state
            .context
            .entries
            .insert("link.state".into(), format!("{:?}", link.dispatch_state));
        let requested_cp = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::ChildLinkage,
            coord_state.clone(),
            FsCoordinationStateStore::now_unix_ms(),
        );
        let expected = Some(coord_state.revision);
        store
            .save_checkpoint_and_state(&requested_cp, expected)
            .map_err(|e| LinkageError::PreDispatchCheckpointFailed(e.to_string()))?;
        coord_state = requested_cp.state.clone();
        link.requested_checkpoint_id = Some(requested_cp.checkpoint_id);

        // 2) execute (may have side effects once invoked)
        let (execution_id, exec_lifecycle) = match run_execution() {
            Ok(v) => v,
            Err(e) => {
                // dispatch failed at/around invocation boundary as reported by caller.
                // We cannot know side effects for sure; mark reconciliation required.
                link.dispatch_state = ChildDispatchState::NeedsReconciliation;
                link.execution_status = ChildExecutionStatusRef::Unknown;
                link.reconciliation_reason = Some("dispatch_error_ambiguous".into());
                let _ = coord_state
                    .context
                    .entries
                    .insert("link.state".into(), format!("{:?}", link.dispatch_state));
                let cp = CoordinationCheckpointRecord::new(
                    CoordinationCheckpointKind::Recovery,
                    coord_state.clone(),
                    FsCoordinationStateStore::now_unix_ms(),
                );
                let expected = Some(coord_state.revision);
                if let Err(store_err) = store.save_checkpoint_and_state(&cp, expected) {
                    return Err(LinkageError::PostLinkCheckpointFailed(format!(
                        "dispatch error '{}' and reconciliation checkpoint failed: {}",
                        e, store_err
                    )));
                }
                let _ = coord_state;
                link.linked_checkpoint_id = Some(cp.checkpoint_id);
                return Err(LinkageError::DispatchFailed(e.to_string()));
            }
        };

        // execution ran/returned; side effects may exist.
        link.execution_id = Some(execution_id);
        link.execution_status = ChildExecutionStatusRef::from(exec_lifecycle);
        link.dispatch_state = ChildDispatchState::DispatchedSideEffectPossible;
        let _ = coord_state
            .context
            .entries
            .insert("link.execution_id".into(), execution_id.to_string());
        let _ = coord_state.context.entries.insert(
            "link.execution_status".into(),
            format!("{:?}", link.execution_status),
        );
        let _ = coord_state
            .context
            .entries
            .insert("link.state".into(), format!("{:?}", link.dispatch_state));

        // 3) durable linkage checkpoint AFTER execution result observed
        let terminal_linked = matches!(
            exec_lifecycle,
            ExecutionLifecycle::Completed
                | ExecutionLifecycle::Failed
                | ExecutionLifecycle::Cancelled
                | ExecutionLifecycle::Interrupted
        );
        if terminal_linked {
            link.dispatch_state = if exec_lifecycle == ExecutionLifecycle::Completed {
                ChildDispatchState::LinkedCompleted
            } else {
                ChildDispatchState::LinkedTerminal
            };
        }
        let _ = coord_state
            .context
            .entries
            .insert("link.state".into(), format!("{:?}", link.dispatch_state));
        let cp = CoordinationCheckpointRecord::new(
            CoordinationCheckpointKind::ChildLinkage,
            coord_state.clone(),
            FsCoordinationStateStore::now_unix_ms(),
        );
        let expected = Some(coord_state.revision);
        if let Err(e) = store.save_checkpoint_and_state(&cp, expected) {
            // execution may have succeeded; do NOT redispatch. mark reconciliation required.
            link.dispatch_state = ChildDispatchState::NeedsReconciliation;
            link.reconciliation_reason = Some("post_link_checkpoint_failed".into());
            let _ = coord_state
                .context
                .entries
                .insert("link.state".into(), format!("{:?}", link.dispatch_state));
            let _ = coord_state
                .context
                .entries
                .insert("link.reconciliation".into(), "required".into());
            let rec_cp = CoordinationCheckpointRecord::new(
                CoordinationCheckpointKind::Recovery,
                coord_state.clone(),
                FsCoordinationStateStore::now_unix_ms(),
            );
            let expected2 = Some(coord_state.revision);
            if store.save_checkpoint_and_state(&rec_cp, expected2).is_ok() {
                link.linked_checkpoint_id = Some(rec_cp.checkpoint_id);
                coord_state = rec_cp.state;
            }
            let _ = coord_state;
            return Err(LinkageError::PostLinkCheckpointFailed(e.to_string()));
        }
        coord_state = cp.state.clone();
        link.linked_checkpoint_id = Some(cp.checkpoint_id);

        Ok((
            LinkageOutcome {
                needs_reconciliation: matches!(
                    link.dispatch_state,
                    ChildDispatchState::NeedsReconciliation
                ),
                execution_ran: true,
                record: link,
            },
            coord_state,
        ))
    }

    /// Inspect linkage against an execution status ref (from ExecutionStore lookup).
    /// Conservative: missing/unknown/ambiguous => NeedsReconciliation.
    pub fn reconcile(
        link: &ChildExecutionLinkRecord,
        execution_found: Option<ChildExecutionStatusRef>,
    ) -> ChildDispatchState {
        // Conservative: never auto-redispatch side effects. Any ambiguity => reconciliation.
        match (link.dispatch_state, link.execution_id, execution_found) {
            (ChildDispatchState::Requested, None, _) => ChildDispatchState::Requested, // no dispatch happened
            (ChildDispatchState::NeedsReconciliation, _, _) => {
                ChildDispatchState::NeedsReconciliation
            }
            // Dispatched but coordination link not durably confirmed => reconciliation/manual.
            (ChildDispatchState::DispatchedSideEffectPossible, Some(_), _) => {
                ChildDispatchState::NeedsReconciliation
            }
            // Linked records are only trusted when execution store confirms matching terminal status.
            (
                ChildDispatchState::LinkedCompleted,
                Some(_),
                Some(ChildExecutionStatusRef::Completed),
            ) => ChildDispatchState::LinkedCompleted,
            (
                ChildDispatchState::LinkedTerminal,
                Some(_),
                Some(
                    ChildExecutionStatusRef::Failed
                    | ChildExecutionStatusRef::Cancelled
                    | ChildExecutionStatusRef::Interrupted,
                ),
            ) => ChildDispatchState::LinkedTerminal,
            // Missing/mismatched/unknown refs => reconciliation.
            _ => ChildDispatchState::NeedsReconciliation,
        }
    }
}
