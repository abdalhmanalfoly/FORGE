//! Conservative coordination recovery planning and explicit manual resolution
//! (FORGE-050).
//!
//! Planning is read-only and dispatches nothing. It classifies resume safety
//! using durable coordination state, integrity findings, lease status, and
//! optional child execution status. Manual resolution records an explicit
//! operator decision via a fenced `Recovery`/`Blocked`/`Terminal` checkpoint;
//! it never replays or redispatch side-effecting actions.
//!
//! No distributed transaction, exactly-once, or automatic unsafe recovery.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use forge_core::{SessionId, SessionLifecycle, WorkflowLifecycle};

use crate::coordination_linkage::{ChildDispatchState, ChildExecutionStatusRef};
use crate::coordination_replay::CoordinationIntegrityReport;
use crate::coordination_state::{
    CoordinationState, CoordinationStateError, CoordinationStateStoreError, CoordinatorLease,
    CoordinatorLeaseStore, LeaseError,
};
use crate::coordination_store::{CoordinationCheckpointKind, CoordinationCheckpointStore};
use crate::hitl::{APPROVAL_SCHEMA_VERSION, ApprovalRequestRecord, ApprovalRequestStatus};
use crate::lease::{LeaseGuard, LeaseProtocol};

pub const RECOVERY_RESOLUTION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum CoordinationRecoveryError {
    #[error("invalid coordination state: {0}")]
    State(#[from] CoordinationStateError),
    #[error("invalid recovery input: {0}")]
    Invalid(String),
    #[error("coordinator lease error: {0}")]
    Lease(#[from] LeaseError),
    #[error("coordination checkpoint error: {0}")]
    Store(#[from] CoordinationStateStoreError),
}

/// Operator-controlled planning flags. Both default to off (manual decision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CoordinationRecoveryOptions {
    /// Permit planning a read-only resume when integrity and lease are clean.
    pub allow_read_only_resume: bool,
    /// Permit planning resume only when dispatch is positively `Requested` /
    /// `NotStarted` with no execution_id and a clean integrity report.
    pub allow_not_dispatched_resume: bool,
}

/// Inputs for a read-only coordination recovery plan.
#[derive(Debug, Clone)]
pub struct CoordinationRecoveryInput {
    pub state: CoordinationState,
    pub integrity: CoordinationIntegrityReport,
    /// Active lease of the requesting coordinator (required for any resume).
    pub lease: Option<CoordinatorLease>,
    /// Coarse status observed from the V1.4 ExecutionStateStore, when linked.
    pub child_execution_status: Option<ChildExecutionStatusRef>,
    pub now_unix_ms: u64,
    pub options: CoordinationRecoveryOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationRecoveryDecisionKind {
    SafeReadOnlyResume,
    SafeResumeNotDispatched,
    KeepTerminal,
    RequireManualDecision,
}

/// Coarse redacted recovery decision. Never contains tool inputs/outputs or raw errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationRecoveryDecision {
    pub kind: CoordinationRecoveryDecisionKind,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hitl_request_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinationRecoveryPlan {
    pub coordination_id: Uuid,
    pub session_id: SessionId,
    pub lease_epoch: Option<u64>,
    pub safe_to_resume: bool,
    pub requires_manual_decision: bool,
    pub decisions: Vec<CoordinationRecoveryDecision>,
}

/// Explicit operator resolution kinds. None authorizes side-effect redispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualResolutionKind {
    MarkBlocked,
    CancelSession,
    ConfirmReadOnlyOnly,
}

impl ManualResolutionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MarkBlocked => "mark_blocked",
            Self::CancelSession => "cancel_session",
            Self::ConfirmReadOnlyOnly => "confirm_read_only_only",
        }
    }
}

/// Redacted, explicit manual resolution record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualResolution {
    pub schema_version: u32,
    pub coordination_id: Uuid,
    pub session_id: SessionId,
    pub kind: ManualResolutionKind,
    pub resolved_by_owner_id: Uuid,
    pub resolved_at_unix_ms: u64,
}

pub struct CoordinationRecoveryProtocol;

impl CoordinationRecoveryProtocol {
    /// Builds a conservative, read-only recovery plan. Never dispatches,
    /// never mutates state, never fabricates a terminal outcome.
    pub fn plan(
        input: CoordinationRecoveryInput,
    ) -> Result<CoordinationRecoveryPlan, CoordinationRecoveryError> {
        let state = &input.state;
        if state.coordination_id != input.integrity.coordination_id {
            return Err(CoordinationRecoveryError::Invalid(
                "state/integrity coordination id mismatch".into(),
            ));
        }
        if input
            .integrity
            .session_id
            .as_ref()
            .is_some_and(|sid| sid != &state.session_id)
        {
            return Err(CoordinationRecoveryError::Invalid(
                "state/integrity session id mismatch".into(),
            ));
        }

        let mut decisions: Vec<CoordinationRecoveryDecision> = Vec::new();
        let mut push = |kind, reason: &str| {
            decisions.push(CoordinationRecoveryDecision {
                kind,
                reason: reason.to_owned(),
                action_id: state.context.entries.get("link.action_id").cloned(),
                execution_id: state
                    .context
                    .entries
                    .get("link.execution_id")
                    .and_then(|v| Uuid::parse_str(v).ok()),
                hitl_request_id: state
                    .context
                    .entries
                    .get("hitl.pending_request_id")
                    .and_then(|v| Uuid::parse_str(v).ok()),
            });
        };

        let invalid_integrity = input
            .integrity
            .issues
            .iter()
            .map(|i| i.kind.as_str())
            .collect::<Vec<_>>();
        let has_issue = |k: &str| invalid_integrity.contains(&k);
        let state_valid = state.validate().is_ok() && input.integrity.state_valid;

        if !state_valid
            || has_issue("missing_state")
            || has_issue("unreadable_state")
            || has_issue("invalid_state")
        {
            push(
                CoordinationRecoveryDecisionKind::RequireManualDecision,
                "invalid_or_missing_state",
            );
        }
        if has_issue("corrupt_checkpoint")
            || has_issue("foreign_checkpoint")
            || has_issue("non_monotonic_checkpoint")
            || has_issue("missing_latest_checkpoint")
            || input.integrity.invalid_checkpoint_count > 0
        {
            push(
                CoordinationRecoveryDecisionKind::RequireManualDecision,
                "checkpoint_integrity_failed",
            );
        }
        if has_issue("invalid_hitl_ref")
            || has_issue("invalid_hitl_record")
            || has_issue("missing_hitl_request")
            || has_issue("invalid_execution_ref")
            || has_issue("missing_execution_ref")
            || has_issue("unreadable_execution_ref")
            || has_issue("invalid_lease_owner")
            || has_issue("invalid_lease_epoch")
        {
            push(
                CoordinationRecoveryDecisionKind::RequireManualDecision,
                "invalid_or_missing_linkage",
            );
        }

        let lease_active = match &input.lease {
            Some(lease) => {
                let valid = lease.validate().is_ok()
                    && lease.session_id == state.session_id
                    && lease.is_active_at(input.now_unix_ms);
                if !valid {
                    push(
                        CoordinationRecoveryDecisionKind::RequireManualDecision,
                        "lease_expired_or_mismatched",
                    );
                }
                valid
            }
            None => {
                push(
                    CoordinationRecoveryDecisionKind::RequireManualDecision,
                    "missing_active_lease",
                );
                false
            }
        };

        // Terminal states are kept; no resume and no manual decision required.
        if state.session_lifecycle.is_terminal() || state.workflow_lifecycle.is_terminal() {
            push(
                CoordinationRecoveryDecisionKind::KeepTerminal,
                "durable_terminal",
            );
        } else {
            let blocked = state.session_lifecycle == SessionLifecycle::Blocked
                || state.workflow_lifecycle == WorkflowLifecycle::Blocked;
            let waiting = state.session_lifecycle == SessionLifecycle::WaitingForHuman
                || state.workflow_lifecycle == WorkflowLifecycle::WaitingForHuman
                || state
                    .context
                    .entries
                    .contains_key("hitl.pending_request_id");
            let hitl_ambiguous = state.context.entries.values().any(|v| {
                serde_json::from_str::<ApprovalRequestRecord>(v).is_ok_and(|req| {
                    req.schema_version == APPROVAL_SCHEMA_VERSION
                        && (req.status == ApprovalRequestStatus::Pending || req.decision.is_none())
                })
            });
            let side_effect_ambiguous =
                state.context.entries.get("link.state").is_some_and(|v| {
                    v.contains("DispatchedSideEffectPossible") || v.contains("NeedsReconciliation")
                }) || state.context.entries.contains_key("link.reconciliation")
                    || matches!(
                        input.child_execution_status,
                        Some(ChildExecutionStatusRef::Unknown)
                            | Some(ChildExecutionStatusRef::Running)
                            | Some(ChildExecutionStatusRef::Completed)
                            | Some(ChildExecutionStatusRef::Failed)
                            | Some(ChildExecutionStatusRef::Cancelled)
                    )
                    || state.context.entries.contains_key("link.execution_id");

            if blocked {
                push(
                    CoordinationRecoveryDecisionKind::RequireManualDecision,
                    "blocked_session",
                );
            }
            if waiting || hitl_ambiguous {
                push(
                    CoordinationRecoveryDecisionKind::RequireManualDecision,
                    "hitl_requires_explicit_decision",
                );
            }
            if side_effect_ambiguous {
                push(
                    CoordinationRecoveryDecisionKind::RequireManualDecision,
                    "uncertain_or_dispatched_child_execution",
                );
            }

            // Only positively not-dispatched linkage may be classified as safe resume.
            let positively_not_dispatched = state
                .context
                .entries
                .get("link.state")
                .is_some_and(|v| v == &format!("{:?}", ChildDispatchState::Requested))
                && !state.context.entries.contains_key("link.execution_id");

            if !blocked && !waiting && !hitl_ambiguous && !side_effect_ambiguous {
                if positively_not_dispatched {
                    if lease_active && input.options.allow_not_dispatched_resume {
                        push(
                            CoordinationRecoveryDecisionKind::SafeResumeNotDispatched,
                            "positively_not_dispatched",
                        );
                    } else {
                        push(
                            CoordinationRecoveryDecisionKind::RequireManualDecision,
                            "resume_not_authorized",
                        );
                    }
                } else if lease_active && input.options.allow_read_only_resume {
                    push(
                        CoordinationRecoveryDecisionKind::SafeReadOnlyResume,
                        "read_only_resume_enabled",
                    );
                } else {
                    push(
                        CoordinationRecoveryDecisionKind::RequireManualDecision,
                        "read_only_resume_not_enabled",
                    );
                }
            }
        }

        let requires_manual_decision = decisions
            .iter()
            .any(|d| d.kind == CoordinationRecoveryDecisionKind::RequireManualDecision);
        let has_safe_resume = decisions.iter().any(|d| {
            matches!(
                d.kind,
                CoordinationRecoveryDecisionKind::SafeReadOnlyResume
                    | CoordinationRecoveryDecisionKind::SafeResumeNotDispatched
            )
        });
        let safe_to_resume = !requires_manual_decision && has_safe_resume;

        Ok(CoordinationRecoveryPlan {
            coordination_id: state.coordination_id,
            session_id: state.session_id.clone(),
            lease_epoch: input.lease.as_ref().map(|l| l.lease_epoch),
            safe_to_resume,
            requires_manual_decision,
            decisions,
        })
    }

    /// Records an explicit, redacted operator resolution via a fenced recovery
    /// checkpoint. Never dispatches tools/agents or replays side effects.
    pub fn record_manual_resolution<C>(
        store: &C,
        guard: &LeaseGuard,
        mut state: CoordinationState,
        resolution: ManualResolution,
    ) -> Result<CoordinationState, CoordinationRecoveryError>
    where
        C: CoordinationCheckpointStore + CoordinatorLeaseStore,
    {
        if resolution.schema_version != RECOVERY_RESOLUTION_SCHEMA_VERSION {
            return Err(CoordinationRecoveryError::Invalid(
                "unsupported manual resolution version".into(),
            ));
        }
        if resolution.coordination_id != state.coordination_id
            || resolution.session_id != state.session_id
            || resolution.session_id != guard.lease.session_id
        {
            return Err(CoordinationRecoveryError::Invalid(
                "resolution id/session mismatch".into(),
            ));
        }
        if resolution.resolved_by_owner_id.is_nil()
            || resolution.resolved_by_owner_id != guard.lease.owner_id
        {
            return Err(CoordinationRecoveryError::Invalid(
                "resolution owner does not match active lease".into(),
            ));
        }
        state.validate()?;
        state.context.entries.insert(
            "recovery.manual_resolution".into(),
            resolution.kind.as_str().into(),
        );
        state.context.entries.insert(
            "recovery.resolved_by".into(),
            resolution.resolved_by_owner_id.to_string(),
        );
        match resolution.kind {
            ManualResolutionKind::MarkBlocked => {
                if !state.session_lifecycle.is_terminal() {
                    state.session_lifecycle = SessionLifecycle::Blocked;
                }
                if !state.workflow_lifecycle.is_terminal() {
                    state.workflow_lifecycle = WorkflowLifecycle::Blocked;
                }
            }
            ManualResolutionKind::CancelSession => {
                if !state.session_lifecycle.is_terminal() {
                    state.session_lifecycle = SessionLifecycle::Cancelled;
                }
                if !state.workflow_lifecycle.is_terminal() {
                    state.workflow_lifecycle = WorkflowLifecycle::Cancelled;
                }
            }
            ManualResolutionKind::ConfirmReadOnlyOnly => {
                state
                    .context
                    .entries
                    .insert("recovery.read_only_only".into(), "true".into());
            }
        }
        let kind = match resolution.kind {
            ManualResolutionKind::MarkBlocked => CoordinationCheckpointKind::Blocked,
            ManualResolutionKind::CancelSession => CoordinationCheckpointKind::Terminal,
            ManualResolutionKind::ConfirmReadOnlyOnly => CoordinationCheckpointKind::Recovery,
        };
        Ok(LeaseProtocol::fenced_checkpoint(
            store,
            guard,
            state,
            kind,
            resolution.resolved_at_unix_ms,
        )?)
    }
}

/// Deterministic JSON rendering of a redacted recovery plan.
pub fn coordination_recovery_plan_json(
    plan: &CoordinationRecoveryPlan,
) -> Result<String, CoordinationRecoveryError> {
    serde_json::to_string(plan)
        .map_err(|e| CoordinationRecoveryError::Invalid(format!("plan encode failed: {e}")))
}

/// Redacted text summary of a recovery plan.
pub fn render_coordination_recovery_plan_text(plan: &CoordinationRecoveryPlan) -> String {
    let mut out = format!(
        "coordination {} session {} safe_to_resume {} manual_required {}\n",
        plan.coordination_id, plan.session_id, plan.safe_to_resume, plan.requires_manual_decision
    );
    for decision in &plan.decisions {
        out.push_str(&format!(
            "  {:?} {} action={:?} execution={:?} hitl={:?}\n",
            decision.kind,
            decision.reason,
            decision.action_id,
            decision.execution_id,
            decision.hitl_request_id
        ));
    }
    out
}
