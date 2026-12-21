# FORGE

<p align="center">
  <img
    src="https://drive.google.com/uc?export=view&id=1fGX-aM69FFXG2DVKFhxP1CjiZyBvAWqk"
    alt="FORGE — Agent Runtime Engine"
    width="100%"
  >
</p>

<p align="center">
  <a href="https://github.com/abdalhmanalfoly/FORGE/releases/tag/v1.3"><img src="https://img.shields.io/badge/release-v1.3-blue.svg" alt="Release v1.3"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-yellow.svg" alt="License: MIT"></a>
</p>

**Current published release: v1.3.** The published crate version remains `0.1.0`; `forge version` reports that crate version and the host platform.

**Local development:** V1.4 (optional execution persistence, conservative recovery, read-only replay/inspection and tool capability metadata) is implemented and verified on the local `feature/forge-v1.4` branch. It is **not pushed, PR'd, merged or published**; see [docs/releases/V1.4.md](docs/releases/V1.4.md) for evidence and limitations.

FORGE (the FORGE MINI runtime) is a Rust runtime that executes tools for AI agents in a structured and relatively safe way.

The core idea: instead of letting an agent run commands/code directly and chaotically, the agent (or a human) submits a **Task** as JSON. The runtime then:

- parses and validates the task
- resolves requested tools
- checks permissions before execution
- schedules operations (sequential or concurrent, with optional dependencies)
- executes tools with timeouts, cancellation, retries, and panic isolation
- emits structured progress events (runtime API; CLI renders them on stderr)
- appends metadata-only execution history for later listing/display
- returns a structured execution report (text or JSON)

> **Important:** This project does **not** include an LLM. It is a tool-execution runtime only. It is also **not a production-secure sandbox**; it is a learning-grade foundation. See [docs/SECURITY.md](docs/SECURITY.md).

---

## What This Project Provides

- Cargo workspace with 4 clearly separated crates
- Rust 2024 edition, with `unsafe_code = "forbid"` in workspace lints
- Extensible tool system:
  - implement `TypedTool` (typed input/output)
  - get a dynamic `Tool` implementation automatically via a blanket impl
- 5 built-in tools:
  - `calculator`
  - `list_files`
  - `read_file`
  - `write_file` (workspace-confined, explicit overwrite, requires grant)
  - `shell` (allowlisted, no shell interpreter)
- Permission system (`filesystem_read`, `filesystem_write`, `shell_execution`) with safe defaults (**read-only**)
- Workspace-confined filesystem access using a canonical root and `cap-std` directory capability
- Dependency-aware scheduling (`depends_on`), skips after failed dependencies, and limited output passing
- Async scheduler (Tokio) with:
  - bounded concurrency
  - task-wide timeout
  - cooperative cancellation (`Ctrl-C` / `CancellationToken`)
  - panic isolation (a tool panic becomes a failed operation, not a runtime crash)
- Task state machine: `pending -> running -> completed | failed | cancelled`
- Structured progress events (`ProgressEvent`) with best-effort delivery to a closed receiver
- Metadata-only JSONL history (`.forge/history.jsonl`) with display-only `history`/`replay` commands
- Unix process-group cleanup for timed-out/cancelled shell commands (Windows caveat documented)
- Draft-07 JSON Schemas generated from each tool's real typed input
- `forge` CLI with text/JSON output and structured logging via `tracing`
- Architecture, security, roadmap, task, and release documentation in `docs/`

---

## Workspace Structure

```text
.
├── Cargo.toml                  # Workspace manifest (license = "MIT")
├── Cargo.lock
├── LICENSE                     # MIT License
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
│   ├── sample_task.json        # Example concurrent task
│   └── shell_task.json         # Example shell task (requires grant + allowlist)
└── crates/
    ├── forge-core/             # Core types/traits (no I/O)
    ├── forge-tools/            # Built-in tools
    ├── forge-runtime/          # Registry, executor, scheduler, engine, history
    └── forge-cli/              # `forge` CLI binary
```

### Crate Responsibilities

| Crate | Responsibility |
|---|---|
| `forge-core` | Shared vocabulary: task/operation/status/mode, tool traits, results/report, errors, permissions. No I/O, no async runtime. |
| `forge-tools` | Concrete built-in tools (`calculator`, filesystem tools, `shell`). Depends on `forge-core` only. |
| `forge-runtime` | Executes tasks: `ToolRegistry`, executor, dependency-aware scheduler, `ForgeEngine`, progress events, and metadata history. |
| `forge-cli` | Composition root: parses CLI args, builds the engine, registers tools, runs/inspects tasks, and renders output. |

This separation allows adding a new tool without modifying the engine.

---

## Architecture and Execution Flow

```mermaid
flowchart LR
    CLI["forge-cli<br/>(clap, output)"] -->|Task JSON| ENG
    subgraph RT["forge-runtime"]
        ENG["ForgeEngine<br/>validate / run / report"]
        REG["ToolRegistry<br/>name -> Arc&lt;dyn Tool&gt; + schema"]
        SCH["Scheduler<br/>JoinSet + deadline + cancel + deps"]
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
        F["list_files / read_file / write_file<br/>(Workspace capability)"]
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
   - registers the five built-in tools in a `ToolRegistry`
4. **Engine** runs `run_with_cancel_and_events` (or the unchanged `run`/`run_with_cancel` wrappers):
   - verifies the task is `Pending`
   - performs pre-flight validation (tool names, permissions, typed inputs, dependency graph)
   - if validation fails, rejects the whole task (`Failed`) and executes nothing
   - if valid, transitions to `Running`, prepares jobs, and passes them to the scheduler
5. **Scheduler** executes ready operations by mode:
   - `sequential`: one at a time, fail-fast, with an implicit dependency chain unless explicit deps are given
   - `concurrent`: up to `max_concurrency` ready operations at once
   - failed operations cause transitive dependents to be skipped; independent branches continue
6. **Executor** runs each operation:
   - re-checks permissions (defense in depth)
   - resolves limited `{{op_id.output...}}` references from successful dependencies
   - applies per-operation timeout/retry policy
   - measures duration and converts tool errors into failed `ToolResult`s
7. **Engine** finalizes task status, emits paired progress events, and returns an `ExecutionReport`.
8. **CLI** appends a metadata-only history record and prints text or JSON.

### Task State Machine

```text
Pending -> Running -> Completed
   |          \-----> Failed
   |          \-----> Cancelled
   \-> Failed      (rejected during validation)
   \-> Cancelled
```

Legal transitions are defined only in `TaskStatus::can_transition_to` and applied only via `Task::transition`.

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

- `id` (optional): UUID; generated when omitted in the task file
- `name` (required): human-readable task name
- `description` (optional): free-form description
- `mode` (optional): `sequential` (default) or `concurrent`
- `timeout_ms` (optional): whole-task timeout in milliseconds (default `30000`, max `3_600_000`)
- `status` (optional): task status; normally omitted for new tasks
- `operations` (required): list of operations

V1.2 dependency/output-passing support:

- `operations[].depends_on` (optional): list of operation IDs that must succeed first
- output references in operation inputs: `{{op_id.output}}` or `{{op_id.output.path}}` (exact placeholder preserves JSON type; embedded placeholders interpolate as strings)

### Operation Fields

- `id` (optional): unique operation ID within the task (auto-filled as `op-1`, ... if omitted)
- `tool` (required): registered tool name
- `input` (optional): tool-specific JSON input (`null`/missing is treated as `{}` during parsing)
- `depends_on` (optional): IDs of operations that must succeed first
- `timeout_ms` (optional): per-operation timeout in milliseconds, bounded by the remaining task deadline
- `retry` (optional): retry policy object `{ "max": <u32>, "backoff_ms": <u64> }` (opt-in)

Tool-specific input fields:

- `calculator`: `operation` (`add`/`subtract`/`multiply`/`divide`, with aliases), `a`, `b`
- `list_files`: `path` (optional, default `"."`)
- `read_file`: `path` (required), `max_bytes` (optional)
- `write_file`: `path` (required), `content` (required UTF-8 string), `overwrite` (optional bool, default `false`)
- `shell`: `command` (required string split on whitespace; no shell syntax)

### Validation Rules

- Unknown JSON fields are rejected (`deny_unknown_fields`) to catch typos early
- Task must contain at least one operation
- Maximum `1000` operations per task
- `timeout_ms` must be between `1` and `3_600_000`
- operation `timeout_ms` (when set) must be between `1` and `3_600_000`
- operation `retry.max` (when set) must be <= `10` and `retry.backoff_ms` must be <= `3_600_000`
- retries are rejected for side-effecting tools (`filesystem_write`, `shell_execution`)
- Operation IDs must be unique and non-empty
- Dependencies must exist, must not be self/duplicate references, and must not form cycles
- Pre-flight validation checks:
  - tool exists
  - required permissions are granted
  - tool input is valid (typed deserialization + tool `check()`; published JSON Schema is generated from the same input type)

If validation fails, **nothing executes**.

---

## Built-in Tools

| Tool | Required permissions | Description | Notes |
|---|---|---|---|
| `calculator` | none | Basic arithmetic | Supports `add/subtract/multiply/divide` (and aliases such as `addition`). Rejects division by zero and non-finite results (`inf`/`NaN`). |
| `list_files` | `filesystem_read` | Lists a directory inside the workspace | Returns sorted entries with `name`, `kind`, `size_bytes`, `modified_unix_secs`. Does not follow symlinks. Caps entries at 10,000 and reports truncation. |
| `read_file` | `filesystem_read` | Reads a UTF-8 text file inside the workspace | Default limit 1 MiB, hard limit 16 MiB. Rejects non-UTF-8 and oversized files. |
| `write_file` | `filesystem_write` | Creates or replaces a UTF-8 text file inside the workspace | Refuses to overwrite unless `overwrite: true`. Requires an explicit `--grant filesystem_write`. |
| `shell` | `shell_execution` | Runs an allowlisted command without a shell | Executes `program + args` directly (no `sh -c`), uses a cleared env with a small passthrough list, timeout, and capped stdout/stderr. Non-zero exit is returned as data, not a tool error. |

### Shell Tool Notes

- **Deny by default**: no commands are allowed unless you pass `--allow-command`
- Matching is **token-prefix based**:
  - allowing `cargo test` allows `cargo test --workspace`
  - it does **not** allow `cargo install ...`
- No quoting support; input is split on whitespace
- No shell parsing, so `; | && $()` are not interpreted as shell syntax (they are literal args)
- On Unix, timed-out/cancelled commands are killed as a process group; on Windows only the direct child is killed
- This is **not** a sandbox: an allowed command can still do anything that program can do under your user account

---

## Permissions

Available permissions:

- `filesystem_read` (granted by default)
- `filesystem_write` (used by `write_file`; never granted by default)
- `shell_execution` (never granted by default; still subject to the command allowlist)

Important properties:

- Permissions are granted by CLI configuration (`--grant ...`), not by the task file
- Enforcement happens twice:
  1. pre-flight validation in `ForgeEngine::validate` (reject whole task)
  2. per-operation re-check in `executor::execute_one` (defense in depth)

---

## CLI (`forge`)

Binary name: `forge` (crate: `forge-cli`; binary is `forge.exe` on Windows).

### Commands

- `forge tools` — list registered tools and required/granted permissions
- `forge run <task.json>` — execute a task
- `forge inspect <task.json>` — validate a task without executing it
- `forge inspect --schema [--tool NAME]` — print draft-07 JSON Schema for tool inputs
- `forge history [--limit N]` — list metadata-only execution history (newest first; default `20`)
- `forge replay <id>` — display a history record by full ID or unique prefix (never re-executes a task)
- `forge version` — print version and host platform info

### Global Options

- `--workspace <DIR>`: workspace root for filesystem tools and shell working directory (default `.`)
- `--grant <PERMISSION>`: grant a permission (repeatable)
- `--allow-command "<PREFIX>"`: allow a shell command prefix (repeatable)
- `--max-concurrency <N>`: max ready operations in `concurrent` mode (default `4`, range `1..=256`)
- `--format text|json`: output format
- `--progress[=BOOL]`: show live progress on stderr during `run` (default on for text, off for JSON; JSON stdout always stays machine-safe). An explicit value requires the equals form, e.g. `--progress=false`.
- `-v / -vv / -vvv`: increase stderr log verbosity (`RUST_LOG` overrides)

### Exit Codes

- `0`: success (task completed / inspect valid / listing printed)
- `1`: task failed, rejected, cancelled, invalid, or history record not found
- `2`: usage/I/O/parse error

### Examples

```bash
# List tools and granted permissions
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

# List history, then display one record (display only, no re-execution)
forge history --limit 5
forge --format json history
forge replay <id>

# Confirm the crate version and host platform
forge version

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
- `results[]` (per operation: `operation_id`, `tool`, `success`, `duration_ms`, `attempts`, `output`, optional `error`)
- `summary` (`total`, `succeeded`, `failed`)
- task-level `error` (for example timeout/cancelled)

### Behavior Notes

- A tool failure does not discard the whole report; it becomes a failed `ToolResult`
- In `sequential` mode, execution stops at the first failure and remaining operations are marked as skipped
- In `concurrent` mode, ready operations continue (subject to the concurrency limit and dependency skips)

---

## Observability and Schemas (V1.3)

### Progress events

`ForgeEngine::run_with_events` and `run_with_cancel_and_events` send typed
`ProgressEvent`s (`TaskStarted`, `OperationStarted`, `OperationFinished`,
`TaskFinished`) over an `mpsc::UnboundedSender`. Every operation emits one
`OperationStarted` followed by one `OperationFinished`, including pre-spawn
failures and operations skipped by dependency propagation. Payloads contain IDs,
names, status flags, durations, attempt counts and coarse error categories.
Tool inputs, outputs and raw error text are never included. If the receiver is
closed, emission is best-effort and never fails the task. The CLI renders these
events on **stderr**; `--format json` stdout remains only the final report.

### History and replay

Completed, failed, cancelled, and rejected runs are appended to
`<workspace>/.forge/history.jsonl` as metadata-only JSONL records: task and
operation IDs/names, statuses, durations, timestamps, granted permissions, and
redacted error categories. Missing files yield an empty history; malformed lines
(including invalid UTF-8) are counted and skipped; 1,000-record and 5 MiB
retention limits trim oldest entries. Unix permission hardening (`0700`
directory / `0600` file) is applied where supported. History write failures warn
on stderr but do not change the run result.

`forge history` lists records (newest first, `--limit 0` returns none) and
`forge replay <id>` displays one record. Replay is intentionally **display-only**:
task inputs are not persisted, so there is no confirmation/re-execution path and
no accidental tool execution.

### Tool input JSON Schemas

Each typed tool input derives `schemars::JsonSchema`; `Tool::input_schema()`
publishes it, and `forge inspect --schema` prints a draft-07 document for all
tools or a single `--tool`. The schema is generated from the same type used by
`serde` validation, so required/optional fields and `deny_unknown_fields` stay
in sync with runtime validation.

---

## Security and Limitations (Practical Summary)

This project applies good habits (least privilege, deny by default, bounded
resources), but it is **not a sandbox**.

### What Is Enforced Well (Within Project Scope)

- Unauthorized tools/permissions are rejected before execution
- `list_files`/`read_file`/`write_file` are confined to the workspace root via capability-relative I/O
- Path traversal (`..`), outside absolute paths, NUL bytes, and symlinks in filesystem tool paths are rejected
- On Unix, timed-out/cancelled shell commands get a process-group `SIGKILL` so descendants are cleaned up in supported paths
- Shell execution uses no shell interpreter, has an allowlist, limited env passthrough, timeout, and output caps
- History/progress records exclude tool inputs, outputs and raw error text

### Known Limits

- An allowlist does not make an allowed program safe (for example, `cargo test` can execute code from the workspace)
- Filesystem checks are not fully atomic; `cap-std` reduces escape risk but does not prove elimination of all same-root TOCTOU races
- Hard links and bind mounts can still bypass lexical/path checks
- No real CPU/memory/process-count limits
- Windows has no descendant process-group cleanup in v1.3; only the direct child is killed there
- A Unix descendant that deliberately leaves its process group is outside the cleanup guarantee
- Filesystem path restrictions apply to filesystem tools, not to what an allowed shell command may access

Full details: [docs/SECURITY.md](docs/SECURITY.md).

---

## Extending the Runtime (Add a New Tool)

Adding a tool does not require changing the engine:

1. Create a new tool type
2. Implement `TypedTool`:
   - `NAME`, `DESCRIPTION`, `PERMISSIONS`
   - `Input`, `Output`
   - `run(...)`
   - optional `check(...)` for extra validation
3. Derive `schemars::JsonSchema` for the input type so `forge inspect --schema` stays accurate
4. Register it in the CLI composition root (`build_engine`) or in any custom registry builder

Small reference example: `crates/forge-tools/src/calculator.rs`.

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
  history concurrency/retention/invalid UTF-8, filesystem symlink hardening
- Unix-only shell/process-group code: `cargo check` and `cargo clippy` against
  `x86_64-unknown-linux-gnu` passed; descendant-cleanup tests are Linux-gated
  and were not executable on this Windows host
- `cargo bench -p forge-runtime`: completed; I/O-bound concurrency scaled to the
  configured limit, and no-op overhead was about 9-26 us/op depending on mode/limit
- No dependency audit (`cargo audit` / `cargo deny`) was run

Local V1.4 verification (2026-12-20, `feature/forge-v1.4`, not published):

- `cargo fmt --all --check`: **PASS**
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (0 warnings)
- `cargo test --workspace`: **PASS** — forge-cli 28, forge-core 24,
  forge-runtime 108 (55 lib + 53 engine), forge-tools 36, doc-tests 0;
  196 tests total (150 published V1.3 baseline + 46 new), 0 failed
- V1.4 adds opt-in `--state-store[=BOOL]` and the read-only `executions`,
  `execution`, `recovery-plan` and `recovery-verify` commands. Recovery never
  executes tools and never automatically retries uncertain side effects.

See [docs/RELEASE_STATUS.md](docs/RELEASE_STATUS.md) for release-by-release evidence.

---

## Performance (Documented Summary)

A scheduler benchmark exists at `crates/forge-runtime/benches/scheduling.rs`.

V1.3 results measured in this environment (2026-12-18):

- for wait/I/O-style workloads, concurrency scales close to the configured limit
- no-op overhead was about 9-26 us/op depending on mode and concurrency limit
- results are host-specific and do not represent CPU-bound parallel speedup

---

## Future Roadmap (from project docs)

- Stronger shell isolation (rlimits, namespaces/seccomp, container/WASM sandboxing; Windows process-group cleanup)
- Fully atomic filesystem access guarantees beyond capability-relative resolution
- LLM front end that converts natural language into task JSON
- Long-running daemon mode and richer progress-event consumers
- Optional schema-driven validation layer (current validation uses the typed input types that generate the schemas)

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
- `docs/ARCHITECTURE.md`, `docs/SECURITY.md`, [docs/releases/V1.3.md](docs/releases/V1.3.md) — design, limits, and evidence

---

## License

FORGE is licensed under the MIT License. See [LICENSE](LICENSE).

Copyright (c) 2026 Abdalrhman Foly khames.

---

## Summary

FORGE is a clean Rust reference project for building an **agent tool execution runtime**:

- clear separation of concerns across core/tools/runtime/CLI
- extensible tool design and published input schemas
- safe-by-default permission model
- structured execution reports, progress events, and metadata-only history
- documented limitations for a learning-grade, non-production runtime
- a solid base for future extensions (LLM planner, stronger isolation, more tools)
