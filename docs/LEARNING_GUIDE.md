# Learning guide: the Rust in FORGE MINI

Every section points at real code in this repository. Read it next to the
source; each module also starts with a "Rust notes" comment covering the same
questions (which concepts, which data structure, who owns what, where `Arc` is
needed, how errors propagate, why async, what it costs).

## 1. Enums as state machines and data

`TaskStatus` is a plain `Copy` enum. The legal transitions are one `matches!`
over a tuple of `(from, to)`, so the compiler's exhaustiveness and pattern
syntax do the work, and nothing else in the program can invent a transition:

```rust
    pub const fn can_transition_to(self, next: TaskStatus) -> bool {
        matches!(
            (self, next),
            (
                TaskStatus::Pending,
                TaskStatus::Running | TaskStatus::Failed | TaskStatus::Cancelled
            ) | (
                TaskStatus::Running,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            )
        )
    }
```

*Concepts:* enums, tuple patterns, or-patterns (`A | B`), `const fn`.
*Why an enum, not strings:* invalid states are unrepresentable and typos are
compile errors. `#[serde(rename_all = "snake_case")]` gives the JSON names for free.

## 2. Structs, ownership and borrowing

`Task` **owns** its `Vec<Operation>`. The engine receives `&mut Task`: it
*borrows* the task mutably for the duration of the run, advances the status and
hands it back. The caller still owns it afterwards, with no `Rc`, no `Mutex` and
no copies. `validate(&self, task: &Task)` only needs to read, so it takes a
shared reference, and several validations could run at once.

**Where cloning is deliberate.** `prepare_jobs` clones each operation's JSON
input, because a spawned Tokio task must own its data (`'static`) while the
task and the report must stay intact. It clones `Arc`s for tools, which is a
reference-count increment, not a deep copy. Everything else is borrowed:
`execute_one(operation_id: &str, tool: &dyn Tool, input: Value, granted: &PermissionSet)`
borrows three things and moves only the input, which the tool consumes.

```rust
    match tool.execute(input).await {
        Ok(output) => ToolResult::success(operation_id, tool.name(), started.elapsed(), output),
        Err(error) => {
            debug!(operation = operation_id, tool = tool.name(), %error, "tool failed");
            ToolResult::failure(
                operation_id,
                tool.name(),
                started.elapsed(),
                error.to_string(),
            )
        }
    }
}
```

## 3. Traits, trait objects, generics

Two traits solve two problems. `Tool` is **object safe** so the registry can hold
`Arc<dyn Tool>`. `TypedTool` has associated types and an `async fn`-like method,
which is nicer to write but not object safe. A *blanket impl* bridges them:

```rust
impl<T: TypedTool> Tool for T {
    fn name(&self) -> &str {
        T::NAME
    }

    fn description(&self) -> &str {
        T::DESCRIPTION
    }

    fn required_permissions(&self) -> &[Permission] {
        T::PERMISSIONS
    }

    fn validate_input(&self, input: &Value) -> Result<(), ToolError> {
        // Cloning the small JSON value keeps `validate_input` object-safe and
        // simple; validation runs once per operation, not in a hot loop.
        let typed: T::Input = parse_input(input.clone())?;
        self.check(&typed)
    }

    // ... (`name`, `description`, `required_permissions`, `validate_input` above)

    fn execute(&self, input: Value) -> ToolFuture<'_> {
        Box::pin(async move {
            let typed: T::Input = parse_input(input)?;
            self.check(&typed)?;
            let output = self.run(typed).await?;
            serde_json::to_value(output).map_err(|e| ToolError::OutputSerialization(e.to_string()))
        })
    }
}
```

* **Associated consts** (`NAME`, `DESCRIPTION`, `PERMISSIONS`): fixed per type, so
  they are not runtime fields.
* **Associated types** (`Input`, `Output`) with bounds `DeserializeOwned + Send + 'static`.
* **Generics with bounds:** `impl<T: TypedTool> Tool for T`; `register<T: Tool + 'static>`.
* **Boxed futures:** `dyn` traits cannot return `impl Future`, so `Tool::execute`
  returns a boxed one. Cost: one allocation per call, irrelevant next to I/O.

```rust
pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send + 'a>>;
```

`+ Send` is required because Tokio's scheduler may move the future between
threads; `'a` ties the future to the borrow of `&self`.

## 4. Lifetimes

Lifetimes appear in three places:

* `ToolFuture<'a>` (above): the future may borrow the tool.
* `resolve` keeps `Vec<&OsStr>` pointing into the caller's `&str`, with no allocation per path component.
* `PermissionSet::missing(&self, required: &[Permission])` returns an owned `Vec`,
  so no lifetime has to leak into the signature.

```rust
    pub fn missing(&self, required: &[Permission]) -> Vec<Permission> {
        required
            .iter()
            .copied()
            .filter(|p| !self.contains(*p))
            .collect()
    }
```

## 5. `Result`, `Option` and error handling

Errors are typed enums built with `thiserror` (`ToolError`, `ForgeError`).
`#[source]` and `#[from]` give error chaining and `?` conversion:

```rust
    #[error("I/O error while {context}: {source}")]
    Io {
        /// What the tool was doing (e.g. `"reading 'README.md'"`).
        context: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
```

*Propagation:* a tool returns `Result<_, ToolError>`; `execute_one` matches it
**once** and converts it to a `ToolResult` (errors become data, so one failure does
not hide the other results). Runtime problems use `Result<_, ForgeError>`;
validation collects *all* issues in a `Vec` instead of stopping at the first.
`Option` is used for "might not exist" (`registry.get`, `ToolResult.error`) with
`let ... else` for early exits.

## 6. Pattern matching

The calculator shows a guard arm that makes division by zero a normal branch:

```rust
        let result = match operation {
            Operator::Add => a + b,
            Operator::Subtract => a - b,
            Operator::Multiply => a * b,
            Operator::Divide if b == 0.0 => return Err(ToolError::DivisionByZero),
            Operator::Divide => a / b,
        };
```

`Workspace::resolve` matches on `std::path::Component` to normalise paths:

```rust
        let mut parts: Vec<&OsStr> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => parts.push(name),
                Component::CurDir => {}
                Component::ParentDir => {
                    if parts.pop().is_none() {
                        return Err(outside());
                    }
                }
                Component::RootDir | Component::Prefix(_) => return Err(outside()),
            }
        }

        // Step 3
```

## 7. Smart pointers: where `Arc` is used (and where it is not)

* `Workspace` holds `Arc<Path>`: two tools share one immutable root. Cloning is
  a counter increment. **No `Mutex`:** nothing ever mutates it.
* `ToolRegistry` stores `Arc<dyn Tool>` so spawned tasks can each hold a tool.
* `Arc<PermissionSet>` in the engine: one read-only set, shared by all jobs.
* **There is no `Arc<Mutex<T>>` anywhere in the runtime.** All shared state is
  immutable, and results flow back through the `JoinSet` (an ownership transfer),
  not through shared mutable memory. The only atomics are in *test* tools,
  which count overlapping calls.

```rust
pub struct Workspace {
    root: Arc<Path>,
}
```

```rust
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) -> Result<(), ForgeError> {
        match self.tools.entry(tool.name().to_owned()) {
            Entry::Occupied(entry) => Err(ForgeError::DuplicateTool(entry.key().clone())),
            Entry::Vacant(entry) => {
                entry.insert(tool);
                Ok(())
            }
```

(`Entry` API: one lookup, no "check then insert" race or double hashing.)

## 8. Async/await and Tokio

Why async at all? Tools wait on disks, child processes and timers. While one
waits, the runtime runs another, on few threads.

* `tokio::fs`, `tokio::process`, `tokio::time::{sleep, timeout}` for non-blocking I/O.
* **Bounded concurrency** with `JoinSet`: refill only while `len() < limit`.

```rust
        // Refill up to the limit. This is the concurrency bound.
        while running.len() < policy.limit {
            let Some((index, job)) = pending.next() else {
                break;
            };
            let granted = Arc::clone(granted);
            let handle = running.spawn(async move {
                let Job {
                    operation_id,
                    tool,
                    input,
                } = job;
                let result = execute_one(&operation_id, tool.as_ref(), input, &granted).await;
                (index, result)
            });
            index_by_task.insert(handle.id(), index);
        }
```

* **`select!`** waits for the first of cancellation, the deadline, or a finished job:

```rust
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
    ...
```

* **Cancellation by drop:** a future that is dropped stops at its next `.await`.
  `running.shutdown().await` aborts the remaining jobs, and `kill_on_drop(true)`
  makes dropping a shell future kill its child.
* **Structured concurrency in the shell tool:** waiting for the child and draining
  its pipes are `join!`ed in *one* future, so one `timeout` covers everything and
  dropping that future drops it all (no detached tasks to leak):

```rust
        let outcome = tokio::time::timeout(limit, async {
            tokio::join!(
                child.wait(),
                read_capped(stdout, cap),
                read_capped(stderr, cap)
            )
        })
        .await;
```

* **Channels:** none are needed. `JoinSet` is already a result channel with
  ownership transfer. (A channel appears naturally once streaming progress
  events are added; see the roadmap.)

## 9. Concurrency and the explicit policy

`ExecutionPolicy { limit, fail_fast }` is derived from the task's mode.
Sequential mode is just `limit = 1` with `fail_fast = true`, so there is **one**
scheduling code path to test. Results go into index-addressed slots, so output
order never depends on finish order.

## 10. Security-minded API use

The shell tool builds a `std::process::Command` (program + explicit arguments, no
shell), clears the environment, then converts it for async waiting:

```rust
        let mut std_command = std::process::Command::new(program);
        std_command
            .args(args)
            .current_dir(&self.policy.working_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in ENV_PASSTHROUGH {
            if let Some(value) = std::env::var_os(key) {
                std_command.env(key, value);
            }
        }

        let mut command = tokio::process::Command::from(std_command);
```

## 11. Serialization

`serde` derives drive everything: task files (`deny_unknown_fields` catches
typos), tool inputs/outputs, results and the report. `serde_json::Value` is the
boundary type: the task layer does not know any tool's schema; each tool parses
`Value` into its own typed `Input`. `#[serde(default = "Uuid::new_v4")]` fills
missing ids; `skip_serializing_if = "Option::is_none"` omits empty `error`s.

## 12. Modules and visibility

One concept per module; `lib.rs` re-exports the public surface (`pub use`).
`forge-runtime` has no dependency on `forge-tools`: the compiler enforces that
the engine cannot name a concrete tool.

## 13. Testing

* Unit tests sit next to the code (`#[cfg(test)] mod tests`) so they can reach private helpers.
* Integration tests (`tests/`) use only the public API; the CLI tests run the real binary.
* Filesystem tests use `tempfile::tempdir()`; none touch your real files.
* **Deterministic async tests:** `#[tokio::test(start_paused = true)]` freezes
  Tokio's clock and auto-advances it when everything is idle, so a 100 ms sleep
  takes no real time and the asserted elapsed times are exact:

```rust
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
```

## 14. Performance trade-offs

* Boxed futures and one spawned task per operation: ~1 µs per operation measured
  (README). Fine for tools that touch disks or processes; wasteful for trivial work.
* Concurrency helps I/O-bound work (measured 2x/4x/8x/16x for limits 2/4/8/16 on
  16 sleeping operations); it does nothing for no-op operations.
* Bounded reads (`take(limit + 1)`) and output caps trade completeness for predictable memory.
* The measuring machine had one core, so **CPU-bound parallelism was not measured**.

## Exercises

1. Add a `write_file` tool that needs `FilesystemWrite` (use `Workspace::resolve`; think about creating new files, which do not exist yet).
2. Add `depends_on` to `Operation` and schedule it as a DAG.
3. Replace the `ToolFuture` box with a different design and compare the benchmark.
4. Make the shell tool kill process groups on Unix (what is the safe-Rust way?).
