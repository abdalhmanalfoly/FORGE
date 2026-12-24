//! # forge-runtime
//!
//! Executes [`Task`](forge_core::Task)s against registered tools.
//!
//! ```text
//!   Task ──► ForgeEngine::run
//!              │ 1. validate   (tools exist, permissions granted, inputs parse)
//!              │ 2. status Pending → Running
//!              │ 3. resolve tools in the ToolRegistry  → Vec<Job>
//!              │ 4. Scheduler  (bounded concurrency, deadline, cancellation)
//!              │       └─ executor::execute_one  (permission re-check, timing)
//!              │ 5. status → Completed | Failed | Cancelled
//!              ▼
//!          ExecutionReport
//! ```
//!
//! The engine never mentions a concrete tool. Tools arrive through
//! [`ToolRegistry::register`].

pub mod agent;
pub mod agent_registry;
pub mod capabilities;
pub mod coordination_linkage;
pub mod coordination_recovery;
pub mod coordination_replay;
pub mod coordination_state;
pub mod coordination_store;
pub mod coordinator;
pub mod engine;
pub mod events;
pub mod executor;
pub mod history;
pub mod hitl;
pub mod integrity;
pub mod lease;
pub mod message_delivery;
pub mod recovery;
pub mod refs;
pub mod registry;
pub mod replay;
pub mod scheduler;
pub mod state;
pub mod store;
pub mod tool_gate;

pub use agent::{Agent, AgentError, AgentFuture, AgentStepInput, AgentStepResult, AgentStepStatus};
pub use agent_registry::{AgentRegistry, AgentRegistryError};
pub use capabilities::{
    IdempotencyClass, IdempotencyDecision, IdempotencyKey, IdempotencyLedger, ToolCapabilities,
    ToolMetadata,
};
pub use coordination_linkage::{
    ChildDispatchState, ChildExecutionLinkRecord, ChildExecutionStatusRef,
    CrossStoreLinkageProtocol, LINK_SCHEMA_VERSION, LinkageError, LinkageOutcome,
};
pub use coordination_recovery::{
    CoordinationRecoveryDecision, CoordinationRecoveryDecisionKind, CoordinationRecoveryError,
    CoordinationRecoveryInput, CoordinationRecoveryOptions, CoordinationRecoveryPlan,
    CoordinationRecoveryProtocol, ManualResolution, ManualResolutionKind,
    RECOVERY_RESOLUTION_SCHEMA_VERSION, coordination_recovery_plan_json,
    render_coordination_recovery_plan_text,
};
pub use coordination_replay::{
    CoordinationIntegrityIssue, CoordinationIntegrityReport, CoordinationReplayError,
    CoordinationReplayFrame, CoordinationReplayMessage, CoordinationReplaySummary,
    CoordinationReplayTimeline, build_coordination_timeline, coordination_integrity_json,
    coordination_timeline_json, render_coordination_timeline_text, summarize_coordination_timeline,
    verify_coordination, verify_coordination_with_execution_store,
};
pub use coordination_state::{
    COORDINATION_STATE_VERSION, CoordinationAgentState, CoordinationMessageState,
    CoordinationState, CoordinationStateError, CoordinationStateStore, CoordinationStateStoreError,
    CoordinatorLease, CoordinatorLeaseStore, LEASE_SCHEMA_VERSION, LeaseError, LeaseStatus,
};
pub use coordination_store::{
    CoordinationCheckpointKind, CoordinationCheckpointRecord, CoordinationCheckpointRestoreOptions,
    CoordinationCheckpointStore, FsCoordinationStateStore, RestoredCoordinationCheckpoint,
};
pub use coordinator::{
    CoordinationReport, CoordinationTerminalState, CoordinatorError, SequentialCoordinator,
    StepExecutionRecord, TransitionRecord,
};
pub use engine::{EngineConfig, ForgeEngine};
pub use events::ProgressEvent;
pub use history::{HistoryError, HistoryRecord, HistoryStore, HistoryTask};
pub use hitl::{
    APPROVAL_SCHEMA_VERSION, ApprovalDecisionKind, ApprovalRequestRecord, ApprovalRequestStatus,
    HitlDecisionOutcome, HitlError, HitlProtocol, HitlResumeOutcome, HitlSuspendOutcome,
    guard_dispatch_eligibility, inspect_execution_store, resume_with_execution_store,
};
pub use integrity::{
    IntegrityIssue, IntegrityReport, MigrationError, migrate_state_json, verify_execution,
};
pub use lease::{CoordinatorMode, LeaseConfig, LeaseGuard, LeaseProtocol, TakeoverOutcome};
pub use recovery::{
    RecoveryAction, RecoveryDecision, RecoveryError, RecoveryOptions, RecoveryPlan, plan_recovery,
    recovery_summary_json, recovery_summary_text,
};
pub use registry::ToolRegistry;
pub use replay::{
    ReplayError, ReplayFrame, ReplayOperation, ReplaySummary, ReplayTimeline, build_timeline,
    find_frame, render_timeline_text, summarize_timeline, timeline_json,
};
pub use scheduler::{BatchOutcome, ExecutionPolicy, Job, Scheduler, Termination};
pub use state::{EXECUTION_STATE_VERSION, ExecutionLifecycle, ExecutionState, OperationRunStatus};
pub use store::{
    CheckpointKind, CheckpointRecord, CheckpointRestoreOptions, ExecutionStateStore,
    FsExecutionStateStore, RestoredCheckpoint, StoreError,
};
pub use tool_gate::{
    ToolAccessDecision, ToolAccessDecisionKind, ToolConstraints, evaluate_tool_access,
};
// Re-exported so callers can create and pass cancellation tokens without
// adding `tokio-util` to their own manifest.
pub use tokio_util::sync::CancellationToken;
