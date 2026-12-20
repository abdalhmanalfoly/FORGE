//! Persistent execution state model (FORGE-025).
//!
//! This model is storage-agnostic and intentionally excludes sensitive data:
//! tool inputs, tool outputs, credentials, and raw error text are never stored.
//! Only IDs, tool names, statuses, timing/attempt metadata, dependency
//! structure, and coarse/redacted failure categories belong here.

use std::collections::{BTreeMap, BTreeSet};

use forge_core::{ExecutionMode, Operation, RetryPolicy, Task, TaskStatus};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Schema version for persisted execution state/checkpoint records.
pub const EXECUTION_STATE_VERSION: u32 = 1;

/// Errors from state validation/transition.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StateError {
    #[error("unsupported execution state version {found} (supported {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("invalid execution state: {0}")]
    Invalid(String),
    #[error("invalid operation state transition for '{operation}': {from:?} -> {to:?}")]
    InvalidOperationTransition {
        operation: String,
        from: OperationRunStatus,
        to: OperationRunStatus,
    },
    #[error("invalid execution state transition: {from:?} -> {to:?}")]
    InvalidExecutionTransition {
        from: ExecutionLifecycle,
        to: ExecutionLifecycle,
    },
}

/// Coarse lifecycle for a persisted execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionLifecycle {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl ExecutionLifecycle {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        use ExecutionLifecycle as S;
        matches!(
            (self, next),
            (
                S::Pending,
                S::Running | S::Failed | S::Cancelled | S::Interrupted
            ) | (
                S::Running,
                S::Running | S::Completed | S::Failed | S::Cancelled | S::Interrupted
            ) | (S::Interrupted, S::Running | S::Failed | S::Cancelled)
        )
    }
}

impl From<TaskStatus> for ExecutionLifecycle {
    fn from(value: TaskStatus) -> Self {
        match value {
            TaskStatus::Pending => Self::Pending,
            TaskStatus::Running => Self::Running,
            TaskStatus::Completed => Self::Completed,
            TaskStatus::Failed => Self::Failed,
            TaskStatus::Cancelled => Self::Cancelled,
        }
    }
}

/// Persisted operation outcome state.
///
/// `Running` means the scheduler had started the operation but no durable
/// terminal outcome was recorded. After a crash this is treated as interrupted
/// and must not be blindly re-run unless a safe recovery policy allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationRunStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
    /// Execution was interrupted before a durable terminal outcome was known.
    Interrupted,
    /// Outcome is uncertain (possible side effect). Requires explicit decision.
    Uncertain,
}

impl OperationRunStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Skipped | Self::Cancelled | Self::Uncertain
        )
    }

    #[must_use]
    pub const fn is_resumable_candidate(self) -> bool {
        matches!(self, Self::Pending | Self::Interrupted)
    }

    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        use OperationRunStatus as S;
        matches!(
            (self, next),
            (S::Pending, S::Running | S::Skipped | S::Cancelled)
                | (
                    S::Running,
                    S::Running
                        | S::Succeeded
                        | S::Failed
                        | S::Skipped
                        | S::Cancelled
                        | S::Interrupted
                        | S::Uncertain
                )
                | (
                    S::Interrupted,
                    S::Running | S::Failed | S::Cancelled | S::Uncertain
                )
                | (
                    S::Uncertain,
                    S::Succeeded | S::Failed | S::Skipped | S::Cancelled
                )
        )
    }
}

fn default_true() -> bool {
    true
}

/// Minimal operation identity/graph metadata needed for recovery decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationState {
    pub operation_id: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    pub status: OperationRunStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    /// Coarse/redacted error category. Never raw error text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// Coarse/redacted reason, e.g. dependency skip / interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Tool-declared side-effect capability snapshot at execution time.
    /// Missing/unknown defaults to `true` (conservative: may have side effects).
    #[serde(default = "default_true")]
    pub side_effecting: bool,
}

impl OperationState {
    #[must_use]
    pub fn from_operation(op: &Operation, side_effecting: bool) -> Self {
        Self {
            operation_id: op.id.clone(),
            tool: op.tool.clone(),
            depends_on: op.depends_on.clone(),
            status: OperationRunStatus::Pending,
            attempts: 0,
            timeout_ms: op.timeout_ms,
            retry: op.retry,
            error_kind: None,
            message_kind: None,
            started_at_unix_ms: None,
            finished_at_unix_ms: None,
            duration_ms: None,
            side_effecting,
        }
    }
}

/// Stable task metadata persisted with execution state (no tool inputs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSnapshot {
    pub task_id: Uuid,
    pub name: String,
    pub mode: ExecutionMode,
    pub timeout_ms: u64,
    pub operation_count: usize,
}

impl TaskSnapshot {
    #[must_use]
    pub fn from_task(task: &Task) -> Self {
        Self {
            task_id: task.id,
            name: task.name.clone(),
            mode: task.mode,
            timeout_ms: task.timeout_ms,
            operation_count: task.operations.len(),
        }
    }
}

/// A recovery attempt record (metadata only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryAttempt {
    pub attempt_id: Uuid,
    pub started_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<Uuid>,
    pub policy: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Persistent execution state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionState {
    pub version: u32,
    pub execution_id: Uuid,
    pub task: TaskSnapshot,
    pub lifecycle: ExecutionLifecycle,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_unix_ms: Option<u64>,
    /// Monotonic per-execution counter used for optimistic concurrency.
    #[serde(default)]
    pub revision: u64,
    /// Last checkpoint id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_checkpoint_id: Option<Uuid>,
    /// Operations keyed by operation_id in task order.
    pub operations: Vec<OperationState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_attempts: Vec<RecoveryAttempt>,
    /// Coarse/redacted task-level error category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

impl ExecutionState {
    /// Creates initial state from a validated task. No tool inputs are copied.
    #[must_use]
    pub fn new(
        task: &Task,
        side_effecting_by_tool: &BTreeMap<String, bool>,
        now_unix_ms: u64,
    ) -> Self {
        let operations = task
            .operations
            .iter()
            .map(|op| {
                let side_effecting = side_effecting_by_tool
                    .get(&op.tool)
                    .copied()
                    .unwrap_or(true);
                OperationState::from_operation(op, side_effecting)
            })
            .collect();
        Self {
            version: EXECUTION_STATE_VERSION,
            execution_id: Uuid::new_v4(),
            task: TaskSnapshot::from_task(task),
            lifecycle: ExecutionLifecycle::Pending,
            created_at_unix_ms: now_unix_ms,
            updated_at_unix_ms: now_unix_ms,
            completed_at_unix_ms: None,
            revision: 0,
            latest_checkpoint_id: None,
            operations,
            recovery_attempts: Vec::new(),
            error_kind: None,
        }
    }

    pub fn touch(&mut self, now_unix_ms: u64) {
        self.updated_at_unix_ms = now_unix_ms;
        self.revision = self.revision.saturating_add(1);
    }

    pub fn op_index(&self, operation_id: &str) -> Option<usize> {
        self.operations
            .iter()
            .position(|op| op.operation_id == operation_id)
    }

    pub fn operation(&self, operation_id: &str) -> Option<&OperationState> {
        self.operations
            .iter()
            .find(|op| op.operation_id == operation_id)
    }

    pub fn operation_mut(&mut self, operation_id: &str) -> Option<&mut OperationState> {
        self.operations
            .iter_mut()
            .find(|op| op.operation_id == operation_id)
    }

    pub fn transition_lifecycle(
        &mut self,
        next: ExecutionLifecycle,
        now_unix_ms: u64,
    ) -> Result<(), StateError> {
        if !self.lifecycle.can_transition_to(next) {
            return Err(StateError::InvalidExecutionTransition {
                from: self.lifecycle,
                to: next,
            });
        }
        self.lifecycle = next;
        if next.is_terminal() {
            self.completed_at_unix_ms = Some(now_unix_ms);
        }
        self.touch(now_unix_ms);
        Ok(())
    }

    pub fn transition_operation(
        &mut self,
        operation_id: &str,
        next: OperationRunStatus,
        now_unix_ms: u64,
    ) -> Result<(), StateError> {
        let Some(op) = self.operation_mut(operation_id) else {
            return Err(StateError::Invalid(format!(
                "unknown operation '{operation_id}'"
            )));
        };
        if !op.status.can_transition_to(next) {
            return Err(StateError::InvalidOperationTransition {
                operation: operation_id.to_owned(),
                from: op.status,
                to: next,
            });
        }
        op.status = next;
        match next {
            OperationRunStatus::Running => {
                op.started_at_unix_ms.get_or_insert(now_unix_ms);
            }
            OperationRunStatus::Succeeded
            | OperationRunStatus::Failed
            | OperationRunStatus::Skipped
            | OperationRunStatus::Cancelled
            | OperationRunStatus::Interrupted
            | OperationRunStatus::Uncertain => {
                op.finished_at_unix_ms = Some(now_unix_ms);
                if let (Some(start), Some(end)) = (op.started_at_unix_ms, op.finished_at_unix_ms) {
                    op.duration_ms = Some(end.saturating_sub(start));
                }
            }
            OperationRunStatus::Pending => {}
        }
        self.touch(now_unix_ms);
        Ok(())
    }

    /// Validates structural consistency. This is used after deserialize/load.
    pub fn validate(&self) -> Result<(), StateError> {
        if self.version != EXECUTION_STATE_VERSION {
            return Err(StateError::UnsupportedVersion {
                found: self.version,
                supported: EXECUTION_STATE_VERSION,
            });
        }
        if self.task.name.trim().is_empty() {
            return Err(StateError::Invalid("task name must not be empty".into()));
        }
        if self.task.operation_count != self.operations.len() {
            return Err(StateError::Invalid(
                "operation_count does not match operations length".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for op in &self.operations {
            if op.operation_id.trim().is_empty() {
                return Err(StateError::Invalid("operation id must not be empty".into()));
            }
            if !seen.insert(op.operation_id.clone()) {
                return Err(StateError::Invalid(format!(
                    "duplicate operation id '{}'",
                    op.operation_id
                )));
            }
            if op.tool.trim().is_empty() {
                return Err(StateError::Invalid(format!(
                    "operation '{}' has empty tool name",
                    op.operation_id
                )));
            }
        }
        for op in &self.operations {
            for dep in &op.depends_on {
                if dep == &op.operation_id {
                    return Err(StateError::Invalid(format!(
                        "operation '{}' depends on itself",
                        op.operation_id
                    )));
                }
                if !seen.contains(dep) {
                    return Err(StateError::Invalid(format!(
                        "operation '{}' depends on unknown operation '{}'",
                        op.operation_id, dep
                    )));
                }
            }
        }
        self.validate_dependency_consistency()?;
        self.validate_lifecycle_consistency()?;
        Ok(())
    }

    fn validate_dependency_consistency(&self) -> Result<(), StateError> {
        let by_id: BTreeMap<&str, &OperationState> = self
            .operations
            .iter()
            .map(|op| (op.operation_id.as_str(), op))
            .collect();
        for op in &self.operations {
            if matches!(
                op.status,
                OperationRunStatus::Succeeded | OperationRunStatus::Running
            ) {
                for dep in &op.depends_on {
                    let Some(dep_state) = by_id.get(dep.as_str()) else {
                        continue;
                    };
                    if dep_state.status != OperationRunStatus::Succeeded {
                        return Err(StateError::Invalid(format!(
                            "operation '{}' is {:?} but dependency '{}' is {:?}",
                            op.operation_id, op.status, dep, dep_state.status
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_lifecycle_consistency(&self) -> Result<(), StateError> {
        let any_running = self
            .operations
            .iter()
            .any(|op| op.status == OperationRunStatus::Running);
        let any_uncertain = self
            .operations
            .iter()
            .any(|op| op.status == OperationRunStatus::Uncertain);
        let all_terminal = self.operations.iter().all(|op| {
            op.status.is_terminal()
                || matches!(
                    op.status,
                    OperationRunStatus::Interrupted | OperationRunStatus::Pending
                )
        });

        match self.lifecycle {
            ExecutionLifecycle::Pending => {
                if self
                    .operations
                    .iter()
                    .any(|op| op.status != OperationRunStatus::Pending)
                {
                    return Err(StateError::Invalid(
                        "pending execution cannot contain non-pending operations".into(),
                    ));
                }
            }
            ExecutionLifecycle::Running => {
                // A checkpoint can legitimately capture the boundary after the
                // last tool finished but before the task lifecycle was moved to
                // its terminal state. It is consistent and recoverable; do not
                // reject it as an invalid running state.
                let _ = (any_running, all_terminal);
            }
            ExecutionLifecycle::Completed => {
                if !self
                    .operations
                    .iter()
                    .all(|op| op.status == OperationRunStatus::Succeeded)
                {
                    return Err(StateError::Invalid(
                        "completed execution must have all operations succeeded".into(),
                    ));
                }
            }
            ExecutionLifecycle::Failed
            | ExecutionLifecycle::Cancelled
            | ExecutionLifecycle::Interrupted => {
                if any_running && self.lifecycle != ExecutionLifecycle::Interrupted {
                    return Err(StateError::Invalid(
                        "failed/cancelled execution cannot contain running operations".into(),
                    ));
                }
            }
        }
        if any_uncertain && self.lifecycle == ExecutionLifecycle::Completed {
            return Err(StateError::Invalid(
                "completed execution cannot contain uncertain operations".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{ExecutionMode, Task};
    use serde_json::json;

    fn sample_task() -> Task {
        Task {
            id: Uuid::new_v4(),
            name: "t".into(),
            description: String::new(),
            operations: vec![
                Operation::new("calculator", json!({"operation":"add","a":1,"b":2})).with_id("a"),
                Operation::new("calculator", json!({"operation":"add","a":3,"b":4}))
                    .with_id("b")
                    .with_depends_on(["a"]),
            ],
            mode: ExecutionMode::Sequential,
            timeout_ms: 30_000,
            status: TaskStatus::Pending,
        }
    }

    #[test]
    fn state_round_trip() {
        let mut side = BTreeMap::new();
        side.insert("calculator".to_string(), false);
        let state = ExecutionState::new(&sample_task(), &side, 1000);
        let json = serde_json::to_string(&state).unwrap();
        let back: ExecutionState = serde_json::from_str(&json).unwrap();
        assert_eq!(state, back);
        back.validate().unwrap();
    }

    #[test]
    fn invalid_operation_transition_rejected() {
        let mut side = BTreeMap::new();
        side.insert("calculator".to_string(), false);
        let mut state = ExecutionState::new(&sample_task(), &side, 1000);
        state
            .transition_operation("a", OperationRunStatus::Running, 1001)
            .unwrap();
        let err = state
            .transition_operation("a", OperationRunStatus::Pending, 1002)
            .unwrap_err();
        assert!(matches!(err, StateError::InvalidOperationTransition { .. }));
    }

    #[test]
    fn completed_state_requires_all_success() {
        let mut side = BTreeMap::new();
        side.insert("calculator".to_string(), false);
        let mut state = ExecutionState::new(&sample_task(), &side, 1000);
        state
            .transition_lifecycle(ExecutionLifecycle::Running, 1001)
            .unwrap();
        state
            .transition_operation("a", OperationRunStatus::Running, 1002)
            .unwrap();
        state
            .transition_operation("a", OperationRunStatus::Succeeded, 1003)
            .unwrap();
        // b still pending -> completing the whole execution is invalid by validation.
        state
            .transition_lifecycle(ExecutionLifecycle::Completed, 1004)
            .unwrap();
        let err = state.validate().unwrap_err();
        assert!(matches!(err, StateError::Invalid(_)));
    }
}
