//! Executing a single operation.
//!
//! [`execute_one`] is the only place where a tool's `execute` is awaited. It
//! turns *any* outcome (success, tool error, missing permission) into a
//! [`ToolResult`], so callers deal with data, not control flow.
//!
//! ## Rust notes
//!
//! * **Borrowing**: `execute_one` borrows the operation id, the tool and the
//!   granted permissions; only the JSON `input` is moved in because the tool
//!   consumes it. This keeps the function usable both inline and inside a
//!   spawned task (where the caller owns the borrowed data).
//! * **Errors**: `Result<Value, ToolError>` is matched exactly once, here, and
//!   converted into `ToolResult::{success, failure}`. Nothing else in the
//!   runtime needs to know about `ToolError`.
//! * **Defence in depth**: the engine already rejects unauthorised tasks
//!   before execution. The permission check is repeated here so that no code
//!   path (a future scheduler, a test, a library user) can run a tool without
//!   going through the check.
//! * **Time**: durations use `tokio::time::Instant` so tests can run with
//!   Tokio's paused clock and stay deterministic.

use forge_core::{ForgeError, PermissionSet, Tool, ToolResult};
use serde_json::Value;
use tokio::time::Instant;
use tracing::{debug, warn};

/// Runs one operation and records how long it took.
pub async fn execute_one(
    operation_id: &str,
    tool: &dyn Tool,
    input: Value,
    granted: &PermissionSet,
) -> ToolResult {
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

    debug!(operation = operation_id, tool = tool.name(), "executing");
    match tool.execute(input).await {
        Ok(output) => ToolResult::success(operation_id, tool.name(), started.elapsed(), output),
        Err(error) => {
            debug!(operation = operation_id, tool = tool.name(), %error, "tool failed");
            ToolResult::failure(
                operation_id,
                tool.name(),
                started.elapsed(),
                error.to_string(),
            )
        }
    }
}
