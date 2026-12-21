//! Integration tests for the engine, scheduler and registry.
//!
//! Timing-sensitive tests use Tokio's **paused clock** (`start_paused = true`):
//! virtual time advances instantly whenever every task is idle, so a "100 ms"
//! sleep costs no real time and the assertions below are exact and
//! deterministic rather than "roughly, on a quiet machine".

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use forge_core::{
    ExecutionMode, ForgeError, Operation, Permission, PermissionSet, Task, TaskStatus, ToolError,
    TypedTool,
};
use forge_runtime::{
    CancellationToken, CheckpointKind, EngineConfig, ExecutionLifecycle, ExecutionStateStore,
    ForgeEngine, FsExecutionStateStore, OperationRunStatus, ToolRegistry, executor,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Test tools
// ---------------------------------------------------------------------------

/// Shared counters so tests can observe what the scheduler did.
#[derive(Clone, Default)]
struct Probe {
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    started: Arc<AtomicUsize>,
}

impl Probe {
    fn max(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }
    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }
}

#[derive(Deserialize, JsonSchema)]
struct SleepInput {
    millis: u64,
}

/// Sleeps on Tokio's clock and records how many sleeps overlap.
struct SleepTool(Probe);

impl TypedTool for SleepTool {
    const NAME: &'static str = "sleep";
    const DESCRIPTION: &'static str = "Sleeps";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = SleepInput;
    type Output = u64;

    async fn run(&self, input: SleepInput) -> Result<u64, ToolError> {
        let probe = &self.0;
        probe.started.fetch_add(1, Ordering::SeqCst);
        let now = probe.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        probe.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(input.millis)).await;
        probe.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(input.millis)
    }
}

/// Always fails with a typed error.
struct FailTool;

impl TypedTool for FailTool {
    const NAME: &'static str = "fail";
    const DESCRIPTION: &'static str = "Always fails";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = Value;
    type Output = Value;

    async fn run(&self, _input: Value) -> Result<Value, ToolError> {
        Err(ToolError::InvalidInput("deliberate failure".into()))
    }
}

/// Panics, to prove panics are isolated.
struct PanicTool;

impl TypedTool for PanicTool {
    const NAME: &'static str = "panic";
    const DESCRIPTION: &'static str = "Panics";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = Value;
    type Output = Value;

    async fn run(&self, _input: Value) -> Result<Value, ToolError> {
        panic!("deliberate panic from PanicTool");
    }
}

/// Needs a permission the default configuration does not grant.
struct WriteTool(Probe);

impl TypedTool for WriteTool {
    const NAME: &'static str = "write";
    const DESCRIPTION: &'static str = "Pretends to write";
    const PERMISSIONS: &'static [Permission] = &[Permission::FilesystemWrite];
    type Input = Value;
    type Output = Value;

    async fn run(&self, _input: Value) -> Result<Value, ToolError> {
        self.0.started.fetch_add(1, Ordering::SeqCst);
        Ok(json!("written"))
    }
}

fn engine_with(max_concurrency: usize, permissions: PermissionSet) -> (ForgeEngine, Probe) {
    let probe = Probe::default();
    let mut registry = ToolRegistry::new();
    registry.register(SleepTool(probe.clone())).unwrap();
    registry.register(FailTool).unwrap();
    registry.register(PanicTool).unwrap();
    registry.register(WriteTool(probe.clone())).unwrap();
    let engine = ForgeEngine::new(
        registry,
        EngineConfig {
            permissions,
            max_concurrency,
        },
    );
    (engine, probe)
}

fn engine(max_concurrency: usize) -> (ForgeEngine, Probe) {
    engine_with(max_concurrency, PermissionSet::default())
}

fn sleeps(count: usize, millis: u64, mode: ExecutionMode) -> Task {
    let operations = (0..count)
        .map(|_| Operation::new("sleep", json!({ "millis": millis })))
        .collect();
    Task::new("sleeps", operations).with_mode(mode)
}

// ---------------------------------------------------------------------------
// Registration and lookup
// ---------------------------------------------------------------------------

#[test]
fn tools_can_be_registered_and_listed_in_name_order() {
    let (engine, _) = engine(2);
    let names: Vec<_> = engine
        .registry()
        .iter()
        .map(|t| t.name().to_owned())
        .collect();
    assert_eq!(names, ["fail", "panic", "sleep", "write"]);
    assert_eq!(engine.registry().len(), 4);
    assert!(!engine.registry().is_empty());
    assert!(engine.registry().get("sleep").is_some());
    assert!(engine.registry().get("nope").is_none());
}

#[test]
fn duplicate_registration_is_rejected_and_keeps_the_original() {
    let (mut engine, _) = engine(2);
    let err = engine.register(FailTool).unwrap_err();
    assert!(matches!(err, ForgeError::DuplicateTool(name) if name == "fail"));
    assert_eq!(engine.registry().len(), 4);
}

#[test]
fn tools_can_be_added_after_the_engine_is_built() {
    let mut engine = ForgeEngine::new(ToolRegistry::new(), EngineConfig::default());
    assert!(engine.registry().is_empty());
    engine.register(FailTool).unwrap();
    assert_eq!(engine.registry().len(), 1);
}

// ---------------------------------------------------------------------------
// Validation and rejection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_tool_is_rejected_before_execution() {
    let (engine, probe) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1})),
            Operation::new("does_not_exist", Value::Null),
        ],
    );
    let issues = engine.validate(&task);
    assert!(
        matches!(issues.as_slice(), [ForgeError::UnknownTool(name)] if name == "does_not_exist"),
        "{issues:?}"
    );

    let err = engine.run(&mut task).await.unwrap_err();
    assert!(matches!(err, ForgeError::Rejected(_)), "{err}");
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(probe.started(), 0, "nothing may run when validation fails");
}

#[tokio::test]
async fn unauthorised_tool_is_rejected_before_execution() {
    let (engine, probe) = engine(2); // read-only by default
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1})),
            Operation::new("write", Value::Null),
        ],
    );
    let issues = engine.validate(&task);
    assert!(
        matches!(
            issues.as_slice(),
            [ForgeError::PermissionDenied { tool, missing }]
                if tool == "write" && missing == &[Permission::FilesystemWrite]
        ),
        "{issues:?}"
    );

    let err = engine.run(&mut task).await.unwrap_err();
    assert!(matches!(err, ForgeError::Rejected(_)), "{err}");
    assert!(err.to_string().contains("filesystem_write"), "{err}");
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(
        probe.started(),
        0,
        "the allowed `sleep` must not run either"
    );
}

#[tokio::test]
async fn granting_the_permission_allows_the_same_task() {
    let mut permissions = PermissionSet::default();
    permissions.grant(Permission::FilesystemWrite);
    let (engine, probe) = engine_with(2, permissions);
    let mut task = Task::new("t", vec![Operation::new("write", Value::Null)]);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    assert_eq!(probe.started(), 1);
}

#[tokio::test]
async fn executor_rechecks_permissions_on_its_own() {
    // Defence in depth: even if the engine's validation were bypassed, the
    // executor refuses to run a tool whose permissions are not granted.
    let probe = Probe::default();
    let tool = WriteTool(probe.clone());
    let result = executor::execute_one(executor::ExecuteRequest {
        operation_id: "op-1",
        tool: &tool,
        input: Value::Null,
        granted: &PermissionSet::none(),
        task_deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        op_timeout_ms: None,
        retry: None,
        cancel: &CancellationToken::new(),
    })
    .await;
    assert!(!result.success);
    assert!(
        result
            .error
            .as_deref()
            .unwrap()
            .contains("filesystem_write")
    );
    assert_eq!(probe.started(), 0);
}

#[test]
fn validation_reports_every_problem_at_once() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "  ",
        vec![
            Operation::new("sleep", json!({"millis": "not a number"})).with_id("dup"),
            Operation::new("nope", Value::Null).with_id("dup"),
        ],
    );
    task.timeout_ms = 0;
    let text: Vec<String> = engine
        .validate(&task)
        .iter()
        .map(ToString::to_string)
        .collect();
    let all = text.join("\n");
    assert!(all.contains("task name must not be empty"), "{all}");
    assert!(all.contains("timeout_ms"), "{all}");
    assert!(all.contains("duplicate operation id 'dup'"), "{all}");
    assert!(all.contains("invalid input"), "{all}");
    assert!(all.contains("unknown tool 'nope'"), "{all}");
}

#[test]
fn an_empty_task_is_invalid() {
    let (engine, _) = engine(2);
    let task = Task::new("empty", vec![]);
    let all: String = engine
        .validate(&task)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(all.contains("at least one operation"), "{all}");
}

// ---------------------------------------------------------------------------
// Status transitions
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn successful_task_goes_pending_to_completed() {
    let (engine, _) = engine(2);
    let mut task = sleeps(2, 10, ExecutionMode::Sequential);
    assert_eq!(task.status, TaskStatus::Pending);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(report.status, TaskStatus::Completed);
    assert_eq!(report.summary.succeeded, 2);
    assert!(report.error.is_none());
}

#[tokio::test]
async fn operation_timeout_fails_only_that_operation() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 100}))
                .with_id("slow")
                .with_timeout_ms(10),
            Operation::new("sleep", json!({"millis": 1})).with_id("fast"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent)
    .with_timeout(Duration::from_millis(500));

    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let slow = report
        .results
        .iter()
        .find(|r| r.operation_id == "slow")
        .unwrap();
    let fast = report
        .results
        .iter()
        .find(|r| r.operation_id == "fast")
        .unwrap();
    assert!(!slow.success);
    assert!(
        slow.error
            .as_deref()
            .unwrap()
            .contains("operation timed out")
    );
    assert_eq!(slow.attempts, 1);
    assert!(fast.success);
}

#[tokio::test(start_paused = true)]
async fn task_deadline_wins_over_longer_operation_timeout() {
    let (engine, probe) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 500}))
                .with_id("a")
                .with_timeout_ms(400),
            Operation::new("sleep", json!({"millis": 500}))
                .with_id("b")
                .with_timeout_ms(400),
        ],
    )
    .with_mode(ExecutionMode::Concurrent)
    .with_timeout(Duration::from_millis(50));

    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert!(report.error.as_deref().unwrap().contains("task timed out"));
    assert!(report.results.iter().all(|r| !r.success));
    // Effective deadline is the task deadline (50ms), not the longer per-op timeout (400ms).
    assert!(report.results.iter().all(|r| {
        let e = r.error.as_deref().unwrap();
        e.contains("task deadline reached") || e.contains("task timed out")
    }));
    assert_eq!(probe.started(), 2);
}

#[tokio::test]
async fn concurrent_operations_have_independent_timeouts() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 100}))
                .with_id("slow")
                .with_timeout_ms(10),
            Operation::new("sleep", json!({"millis": 5}))
                .with_id("ok")
                .with_timeout_ms(200),
        ],
    )
    .with_mode(ExecutionMode::Concurrent)
    .with_timeout(Duration::from_millis(500));
    let report = engine.run(&mut task).await.unwrap();
    let slow = report
        .results
        .iter()
        .find(|r| r.operation_id == "slow")
        .unwrap();
    let ok = report
        .results
        .iter()
        .find(|r| r.operation_id == "ok")
        .unwrap();
    assert!(!slow.success);
    assert!(ok.success);
}

#[derive(Clone, Default)]
struct FlakyProbe {
    attempts: Arc<AtomicUsize>,
}

#[derive(Deserialize, JsonSchema)]
struct FlakyInput {
    fail_times: usize,
}

struct FlakyIoTool(FlakyProbe);

impl TypedTool for FlakyIoTool {
    const NAME: &'static str = "flaky_io";
    const DESCRIPTION: &'static str = "Fails with IO then succeeds";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = FlakyInput;
    type Output = &'static str;

    async fn run(&self, input: FlakyInput) -> Result<&'static str, ToolError> {
        let n = self.0.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if n <= input.fail_times {
            return Err(ToolError::io("flaky", std::io::Error::other("boom")));
        }
        Ok("ok")
    }
}

#[tokio::test]
async fn retry_retries_recoverable_io_failures_and_reports_attempts() {
    let probe = FlakyProbe::default();
    let mut registry = ToolRegistry::new();
    registry.register(FlakyIoTool(probe.clone())).unwrap();
    let engine = ForgeEngine::new(registry, EngineConfig::default());
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("flaky_io", json!({"fail_times": 2}))
                .with_id("f")
                .with_retry(2, 0),
        ],
    );
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    assert_eq!(report.results[0].attempts, 3);
    assert_eq!(probe.attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn retry_does_not_retry_non_retryable_errors() {
    let mut registry = ToolRegistry::new();
    registry.register(FailTool).unwrap();
    let engine = ForgeEngine::new(registry, EngineConfig::default());
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null)
                .with_id("f")
                .with_retry(3, 0),
        ],
    );
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert_eq!(report.results[0].attempts, 1);
}

#[tokio::test]
async fn retry_policy_validation_rejects_side_effecting_tools() {
    let mut permissions = PermissionSet::default();
    permissions.grant(Permission::FilesystemWrite);
    let (engine, _) = engine_with(2, permissions);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("write", Value::Null)
                .with_id("w")
                .with_retry(2, 10),
        ],
    );
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            assert!(
                issues
                    .iter()
                    .any(|i| i.to_string().contains("side-effecting"))
            );
        }
        other => panic!("expected rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn a_failing_operation_makes_the_task_failed() {
    let (engine, _) = engine(2);
    let mut task = Task::new("t", vec![Operation::new("fail", Value::Null)]);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(report.status, TaskStatus::Failed);
    let result = &report.results[0];
    assert!(!result.success);
    assert!(
        result
            .error
            .as_deref()
            .unwrap()
            .contains("deliberate failure")
    );
}

#[tokio::test(start_paused = true)]
async fn a_finished_task_cannot_be_run_again() {
    let (engine, probe) = engine(2);
    let mut task = sleeps(1, 10, ExecutionMode::Sequential);
    engine.run(&mut task).await.unwrap();
    let before = probe.started();
    let err = engine.run(&mut task).await.unwrap_err();
    assert!(
        matches!(
            err,
            ForgeError::InvalidTransition {
                from: TaskStatus::Completed,
                to: TaskStatus::Running
            }
        ),
        "{err}"
    );
    assert_eq!(probe.started(), before);
    assert_eq!(task.status, TaskStatus::Completed);
}

#[tokio::test(start_paused = true)]
async fn cancellation_ends_the_task_as_cancelled() {
    let (engine, probe) = engine(2);
    let mut task = sleeps(3, 10_000, ExecutionMode::Concurrent);
    let token = CancellationToken::new();

    let canceller = {
        let token = token.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        }
    };
    let (report, ()) = tokio::join!(engine.run_with_cancel(&mut task, &token), canceller);
    let report = report.unwrap();

    assert_eq!(report.status, TaskStatus::Cancelled);
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(report.summary.failed, 3);
    assert!(report.results.iter().all(|r| !r.success));
    assert!(
        report.total_duration_ms < 1_000.0,
        "{}",
        report.total_duration_ms
    );
    // Two ran, one never started (limit is 2).
    assert_eq!(probe.started(), 2);
}

// ---------------------------------------------------------------------------
// Scheduling: sequential vs concurrent, bounds, ordering
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn sequential_mode_runs_one_operation_at_a_time() {
    let (engine, probe) = engine(8); // a high limit must not matter
    let mut task = sleeps(4, 100, ExecutionMode::Sequential);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.max_concurrency, 1);
    assert_eq!(probe.max(), 1);
    assert!(
        (400.0..410.0).contains(&report.total_duration_ms),
        "4 x 100 ms in sequence: {}",
        report.total_duration_ms
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_mode_overlaps_independent_operations() {
    let (engine, probe) = engine(4);
    let mut task = sleeps(4, 100, ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    assert_eq!(report.max_concurrency, 4);
    assert_eq!(probe.max(), 4);
    assert!(
        (100.0..110.0).contains(&report.total_duration_ms),
        "4 x 100 ms in parallel: {}",
        report.total_duration_ms
    );
}

#[tokio::test(start_paused = true)]
async fn concurrency_never_exceeds_the_configured_limit() {
    let (engine, probe) = engine(3);
    let mut task = sleeps(10, 50, ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.summary.succeeded, 10);
    assert_eq!(probe.max(), 3, "exactly the limit, never more");
    // ceil(10 / 3) = 4 waves of 50 ms.
    assert!(
        (200.0..210.0).contains(&report.total_duration_ms),
        "{}",
        report.total_duration_ms
    );
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_limit_of_zero_is_treated_as_one() {
    let (engine, probe) = engine(0);
    let mut task = sleeps(3, 10, ExecutionMode::Concurrent);
    engine.run(&mut task).await.unwrap();
    assert_eq!(probe.max(), 1);
}

#[tokio::test(start_paused = true)]
async fn results_follow_operation_order_not_completion_order() {
    let (engine, _) = engine(3);
    let mut task = Task::new(
        "order",
        vec![
            Operation::new("sleep", json!({"millis": 300})).with_id("slow"),
            Operation::new("sleep", json!({"millis": 200})).with_id("medium"),
            Operation::new("sleep", json!({"millis": 100})).with_id("fast"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    let ids: Vec<_> = report
        .results
        .iter()
        .map(|r| r.operation_id.as_str())
        .collect();
    assert_eq!(ids, ["slow", "medium", "fast"]);
    assert_eq!(report.results[0].output, json!(300));
}

// ---------------------------------------------------------------------------
// Failure policy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sequential_mode_stops_at_the_first_failure() {
    let (engine, probe) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null).with_id("first"),
            Operation::new("sleep", json!({"millis": 1})).with_id("second"),
        ],
    );
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert_eq!(probe.started(), 0, "the second operation must not start");
    assert!(
        report.results[1]
            .error
            .as_deref()
            .unwrap()
            .contains("skipped")
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_mode_runs_everything_even_when_one_fails() {
    let (engine, _) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null),
            Operation::new("sleep", json!({"millis": 10})),
            Operation::new("sleep", json!({"millis": 20})),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert_eq!(report.summary.succeeded, 2);
    assert_eq!(report.summary.failed, 1);
}

#[tokio::test]
async fn a_panicking_tool_is_contained() {
    let (engine, _) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("panic", Value::Null).with_id("boom"),
            Operation::new("sleep", json!({"millis": 1})).with_id("fine"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let boom = report
        .results
        .iter()
        .find(|r| r.operation_id == "boom")
        .unwrap();
    let fine = report
        .results
        .iter()
        .find(|r| r.operation_id == "fine")
        .unwrap();
    assert!(!boom.success);
    assert!(boom.error.as_deref().unwrap().contains("panicked"));
    assert!(fine.success);
}

// ---------------------------------------------------------------------------
// Timeouts
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn timeout_stops_slow_operations_and_keeps_finished_results() {
    let (engine, _) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 10})).with_id("quick"),
            Operation::new("sleep", json!({"millis": 60_000})).with_id("stuck"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent)
    .with_timeout(Duration::from_millis(100));

    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(
        report
            .error
            .as_deref()
            .unwrap()
            .contains("timed out after 100 ms")
    );
    assert!(report.results[0].success, "finished work is preserved");
    let stuck = &report.results[1];
    assert!(!stuck.success);
    assert!(stuck.error.as_deref().unwrap().contains("timed out"));
    assert!(
        (100.0..110.0).contains(&report.total_duration_ms),
        "{}",
        report.total_duration_ms
    );
}

#[tokio::test(start_paused = true)]
async fn timeout_applies_to_sequential_tasks_too() {
    let (engine, probe) = engine(1);
    let mut task =
        sleeps(3, 60, ExecutionMode::Sequential).with_timeout(Duration::from_millis(100));
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    // First finished at 60 ms, second was interrupted at 100 ms, third never started.
    assert!(report.results[0].success);
    assert!(!report.results[1].success);
    assert!(!report.results[2].success);
    assert_eq!(probe.started(), 2);
}

// ---------------------------------------------------------------------------
// Serialization
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn report_serializes_to_the_documented_json_shape() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "json",
        vec![
            Operation::new("sleep", json!({"millis": 5})).with_id("ok"),
            Operation::new("fail", Value::Null).with_id("bad"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();

    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["task_name"], json!("json"));
    assert_eq!(value["status"], json!("failed"));
    assert_eq!(value["mode"], json!("concurrent"));
    assert_eq!(
        value["summary"],
        json!({"total": 2, "succeeded": 1, "failed": 1})
    );
    assert!(value["total_duration_ms"].is_f64());
    assert!(value["task_id"].is_string());
    assert_eq!(value["results"][0]["operation_id"], json!("ok"));
    assert_eq!(value["results"][0]["success"], json!(true));
    assert_eq!(value["results"][0]["output"], json!(5));
    assert!(value["results"][0].get("error").is_none());
    assert_eq!(value["results"][1]["success"], json!(false));
    assert!(value["results"][1]["error"].is_string());

    // And it round-trips.
    let back: forge_core::ExecutionReport = serde_json::from_value(value).unwrap();
    assert_eq!(back, report);
}

#[tokio::test]
async fn depends_on_unknown_dependency_is_rejected_before_execution() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("calculator", json!({"operation":"add","a":1,"b":2}))
                .with_id("a")
                .with_depends_on(["missing"]),
        ],
    );
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            assert!(
                issues
                    .iter()
                    .any(|i| i.to_string().contains("unknown operation 'missing'"))
            );
        }
        other => panic!("expected rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn dependency_cycle_is_rejected_before_execution() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("calculator", json!({"operation":"add","a":1,"b":2}))
                .with_id("a")
                .with_depends_on(["b"]),
            Operation::new("calculator", json!({"operation":"add","a":1,"b":2}))
                .with_id("b")
                .with_depends_on(["a"]),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            assert!(issues.iter().any(|i| i.to_string().contains("cycle")));
        }
        other => panic!("expected rejection, got {other:?}"),
    }
}

#[derive(Clone, Default)]
struct OrderProbe {
    events: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Deserialize, JsonSchema)]
struct OrderInput {
    id: String,
    millis: u64,
}

struct OrderTool(OrderProbe);
impl TypedTool for OrderTool {
    const NAME: &'static str = "order_sleep";
    const DESCRIPTION: &'static str = "records start/end for DAG tests";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = OrderInput;
    type Output = &'static str;
    async fn run(&self, input: OrderInput) -> Result<&'static str, ToolError> {
        self.0
            .events
            .lock()
            .unwrap()
            .push(format!("start:{}", input.id));
        tokio::time::sleep(Duration::from_millis(input.millis)).await;
        self.0
            .events
            .lock()
            .unwrap()
            .push(format!("end:{}", input.id));
        Ok("ok")
    }
}

#[tokio::test(start_paused = true)]
async fn diamond_dag_runs_a_then_bc_then_d() {
    let probe = OrderProbe::default();
    let mut registry = ToolRegistry::new();
    registry.register(OrderTool(probe.clone())).unwrap();
    let engine = ForgeEngine::new(
        registry,
        EngineConfig {
            permissions: PermissionSet::default(),
            max_concurrency: 4,
        },
    );
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("order_sleep", json!({"id":"a","millis":10})).with_id("a"),
            Operation::new("order_sleep", json!({"id":"b","millis":10}))
                .with_id("b")
                .with_depends_on(["a"]),
            Operation::new("order_sleep", json!({"id":"c","millis":10}))
                .with_id("c")
                .with_depends_on(["a"]),
            Operation::new("order_sleep", json!({"id":"d","millis":10}))
                .with_id("d")
                .with_depends_on(["b", "c"]),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    let events = probe.events.lock().unwrap().clone();
    let pos = |s: &str| events.iter().position(|e| e == s).unwrap();
    assert!(pos("end:a") < pos("start:b"));
    assert!(pos("end:a") < pos("start:c"));
    assert!(pos("end:b") < pos("start:d"));
    assert!(pos("end:c") < pos("start:d"));
}

#[tokio::test]
async fn failed_dependency_skips_transitive_dependents_and_continues_independent_branch() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null).with_id("a"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b")
                .with_depends_on(["a"]),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("c")
                .with_depends_on(["b"]),
            Operation::new("sleep", json!({"millis": 1})).with_id("ok"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let b = report
        .results
        .iter()
        .find(|r| r.operation_id == "b")
        .unwrap();
    let c = report
        .results
        .iter()
        .find(|r| r.operation_id == "c")
        .unwrap();
    let ok = report
        .results
        .iter()
        .find(|r| r.operation_id == "ok")
        .unwrap();
    assert!(!b.success);
    assert!(b.error.as_deref().unwrap().contains("skipped"));
    assert!(b.error.as_deref().unwrap().contains("a"));
    assert!(!c.success);
    assert!(c.error.as_deref().unwrap().contains("skipped"));
    assert!(ok.success);
}

#[derive(Deserialize, JsonSchema)]
struct SumInput {
    a: i64,
    b: i64,
}
struct SumTool;
impl TypedTool for SumTool {
    const NAME: &'static str = "sum";
    const DESCRIPTION: &'static str = "adds two numbers";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = SumInput;
    type Output = Value;
    async fn run(&self, input: SumInput) -> Result<Value, ToolError> {
        Ok(json!({"sum": input.a + input.b}))
    }
}

#[tokio::test]
async fn output_reference_is_resolved_and_type_preserved() {
    let mut registry = ToolRegistry::new();
    registry.register(SumTool).unwrap();
    let engine = ForgeEngine::new(registry, EngineConfig::default());
    // exact placeholder preserves JSON number type.
    let mut task = Task::from_json(
        r#"{
      "name":"t","mode":"concurrent",
      "operations":[
        {"id":"a","tool":"sum","input":{"a":2,"b":3}},
        {"id":"b","tool":"sum","input":{"a":"{{a.output.sum}}","b":10},"depends_on":["a"]}
      ]
    }"#,
    )
    .unwrap();
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    let b = report
        .results
        .iter()
        .find(|r| r.operation_id == "b")
        .unwrap();
    assert_eq!(b.output["sum"], json!(15));
}

#[tokio::test]
async fn invalid_reference_fails_operation_and_skips_dependents() {
    let mut registry = ToolRegistry::new();
    registry.register(SumTool).unwrap();
    let engine = ForgeEngine::new(registry, EngineConfig::default());
    let mut task = Task::from_json(
        r#"{
      "name":"t","mode":"concurrent",
      "operations":[
        {"id":"a","tool":"sum","input":{"a":1,"b":2}},
        {"id":"b","tool":"sum","input":{"a":"{{a.output.missing}}","b":1},"depends_on":["a"]},
        {"id":"c","tool":"sum","input":{"a":1,"b":1},"depends_on":["b"]}
      ]
    }"#,
    )
    .unwrap();
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let b = report
        .results
        .iter()
        .find(|r| r.operation_id == "b")
        .unwrap();
    let c = report
        .results
        .iter()
        .find(|r| r.operation_id == "c")
        .unwrap();
    assert!(!b.success);
    assert!(
        b.error.as_deref().unwrap().contains("missing field")
            || b.error.as_deref().unwrap().contains("reference")
    );
    assert!(!c.success);
    assert!(c.error.as_deref().unwrap().contains("skipped"));
}

#[tokio::test]
async fn sequential_forward_dependency_is_rejected_clearly() {
    let (engine, _) = engine(2);
    // op-1 depends on op-2, but in sequential mode op-2 runs after op-1.
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("op-1")
                .with_depends_on(["op-2"]),
            Operation::new("sleep", json!({"millis": 1})).with_id("op-2"),
        ],
    )
    .with_mode(ExecutionMode::Sequential);
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            let msg = issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(msg.contains("depends on later operation"), "msg: {msg}");
            assert!(msg.contains("sequential"), "msg: {msg}");
        }
        other => panic!("expected rejection, got {other:?}"),
    }
    // Must not have executed as a misleading completed run.
    assert_eq!(task.status, TaskStatus::Failed);
}

#[tokio::test]
async fn sequential_implicit_cycle_is_rejected_as_effective_graph_conflict() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("a")
                .with_depends_on(["b"]),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b")
                .with_depends_on(["a"]),
        ],
    )
    .with_mode(ExecutionMode::Sequential);
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            let msg = issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                msg.contains("cycle") || msg.contains("later operation"),
                "msg: {msg}"
            );
        }
        other => panic!("expected rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn multiple_dependencies_where_one_fails_skips_dependent() {
    let (engine, _) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1})).with_id("ok"),
            Operation::new("fail", Value::Null).with_id("bad"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("after")
                .with_depends_on(["ok", "bad"]),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let after = report
        .results
        .iter()
        .find(|r| r.operation_id == "after")
        .unwrap();
    assert!(!after.success);
    let err = after.error.as_deref().unwrap();
    assert!(err.contains("skipped"));
    assert!(err.contains("bad"));
}

#[tokio::test]
async fn independent_branches_continue_after_failure() {
    let (engine, probe) = engine(4);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null).with_id("left_fail"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("left_after")
                .with_depends_on(["left_fail"]),
            Operation::new("sleep", json!({"millis": 1})).with_id("right_ok"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("right_after")
                .with_depends_on(["right_ok"]),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let left_after = report
        .results
        .iter()
        .find(|r| r.operation_id == "left_after")
        .unwrap();
    let right_after = report
        .results
        .iter()
        .find(|r| r.operation_id == "right_after")
        .unwrap();
    assert!(!left_after.success);
    assert!(right_after.success);
    // right_ok + right_after ran (sleep tool started count includes them)
    assert!(probe.started() >= 2);
}

#[tokio::test(start_paused = true)]
async fn cancellation_while_multiple_operations_running() {
    let (engine, probe) = engine(4);
    let mut task = sleeps(4, 10_000, ExecutionMode::Concurrent);
    let token = CancellationToken::new();
    let cancel = token.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let report = engine.run_with_cancel(&mut task, &token).await.unwrap();
    handle.await.unwrap();
    assert_eq!(report.status, TaskStatus::Cancelled);
    assert_eq!(report.summary.total, 4);
    // all were started before cancellation (concurrency 4)
    assert_eq!(probe.started(), 4);
}

#[tokio::test(start_paused = true)]
async fn timeout_while_multiple_operations_running() {
    let (engine, probe) = engine(4);
    let mut task =
        sleeps(4, 10_000, ExecutionMode::Concurrent).with_timeout(Duration::from_millis(50));
    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    assert!(report.error.as_deref().unwrap().contains("timed out"));
    assert_eq!(report.summary.total, 4);
    assert_eq!(probe.started(), 4);
    // timed out running ops should be reported as failures
    assert!(report.results.iter().all(|r| !r.success));
}

#[tokio::test]
async fn deterministic_result_ordering_matches_task_operations() {
    let (engine, _) = engine(4);
    // Mix of success/fail/skip in concurrent mode; results must follow operation order.
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 5})).with_id("z-last-by-name"),
            Operation::new("fail", Value::Null).with_id("a-fail"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b-skipped")
                .with_depends_on(["a-fail"]),
            Operation::new("sleep", json!({"millis": 1})).with_id("c-ok"),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let report = engine.run(&mut task).await.unwrap();
    let ids: Vec<&str> = report
        .results
        .iter()
        .map(|r| r.operation_id.as_str())
        .collect();
    assert_eq!(ids, vec!["z-last-by-name", "a-fail", "b-skipped", "c-ok"]);
}

#[tokio::test]
async fn progress_events_emit_start_finish_in_order() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1})).with_id("a"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b")
                .with_depends_on(["a"]),
        ],
    )
    .with_mode(ExecutionMode::Sequential);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report = engine.run_with_events(&mut task, tx).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert!(!events.is_empty());
    // first is task_started, last is task_finished
    match &events[0] {
        forge_runtime::ProgressEvent::TaskStarted {
            operation_count, ..
        } => assert_eq!(*operation_count, 2),
        other => panic!("expected task_started, got {other:?}"),
    }
    match events.last().unwrap() {
        forge_runtime::ProgressEvent::TaskFinished {
            status,
            succeeded,
            failed,
            ..
        } => {
            assert_eq!(*status, TaskStatus::Completed);
            assert_eq!(*succeeded, 2);
            assert_eq!(*failed, 0);
        }
        other => panic!("expected task_finished, got {other:?}"),
    }
    // each op has started and finished
    let started: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            forge_runtime::ProgressEvent::OperationStarted { operation_id, .. } => {
                Some(operation_id.clone())
            }
            _ => None,
        })
        .collect();
    let finished: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            forge_runtime::ProgressEvent::OperationFinished { operation_id, .. } => {
                Some(operation_id.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(started, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(finished, vec!["a".to_string(), "b".to_string()]);
}

#[tokio::test]
async fn progress_events_report_skipped_operations() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("fail", Value::Null).with_id("a"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b")
                .with_depends_on(["a"]),
        ],
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report = engine.run_with_events(&mut task, tx).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let skipped = events
        .iter()
        .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { operation_id, skipped, .. } if operation_id=="b" && *skipped));
    let started = events
        .iter()
        .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationStarted { operation_id, .. } if operation_id=="b"));
    assert!(
        skipped.is_some(),
        "expected skipped event for b: {events:?}"
    );
    assert!(
        started.is_some(),
        "expected started event for b: {events:?}"
    );
    assert!(
        started < skipped,
        "b finished before it started: {events:?}"
    );
}

#[tokio::test]
async fn progress_events_pair_start_and_finish_for_runtime_resolution_failure() {
    let (engine, _) = engine(2);
    let mut task = Task::new(
        "t",
        vec![
            Operation::new("sleep", json!({"millis": 1})).with_id("a"),
            Operation::new("sleep", json!({"millis": "{{a.output.missing}}"}))
                .with_id("b")
                .with_depends_on(["a"]),
        ],
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report = engine.run_with_events(&mut task, tx).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let started = events
        .iter()
        .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationStarted { operation_id, .. } if operation_id=="b"));
    let finished = events
        .iter()
        .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { operation_id, .. } if operation_id=="b"));
    assert!(
        started.is_some(),
        "expected started event for b: {events:?}"
    );
    assert!(
        finished.is_some(),
        "expected finished event for b: {events:?}"
    );
    assert!(
        started < finished,
        "b finished before it started: {events:?}"
    );
}

#[tokio::test]
async fn closed_event_receiver_does_not_fail_execution() {
    let (engine, _) = engine(1);
    let mut task = sleeps(1, 1, ExecutionMode::Sequential);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    drop(rx);
    let report = engine.run_with_events(&mut task, tx).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);
}

#[tokio::test]
async fn progress_events_are_complete_and_ordered_under_concurrency() {
    let (engine, _) = engine(3);
    // Diamond DAG: a -> b, a -> c, (b, c) -> d. Completion order of b/c is
    // timing-dependent, but every operation must emit exactly one started and
    // one finished event, and no operation may finish before it starts.
    let mut task = Task::new(
        "dag",
        vec![
            Operation::new("sleep", json!({"millis": 2})).with_id("a"),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("b")
                .with_depends_on(["a"]),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("c")
                .with_depends_on(["a"]),
            Operation::new("sleep", json!({"millis": 1}))
                .with_id("d")
                .with_depends_on(["b", "c"]),
        ],
    )
    .with_mode(ExecutionMode::Concurrent);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report = engine.run_with_events(&mut task, tx).await.unwrap();
    assert_eq!(report.status, TaskStatus::Completed);

    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert!(matches!(
        events.first(),
        Some(forge_runtime::ProgressEvent::TaskStarted { .. })
    ));
    assert!(matches!(
        events.last(),
        Some(forge_runtime::ProgressEvent::TaskFinished { .. })
    ));
    for id in ["a", "b", "c", "d"] {
        let start = events
            .iter()
            .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationStarted { operation_id, .. } if operation_id == id));
        let finish = events
            .iter()
            .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { operation_id, .. } if operation_id == id));
        assert!(
            start.is_some() && finish.is_some(),
            "missing events for {id}"
        );
        assert!(start < finish, "{id} finished before it started");
    }
    // Dependencies must finish before dependents start.
    let finish_of = |id: &str| {
        events
            .iter()
            .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { operation_id, .. } if operation_id == id))
            .unwrap()
    };
    let start_of = |id: &str| {
        events
            .iter()
            .position(|e| matches!(e, forge_runtime::ProgressEvent::OperationStarted { operation_id, .. } if operation_id == id))
            .unwrap()
    };
    assert!(finish_of("a") < start_of("b"));
    assert!(finish_of("a") < start_of("c"));
    assert!(finish_of("b") < start_of("d"));
    assert!(finish_of("c") < start_of("d"));
}

#[tokio::test]
async fn progress_events_on_cancel_end_with_cancelled_task() {
    let (engine, _) = engine(1);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        token.cancel();
    });
    let mut task = sleeps(1, 500, ExecutionMode::Sequential);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let report = engine
        .run_with_cancel_and_events(&mut task, &cancel, tx)
        .await
        .unwrap();
    assert_eq!(report.status, TaskStatus::Cancelled);

    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert!(matches!(
        events.first(),
        Some(forge_runtime::ProgressEvent::TaskStarted { .. })
    ));
    assert!(matches!(
        events.last(),
        Some(forge_runtime::ProgressEvent::TaskFinished { status, .. })
            if *status == TaskStatus::Cancelled
    ));
    // The running operation must still get a finish event.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { .. }))
    );
}

#[tokio::test]
async fn progress_events_never_contain_raw_error_text() {
    let (engine, _) = engine(1);
    let mut task = Task::new(
        "t",
        vec![Operation::new("fail", json!({"token": "SUPER_SECRET"})).with_id("bad")],
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    engine.run_with_events(&mut task, tx).await.unwrap();
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let text = format!("{events:?}");
    assert!(!text.contains("SUPER_SECRET"), "{text}");
    let finish = events
        .iter()
        .find(|e| matches!(e, forge_runtime::ProgressEvent::OperationFinished { .. }))
        .unwrap();
    match finish {
        forge_runtime::ProgressEvent::OperationFinished {
            success,
            error_kind,
            ..
        } => {
            assert!(!success);
            assert_eq!(error_kind.as_deref(), Some("invalid_input"));
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn no_ready_operations_due_to_invalid_effective_graph_reports_clearly() {
    // Validation catches the sequential forward-dependency case (which would deadlock
    // without the effective-graph fix). It must be a clear validation rejection,
    // not a misleading completed report.
    let (engine, _) = engine(2);
    let mut task = Task::from_json(
        r#"{
          "name":"t","mode":"sequential",
          "operations":[
            {"id":"first","tool":"sleep","input":{"millis":1},"depends_on":["second"]},
            {"id":"second","tool":"sleep","input":{"millis":1}}
          ]
        }"#,
    )
    .unwrap();
    let err = engine.run(&mut task).await.unwrap_err();
    match err {
        ForgeError::Rejected(issues) => {
            let msg = issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                msg.contains("depends on later operation") || msg.contains("cycle"),
                "msg: {msg}"
            );
            assert!(!msg.to_lowercase().contains("completed"));
        }
        other => panic!("expected rejection, got {other:?}"),
    }
    assert_eq!(task.status, TaskStatus::Failed);
}

// ---------------------------------------------------------------------------
// FORGE-027/028: optional checkpoint persistence
// ---------------------------------------------------------------------------

fn temp_state_root(test: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forge-v14-{test}-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[tokio::test]
async fn state_store_records_checkpoints_without_sensitive_data() {
    let root = temp_state_root("checkpoints");
    let store = FsExecutionStateStore::new(&root);
    let (base, _) = engine(2);
    let engine = base.with_state_store(Arc::new(store.clone()));

    let mut task = Task::from_json(
        r#"{
          "name":"stored","mode":"concurrent","timeout_ms":5000,
          "operations":[
            {"id":"bad","tool":"fail","input":{"SUPER_SECRET":"do-not-persist"}},
            {"id":"sleep","tool":"sleep","input":{"millis":1}}
          ]
        }"#,
    )
    .unwrap();

    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);

    let states = store.list_states().unwrap();
    assert_eq!(states.len(), 1);
    let state = &states[0];
    assert_eq!(state.lifecycle, ExecutionLifecycle::Failed);
    assert_eq!(
        state.operation("bad").unwrap().status,
        OperationRunStatus::Failed
    );
    assert_eq!(
        state.operation("sleep").unwrap().status,
        OperationRunStatus::Succeeded
    );

    let checkpoints = store.list_checkpoints(state.execution_id).unwrap();
    let kinds: Vec<CheckpointKind> = checkpoints.iter().map(|cp| cp.kind).collect();
    assert!(kinds.contains(&CheckpointKind::ExecutionStart));
    assert!(kinds.contains(&CheckpointKind::OperationStarted));
    assert!(kinds.contains(&CheckpointKind::OperationFinished));
    assert!(kinds.contains(&CheckpointKind::ExecutionTerminal));

    let persisted = serde_json::to_string(&checkpoints).unwrap();
    assert!(!persisted.contains("SUPER_SECRET"), "{persisted}");
    assert!(!persisted.contains("do-not-persist"), "{persisted}");
    assert!(!persisted.contains("deliberate failure"), "{persisted}");
    assert!(!persisted.contains("\"input\""), "{persisted}");
    assert!(!persisted.contains("\"output\""), "{persisted}");

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn state_store_marks_panicked_side_effecting_operation_uncertain() {
    let root = temp_state_root("panic");
    let store = FsExecutionStateStore::new(&root);
    let (base, _) = engine(1);
    let engine = base.with_state_store(Arc::new(store.clone()));

    let mut task = Task::from_json(
        r#"{
          "name":"panic","mode":"sequential","timeout_ms":5000,
          "operations":[{"id":"boom","tool":"panic","input":{"secret":"never-store"}}]
        }"#,
    )
    .unwrap();

    let report = engine.run(&mut task).await.unwrap();
    assert_eq!(report.status, TaskStatus::Failed);

    let state = store.list_states().unwrap().remove(0);
    assert_eq!(state.lifecycle, ExecutionLifecycle::Failed);
    assert_eq!(
        state.operation("boom").unwrap().status,
        OperationRunStatus::Uncertain
    );

    let persisted = serde_json::to_string(&state).unwrap();
    assert!(!persisted.contains("never-store"), "{persisted}");
    assert!(!persisted.contains("deliberate panic"), "{persisted}");

    std::fs::remove_dir_all(root).unwrap();
}
