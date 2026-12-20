# Architecture

## Crate graph

```text
forge-cli ──► forge-runtime ──► forge-core
    │                              ▲
    └──────► forge-tools ──────────┘
```

* `forge-core` has no async runtime and no I/O. It defines the vocabulary.
* `forge-runtime` depends only on `forge-core`. It cannot name a concrete tool.
  (`forge-tools` is a *dev*-dependency for tests only.)
* `forge-tools` depends only on `forge-core`. It cannot see the engine.
* `forge-cli` is the composition root: it builds a `ToolRegistry`, registers the
  tools according to flags, and hands it to the engine.

This is what lets you add a tool without modifying the engine: the tool
implements `TypedTool` (or `Tool`) and is passed to `register`.

## Data flow of `forge run task.json`

```mermaid
sequenceDiagram
    participant U as User
    participant C as forge-cli
    participant E as ForgeEngine
    participant S as Scheduler
    participant X as executor
    participant T as Tool
    U->>C: forge run task.json
    C->>C: read file, Task::from_json (defaults, unknown fields rejected)
    C->>C: build_engine (workspace, permissions, shell policy, tools)
    C->>E: run_with_cancel(&mut task, token)
    E->>E: validate(): shape, tools, permissions, Tool::validate_input
    alt any issue
        E-->>C: Err(Rejected(issues)), task = Failed, nothing ran
    else valid
        E->>E: task: Pending → Running
        E->>S: run(jobs, mode, permissions, deadline, token)
        loop while jobs remain, up to the concurrency limit
            S->>X: spawn execute_one(job)
            X->>X: re-check permissions
            X->>T: execute(input).await
            T-->>X: Result<Value, ToolError>
            X-->>S: ToolResult (errors become data)
        end
        S-->>E: BatchOutcome (one result per job, in order)
        E->>E: task → Completed / Failed / Cancelled
        E-->>C: ExecutionReport
    end
    C-->>U: text or JSON, exit code 0/1
```

### The steps in the code

| Step | Where |
|---|---|
| Parse | `Task::from_json` (`forge-core/src/task.rs`) |
| Validate | `ForgeEngine::validate` (`forge-runtime/src/engine.rs`) |
| Resolve tools / deps | `ToolRegistry::get`, DAG validation/readiness in `ForgeEngine` |
| Resolve output refs | `forge-runtime/src/refs.rs` (`{{op.output...}}`) |
| Check permissions | `validate` (pre-flight) and `executor::execute_one` (re-check) |
| Schedule | `ForgeEngine` dependency-ready loop (`JoinSet` + bounded concurrency) |
| Execute | `executor::execute_one` |
| Collect / report | `ExecutionReport::new` |
| Progress events | `forge-runtime/src/events.rs` (`ProgressEvent`, `run_with_events`) |
| History | `forge-runtime/src/history.rs` (append/read `.forge/history.jsonl`) |

Progress events are emitted after successful pre-flight validation: one
`TaskStarted`, one `OperationStarted`/`OperationFinished` pair per operation
(including pre-spawn failures and dependency skips), then one `TaskFinished`.
Tasks rejected by pre-flight validation emit no progress events; they are still
recorded in history.

## Task state machine

```text
Pending ──► Running ──► Completed
   │           ├──────► Failed
   │           └──────► Cancelled
   ├──► Failed      (rejected by validation)
   └──► Cancelled
```

`TaskStatus::can_transition_to` is the only definition of legal transitions and
`Task::transition` is the only way the engine changes status. Terminal states
never change, so a finished task cannot be run twice.

## Scheduling policy

The policy is data, not an accident (`ExecutionPolicy`):

| Mode | `limit` | `fail_fast` |
|---|---|---|
| `sequential` | 1 | yes: later operations are reported as "skipped" |
| `concurrent` | `--max-concurrency` | no: every operation runs |

Implementation: a `tokio::task::JoinSet` that is refilled only while
`len() < limit`, so at most `limit` Tokio tasks exist. A `select!` waits for
(in priority order) cancellation, the task deadline, or the next finished job.
On cancellation or deadline the set is shut down: unfinished tool futures are
dropped, and `kill_on_drop` kills shell children. Every submitted job always has
exactly one entry in the report, in operation order; unfinished jobs are
reported as failed with an explanatory message.

Panics inside a tool are caught at the task boundary (`JoinError::is_panic`) and
reported as a failed operation.

## Error model

| Layer | Type | Behaviour |
|---|---|---|
| inside a tool | `ToolError` | converted by `execute_one` into `ToolResult { success: false, error }` |
| runtime pre-flight | `ForgeError::Rejected(Vec<ForgeError>)` | returned as `Err`; nothing executes |
| task-level | `ExecutionReport.error` | set on timeout or cancellation |
| CLI | `CliError` | exit code 2 |

A failing tool never hides the results of other tools.

## Extension points

* **New tool:** implement `TypedTool` (`NAME`, `DESCRIPTION`, `PERMISSIONS`,
  `Input`, `Output`, `run`; optionally `check`) and register it.
* **New permission:** add a variant to `Permission` and declare it on tools.
* **Future LLM front end:** produce a `Task` (JSON) and call `ForgeEngine::run`.
  The engine already validates tool names, inputs and permissions, which is
  exactly what untrusted model output requires.

## V1.4 — persistence, recovery and replay (local, unreleased)

### Layering

```text
forge-core        vocabulary only (no I/O, no storage types)
forge-runtime     state / store / recovery / replay / integrity / capabilities
                  + engine, scheduler, registry, executor (unchanged boundaries)
forge-tools       concrete tools (unchanged)
forge-cli         opt-in --state-store + read-only inspection commands
```

`forge-core` gained one additive error variant (`ForgeError::StateStore`) but has
no dependency on the store or state model. Storage is a runtime concern and is
**optional**: an engine without `with_state_store` behaves exactly as in V1.3.

### Execution state and checkpoints

`ExecutionState` is a versioned, redacted snapshot. It contains task metadata,
operation identity/graph/status/timing, coarse reason/error categories, and a
monotonic `revision`. Tool inputs, outputs, credentials and raw error text are
absent from the type itself, so no serializer can leak them.

`ExecutionStateStore` is the storage-agnostic trait. `FsExecutionStateStore`
stores `<root>/executions/<id>/state.json` and
`<root>/executions/<id>/checkpoints/<checkpoint-id>.json`. Writes are
temp-file → `sync_all` → rename under a per-execution advisory lock, with
optimistic revision checks. Checkpoint IDs are immutable. `save_checkpoint_and_state`
writes the checkpoint before the state under one lock, so a crash can at worst
leave state behind a durable checkpoint (never a fabricated state).

`RunStateCtx` tracks both in-memory and last-durable revisions. Conflict checks
use the durable revision so ordinary unpersisted transitions are not mistaken
for concurrent writes.

### Recovery safety model

```text
Succeeded        -> ReuseSucceeded      (durable)
Failed/Skipped/… -> KeepTerminal        (durable)
Uncertain        -> RequireManualDecision
Running          -> RequireManualDecision (side-effecting => Uncertain, else Interrupted)
Pending/Interrupted -> Skip when deps did not succeed
                      -> manual unless read-only retry is explicitly enabled
```

`plan_recovery` is read-only. `apply_recovery_plan` only mutates in-memory state
and records a `RecoveryAttempt`; it never executes a tool or infers success.
`resolve_uncertain_manually` is the explicit operator decision point. There is
no automatic retry of uncertain or side-effecting operations, and no
exactly-once or full-crash-safety claim.

### Replay and integrity

`ReplayTimeline` is derived only from validated checkpoints. Every field is
redacted metadata. Malformed/foreign checkpoints are skipped and counted, not
merged. If no checkpoints are valid but state exists, the timeline is empty by
design. All replay/inspection commands are read-only.

`verify_execution` reports state validity and checkpoint consistency as data,
including missing state. `migrate_state_json` accepts only the supported schema
version and rejects anything else; incompatible state is never silently dropped.

### Capability declarations

`ToolCapabilities` is object-safe and deliberately has no blanket `Tool` impl.
Registration is explicit (`register_capable`, `register_with_metadata`,
`register_arc_with_metadata`). Undeclared tools are side-effectful with unknown
idempotency. `IdempotencyLedger` is a process-local guard, not a durable
exactly-once mechanism. `ToolMetadata` and `RecoveryAttempt.message` are
caller-supplied metadata; callers must not place secrets in them.
