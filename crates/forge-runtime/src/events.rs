//! Structured progress events emitted during task execution.
//!
//! Events are observational: they must not change execution semantics.
//! Payloads intentionally exclude tool inputs, outputs and raw error text so a
//! telemetry consumer can never receive secrets by accident.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use forge_core::{ExecutionMode, TaskStatus};

/// A lifecycle event emitted by the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProgressEvent {
    /// A task started after successful pre-flight validation.
    TaskStarted {
        task_id: Uuid,
        task_name: String,
        mode: ExecutionMode,
        operation_count: usize,
    },
    /// An operation was selected for execution. A start is emitted before
    /// either spawning the tool future or recording a pre-spawn failure/skip,
    /// so every operation has exactly one matching `OperationFinished`.
    OperationStarted {
        task_id: Uuid,
        operation_id: String,
        tool: String,
    },
    /// An operation finished (success, failure, cancellation, timeout or skip).
    OperationFinished {
        task_id: Uuid,
        operation_id: String,
        tool: String,
        success: bool,
        /// Wall-clock duration in whole milliseconds.
        duration_ms: u64,
        /// Number of attempts made by the executor.
        attempts: u32,
        /// Coarse, redacted reason; never raw tool input/output or error text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        /// `true` when the operation was skipped due to a dependency failure.
        #[serde(default)]
        skipped: bool,
    },
    /// A task reached a terminal state.
    TaskFinished {
        task_id: Uuid,
        status: TaskStatus,
        total_duration_ms: u64,
        succeeded: usize,
        failed: usize,
    },
}

/// Best-effort event send. Never blocks execution and never fails the task,
/// even when every receiver has been dropped.
pub fn emit(tx: &Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>, event: ProgressEvent) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

/// Maps an error string to a small fixed vocabulary.
///
/// Raw error text can include file paths or command lines (caller input), so it
/// is never copied into an event. Only a coarse category is exposed.
#[must_use]
pub fn redact_error(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("skipped") {
        "skipped"
    } else if lower.contains("cancel") {
        "cancelled"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout"
    } else if lower.contains("not allowed by policy") {
        "policy_denied"
    } else if lower.contains("outside the workspace")
        || lower.contains("symbolic link")
        || lower.contains("path")
    {
        "path_violation"
    } else if lower.contains("invalid input") || lower.contains("invalid input after") {
        "invalid_input"
    } else if lower.contains("io error") {
        "io_error"
    } else {
        "tool_error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_never_returns_raw_input() {
        let cases = [
            (
                "path '../../secret' is outside the workspace",
                "path_violation",
            ),
            (
                "command not allowed by policy: curl http://x",
                "policy_denied",
            ),
            ("invalid input: token=SUPERSECRET", "invalid_input"),
            ("command timed out after 1s and was killed", "timeout"),
            ("not completed: the task was cancelled", "cancelled"),
            ("something unexpected with API_KEY=abc", "tool_error"),
        ];
        for (raw, expected) in cases {
            let kind = redact_error(raw);
            assert_eq!(kind, expected);
            assert!(!raw.contains(kind) || kind == "tool_error" || kind.len() < raw.len());
            assert!(!kind.contains("secret") && !kind.contains("curl"));
        }
    }

    #[test]
    fn events_serialize_without_raw_error_text() {
        let event = ProgressEvent::OperationFinished {
            task_id: Uuid::nil(),
            operation_id: "op".into(),
            tool: "shell".into(),
            success: false,
            duration_ms: 1,
            attempts: 1,
            error_kind: Some(redact_error("command not allowed by policy: curl -T secret").into()),
            skipped: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("curl"));
        assert!(!json.contains("secret"));
        assert!(json.contains("policy_denied"));
    }
}
