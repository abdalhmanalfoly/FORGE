//! Structured results: one [`ToolResult`] per operation and a final
//! [`ExecutionReport`] per task. Everything is `Serialize`, so the CLI's
//! `--format json` output is just `serde_json` applied to these types.
//!
//! ## Rust notes
//!
//! * **Concepts**: constructors that take `impl Into<String>`, `Duration`
//!   conversion, `Option` with `skip_serializing_if`, `#[derive]` of
//!   `Serialize`/`Deserialize`/`PartialEq`.
//! * **Why `duration_ms: f64`**: JSON has no duration type and most tool calls
//!   take well under a millisecond, so whole milliseconds would print `0`.
//! * **Errors as data**: a failed tool does not make the *runtime* fail. The
//!   error becomes `success: false` plus an `error` string, so one bad
//!   operation never hides the results of the others.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::task::{ExecutionMode, Task, TaskStatus};

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The outcome of one operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Id of the operation within its task.
    pub operation_id: String,
    /// Name of the tool that was (or would have been) run.
    pub tool: String,
    /// `true` if the tool ran and returned `Ok`.
    pub success: bool,
    /// Time spent executing the tool, in milliseconds.
    pub duration_ms: f64,
    /// Tool output (`null` on failure).
    pub output: Value,
    /// Error message on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Number of execution attempts made (1 when no retry occurred).
    #[serde(default = "default_attempts")]
    pub attempts: u32,
}

fn default_attempts() -> u32 {
    1
}

impl ToolResult {
    /// A successful result.
    pub fn success(
        operation_id: impl Into<String>,
        tool: impl Into<String>,
        duration: Duration,
        output: Value,
    ) -> Self {
        Self::success_with_attempts(operation_id, tool, duration, output, 1)
    }

    /// A successful result with an explicit attempt count.
    pub fn success_with_attempts(
        operation_id: impl Into<String>,
        tool: impl Into<String>,
        duration: Duration,
        output: Value,
        attempts: u32,
    ) -> Self {
        Self {
            operation_id: operation_id.into(),
            tool: tool.into(),
            success: true,
            duration_ms: millis(duration),
            output,
            error: None,
            attempts: attempts.max(1),
        }
    }

    /// A failed result.
    pub fn failure(
        operation_id: impl Into<String>,
        tool: impl Into<String>,
        duration: Duration,
        error: impl Into<String>,
    ) -> Self {
        Self::failure_with_attempts(operation_id, tool, duration, error, 1)
    }

    /// A failed result with an explicit attempt count.
    pub fn failure_with_attempts(
        operation_id: impl Into<String>,
        tool: impl Into<String>,
        duration: Duration,
        error: impl Into<String>,
        attempts: u32,
    ) -> Self {
        Self {
            operation_id: operation_id.into(),
            tool: tool.into(),
            success: false,
            duration_ms: millis(duration),
            output: Value::Null,
            error: Some(error.into()),
            attempts: attempts.max(1),
        }
    }
}

/// Counts over a task's results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSummary {
    /// Number of operations in the task.
    pub total: usize,
    /// Operations that succeeded.
    pub succeeded: usize,
    /// Operations that failed, timed out, were skipped or cancelled.
    pub failed: usize,
}

impl ExecutionSummary {
    /// Computes the summary by borrowing the results.
    pub fn from_results(results: &[ToolResult]) -> Self {
        let succeeded = results.iter().filter(|r| r.success).count();
        Self {
            total: results.len(),
            succeeded,
            failed: results.len() - succeeded,
        }
    }
}

/// The final, serializable report for one executed task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReport {
    /// Task id.
    pub task_id: Uuid,
    /// Task name.
    pub task_name: String,
    /// Final task status.
    pub status: TaskStatus,
    /// Scheduling mode that was used.
    pub mode: ExecutionMode,
    /// Maximum number of operations that could run at the same time.
    pub max_concurrency: usize,
    /// Wall-clock time for the whole task, in milliseconds.
    pub total_duration_ms: f64,
    /// One result per operation, in the task's operation order.
    pub results: Vec<ToolResult>,
    /// Aggregate counts.
    pub summary: ExecutionSummary,
    /// Task-level problem (timeout or cancellation), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ExecutionReport {
    /// Builds a report. The summary is derived from `results`.
    pub fn new(
        task: &Task,
        status: TaskStatus,
        max_concurrency: usize,
        total: Duration,
        results: Vec<ToolResult>,
        error: Option<String>,
    ) -> Self {
        Self {
            task_id: task.id,
            task_name: task.name.clone(),
            status,
            mode: task.mode,
            max_concurrency,
            total_duration_ms: millis(total),
            summary: ExecutionSummary::from_results(&results),
            results,
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn success_and_failure_constructors() {
        let ok = ToolResult::success("op-1", "calculator", Duration::from_micros(1500), json!(5));
        assert!(ok.success);
        assert!((ok.duration_ms - 1.5).abs() < 1e-9);
        assert!(ok.error.is_none());

        let bad = ToolResult::failure("op-2", "calculator", Duration::ZERO, "boom");
        assert!(!bad.success);
        assert_eq!(bad.output, Value::Null);
        assert_eq!(bad.error.as_deref(), Some("boom"));
    }

    #[test]
    fn error_field_is_omitted_from_json_on_success() {
        let ok = ToolResult::success("op-1", "t", Duration::ZERO, json!({"x": 1}));
        let value = serde_json::to_value(&ok).unwrap();
        assert!(value.get("error").is_none());
        assert_eq!(value["success"], json!(true));
        assert_eq!(value["tool"], json!("t"));
    }

    #[test]
    fn tool_result_json_round_trip() {
        let bad = ToolResult::failure("op-2", "t", Duration::from_millis(3), "nope");
        let text = serde_json::to_string(&bad).unwrap();
        let back: ToolResult = serde_json::from_str(&text).unwrap();
        assert_eq!(back, bad);
    }

    #[test]
    fn report_summary_counts_results() {
        let task = Task::new("t", vec![]);
        let results = vec![
            ToolResult::success("a", "t", Duration::ZERO, json!(1)),
            ToolResult::failure("b", "t", Duration::ZERO, "x"),
            ToolResult::failure("c", "t", Duration::ZERO, "y"),
        ];
        let report = ExecutionReport::new(
            &task,
            TaskStatus::Failed,
            1,
            Duration::from_millis(2),
            results,
            None,
        );
        assert_eq!(
            report.summary,
            ExecutionSummary {
                total: 3,
                succeeded: 1,
                failed: 2
            }
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["status"], json!("failed"));
        assert_eq!(json["mode"], json!("sequential"));
        assert_eq!(json["results"].as_array().unwrap().len(), 3);
    }
}
