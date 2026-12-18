//! Benchmark: sequential vs concurrent scheduling.
//!
//! Run with `cargo bench -p forge-runtime`. It uses a plain `main` (no
//! benchmarking framework) and the **real** Tokio clock.
//!
//! Two controlled workloads:
//!
//! 1. **I/O-bound**: 16 operations that each sleep 20 ms (a stand-in for a
//!    slow disk, process or network call). Concurrency should help roughly in
//!    proportion to the limit, up to 16x.
//! 2. **Engine overhead**: 1000 operations that do nothing. This measures what
//!    the runtime itself costs per operation (validation, job preparation,
//!    task spawn, result collection), and shows that concurrency does *not* make
//!    trivially short operations faster.
//!
//! Each configuration is run several times; min / median / max wall-clock
//! times are printed as a Markdown table.

use std::time::{Duration, Instant};

use forge_core::{ExecutionMode, Operation, Permission, PermissionSet, Task, ToolError, TypedTool};
use forge_runtime::{EngineConfig, ForgeEngine, ToolRegistry};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

const ITERATIONS: usize = 7;
const SLEEP_OPS: usize = 16;
const SLEEP_MS: u64 = 20;
const NOOP_OPS: usize = 1_000;

#[derive(Deserialize, JsonSchema)]
struct SleepInput {
    millis: u64,
}

struct SleepTool;

impl TypedTool for SleepTool {
    const NAME: &'static str = "sleep";
    const DESCRIPTION: &'static str = "Sleeps for the given milliseconds";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = SleepInput;
    type Output = u64;

    async fn run(&self, input: SleepInput) -> Result<u64, ToolError> {
        tokio::time::sleep(Duration::from_millis(input.millis)).await;
        Ok(input.millis)
    }
}

struct NoopTool;

impl TypedTool for NoopTool {
    const NAME: &'static str = "noop";
    const DESCRIPTION: &'static str = "Does nothing";
    const PERMISSIONS: &'static [Permission] = &[];
    type Input = Value;
    type Output = u64;

    async fn run(&self, _input: Value) -> Result<u64, ToolError> {
        Ok(0)
    }
}

fn engine(max_concurrency: usize) -> ForgeEngine {
    let mut registry = ToolRegistry::new();
    registry.register(SleepTool).expect("unique name");
    registry.register(NoopTool).expect("unique name");
    ForgeEngine::new(
        registry,
        EngineConfig {
            permissions: PermissionSet::none(),
            max_concurrency,
        },
    )
}

fn task(tool: &str, count: usize, input: &Value, mode: ExecutionMode) -> Task {
    let operations = (0..count)
        .map(|_| Operation::new(tool, input.clone()))
        .collect();
    Task::new("bench", operations).with_mode(mode)
}

struct Stats {
    min: f64,
    median: f64,
    max: f64,
}

fn stats(mut samples: Vec<f64>) -> Stats {
    samples.sort_by(f64::total_cmp);
    Stats {
        min: samples[0],
        median: samples[samples.len() / 2],
        max: samples[samples.len() - 1],
    }
}

/// Runs the task `ITERATIONS` times and measures wall-clock milliseconds.
async fn measure(
    engine: &ForgeEngine,
    tool: &str,
    count: usize,
    input: &Value,
    mode: ExecutionMode,
) -> Stats {
    let mut samples = Vec::with_capacity(ITERATIONS);
    for _ in 0..ITERATIONS {
        let mut task = task(tool, count, input, mode);
        let started = Instant::now();
        let report = engine.run(&mut task).await.expect("task is valid");
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            report.summary.failed, 0,
            "benchmark operations must succeed"
        );
    }
    stats(samples)
}

fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("tokio runtime");

    println!("# FORGE MINI scheduling benchmark\n");
    println!(
        "{ITERATIONS} iterations per row; wall-clock milliseconds; hardware threads: {}\n",
        std::thread::available_parallelism().map_or(0, std::num::NonZero::get)
    );

    runtime.block_on(async {
        // --- Workload 1: I/O-bound --------------------------------------
        let sleep_input = json!({ "millis": SLEEP_MS });
        println!("## Workload 1: {SLEEP_OPS} operations x {SLEEP_MS} ms sleep (I/O-bound)\n");
        println!("| mode        | limit | min ms | median ms | max ms | speed-up (median) |");
        println!("|-------------|------:|-------:|----------:|-------:|------------------:|");

        let sequential = measure(&engine(1), "sleep", SLEEP_OPS, &sleep_input, ExecutionMode::Sequential).await;
        println!(
            "| sequential  | {:>5} | {:>6.1} | {:>9.1} | {:>6.1} | {:>17} |",
            1, sequential.min, sequential.median, sequential.max, "1.0x"
        );
        for limit in [2, 4, 8, 16] {
            let s = measure(&engine(limit), "sleep", SLEEP_OPS, &sleep_input, ExecutionMode::Concurrent).await;
            println!(
                "| concurrent  | {:>5} | {:>6.1} | {:>9.1} | {:>6.1} | {:>16.1}x |",
                limit, s.min, s.median, s.max, sequential.median / s.median
            );
        }
        println!(
            "\nIdeal times: sequential = {} ms; concurrent = ceil({SLEEP_OPS}/limit) x {SLEEP_MS} ms.\n",
            SLEEP_OPS as u64 * SLEEP_MS
        );

        // --- Workload 2: engine overhead ---------------------------------
        println!("## Workload 2: {NOOP_OPS} no-op operations (engine overhead)\n");
        println!("| mode        | limit | min ms | median ms | max ms | median us / op |");
        println!("|-------------|------:|-------:|----------:|-------:|---------------:|");
        let seq = measure(&engine(1), "noop", NOOP_OPS, &Value::Null, ExecutionMode::Sequential).await;
        println!(
            "| sequential  | {:>5} | {:>6.2} | {:>9.2} | {:>6.2} | {:>14.2} |",
            1, seq.min, seq.median, seq.max, seq.median * 1000.0 / NOOP_OPS as f64
        );
        for limit in [4, 16] {
            let s = measure(&engine(limit), "noop", NOOP_OPS, &Value::Null, ExecutionMode::Concurrent).await;
            println!(
                "| concurrent  | {:>5} | {:>6.2} | {:>9.2} | {:>6.2} | {:>14.2} |",
                limit, s.min, s.median, s.max, s.median * 1000.0 / NOOP_OPS as f64
            );
        }
    });
}
