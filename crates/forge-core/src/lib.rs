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
//! | [`agent`]       | V1.5 agent domain models (spec/role/capability IDs)    |
//! | [`team`]        | V1.5 team domain models                                 |
//! | [`workflow`]    | V1.5 workflow definitions                               |
//! | [`coordination`]| V1.5 session/mode/budget domain models                  |
//! | [`validation`]  | Structured domain validation errors                     |

pub mod agent;
pub mod context;
pub mod coordination;
pub mod error;
pub mod lifecycle;
pub mod message;
pub mod permissions;
pub mod result;
pub mod task;
pub mod team;
pub mod tool;
pub mod validation;
pub mod workflow;

pub use agent::{AgentCapability, AgentId, AgentRole, AgentSpec};
pub use context::{
    CONTEXT_SCHEMA_VERSION, ContextPatch, ContextPatchOp, MAX_CONTEXT_BYTES, MAX_CONTEXT_ENTRIES,
    MAX_CONTEXT_KEY_BYTES, MAX_CONTEXT_VALUE_BYTES, MAX_PATCH_OPS, SessionContext,
    validate_message_sequence,
};
pub use coordination::{CoordinationBudget, CoordinationMode, SessionId, SessionSpec};
pub use error::{ForgeError, ToolError};
pub use lifecycle::{
    AgentLifecycle, LifecycleResult, LifecycleTransitionError, SessionLifecycle, TeamLifecycle,
    WorkflowLifecycle, can_transition_message, transition_message, validate_message_transition,
};
pub use message::{
    COORDINATION_SCHEMA_VERSION, MAX_CONTENT_HASH_BYTES, MAX_MESSAGE_BYTES,
    MAX_MESSAGE_METADATA_ENTRIES, MAX_MESSAGE_TEXT_BYTES, MAX_MESSAGES_PER_SESSION,
    MessageDeliveryState, MessageEnvelope, MessageId, MessageKind, MessageRecord, RedactedPayload,
};
pub use permissions::{Permission, PermissionSet};
pub use result::{ExecutionReport, ExecutionSummary, ToolResult};
pub use task::{ExecutionMode, Operation, RetryPolicy, Task, TaskStatus};
pub use team::{TeamId, TeamMember, TeamSpec};
pub use tool::{Tool, ToolFuture, TypedTool};
pub use validation::{ValidationError, ValidationErrorKind, ValidationErrors};
pub use workflow::{StepAssignment, WorkflowId, WorkflowSpec, WorkflowStep, WorkflowStepId};
