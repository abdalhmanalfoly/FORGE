//! Executing a single operation.
//!
//! [`execute_one`] is the only place where a tool's `execute` is awaited. It
//! turns *any* outcome (success, tool error, missing permission) into a
//! [`ToolResult`], so callers deal with data, not control flow.

use std::time::Duration;

use forge_core::{ForgeError, PermissionSet, RetryPolicy, Tool, ToolError, ToolResult};
use serde_json::Value;
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

fn is_retryable(error: &ToolError) -> bool {
    matches!(error, ToolError::Io { .. } | ToolError::CommandTimedOut(_))
}

/// Inputs for a single operation execution.
pub struct ExecuteRequest<'a> {
    pub operation_id: &'a str,
    pub tool: &'a dyn Tool,
    pub input: Value,
    pub granted: &'a PermissionSet,
    pub task_deadline: Instant,
    pub op_timeout_ms: Option<u64>,
    pub retry: Option<RetryPolicy>,
    pub cancel: &'a CancellationToken,
}

/// Runs one operation and records how long it took.
///
/// Retries are opt-in (`retry`). Only recoverable errors are retried
/// (currently I/O and command timeouts). Permission/validation errors are never
/// retried. The operation deadline is capped by both the task deadline and the
/// optional per-operation timeout.
pub async fn execute_one(req: ExecuteRequest<'_>) -> ToolResult {
    let ExecuteRequest {
        operation_id,
        tool,
        input,
        granted,
        task_deadline,
        op_timeout_ms,
        retry,
        cancel,
    } = req;
    let started = Instant::now();

    let missing = granted.missing(tool.required_permissions());
    if !missing.is_empty() {
        let error = ForgeError::PermissionDenied {
            tool: tool.name().to_owned(),
            missing,
        };
        warn!(operation = operation_id, tool = tool.name(), %error, "permission denied");
        return ToolResult::failure(
            operation_id,
            tool.name(),
            started.elapsed(),
            error.to_string(),
        );
    }

    let op_deadline = op_timeout_ms.map(|ms| started + Duration::from_millis(ms));
    let effective_deadline = match op_deadline {
        Some(d) if d < task_deadline => d,
        _ => task_deadline,
    };

    let policy = retry.unwrap_or(RetryPolicy {
        max: 0,
        backoff_ms: 0,
    });
    let max_attempts = 1u32.saturating_add(policy.max.min(10));
    let mut attempts: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            return ToolResult::failure_with_attempts(
                operation_id,
                tool.name(),
                started.elapsed(),
                "operation cancelled",
                attempts.max(1),
            );
        }
        if Instant::now() >= effective_deadline {
            let msg = match op_deadline {
                Some(d) if d <= task_deadline => format!(
                    "operation timed out after {} ms",
                    op_timeout_ms.unwrap_or_default()
                ),
                _ => "operation timed out (task deadline reached)".to_string(),
            };
            return ToolResult::failure_with_attempts(
                operation_id,
                tool.name(),
                started.elapsed(),
                msg,
                attempts.max(1),
            );
        }

        attempts += 1;
        debug!(
            operation = operation_id,
            tool = tool.name(),
            attempt = attempts,
            "executing"
        );

        let exec = timeout_at(effective_deadline, tool.execute(input.clone()));
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return ToolResult::failure_with_attempts(
                    operation_id,
                    tool.name(),
                    started.elapsed(),
                    "operation cancelled",
                    attempts,
                );
            }
            r = exec => r,
        };

        match outcome {
            Ok(Ok(output)) => {
                return ToolResult::success_with_attempts(
                    operation_id,
                    tool.name(),
                    started.elapsed(),
                    output,
                    attempts,
                );
            }
            Ok(Err(error)) => {
                let can_retry = policy.max > 0
                    && is_retryable(&error)
                    && attempts < max_attempts
                    && Instant::now() < effective_deadline
                    && !cancel.is_cancelled();
                if can_retry {
                    warn!(
                        operation = operation_id,
                        tool = tool.name(),
                        attempt = attempts,
                        max_attempts,
                        %error,
                        "retryable tool failure; backing off"
                    );
                    if policy.backoff_ms > 0 {
                        let requested = Instant::now() + Duration::from_millis(policy.backoff_ms);
                        let wake = if requested < effective_deadline {
                            requested
                        } else {
                            effective_deadline
                        };
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return ToolResult::failure_with_attempts(
                                    operation_id,
                                    tool.name(),
                                    started.elapsed(),
                                    "operation cancelled during retry backoff",
                                    attempts,
                                );
                            }
                            _ = sleep_until(wake) => {}
                        }
                    }
                    continue;
                }

                debug!(operation = operation_id, tool = tool.name(), attempts, %error, "tool failed");
                return ToolResult::failure_with_attempts(
                    operation_id,
                    tool.name(),
                    started.elapsed(),
                    error.to_string(),
                    attempts,
                );
            }
            Err(_elapsed) => {
                let msg = match op_deadline {
                    Some(d) if d <= task_deadline => format!(
                        "operation timed out after {} ms",
                        op_timeout_ms.unwrap_or_default()
                    ),
                    _ => "operation timed out (task deadline reached)".to_string(),
                };
                return ToolResult::failure_with_attempts(
                    operation_id,
                    tool.name(),
                    started.elapsed(),
                    msg,
                    attempts,
                );
            }
        }
    }
}
