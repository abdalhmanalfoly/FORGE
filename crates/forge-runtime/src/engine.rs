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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use forge_core::{
    ExecutionMode, ExecutionReport, ForgeError, PermissionSet, Task, TaskStatus, Tool, ToolResult,
};
use serde_json::Value;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::events::{self, ProgressEvent};
use crate::executor::{ExecuteRequest, execute_one};
use crate::refs::resolve_input;
use crate::registry::ToolRegistry;
use crate::scheduler::{Scheduler, Termination};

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
        let mut known_ids = std::collections::HashSet::new();
        for operation in &task.operations {
            if !operation.id.is_empty() {
                known_ids.insert(operation.id.clone());
            }
        }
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

            let mut seen_dep = std::collections::HashSet::new();
            for dep in &operation.depends_on {
                if dep == &operation.id {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' cannot depend on itself",
                        operation.id
                    )));
                } else if !known_ids.contains(dep) {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' depends on unknown operation '{}'",
                        operation.id, dep
                    )));
                } else if !seen_dep.insert(dep.as_str()) {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' has duplicate dependency '{}'",
                        operation.id, dep
                    )));
                }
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

            // If input contains output references ({{op.output...}}), raw schema validation
            // may fail because placeholders are strings. Defer to runtime after resolution,
            // where resolved input is validated before execution.
            if !crate::refs::input_has_references(&operation.input) {
                if let Err(source) = tool.validate_input(&operation.input) {
                    issues.push(ForgeError::InvalidInput {
                        operation: operation.id.clone(),
                        source,
                    });
                }
            }
        }
        // Build effective dependencies (sequential mode adds implicit chain).
        let mut effective_deps: Vec<Vec<String>> = task
            .operations
            .iter()
            .map(|op| op.depends_on.clone())
            .collect();
        if task.mode == ExecutionMode::Sequential {
            for i in 1..task.operations.len() {
                let prev = task.operations[i - 1].id.clone();
                if !effective_deps[i].iter().any(|d| d == &prev) {
                    effective_deps[i].push(prev);
                }
            }
            // In sequential mode, an explicit dependency on a later operation conflicts
            // with the implicit execution chain and must be rejected clearly.
            let index_by_id: std::collections::HashMap<&str, usize> = task
                .operations
                .iter()
                .enumerate()
                .map(|(i, o)| (o.id.as_str(), i))
                .collect();
            for (i, op) in task.operations.iter().enumerate() {
                for dep in &op.depends_on {
                    if let Some(&dep_idx) = index_by_id.get(dep.as_str()) {
                        if dep_idx >= i {
                            issues.push(ForgeError::InvalidTask(format!(
                                "operation '{}' depends on later operation '{}' but task mode is sequential (conflicts with sequential execution order)",
                                op.id, dep
                            )));
                        }
                    }
                }
            }
        }

        // Dependency cycle detection on EFFECTIVE graph (includes implicit sequential edges).
        let mut indegree: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut dependents: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for op in &task.operations {
            indegree.entry(op.id.as_str()).or_insert(0);
            dependents.entry(op.id.as_str()).or_default();
        }
        let mut has_unknown_or_self_or_dup = false;
        for (op, dep_list) in task.operations.iter().zip(effective_deps.iter()) {
            let mut seen_dep = std::collections::HashSet::new();
            for dep in dep_list {
                if dep == &op.id || !known_ids.contains(dep) || !seen_dep.insert(dep.as_str()) {
                    has_unknown_or_self_or_dup = true;
                    continue;
                }
                *indegree.entry(op.id.as_str()).or_insert(0) += 1;
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(op.id.as_str());
            }
        }
        if !has_unknown_or_self_or_dup {
            let mut queue: std::collections::VecDeque<&str> = indegree
                .iter()
                .filter(|(_, d)| **d == 0)
                .map(|(id, _)| *id)
                .collect();
            let mut visited = 0usize;
            while let Some(id) = queue.pop_front() {
                visited += 1;
                if let Some(children) = dependents.get(id) {
                    for child in children {
                        if let Some(d) = indegree.get_mut(child) {
                            *d -= 1;
                            if *d == 0 {
                                queue.push_back(child);
                            }
                        }
                    }
                }
            }
            if visited != task.operations.len() {
                issues.push(ForgeError::InvalidTask(
                    "operation dependency graph contains a cycle (including sequential implicit dependencies)".into(),
                ));
            }
        }

        // Static reference validation (syntax + unknown op ids + dependency requirement).
        for op in &task.operations {
            let dep_set: std::collections::HashSet<&str> =
                op.depends_on.iter().map(String::as_str).collect();
            for ref_id in crate::refs::referenced_op_ids(&op.input) {
                if !known_ids.contains(&ref_id) {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' references unknown operation '{}'",
                        op.id, ref_id
                    )));
                } else if !dep_set.contains(ref_id.as_str()) {
                    issues.push(ForgeError::InvalidTask(format!(
                        "operation '{}' references output of '{}' but does not declare it in depends_on",
                        op.id, ref_id
                    )));
                }
            }
            // Dry resolve to catch malformed/invalid reference syntax. Missing outputs are runtime.
            let empty: std::collections::HashMap<String, serde_json::Value> =
                std::collections::HashMap::new();
            if let Err(e) = crate::refs::resolve_input(&op.id, &op.input, &empty, &known_ids) {
                let msg = e.to_string();
                if msg.contains("malformed reference") || msg.contains("invalid reference") {
                    issues.push(ForgeError::InvalidTask(msg));
                }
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

    /// Runs `task` and emits structured progress events to `events`.
    ///
    /// A closed/disconnected receiver never fails the task.
    pub async fn run_with_events(
        &self,
        task: &mut Task,
        events: tokio::sync::mpsc::UnboundedSender<ProgressEvent>,
    ) -> Result<ExecutionReport, ForgeError> {
        self.run_with_cancel_and_events(task, &CancellationToken::new(), events)
            .await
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
        self.run_impl(task, cancel, None).await
    }

    /// Runs `task` with both cancellation and progress observation.
    ///
    /// This is the combined form used by the CLI, which needs Ctrl-C
    /// cancellation and live progress at the same time. Closing the event
    /// receiver never fails the task.
    ///
    /// # Errors
    /// See [`run`](Self::run).
    pub async fn run_with_cancel_and_events(
        &self,
        task: &mut Task,
        cancel: &CancellationToken,
        events: tokio::sync::mpsc::UnboundedSender<ProgressEvent>,
    ) -> Result<ExecutionReport, ForgeError> {
        self.run_impl(task, cancel, Some(events)).await
    }

    async fn run_impl(
        &self,
        task: &mut Task,
        cancel: &CancellationToken,
        events: Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>,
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

        task.transition(TaskStatus::Running)?;
        let started = Instant::now();
        let deadline = started + task.timeout();
        let concurrency = self.scheduler.effective_concurrency(task.mode);
        info!(
            task_id = %task.id,
            name = %task.name,
            mode = %task.mode,
            operations = task.operations.len(),
            concurrency,
            "task started"
        );

        events::emit(
            &events,
            ProgressEvent::TaskStarted {
                task_id: task.id,
                task_name: task.name.clone(),
                mode: task.mode,
                operation_count: task.operations.len(),
            },
        );

        let outcome = self
            .run_dag(task, deadline, cancel, concurrency, events.clone())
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
        let report = ExecutionReport::new(task, status, concurrency, total, outcome.results, error);
        events::emit(
            &events,
            ProgressEvent::TaskFinished {
                task_id: task.id,
                status,
                total_duration_ms: report.total_duration_ms as u64,
                succeeded: report.summary.succeeded,
                failed: report.summary.failed,
            },
        );
        Ok(report)
    }

    async fn run_dag(
        &self,
        task: &Task,
        deadline: Instant,
        cancel: &CancellationToken,
        concurrency: usize,
        events: Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>,
    ) -> crate::scheduler::BatchOutcome {
        // Effective dependencies. Sequential mode adds an implicit chain while honoring explicit deps.
        let mut deps: Vec<Vec<String>> = task
            .operations
            .iter()
            .map(|op| op.depends_on.clone())
            .collect();
        if task.mode == ExecutionMode::Sequential {
            for i in 1..task.operations.len() {
                let prev = task.operations[i - 1].id.clone();
                if !deps[i].iter().any(|d| d == &prev) {
                    deps[i].push(prev);
                }
            }
        }

        let n = task.operations.len();
        let id_to_index: HashMap<String, usize> = task
            .operations
            .iter()
            .enumerate()
            .map(|(i, op)| (op.id.clone(), i))
            .collect();
        let known_ops: HashSet<String> = id_to_index.keys().cloned().collect();

        let mut indegree: Vec<usize> = vec![0; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, dep_list) in deps.iter().enumerate() {
            let mut seen = HashSet::new();
            for dep in dep_list {
                if !seen.insert(dep.clone()) {
                    continue;
                }
                if let Some(&j) = id_to_index.get(dep) {
                    indegree[i] += 1;
                    dependents[j].push(i);
                }
            }
        }

        let mut results: Vec<Option<ToolResult>> = vec![None; n];
        let mut outputs: HashMap<String, Value> = HashMap::new();
        let mut blocked_reason: Vec<Option<String>> = vec![None; n];
        // Every operation gets exactly one started/finished pair, including
        // pre-spawn failures and skips that never reach a tool future.
        let mut started: Vec<bool> = vec![false; n];
        let mut ready: VecDeque<usize> = VecDeque::new();
        for (i, deg) in indegree.iter().enumerate() {
            if *deg == 0 {
                ready.push_back(i);
            }
        }

        let mut running: JoinSet<(usize, ToolResult)> = JoinSet::new();
        let mut index_by_task: HashMap<tokio::task::Id, usize> = HashMap::new();
        let mut termination = Termination::Completed;
        let limit = concurrency.max(1);

        loop {
            while running.len() < limit {
                let Some(idx) = ready.pop_front() else {
                    break;
                };
                if results[idx].is_some() {
                    continue;
                }
                let op = &task.operations[idx];
                let tool = match self.registry.get(&op.tool) {
                    Some(t) => Arc::clone(t),
                    None => {
                        let r = ToolResult::failure(
                            op.id.clone(),
                            op.tool.clone(),
                            Duration::ZERO,
                            format!("unknown tool '{}'", op.tool),
                        );
                        emit_started_once(&events, task.id, op, &mut started[idx]);
                        emit_finished(&events, task.id, &r, false);
                        results[idx] = Some(r);
                        propagate_skip(
                            idx,
                            &dependents,
                            &task.operations,
                            &mut SkipState {
                                results: &mut results,
                                blocked_reason: &mut blocked_reason,
                                indegree: &mut indegree,
                                started: &mut started,
                            },
                            &events,
                            task.id,
                        );
                        continue;
                    }
                };

                let resolved_input = match resolve_input(&op.id, &op.input, &outputs, &known_ops) {
                    Ok(v) => v,
                    Err(e) => {
                        let r = ToolResult::failure(
                            op.id.clone(),
                            op.tool.clone(),
                            Duration::ZERO,
                            e.to_string(),
                        );
                        emit_started_once(&events, task.id, op, &mut started[idx]);
                        emit_finished(&events, task.id, &r, false);
                        results[idx] = Some(r);
                        propagate_skip(
                            idx,
                            &dependents,
                            &task.operations,
                            &mut SkipState {
                                results: &mut results,
                                blocked_reason: &mut blocked_reason,
                                indegree: &mut indegree,
                                started: &mut started,
                            },
                            &events,
                            task.id,
                        );
                        continue;
                    }
                };
                // Re-validate resolved input before execution (dependency outputs are untrusted).
                if let Err(e) = tool.validate_input(&resolved_input) {
                    let r = ToolResult::failure(
                        op.id.clone(),
                        tool.name().to_owned(),
                        Duration::ZERO,
                        format!("invalid input after reference resolution: {e}"),
                    );
                    emit_started_once(&events, task.id, op, &mut started[idx]);
                    emit_finished(&events, task.id, &r, false);
                    results[idx] = Some(r);
                    propagate_skip(
                        idx,
                        &dependents,
                        &task.operations,
                        &mut SkipState {
                            results: &mut results,
                            blocked_reason: &mut blocked_reason,
                            indegree: &mut indegree,
                            started: &mut started,
                        },
                        &events,
                        task.id,
                    );
                    continue;
                }

                let granted = Arc::clone(&self.permissions);
                let cancel_for_job = cancel.clone();
                let op_id = op.id.clone();
                let timeout_ms = op.timeout_ms;
                let retry = op.retry;
                emit_started_once(&events, task.id, op, &mut started[idx]);
                let handle = running.spawn(async move {
                    let result = execute_one(ExecuteRequest {
                        operation_id: &op_id,
                        tool: tool.as_ref(),
                        input: resolved_input,
                        granted: &granted,
                        task_deadline: deadline,
                        op_timeout_ms: timeout_ms,
                        retry,
                        cancel: &cancel_for_job,
                    })
                    .await;
                    (idx, result)
                });
                index_by_task.insert(handle.id(), idx);
            }

            if running.is_empty() {
                // No ready/running operations but some are unfinished: invalid effective graph
                // (cycle/deadlock) or missing propagation. Fail clearly.
                let deadlock = results.iter().any(|r| r.is_none())
                    && blocked_reason.iter().all(|r| r.is_none());
                for (i, slot) in results.iter_mut().enumerate() {
                    if slot.is_none() {
                        let reason = blocked_reason[i].clone().unwrap_or_else(|| {
                            if deadlock {
                                "not executed: invalid effective dependency graph (no ready operations)".to_string()
                            } else {
                                "not executed: dependency chain did not complete".to_string()
                            }
                        });
                        let op = &task.operations[i];
                        let r = ToolResult::failure(
                            op.id.clone(),
                            op.tool.clone(),
                            Duration::ZERO,
                            reason,
                        );
                        // These operations were never scheduled; report a
                        // paired start/finish so observers can track them.
                        emit_started_once(&events, task.id, op, &mut started[i]);
                        emit_finished(&events, task.id, &r, true);
                        *slot = Some(r);
                    }
                }
                break;
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => { termination = Termination::Cancelled; break; }
                _ = tokio::time::sleep_until(deadline) => { termination = Termination::TimedOut; break; }
                joined = running.join_next_with_id() => {
                    match joined {
                        Some(Ok((_task_id, (idx, result)))) => {
                            let success = result.success;
                            if success { outputs.insert(task.operations[idx].id.clone(), result.output.clone()); }
                            emit_finished(&events, task.id, &result, false);
                            results[idx] = Some(result);
                            if success {
                                for &dep_idx in &dependents[idx] {
                                    if results[dep_idx].is_some() { continue; }
                                    if indegree[dep_idx] > 0 { indegree[dep_idx] -= 1; }
                                    if indegree[dep_idx] == 0 && blocked_reason[dep_idx].is_none() {
                                        ready.push_back(dep_idx);
                                    }
                                }
                            } else {
                                propagate_skip(
                                    idx,
                                    &dependents,
                                    &task.operations,
                                    &mut SkipState {
                                        results: &mut results,
                                        blocked_reason: &mut blocked_reason,
                                        indegree: &mut indegree,
                                        started: &mut started,
                                    },
                                    &events,
                                    task.id,
                                );
                            }
                        }
                        Some(Err(join_error)) => {
                            let id = join_error.id();
                            if let Some(&idx) = index_by_task.get(&id) {
                                let op = &task.operations[idx];
                                let msg = if join_error.is_panic() { "tool panicked while executing" } else { "tool task was aborted" };
                                let r = ToolResult::failure(op.id.clone(), op.tool.clone(), Duration::ZERO, msg);
                                emit_finished(&events, task.id, &r, false);
                                results[idx] = Some(r);
                                propagate_skip(
                                    idx,
                                    &dependents,
                                    &task.operations,
                                    &mut SkipState {
                                        results: &mut results,
                                        blocked_reason: &mut blocked_reason,
                                        indegree: &mut indegree,
                                        started: &mut started,
                                    },
                                    &events,
                                    task.id,
                                );
                            } else {
                                warn!(error = %join_error, "task join error for unknown operation");
                            }
                        }
                        None => {}
                    }
                }
            }
        }

        if termination != Termination::Completed {
            running.abort_all();
            while let Some(joined) = running.join_next_with_id().await {
                match joined {
                    Ok((_id, (idx, result))) => {
                        if results[idx].is_none() {
                            emit_finished(&events, task.id, &result, false);
                            results[idx] = Some(result);
                        }
                    }
                    Err(join_error) => {
                        let jid = join_error.id();
                        if let Some(&idx) = index_by_task.get(&jid) {
                            if results[idx].is_none() {
                                let op = &task.operations[idx];
                                let msg = if join_error.is_panic() {
                                    "tool panicked while executing"
                                } else {
                                    match termination {
                                        Termination::Cancelled => {
                                            "not completed: the task was cancelled"
                                        }
                                        Termination::TimedOut => {
                                            "not completed: the task timed out"
                                        }
                                        _ => "tool task was aborted",
                                    }
                                };
                                let r = ToolResult::failure(
                                    op.id.clone(),
                                    op.tool.clone(),
                                    Duration::ZERO,
                                    msg,
                                );
                                emit_finished(&events, task.id, &r, false);
                                results[idx] = Some(r);
                            }
                        }
                    }
                }
            }
        }

        // Fill any unfinished operations.
        for (i, slot) in results.iter_mut().enumerate() {
            if slot.is_none() {
                let reason = blocked_reason[i]
                    .clone()
                    .unwrap_or_else(|| match termination {
                        Termination::Cancelled => {
                            "not completed: the task was cancelled".to_string()
                        }
                        Termination::TimedOut => "not completed: the task timed out".to_string(),
                        _ => "not executed: dependency chain did not complete".to_string(),
                    });
                let op = &task.operations[i];
                let skipped = reason.contains("skipped");
                let r = ToolResult::failure(op.id.clone(), op.tool.clone(), Duration::ZERO, reason);
                emit_started_once(&events, task.id, op, &mut started[i]);
                emit_finished(&events, task.id, &r, skipped);
                *slot = Some(r);
            }
        }

        let results = results
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                r.unwrap_or_else(|| {
                    let op = &task.operations[i];
                    ToolResult::failure(
                        op.id.clone(),
                        op.tool.clone(),
                        Duration::ZERO,
                        "not executed".to_string(),
                    )
                })
            })
            .collect();

        crate::scheduler::BatchOutcome {
            results,
            termination,
        }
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

/// Emits at most one `OperationStarted` for an operation, even when it fails
/// before a tool future is spawned or is skipped by dependency propagation.
fn emit_started_once(
    events: &Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>,
    task_id: Uuid,
    op: &forge_core::Operation,
    already_started: &mut bool,
) {
    if *already_started {
        return;
    }
    *already_started = true;
    events::emit(
        events,
        ProgressEvent::OperationStarted {
            task_id,
            operation_id: op.id.clone(),
            tool: op.tool.clone(),
        },
    );
}

fn emit_finished(
    events: &Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>,
    task_id: Uuid,
    result: &ToolResult,
    skipped: bool,
) {
    events::emit(
        events,
        ProgressEvent::OperationFinished {
            task_id,
            operation_id: result.operation_id.clone(),
            tool: result.tool.clone(),
            success: result.success,
            duration_ms: result.duration_ms as u64,
            attempts: result.attempts,
            error_kind: result
                .error
                .as_deref()
                .map(events::redact_error)
                .map(str::to_owned),
            skipped,
        },
    );
}

/// The mutable scheduler state touched when a failure blocks dependents.
struct SkipState<'a> {
    results: &'a mut [Option<ToolResult>],
    blocked_reason: &'a mut [Option<String>],
    indegree: &'a mut [usize],
    started: &'a mut [bool],
}

fn propagate_skip(
    failed_idx: usize,
    dependents: &[Vec<usize>],
    ops: &[forge_core::Operation],
    state: &mut SkipState<'_>,
    events: &Option<tokio::sync::mpsc::UnboundedSender<ProgressEvent>>,
    task_id: Uuid,
) {
    let failed_id = ops[failed_idx].id.clone();
    // BFS over transitive dependents
    let mut queue: VecDeque<usize> = VecDeque::new();
    for &d in &dependents[failed_idx] {
        queue.push_back(d);
    }
    while let Some(idx) = queue.pop_front() {
        if state.results[idx].is_some() {
            continue;
        }
        // Keep legacy-compatible wording ("earlier operation failed") while also naming dependency.
        let reason = format!(
            "skipped: an earlier operation failed (dependency '{}' did not succeed)",
            failed_id
        );
        if state.blocked_reason[idx].is_none() {
            state.blocked_reason[idx] = Some(reason.clone());
        }
        let op = &ops[idx];
        let r = ToolResult::failure(
            op.id.clone(),
            op.tool.clone(),
            Duration::ZERO,
            state.blocked_reason[idx].clone().unwrap(),
        );
        emit_started_once(events, task_id, op, &mut state.started[idx]);
        emit_finished(events, task_id, &r, true);
        state.results[idx] = Some(r);
        for &child in &dependents[idx] {
            if state.results[child].is_none() {
                if state.blocked_reason[child].is_none() {
                    state.blocked_reason[child] = Some(format!(
                        "skipped: an earlier operation failed (dependency '{}' did not succeed)",
                        failed_id
                    ));
                }
                queue.push_back(child);
            }
        }
        state.indegree[idx] = 0;
    }
}
