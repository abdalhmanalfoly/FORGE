//! Typed errors.
//!
//! Two enums, split by *who* is at fault:
//!
//! * [`ToolError`]: a single tool failed while running (bad input, I/O
//!   problem, policy violation inside the tool).
//! * [`ForgeError`]: the runtime rejected or could not process a task
//!   (unknown tool, missing permission, invalid state transition, ...).
//!
//! ## Rust notes
//!
//! * **Concepts**: enums with data, `thiserror` derive, `#[source]` /
//!   `#[from]` for error chaining, `Result` aliases through `?`.
//! * **Why enums**: callers can `match` on the exact failure instead of
//!   parsing strings, and tests can assert on variants.
//! * **Propagation**: tools return `Result<_, ToolError>`; the executor turns
//!   that into a [`ToolResult`](crate::ToolResult) (errors become *data* in the
//!   report). Runtime-level problems travel as `Result<_, ForgeError>`.
//! * **Ownership**: paths are stored as `String` (already lossily displayed)
//!   so errors are `'static` and can cross task boundaries.

use std::io;
use std::time::Duration;

use thiserror::Error;

use crate::permissions::Permission;
use crate::task::TaskStatus;

/// A failure inside one tool invocation.
#[derive(Debug, Error)]
pub enum ToolError {
    /// The JSON input did not match what the tool expects.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// The calculator was asked to divide by zero.
    #[error("division by zero")]
    DivisionByZero,

    /// An arithmetic result overflowed to infinity or NaN (not representable in JSON).
    #[error("result is not a finite number")]
    NonFiniteResult,

    /// A path resolved to a location outside the workspace root.
    #[error("path '{0}' is outside the workspace")]
    PathOutsideWorkspace(String),

    /// A path component is a symbolic link, which tools do not follow.
    #[error("path '{0}' passes through a symbolic link, which is not allowed")]
    SymlinkNotAllowed(String),

    /// The path does not exist.
    #[error("path '{0}' does not exist")]
    NotFound(String),

    /// The path exists but is the wrong kind (file vs directory).
    #[error("path '{path}' is not a {expected}")]
    WrongKind {
        /// Path as requested by the caller.
        path: String,
        /// What the tool needed (`"file"` or `"directory"`).
        expected: &'static str,
    },

    /// The target file already exists and overwrite was not requested.
    #[error("path '{0}' already exists")]
    AlreadyExists(String),

    /// The file is larger than the configured read limit.
    #[error("file '{path}' is larger than the {limit} byte limit")]
    FileTooLarge {
        /// Path as requested by the caller.
        path: String,
        /// The limit that was exceeded, in bytes.
        limit: u64,
    },

    /// The file is not valid UTF-8 text.
    #[error("file '{0}' is not valid UTF-8")]
    InvalidUtf8(String),

    /// The command is not on the shell allowlist.
    #[error("command not allowed by policy: {0}")]
    CommandNotAllowed(String),

    /// The child process ran past its timeout and was killed.
    #[error("command timed out after {0:?} and was killed")]
    CommandTimedOut(Duration),

    /// The tool output could not be converted to JSON.
    #[error("failed to serialize tool output: {0}")]
    OutputSerialization(String),

    /// An operating-system I/O error, with context about what was attempted.
    #[error("I/O error while {context}: {source}")]
    Io {
        /// What the tool was doing (e.g. `"reading 'README.md'"`).
        context: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

impl ToolError {
    /// Convenience constructor for [`ToolError::Io`].
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

/// A failure at the runtime level (not inside a single tool).
#[derive(Debug, Error)]
pub enum ForgeError {
    /// A tool with this name is already registered.
    #[error("a tool named '{0}' is already registered")]
    DuplicateTool(String),

    /// The task refers to a tool that is not registered.
    #[error("unknown tool '{0}'")]
    UnknownTool(String),

    /// The task needs permissions the runtime has not granted.
    #[error(
        "tool '{tool}' requires permissions that are not granted: {}",
        join_permissions(.missing)
    )]
    PermissionDenied {
        /// The tool that was requested.
        tool: String,
        /// The permissions it needs that are not granted.
        missing: Vec<Permission>,
    },

    /// The task description itself is malformed.
    #[error("invalid task: {0}")]
    InvalidTask(String),

    /// The task file is not valid JSON for a [`Task`](crate::Task).
    #[error("invalid task JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),

    /// An operation's input failed the tool's own validation.
    #[error("operation '{operation}' has invalid input: {source}")]
    InvalidInput {
        /// The operation id.
        operation: String,
        /// Why the tool rejected the input.
        #[source]
        source: ToolError,
    },

    /// A task status change that the state machine does not allow.
    #[error("invalid task status transition: {from} -> {to}")]
    InvalidTransition {
        /// Current status.
        from: TaskStatus,
        /// Requested status.
        to: TaskStatus,
    },

    /// The task failed pre-flight validation; nothing was executed.
    #[error("task rejected before execution: {}", join_issues(.0))]
    Rejected(Vec<ForgeError>),

    /// Persistent execution state/checkpoint storage failed.
    #[error("execution state store error while {context}: {message}")]
    StateStore {
        /// What the runtime was doing.
        context: String,
        /// Store error message (metadata only).
        message: String,
    },
}

fn join_permissions(permissions: &[Permission]) -> String {
    permissions
        .iter()
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn join_issues(issues: &[ForgeError]) -> String {
    issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denied_message_lists_permissions() {
        let err = ForgeError::PermissionDenied {
            tool: "shell".into(),
            missing: vec![Permission::ShellExecution, Permission::FilesystemWrite],
        };
        let text = err.to_string();
        assert!(text.contains("shell_execution, filesystem_write"), "{text}");
    }

    #[test]
    fn rejected_joins_all_issues() {
        let err = ForgeError::Rejected(vec![
            ForgeError::UnknownTool("a".into()),
            ForgeError::UnknownTool("b".into()),
        ]);
        let text = err.to_string();
        assert!(
            text.contains("unknown tool 'a'; unknown tool 'b'"),
            "{text}"
        );
    }
}
