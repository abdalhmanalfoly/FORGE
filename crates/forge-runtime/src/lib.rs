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

pub mod engine;
pub mod events;
pub mod executor;
pub mod history;
pub mod refs;
pub mod registry;
pub mod scheduler;

pub use engine::{EngineConfig, ForgeEngine};
pub use events::ProgressEvent;
pub use history::{HistoryError, HistoryRecord, HistoryStore, HistoryTask};
pub use registry::ToolRegistry;
pub use scheduler::{BatchOutcome, ExecutionPolicy, Job, Scheduler, Termination};
// Re-exported so callers can create and pass cancellation tokens without
// adding `tokio-util` to their own manifest.
pub use tokio_util::sync::CancellationToken;
