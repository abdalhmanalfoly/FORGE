# FORGE 

<p align="center">
  <img
    src="https://drive.google.com/uc?export=view&id=1fGX-aM69FFXG2DVKFhxP1CjiZyBvAWqk"
    alt="FORGE — Agent Runtime Engine"
    width="100%"
  >
</p>

FORGE  is a Rust runtime that executes tools for AI agents in a structured and relatively safe way.

The core idea: instead of letting an agent run commands/code directly and chaotically, the agent (or a human) submits a **Task** as JSON. The runtime then:
- parses and validates the task
- resolves requested tools
- checks permissions before execution
- schedules operations (sequential or concurrent)
- executes tools with timeouts, cancellation, and panic isolation
- emits structured progress events (runtime API; CLI renders them on stderr)
- appends metadata-only execution history for later listing/display
- returns a structured execution report (text or JSON)

> **Important:** This project does **not** include an LLM. It is a tool-execution runtime only. It is also **not a production-secure sandbox**; it is a learning-grade foundation. See `docs/SECURITY.md`.

---

## What This Project Provides

- Cargo workspace with 4 clearly separated crates
- Rust 2024 edition, with `unsafe_code = "forbid"` (no `unsafe`)
- Extensible tool system:
  - implement `TypedTool` (typed input/output)
  - get a dynamic `Tool` implementation automatically via a blanket impl
- 5 built-in tools:
  - `calculator`
  - `list_files`
  - `read_file`
  - `write_file` (workspace-confined, explicit overwrite, requires grant)
  - `shell` (restricted)
- Permission system (`filesystem_read`, `filesystem_write`, `shell_execution`) with safe defaults (**read-only**)
- Workspace-confined filesystem access (rejects traversal, outside absolute paths, and symlinks in tool paths)
- Async scheduler (Tokio) with:
  - bounded concurrency
  - task-wide timeout
  - cooperative cancellation (`Ctrl-C` / `CancellationToken`)
  - panic isolation (a tool panic becomes a failed operation, not a runtime crash)
- Task state machine: `pending -> running -> completed | failed | cancelled`
- Structured progress events (`ProgressEvent`) with a closed receiver treated as best-effort
- Metadata-only JSONL history (`.forge/history.jsonl`) with safe `history`/display-only `replay`
- Unix process-group cleanup for timed-out/cancelled shell commands (Windows caveat documented)
- Capability-backed (`cap-std`) workspace I/O with traversal/symlink prechecks
- Draft-07 JSON Schemas generated from each tool's real typed input
- `forge` CLI with text/JSON output and structured logging via `tracing`
- Architecture, security, and learning documentation in `docs/`

---

## Workspace Structure

```text
.
├── Cargo.toml                  # Workspace manifest
├── Cargo.lock
├── README.md
├── docs/
│   ├── ARCHITECTURE.md         # Architecture and execution flow
│   ├── SECURITY.md             # Threat model and security limits
│   ├── ROADMAP.md              # Release scope and exit gates
│   ├── IMPLEMENTATION_TASKS.md # Task IDs and acceptance criteria
│   ├── RELEASE_STATUS.md       # Verified release/PR status
│   ├── releases/               # Per-release evidence and limitations
│   └── LEARNING_GUIDE.md       # Rust concepts used in this project
├── examples/
│   ├── sample_task.json        # Example task (concurrent)
│   └── shell_task.json         # Example shell task (requires grant + allowlist)
└── crates/
    ├── forge-core/             # Core types/traits (no I/O)
    ├── forge-tools/            # Built-in tools
    ├── forge-runtime/          # Registry, executor, scheduler, engine
    └── forge-cli/              # `forge` CLI binary
```

### Crate Responsibilities

| Crate | Responsibility |
|---|---|
| `forge-core` | Shared vocabulary: task/operation/status/mode, tool traits, results/report, errors, permissions. No I/O, no async runtime. |
| `forge-tools` | Concrete built-in tools (`calculator`, `filesystem`, `shell`). Depends on `forge-core` only. |
| `forge-runtime` | Executes tasks: `ToolRegistry`, executor, scheduler, and `ForgeEngine`. Depends on `forge-core` (and `forge-tools` only in tests). |
| `forge-cli` | Composition root: parses CLI args, builds the engine, registers tools, runs/inspects tasks, renders output. |

This separation allows adding a new tool without modifying the engine.

---

## Architecture and Execution Flow

```mermaid
flowchart LR
    CLI["forge-cli<br/>(clap, output)"] -->|Task JSON| ENG
    subgraph RT["forge-runtime"]
        ENG["ForgeEngine<br/>validate / run / report"]
        REG["ToolRegistry<br/>name -> Arc&lt;dyn Tool&gt; + schema"]
        SCH["Scheduler<br/>JoinSet + deadline + cancel"]
        EXE["executor::execute_one<br/>permission re-check + timing"]
        EV["ProgressEvent stream<br/>run_with_events"]
        HIS["HistoryStore<br/>.forge/history.jsonl"]
        ENG --> REG
        ENG --> SCH --> EXE
        ENG --> EV
        CLI -.append.-> HIS
    end
    subgraph CORE["forge-core"]
        T["Task / Operation / TaskStatus"]
        TR["Tool + TypedTool traits"]
        R["ToolResult / ExecutionReport"]
        P["Permission / PermissionSet"]
    end
    subgraph TOOLS["forge-tools"]
        C["calculator"]
        F["list_files / read_file<br/>(Workspace sandbox)"]
        S["shell<br/>(allowlist, no shell)"]
    end
    CLI -.registers.-> TOOLS
    TOOLS --> CORE
    RT --> CORE
    EXE --> TR
```

### What Happens on `forge run task.json`

1. **CLI** reads the JSON file and parses it into a `Task` (`Task::from_json`).
2. The task is normalized (missing operation IDs become `op-1`, `op-2`, ...).
3. **CLI** builds a `ForgeEngine`:
   - opens/canonicalizes the workspace
   - builds a `ShellPolicy` (deny by default + allowed command prefixes from CLI args)
   - builds the granted permission set
   - registers built-in tools in a `ToolRegistry`
4. **Engine** runs `run_with_cancel_and_events` (or the unchanged `run`/`run_with_cancel` wrappers):
   - verifies the task is `Pending`
   - performs pre-flight validation
   - if validation fails: rejects the whole task (`Rejected`) and executes nothing
   - if valid: transitions to `Running`, prepares jobs, and passes them to the scheduler
5. **Scheduler** executes jobs by mode:
   - `sequential`: one at a time, fail-fast
   - `concurrent`: up to `max_concurrency` at once, continue running remaining jobs even if some fail
6. **Executor** runs each operation:
   - re-checks permissions (defense in depth)
   - measures duration
   - executes the tool
   - converts tool errors into failed `ToolResult`s (without hiding other results)
7. **Engine** finalizes task status and returns an `ExecutionReport`.

### Task State Machine

```text
Pending -> Running -> Completed
   |          \-----> Failed
   |          \-----> Cancelled
   \-> Failed      (rejected during validation)
   \-> Cancelled
```

Legal transitions are defined only in `TaskStatus::can_transition_to`, and applied only via `Task::transition`.

---

## Task Format (JSON)

Example (`examples/sample_task.json`):

```json
{
  "name": "inspect-project",
  "description": "List the workspace, run a calculation and read the README as three independent operations.",
  "mode": "concurrent",
  "timeout_ms": 10000,
  "operations": [
    { "id": "list-workspace", "tool": "list_files", "input": { "path": "." } },
    { "id": "multiply", "tool": "calculator", "input": { "operation": "multiply", "a": 10, "b": 5 } },
    { "id": "read-readme", "tool": "read_file", "input": { "path": "README.md" } }
  ]
}
```

### Task Fields

- `name` (required): human-readable task name
- `description` (optional): free-form description
- `mode` (optional): `sequential` (default) or `concurrent`
- `timeout_ms` (optional): whole-task timeout in milliseconds (default `30000`, max `3_600_000`)
- `operations` (required): list of operations

V1.2 dependency/output-passing support:
- `operations[].depends_on` (optional): list of operation IDs that must succeed first
- output references in operation inputs: `{{op_id.output}}` or `{{op_id.output.path}}` (exact placeholder preserves JSON type; embedded placeholders interpolate as strings)

### Operation Fields

- `id` (optional): unique operation ID within the task (auto-filled as `op-1`, ... if omitted)
- `tool` (required): registered tool name
- `input` (optional): tool-specific JSON input (`null`/missing is treated as `{}` during parsing)
- `timeout_ms` (optional): per-operation timeout in milliseconds
- `retry` (optional): retry policy object `{ "max": <u32>, "backoff_ms": <u64> }` (opt-in)

`write_file` input fields: `path` (required), `content` (required UTF-8 string), `overwrite` (optional bool, default `false`).

### Validation Rules (Important)

- Unknown JSON fields are rejected (`deny_unknown_fields`) to catch typos early
- Task must contain at least one operation
- Maximum `1000` operations per task
- `timeout_ms` must be between `1` and `3_600_000`
- operation `timeout_ms` (when set) must be between `1` and `3_600_000`
- operation `retry.max` (when set) must be <= `10` and `retry.backoff_ms` must be <= `3_600_000`
- Operation IDs must be unique and non-empty
- Pre-flight validation checks:
  - tool exists
  - required permissions are granted
  - tool input is valid (typed deserialization + tool `check()`; published JSON Schema is generated from the same input type)

If validation fails, **nothing executes**.

---

## Built-in Tools

| Tool | Required permissions | Description | Notes |
|---|---|---|---|
| `calculator` | none | Basic arithmetic | Supports `add/subtract/multiply/divide` (and aliases like `addition`). Rejects division by zero and non-finite results (`inf`/`NaN`). |
| `list_files` | `filesystem_read` | Lists a directory inside the workspace | Returns sorted entries with `name`, `kind`, `size_bytes`, `modified_unix_secs`. Does not follow symlinks. Max 10,000 entries. |
| `read_file` | `filesystem_read` | Reads a UTF-8 text file inside the workspace | Default limit 1 MiB, hard limit 16 MiB. Rejects non-UTF-8 and oversized files. |
| `shell` | `shell_execution` | Runs an allowlisted command without a shell | Executes `program + args` directly (no `sh -c`), uses a cleared env with a small passthrough list, timeout, and capped stdout/stderr. Non-zero exit is returned as data, not a tool error. |

### Shell Tool Notes

- **Deny by default**: no commands are allowed unless you pass `--allow-command`
- Matching is **token-prefix based**:
  - allowing `cargo test` allows `cargo test --workspace`
  - it does **not** allow `cargo install ...`
- No quoting support; input is split on whitespace
- No shell parsing, so `; | && $()` are not interpreted as shell syntax (they are literal args)
- This is **not** a sandbox: an allowed command can still do anything that program can do under your user account

---

## Permissions

Available permissions:
- `filesystem_read` (granted by default)
- `filesystem_write` (used by `write_file`; never granted by default)
- `shell_execution`

Important properties:
- Permissions are granted by CLI configuration (`--grant ...`), not by the task file
- Enforcement happens twice:
  1. pre-flight validation in `ForgeEngine::validate` (reject whole task)
  2. per-operation re-check in `executor::execute_one` (defense in depth)

---

## CLI (`forge`)

Binary name: `forge` (crate: `forge-cli`)

### Commands

- `forge tools` — list registered tools and required/granted permissions
- `forge run <task.json>` — execute a task
- `forge inspect <task.json>` — validate a task without executing it
- `forge inspect --schema [--tool NAME]` — print draft-07 JSON Schema for tool inputs
- `forge history [--limit N]` — list metadata-only execution history
- `forge replay <id>` — display a history record (never re-executes a task)
- `forge version` — print version info

### Global Options

- `--workspace <DIR>`: workspace root for filesystem tools and shell working directory (default `.`)
- `--grant <PERMISSION>`: grant a permission (repeatable)
- `--allow-command "<PREFIX>"`: allow a shell command prefix (repeatable)
- `--max-concurrency <N>`: max parallel operations in `concurrent` mode (default `4`, range `1..=256`)
- `--format text|json`: output format
- `--progress[=BOOL]`: show live progress on stderr during `run` (default on for text, off for JSON; JSON stdout always stays machine-safe). The flag requires the equals form when a value is given.
- `-v / -vv / -vvv`: increase stderr log verbosity (`RUST_LOG` overrides)

### Exit Codes

- `0`: success (task completed / inspect valid)
- `1`: task failed, rejected, cancelled, or invalid
- `2`: usage/I/O/parse error

### Examples

```bash
# List tools
forge tools

# Validate a task without executing it
forge inspect examples/sample_task.json

# Print tool-input JSON Schemas (all tools, or one tool)
forge --format json inspect --schema
forge --format json inspect --schema --tool calculator

# Run a task
forge run examples/sample_task.json

# Run with JSON output and stderr-only progress
forge --format json --progress run examples/sample_task.json

# List history, then display a record (display only, no re-execution)
forge history
forge replay <id>

# Run the shell example (requires permission + allowlist)
forge --grant shell_execution --allow-command "cargo --version" run examples/shell_task.json
```

During development inside this repository, use:

```bash
cargo run -p forge-cli -- <args>
```

---

## Output / Reports

### Execution Report (`ExecutionReport`)

Contains:
- `task_id`, `task_name`, `status`, `mode`, `max_concurrency`
- `total_duration_ms`
- `results[]` (per operation: `operation_id`, `tool`, `success`, `duration_ms`, `output`, optional `error`)
- `summary` (`total`, `succeeded`, `failed`)
- task-level `error` (e.g. timeout/cancelled)

### Behavior Notes

- A tool failure does not discard the whole report; it becomes a failed `ToolResult`
- In `sequential` mode, execution stops at the first failure and remaining operations are marked as skipped
- In `concurrent` mode, all operations run (subject to concurrency limit)

---

## Observability and Schemas (V1.3)

### Progress events

`ForgeEngine::run_with_events` and `run_with_cancel_and_events` send typed
`ProgressEvent`s (`TaskStarted`, `OperationStarted`, `OperationFinished`,
`TaskFinished`) over an `mpsc::UnboundedSender`. Every operation emits one
`OperationStarted` followed by one `OperationFinished`, including failures before
a tool future spawns and operations skipped by dependency propagation. Payloads
contain IDs, names, status flags, durations, attempt counts and coarse error
categories. Tool inputs, outputs and raw error text are never included. If the
receiver is closed, emission is best-effort and never fails the task. The CLI
renders these events on **stderr**; `--format json` stdout remains only the final
report.

### History and replay

Successful runs, rejected tasks and task-level failures are appended to
`<workspace>/.forge/history.jsonl` as metadata-only JSONL records (IDs, tool
names, statuses, durations, timestamps, granted permissions, redacted error
categories). Missing files yield an empty history; malformed lines (including
invalid UTF-8) are counted and skipped; record-count and byte limits trim oldest
entries. Unix permission
hardening (`0700` directory / `0600` file) is applied where supported. History
write failures warn on stderr but do not change the run result.

`forge history` lists records and `forge replay <id>` displays one record.
Replay is intentionally **display-only**: task inputs are not persisted, so
there is no confirmation/re-execution path and no accidental tool execution.

### Tool input JSON Schemas

Each typed tool input derives `schemars::JsonSchema`; `Tool::input_schema()`
publishes it, and `forge inspect --schema` prints a draft-07 document for all
tools or a single `--tool`. The schema is generated from the same type used by
`serde` validation, so required/optional fields and `deny_unknown_fields` stay
in sync with runtime validation.

---

## Security and Limitations (Practical Summary)

This project applies good habits (least privilege, deny by default, bounded resources), but it is **not a sandbox**.

### What Is Enforced Well (Within Project Scope)

- Unauthorized tools/permissions are rejected before execution
- `list_files`/`read_file`/`write_file` are confined to the workspace
- Path traversal (`..`) and outside absolute paths are rejected
- Symlinks in filesystem tool paths are rejected
- Filesystem I/O is relative to a `cap-std` directory capability opened at the workspace root
- On Unix, timed-out/cancelled shell commands get a process-group `SIGKILL` so descendants are cleaned up in the supported paths
- Shell execution uses no shell interpreter, has an allowlist, limited env passthrough, timeout, and output caps
- History/progress records exclude tool inputs, outputs and raw error text

### Known Limits

- An allowlist does not make an allowed program safe (e.g. `cargo test` can execute code from the workspace)
- Filesystem checks are not fully atomic; `cap-std` reduces escape risk but does not prove elimination of all same-root TOCTOU races
- No real CPU/memory/process-count limits
- Windows has no descendant process-group cleanup in v1.3; only the direct child is killed there
- A Unix descendant that deliberately leaves its process group is outside the cleanup guarantee
- Filesystem path restrictions apply to filesystem tools, not to what an allowed shell command may access

Full details: `docs/SECURITY.md`

---

## Extending the Runtime (Add a New Tool)

Adding a tool does not require changing the engine:

1. Create a new tool type
2. Implement `TypedTool`:
   - `NAME`, `DESCRIPTION`, `PERMISSIONS`
   - `Input`, `Output`
   - `run(...)`
   - optional `check(...)` for extra validation
3. Register it in the CLI composition root (`build_engine`) or in any custom registry builder

Small reference example: `crates/forge-tools/src/calculator.rs`

### Why This Design Works Well

- The runtime operates on `dyn Tool` only
- `TypedTool -> Tool` conversion is automatic (blanket impl), including:
  - JSON parsing
  - input validation
  - output serialization
  - error normalization

---

## Testing and Quality

The project contains unit/integration tests inside the crates (no root `tests/` directory because the workspace is virtual).

Standard checks:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo bench -p forge-runtime
```

Verified in this environment (2026-12-18, `PATH=/c/Users/A1/.cargo/bin:$PATH`):
- `cargo fmt --all --check`: **PASS**
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**
- `cargo test --workspace`: **PASS** — forge-cli 25, forge-core 24,
  forge-runtime 65 (51 engine + 14 history/events unit tests), forge-tools 36,
  doc-tests 0; 150 tests total, 0 failed
- Targeted V1.3 tests: progress events, CLI progress/history/replay/schema,
  history concurrency/retention/malformed input, filesystem symlink hardening
- Unix-only shell/process-group code: `cargo check` and `cargo clippy` against
  `x86_64-unknown-linux-gnu` passed; the descendant-cleanup tests are Linux-gated
  and were not executable on this Windows host
- `cargo bench -p forge-runtime`: completed; I/O-bound concurrency scaled to the
  configured limit, and no-op overhead was ~9-26 us/op depending on mode/limit

The earlier README claim of 99 passing tests was not reproducible on the current
code; see `docs/RELEASE_STATUS.md` for release-by-release evidence.

---

## Performance (Documented Summary)

A scheduler benchmark exists at `crates/forge-runtime/benches/scheduling.rs` (and is documented in the project).

V1.3 results measured in this environment (2026-12-18):
- for wait/I-O-style workloads, concurrency scales close to the configured limit
- no-op overhead was about 9-26 us/op depending on mode and concurrency limit;
  the older ~1 microsecond claim was not reproduced here
- results are host-specific and do not represent CPU-bound parallel speedup

---

## Future Roadmap (from project docs)

- Stronger shell isolation (rlimits, namespaces/seccomp, container/WASM sandboxing; Windows process-group cleanup)
- Fully atomic filesystem access guarantees beyond capability-relative resolution
- LLM front end that converts natural language into task JSON
- Long-running daemon mode and richer stream consumers
- Optional schema validation of inputs before execution (current schemas describe the same constraints used by typed deserialization)

---

## Good Files to Read First

- `crates/forge-core/src/task.rs` — task model and state machine
- `crates/forge-core/src/tool.rs` — `Tool` / `TypedTool` abstraction
- `crates/forge-runtime/src/engine.rs` — validation, execution orchestration, reporting
- `crates/forge-runtime/src/events.rs` — redacted progress event types
- `crates/forge-runtime/src/history.rs` — metadata-only JSONL history
- `crates/forge-tools/src/filesystem.rs` — capability-backed workspace confinement
- `crates/forge-tools/src/shell.rs` — restricted command execution and process-group cleanup
- `crates/forge-cli/src/commands.rs` — composition root (wires everything together)
- `docs/ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/releases/V1.3.md` — design, limits, and evidence

---

## Summary

FORGE MINI is a clean Rust reference project for building an **agent tool execution runtime**:
- clear separation of concerns across core/tools/runtime/CLI
- extensible tool design
- safe-by-default permission model
- structured execution reports and explicit error handling
- a solid base for future extensions (LLM planner, stronger isolation, more tools)
