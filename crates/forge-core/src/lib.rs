//! # forge-core
//!
//! The shared vocabulary of FORGE MINI. This crate contains no I/O and no
//! async runtime: only plain data types and traits that the other crates
//! build on.
//!
//! | Module          | Responsibility                                          |
//! |-----------------|---------------------------------------------------------|
//! | [`task`]        | `Task`, `Operation`, `TaskStatus`, `ExecutionMode`      |
//! | [`tool`]        | the `Tool` and `TypedTool` traits                       |
//! | [`result`]      | `ToolResult` and the final `ExecutionReport`            |
//! | [`error`]       | typed errors (`ToolError`, `ForgeError`)                |
//! | [`permissions`] | `Permission` and `PermissionSet`                        |

pub mod error;
pub mod permissions;
pub mod result;
pub mod task;
pub mod tool;

pub use error::{ForgeError, ToolError};
pub use permissions::{Permission, PermissionSet};
pub use result::{ExecutionReport, ExecutionSummary, ToolResult};
pub use task::{ExecutionMode, Operation, RetryPolicy, Task, TaskStatus};
pub use tool::{Tool, ToolFuture, TypedTool};
