//! Conservative crash-recovery planning (FORGE-029/030/032).
//!
//! Recovery here is **planning and state bookkeeping only**. It never executes
//! a tool, never reuses tool inputs, and never invents a terminal outcome.
//! An operation with an unknown outcome stays unknown until an operator makes
//! an explicit decision.
//!
//! Safety defaults:
//! * running/side-effecting operations become `Uncertain`, never `Pending`;
//! * `Uncertain` operations require an explicit manual decision;
//! * automatic retry is available only for read-only `Pending`/`Interrupted`
//!   operations and only when explicitly enabled.

use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use crate::state::{
    ExecutionLifecycle, ExecutionState, OperationRunStatus, RecoveryAttempt, StateError,
};

/// Errors from recovery planning/application.
#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error(transparent)]
    InvalidState(#[from] StateError),
    #[error("unknown operation '{0}' in recovery state")]
    UnknownOperation(String),
    #[error("manual decision still required for: {}", .0.join(", "))]
    ManualDecisionRequired(Vec<String>),
    #[error("invalid manual resolution for '{operation}': {from:?} -> {to:?}")]
    InvalidTarget {
        operation: String,
        from: OperationRunStatus,
        to: OperationRunStatus,
    },
}

/// What recovery proposes for one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Durable success is already recorded; no new execution is needed.
    ReuseSucceeded,
    /// Explicitly selected for a later, caller-driven read-only retry.
    RetrySafe,
    /// Never started or blocked; leave it non-executable.
    Skip,
    /// A human/operator must decide the outcome.
    RequireManualDecision,
    /// A durable non-success terminal state is kept as-is.
    KeepTerminal,
}

/// One recovery decision, containing metadata only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryDecision {
    pub operation_id: String,
    pub from: OperationRunStatus,
    pub action: RecoveryAction,
    pub side_effecting: bool,
    /// Coarse reason category; never raw error text or tool data.
    pub reason: String,
}

/// Operator-controlled recovery options. Both default to off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryOptions {
    /// Allow planning a retry for read-only `Pending`/`Interrupted` ops.
    pub allow_retry_read_only: bool,
    /// Reserved for callers that expose an explicit resolution UI. Calling
    /// `resolve_uncertain_manually` itself is the explicit decision.
    pub allow_manual_resolution: bool,
}

/// A read-only plan derived from persisted state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryPlan {
    pub execution_id: Uuid,
    pub decisions: Vec<RecoveryDecision>,
    pub requires_manual_decision: bool,
}

impl RecoveryPlan {
    #[must_use]
    pub fn manual_operation_ids(&self) -> Vec<String> {
        self.decisions
            .iter()
            .filter(|d| d.action == RecoveryAction::RequireManualDecision)
            .map(|d| d.operation_id.clone())
            .collect()
    }

    #[must_use]
    pub fn retryable_operation_ids(&self) -> Vec<String> {
        self.decisions
            .iter()
            .filter(|d| d.action == RecoveryAction::RetrySafe)
            .map(|d| d.operation_id.clone())
            .collect()
    }
}

fn dependencies_succeeded(state: &ExecutionState, operation_id: &str) -> bool {
    state.operation(operation_id).is_some_and(|op| {
        op.depends_on.iter().all(|dep| {
            state
                .operation(dep)
                .is_some_and(|dep_state| dep_state.status == OperationRunStatus::Succeeded)
        })
    })
}

/// Builds a conservative recovery plan from a validated snapshot.
///
/// # Errors
/// [`RecoveryError::InvalidState`] if the snapshot fails structural validation.
pub fn plan_recovery(
    state: &ExecutionState,
    options: &RecoveryOptions,
) -> Result<RecoveryPlan, RecoveryError> {
    state.validate()?;
    let decisions: Vec<RecoveryDecision> = state
        .operations
        .iter()
        .map(|op| {
            let (action, reason) = match op.status {
                OperationRunStatus::Succeeded => {
                    (RecoveryAction::ReuseSucceeded, "durable_success")
                }
                OperationRunStatus::Failed
                | OperationRunStatus::Skipped
                | OperationRunStatus::Cancelled => {
                    (RecoveryAction::KeepTerminal, "durable_terminal")
                }
                OperationRunStatus::Uncertain => {
                    (RecoveryAction::RequireManualDecision, "outcome_uncertain")
                }
                OperationRunStatus::Running => (
                    RecoveryAction::RequireManualDecision,
                    if op.side_effecting {
                        "running_side_effecting"
                    } else {
                        "running_read_only"
                    },
                ),
                OperationRunStatus::Pending | OperationRunStatus::Interrupted => {
                    if !dependencies_succeeded(state, &op.operation_id) {
                        (RecoveryAction::Skip, "dependencies_not_succeeded")
                    } else if op.side_effecting {
                        (RecoveryAction::RequireManualDecision, "side_effecting")
                    } else if options.allow_retry_read_only {
                        (RecoveryAction::RetrySafe, "read_only_retry_enabled")
                    } else {
                        (RecoveryAction::RequireManualDecision, "retry_not_enabled")
                    }
                }
            };
            RecoveryDecision {
                operation_id: op.operation_id.clone(),
                from: op.status,
                action,
                side_effecting: op.side_effecting,
                reason: reason.to_owned(),
            }
        })
        .collect();

    Ok(RecoveryPlan {
        execution_id: state.execution_id,
        requires_manual_decision: decisions
            .iter()
            .any(|d| d.action == RecoveryAction::RequireManualDecision),
        decisions,
    })
}

fn record_attempt(
    state: &mut ExecutionState,
    now_unix_ms: u64,
    policy: &str,
    outcome: &str,
    message: Option<&str>,
) {
    state.recovery_attempts.push(RecoveryAttempt {
        attempt_id: Uuid::new_v4(),
        started_at_unix_ms: now_unix_ms,
        finished_at_unix_ms: Some(now_unix_ms),
        checkpoint_id: None,
        policy: policy.to_owned(),
        outcome: outcome.to_owned(),
        message: message.map(str::to_owned),
    });
}

fn settle_lifecycle(state: &mut ExecutionState, now_unix_ms: u64) -> Result<(), StateError> {
    let unresolved = state.operations.iter().any(|op| {
        matches!(
            op.status,
            OperationRunStatus::Running
                | OperationRunStatus::Uncertain
                | OperationRunStatus::Interrupted
                | OperationRunStatus::Pending
        )
    });
    if unresolved {
        if matches!(
            state.lifecycle,
            ExecutionLifecycle::Running | ExecutionLifecycle::Interrupted
        ) {
            let _ = state.transition_lifecycle(ExecutionLifecycle::Interrupted, now_unix_ms);
            state.error_kind = Some("manual_decision_required".to_owned());
        }
        return Ok(());
    }

    let target = if state
        .operations
        .iter()
        .all(|op| op.status == OperationRunStatus::Succeeded)
    {
        ExecutionLifecycle::Completed
    } else if state
        .operations
        .iter()
        .all(|op| op.status == OperationRunStatus::Cancelled)
    {
        ExecutionLifecycle::Cancelled
    } else {
        ExecutionLifecycle::Failed
    };
    if state.lifecycle.can_transition_to(target) {
        state.transition_lifecycle(target, now_unix_ms)?;
    }
    state.error_kind = None;
    Ok(())
}

/// Applies only safe, non-fabricating parts of a recovery plan.
///
/// This function never executes tools. It may mark a read-only op as `Running`
/// to record that a caller selected it for a later retry; no success is
/// inferred from that selection.
///
/// # Errors
/// [`RecoveryError::InvalidState`] if the resulting state is inconsistent.
pub fn apply_recovery_plan(
    state: &mut ExecutionState,
    plan: &RecoveryPlan,
    now_unix_ms: u64,
) -> Result<(), RecoveryError> {
    if plan.execution_id != state.execution_id {
        return Err(RecoveryError::UnknownOperation(
            plan.execution_id.to_string(),
        ));
    }
    state.validate()?;

    for decision in &plan.decisions {
        match decision.action {
            RecoveryAction::ReuseSucceeded | RecoveryAction::KeepTerminal => {}
            RecoveryAction::Skip => {
                let current = state
                    .operation(&decision.operation_id)
                    .map_or(OperationRunStatus::Uncertain, |op| op.status);
                if current == OperationRunStatus::Pending {
                    let _ = state.transition_operation(
                        &decision.operation_id,
                        OperationRunStatus::Skipped,
                        now_unix_ms,
                    );
                    if let Some(op) = state.operation_mut(&decision.operation_id) {
                        op.message_kind = Some("recovery_skipped".to_owned());
                    }
                }
            }
            RecoveryAction::RetrySafe => {
                let current = state
                    .operation(&decision.operation_id)
                    .map_or(OperationRunStatus::Uncertain, |op| op.status);
                if matches!(
                    current,
                    OperationRunStatus::Pending | OperationRunStatus::Interrupted
                ) && dependencies_succeeded(state, &decision.operation_id)
                {
                    let _ = state.transition_operation(
                        &decision.operation_id,
                        OperationRunStatus::Running,
                        now_unix_ms,
                    );
                    if let Some(op) = state.operation_mut(&decision.operation_id) {
                        op.message_kind = Some("retry_selected".to_owned());
                    }
                }
            }
            RecoveryAction::RequireManualDecision => {
                let current = state
                    .operation(&decision.operation_id)
                    .map_or(OperationRunStatus::Uncertain, |op| op.status);
                if current == OperationRunStatus::Running {
                    let side_effecting = state
                        .operation(&decision.operation_id)
                        .is_none_or(|op| op.side_effecting);
                    let target = if side_effecting {
                        OperationRunStatus::Uncertain
                    } else {
                        OperationRunStatus::Interrupted
                    };
                    let _ = state.transition_operation(&decision.operation_id, target, now_unix_ms);
                    if let Some(op) = state.operation_mut(&decision.operation_id) {
                        op.message_kind = Some("interrupted_by_recovery".to_owned());
                    }
                }
            }
        }
    }

    record_attempt(
        state,
        now_unix_ms,
        "conservative_recovery",
        if plan.requires_manual_decision {
            "manual_decision_required"
        } else {
            "safe_plan_applied"
        },
        None,
    );
    settle_lifecycle(state, now_unix_ms)?;
    state.validate()?;
    Ok(())
}

/// Applies an explicit operator decision for one uncertain operation.
///
/// Calling this function *is* the manual decision; no implicit resolution is
/// ever performed by planning or applying a plan.
///
/// # Errors
/// [`RecoveryError::UnknownOperation`] / [`RecoveryError::InvalidTarget`] when
/// the decision cannot be applied, or [`RecoveryError::InvalidState`] if the
/// resulting state is inconsistent.
pub fn resolve_uncertain_manually(
    state: &mut ExecutionState,
    operation_id: &str,
    target: OperationRunStatus,
    reason_kind: &str,
    now_unix_ms: u64,
) -> Result<(), RecoveryError> {
    state.validate()?;
    let current = state
        .operation(operation_id)
        .ok_or_else(|| RecoveryError::UnknownOperation(operation_id.to_owned()))?
        .status;
    if current != OperationRunStatus::Uncertain
        || !matches!(
            target,
            OperationRunStatus::Succeeded
                | OperationRunStatus::Failed
                | OperationRunStatus::Skipped
                | OperationRunStatus::Cancelled
        )
        || !current.can_transition_to(target)
    {
        return Err(RecoveryError::InvalidTarget {
            operation: operation_id.to_owned(),
            from: current,
            to: target,
        });
    }
    state.transition_operation(operation_id, target, now_unix_ms)?;
    if let Some(op) = state.operation_mut(operation_id) {
        op.message_kind = Some(format!("manual_{}", reason_kind.to_ascii_lowercase()));
    }
    record_attempt(
        state,
        now_unix_ms,
        "manual_resolution",
        "resolved",
        Some(reason_kind),
    );
    settle_lifecycle(state, now_unix_ms)?;
    state.validate()?;
    Ok(())
}

/// Redacted text summary for CLI/operator use.
#[must_use]
pub fn recovery_summary_text(plan: &RecoveryPlan) -> String {
    let mut out = format!("Recovery plan for {}:\n", plan.execution_id);
    for decision in &plan.decisions {
        out.push_str(&format!(
            "  {}: {:?} -> {:?} ({})\n",
            decision.operation_id, decision.from, decision.action, decision.reason
        ));
    }
    if plan.requires_manual_decision {
        out.push_str("  Manual decisions are required before recovery can complete.\n");
    }
    out
}

/// Machine-safe JSON summary. No tool inputs/outputs/raw errors are included.
#[must_use]
pub fn recovery_summary_json(plan: &RecoveryPlan) -> serde_json::Value {
    json!({
        "execution_id": plan.execution_id,
        "requires_manual_decision": plan.requires_manual_decision,
        "decisions": plan.decisions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::OperationState;
    use forge_core::{Operation, Task};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn sample_state() -> ExecutionState {
        let task = Task::new(
            "recovery",
            vec![
                Operation::new("read", json!({"path": "a"})).with_id("r"),
                Operation::new("write", json!({"path": "b"}))
                    .with_id("w")
                    .with_depends_on(["r"]),
            ],
        );
        let mut state = ExecutionState::new(&task, &BTreeMap::new(), 1000);
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        state
    }

    fn set_side_effecting(state: &mut ExecutionState, operation_id: &str, value: bool) {
        if let Some(op) = state.operation_mut(operation_id) {
            op.side_effecting = value;
        }
    }

    fn set_status(state: &mut ExecutionState, operation_id: &str, status: OperationRunStatus) {
        // Tests construct states directly because transitions model history;
        // status assignment here is only fixture setup.
        if let Some(op) = state.operation_mut(operation_id) {
            op.status = status;
        }
    }

    #[test]
    fn default_options_never_plan_automatic_retry() {
        let mut state = sample_state();
        set_side_effecting(&mut state, "r", false);
        let plan = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        assert!(plan.retryable_operation_ids().is_empty());
        // Retry is opt-in; even a read-only Pending op needs an explicit
        // decision before it may be selected again.
        assert!(plan.requires_manual_decision);
    }

    #[test]
    fn read_only_retry_requires_opt_in_and_succeeded_dependencies() {
        let mut state = sample_state();
        set_side_effecting(&mut state, "r", false);
        set_side_effecting(&mut state, "w", false);
        set_status(&mut state, "r", OperationRunStatus::Succeeded);

        let no_retry = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        assert!(no_retry.retryable_operation_ids().is_empty());

        let options = RecoveryOptions {
            allow_retry_read_only: true,
            ..RecoveryOptions::default()
        };
        let plan = plan_recovery(&state, &options).unwrap();
        assert_eq!(plan.retryable_operation_ids(), vec!["w".to_owned()]);
        apply_recovery_plan(&mut state, &plan, 2000).unwrap();
        assert_eq!(
            state.operation("w").unwrap().status,
            OperationRunStatus::Running
        );
        assert_eq!(
            state.operation("w").unwrap().message_kind.as_deref(),
            Some("retry_selected")
        );
    }

    #[test]
    fn running_side_effecting_operation_becomes_uncertain_never_pending() {
        let mut state = sample_state();
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Running);
        let plan = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        assert!(plan.requires_manual_decision);
        apply_recovery_plan(&mut state, &plan, 2000).unwrap();
        assert_eq!(
            state.operation("w").unwrap().status,
            OperationRunStatus::Uncertain
        );
        assert_eq!(state.lifecycle, ExecutionLifecycle::Interrupted);
    }

    #[test]
    fn running_read_only_operation_becomes_interrupted() {
        let mut state = sample_state();
        set_side_effecting(&mut state, "w", false);
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Running);
        let plan = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        apply_recovery_plan(&mut state, &plan, 2000).unwrap();
        assert_eq!(
            state.operation("w").unwrap().status,
            OperationRunStatus::Interrupted
        );
    }

    #[test]
    fn uncertain_operation_is_not_changed_by_plan_application() {
        let mut state = sample_state();
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Uncertain);
        let plan = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        apply_recovery_plan(&mut state, &plan, 2000).unwrap();
        assert_eq!(
            state.operation("w").unwrap().status,
            OperationRunStatus::Uncertain
        );
    }

    #[test]
    fn manual_resolution_is_explicit_and_recorded() {
        let mut state = sample_state();
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Uncertain);
        resolve_uncertain_manually(
            &mut state,
            "w",
            OperationRunStatus::Failed,
            "operator_confirmed_failure",
            2000,
        )
        .unwrap();
        assert_eq!(
            state.operation("w").unwrap().status,
            OperationRunStatus::Failed
        );
        assert_eq!(state.lifecycle, ExecutionLifecycle::Failed);
        assert_eq!(state.recovery_attempts.len(), 1);
        assert_eq!(state.recovery_attempts[0].policy, "manual_resolution");
        assert_eq!(
            state.recovery_attempts[0].message.as_deref(),
            Some("operator_confirmed_failure")
        );
    }

    #[test]
    fn invalid_manual_target_is_rejected() {
        let mut state = sample_state();
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Uncertain);
        let err =
            resolve_uncertain_manually(&mut state, "w", OperationRunStatus::Pending, "bad", 2000)
                .unwrap_err();
        assert!(matches!(err, RecoveryError::InvalidTarget { .. }));
    }

    #[test]
    fn summary_excludes_sensitive_payloads() {
        let mut state = sample_state();
        set_status(&mut state, "r", OperationRunStatus::Succeeded);
        set_status(&mut state, "w", OperationRunStatus::Uncertain);
        if let Some(op) = state.operation_mut("w") {
            op.error_kind = Some("SUPER_SECRET".to_owned());
            op.message_kind = Some("secret".to_owned());
        }
        let plan = plan_recovery(&state, &RecoveryOptions::default()).unwrap();
        let text = recovery_summary_text(&plan);
        let json = recovery_summary_json(&plan).to_string();
        assert!(!text.contains("SUPER_SECRET"), "{text}");
        assert!(!json.contains("SUPER_SECRET"), "{json}");
    }

    #[test]
    fn invalid_state_is_rejected() {
        let mut state = sample_state();
        state.version += 1;
        let err = plan_recovery(&state, &RecoveryOptions::default()).unwrap_err();
        assert!(matches!(err, RecoveryError::InvalidState(_)));
    }

    #[test]
    fn operation_state_defaults_are_conservative() {
        let task = Task::new(
            "x",
            vec![Operation::new("unknown", json!({})).with_id("op")],
        );
        let state = ExecutionState::new(&task, &BTreeMap::new(), 1);
        let op = state.operation("op").unwrap();
        assert!(op.side_effecting);
        assert_eq!(op.status, OperationRunStatus::Pending);
        assert_eq!(op.attempts, 0);
        let _: &OperationState = op;
    }
}
