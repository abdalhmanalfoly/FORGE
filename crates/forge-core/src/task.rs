//! Tasks: the unit of work submitted to the runtime.
//!
//! A [`Task`] is a named list of [`Operation`]s (tool name + JSON input), an
//! [`ExecutionMode`], a timeout and a [`TaskStatus`].
//!
//! ## Rust notes
//!
//! * **Concepts**: structs, enums, `#[derive]`, `serde` defaults and
//!   `deny_unknown_fields`, `matches!`, builder-style `self` methods,
//!   `impl Into<String>` parameters.
//! * **Data structures**: operations live in a `Vec` because order matters
//!   (sequential mode runs them in order, reports keep that order). The
//!   operation `input` stays a `serde_json::Value`: the task layer must not
//!   know any tool's input schema; each tool parses its own typed input.
//! * **Ownership**: `Task` owns its operations. The engine borrows the task
//!   mutably (`&mut Task`) to advance the status, so the caller can inspect
//!   the final state afterwards without any shared ownership.
//! * **State machine**: [`TaskStatus::can_transition_to`] is the single place
//!   that defines legal status changes; [`Task::transition`] enforces it.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::ForgeError;

/// Default task timeout when the task file does not specify one.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Lifecycle of a task.
///
/// ```text
/// Pending --> Running --> Completed
///    |           |------> Failed
///    |           '------> Cancelled
///    |--> Failed      (rejected by validation)
///    '--> Cancelled
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Created but not started.
    #[default]
    Pending,
    /// Operations are executing.
    Running,
    /// Every operation succeeded.
    Completed,
    /// Rejected, timed out, or at least one operation failed.
    Failed,
    /// Stopped by the caller.
    Cancelled,
}

impl TaskStatus {
    /// Lower-case name, as used in JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }

    /// `true` once the task can no longer change state.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }

    /// Whether `self -> next` is a legal transition.
    pub const fn can_transition_to(self, next: TaskStatus) -> bool {
        matches!(
            (self, next),
            (
                TaskStatus::Pending,
                TaskStatus::Running | TaskStatus::Failed | TaskStatus::Cancelled
            ) | (
                TaskStatus::Running,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            )
        )
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the operations of a task are scheduled.
///
/// The choice is **explicit** and never inferred: the runtime does not analyse
/// data dependencies, so it only runs operations in parallel when the task
/// author says they are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// One operation at a time, in order. Stops at the first failure.
    #[default]
    Sequential,
    /// Independent operations, run in parallel up to the concurrency limit.
    /// All operations run even if some fail.
    Concurrent,
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ExecutionMode::Sequential => "sequential",
            ExecutionMode::Concurrent => "concurrent",
        })
    }
}

/// Retry policy for an operation. Retries are opt-in and only apply to
/// recoverable errors (currently I/O and command timeouts). Validation/permission
/// errors are never retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryPolicy {
    /// Maximum number of retry attempts after the initial attempt.
    pub max: u32,
    /// Backoff delay before each retry attempt, in milliseconds.
    #[serde(default)]
    pub backoff_ms: u64,
}

/// One requested tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    /// Identifier unique within the task. Filled in as `op-N` when omitted.
    #[serde(default)]
    pub id: String,
    /// Name of the registered tool to run.
    pub tool: String,
    /// Tool-specific JSON input. `null`/absent is treated as `{}`.
    #[serde(default)]
    pub input: Value,
    /// Operation IDs this operation depends on. The operation runs only after
    /// all dependencies complete successfully.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Optional per-operation timeout in milliseconds. Must not exceed the task timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Optional retry policy. Retries are opt-in; see docs/SECURITY.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
}

impl Operation {
    /// Creates an operation with no explicit id.
    pub fn new(tool: impl Into<String>, input: Value) -> Self {
        Self {
            id: String::new(),
            tool: tool.into(),
            input,
            depends_on: Vec::new(),
            timeout_ms: None,
            retry: None,
        }
    }

    /// Sets an explicit id.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Sets a per-operation timeout in milliseconds.
    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Sets a retry policy.
    #[must_use]
    pub fn with_retry(mut self, max: u32, backoff_ms: u64) -> Self {
        self.retry = Some(RetryPolicy { max, backoff_ms });
        self
    }

    /// Sets dependencies by operation id.
    #[must_use]
    pub fn with_depends_on(mut self, deps: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }
}

/// A batch of operations to execute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Unique identifier (random UUID v4 when omitted in the task file).
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    /// Short human-readable name.
    pub name: String,
    /// Longer free-form description.
    #[serde(default)]
    pub description: String,
    /// The requested tool operations.
    pub operations: Vec<Operation>,
    /// Scheduling policy. Defaults to [`ExecutionMode::Sequential`].
    #[serde(default)]
    pub mode: ExecutionMode,
    /// Wall-clock budget for the whole task, in milliseconds.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Current lifecycle state.
    #[serde(default)]
    pub status: TaskStatus,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

impl Task {
    /// Creates a pending sequential task with the default timeout.
    pub fn new(name: impl Into<String>, operations: Vec<Operation>) -> Self {
        let mut task = Self {
            id: Uuid::new_v4(),
            name: name.into(),
            description: String::new(),
            operations,
            mode: ExecutionMode::default(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            status: TaskStatus::Pending,
        };
        task.normalize();
        task
    }

    /// Parses a task from JSON text and fills in default operation ids.
    ///
    /// # Errors
    /// Returns [`ForgeError::InvalidJson`] for malformed JSON, unknown fields
    /// or wrong types.
    pub fn from_json(json: &str) -> Result<Self, ForgeError> {
        let mut task: Task = serde_json::from_str(json)?;
        task.normalize();
        Ok(task)
    }

    /// Assigns `op-N` ids (1-based) to operations that have none.
    pub fn normalize(&mut self) {
        for (index, operation) in self.operations.iter_mut().enumerate() {
            if operation.id.is_empty() {
                operation.id = format!("op-{}", index + 1);
            }
        }
    }

    /// Sets the execution mode.
    #[must_use]
    pub fn with_mode(mut self, mode: ExecutionMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets the timeout (saturating at `u64::MAX` milliseconds).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self
    }

    /// The timeout as a [`Duration`].
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    /// Moves the task to `next`, enforcing the state machine.
    ///
    /// # Errors
    /// [`ForgeError::InvalidTransition`] if the change is not allowed. The
    /// status is left unchanged in that case.
    pub fn transition(&mut self, next: TaskStatus) -> Result<(), ForgeError> {
        if self.status.can_transition_to(next) {
            self.status = next;
            Ok(())
        } else {
            Err(ForgeError::InvalidTransition {
                from: self.status,
                to: next,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_task_starts_pending_with_generated_operation_ids() {
        let task = Task::new(
            "t",
            vec![
                Operation::new("a", Value::Null),
                Operation::new("b", Value::Null).with_id("custom"),
            ],
        );
        assert_eq!(task.status, TaskStatus::Pending);
        assert_eq!(task.operations[0].id, "op-1");
        assert_eq!(task.operations[1].id, "custom");
        assert!(task.operations[0].depends_on.is_empty());
    }

    #[test]
    fn legal_transitions_are_accepted() {
        for (from, to) in [
            (TaskStatus::Pending, TaskStatus::Running),
            (TaskStatus::Pending, TaskStatus::Failed),
            (TaskStatus::Pending, TaskStatus::Cancelled),
            (TaskStatus::Running, TaskStatus::Completed),
            (TaskStatus::Running, TaskStatus::Failed),
            (TaskStatus::Running, TaskStatus::Cancelled),
        ] {
            assert!(from.can_transition_to(to), "{from} -> {to}");
        }
    }

    #[test]
    fn illegal_transitions_are_rejected_and_leave_status_unchanged() {
        let mut task = Task::new("t", vec![]);
        let err = task.transition(TaskStatus::Completed).unwrap_err();
        assert!(matches!(
            err,
            ForgeError::InvalidTransition {
                from: TaskStatus::Pending,
                to: TaskStatus::Completed
            }
        ));
        assert_eq!(task.status, TaskStatus::Pending);

        task.transition(TaskStatus::Running).unwrap();
        task.transition(TaskStatus::Completed).unwrap();
        assert!(task.status.is_terminal());
        // Terminal states are final.
        for next in [
            TaskStatus::Pending,
            TaskStatus::Running,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            assert!(task.transition(next).is_err());
        }
    }

    #[test]
    fn task_json_round_trip() {
        let task = Task::new(
            "demo",
            vec![Operation::new(
                "calculator",
                json!({"operation": "add", "a": 1, "b": 2}),
            )],
        )
        .with_mode(ExecutionMode::Concurrent)
        .with_timeout(Duration::from_millis(1500));
        let json = serde_json::to_string(&task).unwrap();
        let back = Task::from_json(&json).unwrap();
        assert_eq!(back, task);
        assert_eq!(back.timeout(), Duration::from_millis(1500));
    }

    #[test]
    fn minimal_task_file_gets_defaults() {
        let task =
            Task::from_json(r#"{"name":"x","operations":[{"tool":"calculator","input":{"a":1}}]}"#)
                .unwrap();
        assert_eq!(task.status, TaskStatus::Pending);
        assert_eq!(task.mode, ExecutionMode::Sequential);
        assert_eq!(task.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(task.operations[0].id, "op-1");
        assert!(task.operations[0].depends_on.is_empty());
        assert!(task.operations[0].timeout_ms.is_none());
        assert!(task.operations[0].retry.is_none());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = Task::from_json(r#"{"name":"x","operations":[],"timeout":5}"#).unwrap_err();
        assert!(matches!(err, ForgeError::InvalidJson(_)));
    }

    #[test]
    fn status_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&TaskStatus::Cancelled).unwrap(),
            "\"cancelled\""
        );
        assert_eq!(
            serde_json::to_string(&ExecutionMode::Concurrent).unwrap(),
            "\"concurrent\""
        );
    }

    #[test]
    fn from_json_rejects_unknown_fields_and_fills_defaults() {
        let err = Task::from_json(r#"{"name":"t","operations":[],"extra":1}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field"));

        let task = Task::from_json(
            r#"{"name":"t","operations":[{"tool":"calculator","input":{"operation":"add","a":1,"b":2}}]}"#,
        )
        .unwrap();
        assert_eq!(task.mode, ExecutionMode::Sequential);
        assert_eq!(task.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(task.operations[0].id, "op-1");
        assert_eq!(task.operations[0].depends_on, Vec::<String>::new());
    }

    #[test]
    fn operation_depends_on_round_trips() {
        let task = Task::from_json(
            r#"{"name":"t","operations":[
                {"id":"a","tool":"calculator","input":{"operation":"add","a":1,"b":2}},
                {"id":"b","tool":"calculator","input":{"operation":"add","a":3,"b":4},"depends_on":["a"]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(task.operations[1].depends_on, vec!["a".to_string()]);
        let json = serde_json::to_string(&task).unwrap();
        assert!(json.contains("depends_on"));
        let back = Task::from_json(&json).unwrap();
        assert_eq!(back.operations[1].depends_on, vec!["a".to_string()]);
    }
}
