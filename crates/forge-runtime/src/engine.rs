//! [`ForgeEngine`]: validate → schedule → report.
//!
//! The engine owns a [`ToolRegistry`], the granted [`PermissionSet`] and a
//! [`Scheduler`]. It contains no tool-specific code.
//!
//! ## Rust notes
//!
//! * **Ownership**: `run` takes `&mut Task` so the engine can advance the
//!   task's status in place and the caller sees the final state afterwards.
//!   The engine itself is used through `&self` (it is immutable after set-up),
//!   so one engine can run many tasks, even concurrently, with no locking.
//! * **Where `Arc` is needed**: the granted permissions are wrapped in an
//!   `Arc<PermissionSet>` because every spawned job needs its own handle.
//!   Nothing is wrapped in a `Mutex`: all shared data is read-only.
//! * **Why a clone of each operation's input**: spawned jobs must own their
//!   data (`'static`), while the task must stay intact for the caller and the
//!   report. Cloning the (small) JSON `Value` is the honest price; the tool
//!   `Arc`s are cloned by reference count only.
//! * **Errors**: pre-flight problems are returned as
//!   [`ForgeError::Rejected`] (all issues at once). Runtime problems inside a
//!   tool never abort the run; they become failed [`ToolResult`]s.
//! * **State machine**: every status change goes through [`Task::transition`].
//! * **Async**: `run` is `async` because it awaits the scheduler (I/O-bound
//!   tools, timers and cancellation).

use std::sync::Arc;

use forge_core::{ExecutionReport, ForgeError, PermissionSet, Task, TaskStatus, Tool, ToolResult};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::registry::ToolRegistry;
use crate::scheduler::{Job, Scheduler, Termination};

/// Upper bound on operations per task, to keep memory use predictable.
pub const MAX_OPERATIONS_PER_TASK: usize = 1_000;
/// Upper bound on a task timeout (one hour).
pub const MAX_TIMEOUT_MS: u64 = 3_600_000;

/// Engine settings. The defaults are safe: read-only permissions and a
/// concurrency limit of 4.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Permissions granted to every task this engine runs.
    pub permissions: PermissionSet,
    /// Maximum parallel operations in `concurrent` mode.
    pub max_concurrency: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            permissions: PermissionSet::default(),
            max_concurrency: 4,
        }
    }
}

/// The runtime entry point.
pub struct ForgeEngine {
    registry: ToolRegistry,
    permissions: Arc<PermissionSet>,
    scheduler: Scheduler,
}

impl ForgeEngine {
    /// Creates an engine from a populated registry.
    pub fn new(registry: ToolRegistry, config: EngineConfig) -> Self {
        Self {
            registry,
            permissions: Arc::new(config.permissions),
            scheduler: Scheduler::new(config.max_concurrency),
        }
    }

    /// Registers one more tool. The engine code does not change when tools do.
    ///
    /// # Errors
    /// [`ForgeError::DuplicateTool`] if the name is already registered.
    pub fn register<T: Tool + 'static>(&mut self, tool: T) -> Result<(), ForgeError> {
        self.registry.register(tool)
    }

    /// The registered tools.
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// The permissions granted to tasks.
    pub fn permissions(&self) -> &PermissionSet {
        &self.permissions
    }

    /// The scheduler (for reporting the effective concurrency).
    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    /// Checks a task without executing anything and returns **every** problem
    /// found (an empty list means the task is valid).
    ///
    /// Checks: task shape (name, operation count, timeout, unique ids), tool
    /// resolution, permissions, and each tool's own input validation.
    pub fn validate(&self, task: &Task) -> Vec<ForgeError> {
        let mut issues = Vec::new();

        if task.name.trim().is_empty() {
            issues.push(ForgeError::InvalidTask(
                "task name must not be empty".into(),
            ));
        }
        if task.operations.is_empty() {
            issues.push(ForgeError::InvalidTask(
                "task must contain at least one operation".into(),
            ));
        }
        if task.operations.len() > MAX_OPERATIONS_PER_TASK {
            issues.push(ForgeError::InvalidTask(format!(
                "task has {} operations; the limit is {MAX_OPERATIONS_PER_TASK}",
                task.operations.len()
            )));
        }
        if task.timeout_ms == 0 || task.timeout_ms > MAX_TIMEOUT_MS {
            issues.push(ForgeError::InvalidTask(format!(
                "timeout_ms must be between 1 and {MAX_TIMEOUT_MS}"
            )));
        }

        let mut seen_ids = std::collections::HashSet::new();
        for operation in &task.operations {
            if operation.id.is_empty() {
                issues.push(ForgeError::InvalidTask(
                    "operation ids must not be empty".into(),
                ));
            } else if !seen_ids.insert(operation.id.as_str()) {
                issues.push(ForgeError::InvalidTask(format!(
                    "duplicate operation id '{}'",
                    operation.id
                )));
            }

            if let Some(timeout_ms) = operation.timeout_ms {
                if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' timeout_ms must be between 1 and {MAX_TIMEOUT_MS}",
                        operation.id
                    )));
                }
                // An operation timeout larger than the task timeout is allowed;
                // the effective deadline is min(task deadline, op deadline).
            }

            let Some(tool) = self.registry.get(&operation.tool) else {
                issues.push(ForgeError::UnknownTool(operation.tool.clone()));
                continue;
            };

            if let Some(retry) = operation.retry {
                if retry.max > 10 {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' retry.max must be <= 10",
                        operation.id
                    )));
                }
                if retry.backoff_ms > MAX_TIMEOUT_MS {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' retry.backoff_ms must be <= {MAX_TIMEOUT_MS}",
                        operation.id
                    )));
                }
                // Safety policy: retries are opt-in, but side-effecting operations
                // (filesystem_write/shell_execution) are rejected by default.
                let side_effecting = tool.required_permissions().iter().any(|p| {
                    matches!(
                        p,
                        forge_core::Permission::FilesystemWrite
                            | forge_core::Permission::ShellExecution
                    )
                });
                if side_effecting {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' configures retry for side-effecting tool '{}'; retries are disabled for side-effecting tools in v1.1",
                        operation.id, operation.tool
                    )));
                }
            }

            let missing = self.permissions.missing(tool.required_permissions());
            if !missing.is_empty() {
                issues.push(ForgeError::PermissionDenied {
                    tool: operation.tool.clone(),
                    missing,
                });
            }

            if let Err(source) = tool.validate_input(&operation.input) {
                issues.push(ForgeError::InvalidInput {
                    operation: operation.id.clone(),
                    source,
                });
            }
        }
        issues
    }

    /// Runs `task` to completion.
    ///
    /// # Errors
    /// * [`ForgeError::InvalidTransition`]: the task is not `Pending`.
    /// * [`ForgeError::Rejected`]: pre-flight validation failed; nothing ran
    ///   and the task is marked `Failed`.
    ///
    /// Failures *inside* tools are not errors here: they appear in the report.
    pub async fn run(&self, task: &mut Task) -> Result<ExecutionReport, ForgeError> {
        self.run_with_cancel(task, &CancellationToken::new()).await
    }

    /// Like [`run`](Self::run), but stops early when `cancel` is triggered
    /// (the task then ends as `Cancelled`).
    ///
    /// # Errors
    /// See [`run`](Self::run).
    pub async fn run_with_cancel(
        &self,
        task: &mut Task,
        cancel: &CancellationToken,
    ) -> Result<ExecutionReport, ForgeError> {
        if task.status != TaskStatus::Pending {
            return Err(ForgeError::InvalidTransition {
                from: task.status,
                to: TaskStatus::Running,
            });
        }

        let issues = self.validate(task);
        if !issues.is_empty() {
            warn!(task_id = %task.id, issues = issues.len(), "task rejected");
            task.transition(TaskStatus::Failed)?;
            return Err(ForgeError::Rejected(issues));
        }

        let jobs = match self.prepare_jobs(task) {
            Ok(jobs) => jobs,
            Err(error) => {
                task.transition(TaskStatus::Failed)?;
                return Err(error);
            }
        };

        task.transition(TaskStatus::Running)?;
        let started = Instant::now();
        let deadline = started + task.timeout();
        let concurrency = self.scheduler.effective_concurrency(task.mode);
        info!(
            task_id = %task.id,
            name = %task.name,
            mode = %task.mode,
            operations = jobs.len(),
            concurrency,
            "task started"
        );

        let outcome = self
            .scheduler
            .run(jobs, task.mode, &self.permissions, deadline, cancel)
            .await;

        let (status, error) = match outcome.termination {
            Termination::Cancelled => {
                (TaskStatus::Cancelled, Some("task was cancelled".to_owned()))
            }
            Termination::TimedOut => (
                TaskStatus::Failed,
                Some(format!("task timed out after {} ms", task.timeout_ms)),
            ),
            Termination::Completed | Termination::FailedFast => {
                if outcome.results.iter().all(|r: &ToolResult| r.success) {
                    (TaskStatus::Completed, None)
                } else {
                    (TaskStatus::Failed, None)
                }
            }
        };
        task.transition(status)?;

        let total = started.elapsed();
        debug!(task_id = %task.id, %status, ?total, "task finished");
        Ok(ExecutionReport::new(
            task,
            status,
            concurrency,
            total,
            outcome.results,
            error,
        ))
    }

    /// Resolves each operation's tool and clones its input into an owned [`Job`].
    fn prepare_jobs(&self, task: &Task) -> Result<Vec<Job>, ForgeError> {
        task.operations
            .iter()
            .map(|operation| {
                let tool = self
                    .registry
                    .get(&operation.tool)
                    .ok_or_else(|| ForgeError::UnknownTool(operation.tool.clone()))?;
                Ok(Job {
                    operation_id: operation.id.clone(),
                    tool: Arc::clone(tool),
                    input: operation.input.clone(),
                    timeout_ms: operation.timeout_ms,
                    retry: operation.retry,
                })
            })
            .collect()
    }
}

impl std::fmt::Debug for ForgeEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeEngine")
            .field("tools", &self.registry)
            .field("permissions", &self.permissions)
            .field("scheduler", &self.scheduler)
            .finish()
    }
}
