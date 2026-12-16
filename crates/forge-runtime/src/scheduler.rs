//! The async scheduler: bounded concurrency, a task deadline and cancellation.
//!
//! The scheduling policy is **explicit** ([`ExecutionPolicy`]):
//!
//! | Mode         | Concurrency limit        | On failure            |
//! |--------------|--------------------------|-----------------------|
//! | `Sequential` | 1                        | stop (fail-fast)      |
//! | `Concurrent` | `max_concurrency` (≥ 1)  | keep going            |
//!
//! The scheduler does not analyse dependencies. Operations only run in parallel
//! when the task author chose `Concurrent`, which is a declaration that they
//! are independent.
//!
//! ## Rust notes
//!
//! * **Concepts**: `tokio::task::JoinSet`, `tokio::select!` (with `biased;`),
//!   `CancellationToken`, `HashMap` for task-id → index, `Option` slots,
//!   iterator adaptors (`zip`, `enumerate`).
//! * **Bounded concurrency without a semaphore**: a `JoinSet` is only refilled
//!   while `len() < limit`, so there are never more than `limit` Tokio tasks
//!   alive. The set *is* the bound. Sequential mode is the same code with
//!   `limit = 1`.
//! * **Why spawn at all**: `spawn` gives panic isolation (a panicking tool
//!   becomes a failed result, not a crashed runtime) and real parallelism on
//!   the multi-thread scheduler. It requires `'static` data, which is why jobs
//!   own `Arc<dyn Tool>`, an owned `Value`, and a cloned `Arc<PermissionSet>`.
//! * **Cancellation is cooperative-by-drop**: when the deadline passes or the
//!   token fires, the set is shut down. That *drops* each tool future at its
//!   next `.await`; the shell tool's `kill_on_drop` then kills child processes.
//! * **Result order**: results are stored in slots by job index, so the report
//!   always follows the task's operation order regardless of finish order.
//! * **Performance**: one task spawn and one boxed future per operation. That
//!   is microseconds, and only pays off for I/O-bound tools, which is the
//!   intended workload (see `benches/scheduling.rs`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use forge_core::{ExecutionMode, PermissionSet, Tool, ToolResult};
use serde_json::Value;
use tokio::task::{Id, JoinSet};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::executor::execute_one;

/// One prepared operation, owning everything it needs to run on its own task.
pub struct Job {
    /// Operation id (unique within the task).
    pub operation_id: String,
    /// The resolved tool.
    pub tool: Arc<dyn Tool>,
    /// The tool input.
    pub input: Value,
    /// Optional per-operation timeout.
    pub timeout_ms: Option<u64>,
    /// Optional retry policy.
    pub retry: Option<forge_core::RetryPolicy>,
}

/// How a batch of jobs is scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionPolicy {
    /// Maximum number of jobs running at once (at least 1).
    pub limit: usize,
    /// Stop starting new jobs after the first failure.
    pub fail_fast: bool,
}

impl ExecutionPolicy {
    /// The policy for `mode`, given the configured concurrency maximum.
    pub fn for_mode(mode: ExecutionMode, max_concurrency: usize) -> Self {
        match mode {
            ExecutionMode::Sequential => Self {
                limit: 1,
                fail_fast: true,
            },
            ExecutionMode::Concurrent => Self {
                limit: max_concurrency.max(1),
                fail_fast: false,
            },
        }
    }
}

/// Why a batch stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// Every job was executed (individual jobs may still have failed).
    Completed,
    /// Sequential mode stopped after a failure.
    FailedFast,
    /// The deadline passed.
    TimedOut,
    /// The cancellation token fired.
    Cancelled,
}

/// The outcome of [`Scheduler::run`].
#[derive(Debug)]
pub struct BatchOutcome {
    /// Exactly one result per submitted job, in submission order. Jobs that
    /// never finished are filled in with a failure explaining why.
    pub results: Vec<ToolResult>,
    /// Why the batch ended.
    pub termination: Termination,
}

/// Runs batches of jobs under an [`ExecutionPolicy`].
#[derive(Debug, Clone, Copy)]
pub struct Scheduler {
    max_concurrency: usize,
}

impl Scheduler {
    /// Creates a scheduler. A `max_concurrency` of 0 is treated as 1.
    pub fn new(max_concurrency: usize) -> Self {
        Self {
            max_concurrency: max_concurrency.max(1),
        }
    }

    /// The configured concurrency maximum for concurrent mode.
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    /// The number of operations that may run at once in `mode`.
    pub fn effective_concurrency(&self, mode: ExecutionMode) -> usize {
        ExecutionPolicy::for_mode(mode, self.max_concurrency).limit
    }

    /// Executes `jobs` until they finish, `deadline` passes, or `cancel` fires.
    pub async fn run(
        &self,
        jobs: Vec<Job>,
        mode: ExecutionMode,
        granted: &Arc<PermissionSet>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> BatchOutcome {
        let policy = ExecutionPolicy::for_mode(mode, self.max_concurrency);

        // Remember who each slot belongs to, so unfinished jobs can still be
        // reported by name after the jobs themselves have been moved away.
        let names: Vec<(String, String)> = jobs
            .iter()
            .map(|job| (job.operation_id.clone(), job.tool.name().to_owned()))
            .collect();

        let (slots, termination) =
            run_bounded(jobs, policy, granted, deadline, cancel, &names).await;

        let reason = match termination {
            Termination::Completed => "not executed",
            Termination::FailedFast => "skipped: an earlier operation failed",
            Termination::TimedOut => "not completed: the task timed out",
            Termination::Cancelled => "not completed: the task was cancelled",
        };
        let results = slots
            .into_iter()
            .zip(names)
            .map(|(slot, (operation_id, tool))| {
                slot.unwrap_or_else(|| {
                    ToolResult::failure(operation_id, tool, Duration::ZERO, reason)
                })
            })
            .collect();

        BatchOutcome {
            results,
            termination,
        }
    }
}

async fn run_bounded(
    jobs: Vec<Job>,
    policy: ExecutionPolicy,
    granted: &Arc<PermissionSet>,
    deadline: Instant,
    cancel: &CancellationToken,
    names: &[(String, String)],
) -> (Vec<Option<ToolResult>>, Termination) {
    let mut slots: Vec<Option<ToolResult>> = vec![None; jobs.len()];
    let mut pending = jobs.into_iter().enumerate();
    let mut running: JoinSet<(usize, ToolResult)> = JoinSet::new();
    let mut index_by_task: HashMap<Id, usize> = HashMap::new();
    let mut termination = Termination::Completed;

    loop {
        // Refill up to the limit. This is the concurrency bound.
        while running.len() < policy.limit {
            let Some((index, job)) = pending.next() else {
                break;
            };
            let granted = Arc::clone(granted);
            let cancel_for_job = cancel.clone();
            let handle = running.spawn(async move {
                let Job {
                    operation_id,
                    tool,
                    input,
                    timeout_ms,
                    retry,
                } = job;
                let result = execute_one(crate::executor::ExecuteRequest {
                    operation_id: &operation_id,
                    tool: tool.as_ref(),
                    input,
                    granted: &granted,
                    task_deadline: deadline,
                    op_timeout_ms: timeout_ms,
                    retry,
                    cancel: &cancel_for_job,
                })
                .await;
                (index, result)
            });
            index_by_task.insert(handle.id(), index);
        }

        if running.is_empty() {
            break; // nothing running and nothing left to start
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                termination = Termination::Cancelled;
                break;
            }
            () = sleep_until(deadline) => {
                termination = Termination::TimedOut;
                break;
            }
            joined = running.join_next_with_id() => {
                let failed = match joined {
                    Some(Ok((_task_id, (index, result)))) => {
                        let failed = !result.success;
                        slots[index] = Some(result);
                        failed
                    }
                    Some(Err(join_error)) => {
                        // The tool panicked (or its task was aborted). Report it
                        // against the right operation instead of crashing.
                        if let Some(&index) = index_by_task.get(&join_error.id()) {
                            let (operation_id, tool) = &names[index];
                            slots[index] = Some(ToolResult::failure(
                                operation_id.clone(),
                                tool.clone(),
                                Duration::ZERO,
                                if join_error.is_panic() {
                                    "tool panicked while executing"
                                } else {
                                    "tool task was aborted"
                                },
                            ));
                        }
                        true
                    }
                    None => false,
                };
                if failed && policy.fail_fast {
                    termination = Termination::FailedFast;
                    break;
                }
            }
        }
    }

    // Abort anything still running and wait until those futures are dropped, so
    // child processes are killed before we return.
    running.shutdown().await;
    (slots, termination)
}
