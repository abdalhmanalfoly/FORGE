# FORGE MINI Development Audit (Phase Zero)

Date: 2026-12-16  
Repository: `D:\collega active\rust\forge-mini\forge-mini`  
Branch: `main` (tracking `origin/main`)  
HEAD: `ea32303 docs: rewrite README in English`  
Working tree: clean at audit start (`git status --short --branch` showed only branch line)

## Scope

This audit was performed before any source-code changes, per mission instructions. It is based on:
- direct source inspection of all crates (`forge-core`, `forge-tools`, `forge-runtime`, `forge-cli`)
- docs/examples inspection (`README.md`, `docs/ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/LEARNING_GUIDE.md`, `examples/*.json`)
- Git/GitHub metadata inspection
- static test inventory scan
- attempted baseline toolchain/test commands (see Baseline section)

No feature implementation was started.

## Baseline Verification (Actual)

### Commands attempted/executed

```text
git status --short --branch
git remote -v
git log --oneline -n 5
# initial attempt (before PATH/toolchain discovery)
cargo --version && rustc --version
cmd.exe /c "where cargo"
cmd.exe /c "where rustc"

# after toolchain availability confirmed (PATH included ~/.cargo/bin)
export PATH="/c/Users/A1/.cargo/bin:$PATH"
rustc --version
cargo --version
rustfmt --version
cargo fmt --version
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

### Results

- Git repo was clean and synced with `origin/main` at audit start.
- Remote: `https://github.com/abdalhmanalfoly/forge-mini.git` (fetch/push).
- Rust toolchain was initially not on PATH in this shell session, then located at `C:\Users\A1\.cargo\bin` and verified:
  - `rustc 1.100.1 (20ddd0171 2026-11-25)`
  - `cargo 1.100.1 (3acc79c0c 2026-11-05)`
  - `rustfmt 1.11.0-stable (20ddd01716 2026-11-25)`
  - `cargo fmt 1.11.0-stable (20ddd01716 2026-11-25)`

### Baseline tests/format/lint status (actual)

**Executed successfully (no code changes before baseline run).**

- `cargo test --workspace` PASS
  - `forge-cli` integration tests (`tests/cli.rs`): **13 passed, 0 failed**
  - `forge-core` unit tests: **21 passed, 0 failed**
  - `forge-runtime` unit tests: **0 passed, 0 failed** (no unit tests in `src/lib.rs`)
  - `forge-runtime` integration tests (`tests/engine.rs`): **24 passed, 0 failed**
  - `forge-tools` unit tests: **29 passed, 0 failed**
  - Doc-tests: **0 passed, 0 failed** in `forge-core`, `forge-runtime`, `forge-tools` (3 doctest binaries total)
  - **Workspace total: 87 passed, 0 failed, 0 ignored**
- `cargo fmt --all --check` PASS (exit code 0, no diff)
- `cargo clippy --workspace --all-targets -- -D warnings` PASS (`Finished dev profile`, no warnings/errors)

### README claim vs verified evidence

- `README.md` claims: "99 passed, 0 failed" (previous local run) and clippy passing.
- Actual verified baseline on 2026-12-16 in this environment: **87 passed, 0 failed, 0 ignored**.
- Static source attribute scan also found **87** `#[test]` / `#[tokio::test]` attributes, matching the executed total.
- Conclusion: README's "99 passed" claim is **not reproducible** from the current repository state; current verified baseline is 87 passing tests. No tests were removed/hidden.

## Current Architecture (Verified)

## Workspace / crates

Cargo workspace (`resolver = "3"`, Rust 2024, `unsafe_code = "forbid"`):
- `crates/forge-core` — shared types/traits/errors/permissions (no I/O, no async runtime)
- `crates/forge-tools` — built-in tools + workspace/shell policies
- `crates/forge-runtime` — registry, executor, scheduler, engine
- `crates/forge-cli` — `forge` binary (composition root)

## Module responsibilities

### `forge-core`
- `task.rs`: `Task`, `Operation`, `ExecutionMode` (`Sequential`/`Concurrent`), `TaskStatus` state machine, JSON parsing (`deny_unknown_fields`), normalization (`op-N` IDs), timeout default/max.
- `tool.rs`: object-safe `Tool` trait + typed `TypedTool` trait; blanket impl handles JSON parse/validate/serialize and boxed async execution.
- `permissions.rs`: `Permission` enum (`FilesystemRead`, `FilesystemWrite`, `ShellExecution`), `PermissionSet` (default read-only), parsing/display.
- `result.rs`: `ToolResult`, `ExecutionSummary`, `ExecutionReport` (serializable).
- `error.rs`: `ToolError` (tool-level) and `ForgeError` (runtime/validation-level), including `Rejected(Vec<ForgeError>)`.

### `forge-tools`
- `calculator.rs`: pure arithmetic tool, no permissions, validates div-by-zero/non-finite.
- `filesystem.rs`: `Workspace` path confinement + `ListFilesTool` + `ReadFileTool` (`filesystem_read` only). Rejects traversal/outside absolute paths/symlinks; size/list caps.
- `shell.rs`: `ShellPolicy` + `ShellTool` (`shell_execution`). No shell interpreter (`Command::new(program).args(args)`), token-prefix allowlist, cleared env passthrough, timeout/kill-on-drop, capped stdout/stderr.
- `lib.rs`: exports built-ins (`CalculatorTool`, `ListFilesTool`, `ReadFileTool`, `ShellPolicy`, `ShellTool`, `Workspace`).

### `forge-runtime`
- `registry.rs`: `ToolRegistry` (`BTreeMap<String, Arc<dyn Tool>>`), duplicate detection, ordered iteration.
- `executor.rs`: `execute_one()`; re-checks permissions, times execution, converts `ToolError`/permission denial into `ToolResult`.
- `scheduler.rs`: bounded concurrency via `JoinSet` refill, `tokio::select!` on cancel/deadline/join, fail-fast for sequential, per-job result slots in submission order, panic isolation.
- `engine.rs`: pre-flight validation (shape/IDs/timeout/tools/permissions/input validation), prepares jobs, runs scheduler, maps termination to task status/report.

### `forge-cli`
- `commands.rs`: clap CLI (`tools`, `run`, `inspect`, `version`), global options (`--workspace`, `--grant`, `--allow-command`, `--max-concurrency`, `--format`, `-v`), engine composition, Ctrl-C cancellation token wiring.
- `output.rs`: human-readable/JSON rendering for tools/inspect/run/version/rejection.
- `main.rs`: logging init + dispatch + exit code mapping.

## Execution lifecycle (current)

1. CLI reads task JSON (`Task::from_json`), normalizes missing op IDs.
2. CLI builds engine (workspace, shell policy, permissions, registry).
3. `ForgeEngine::run_with_cancel` validates task and rejects before execution on any issue.
4. Engine transitions `Pending -> Running`, builds owned jobs (`Arc<dyn Tool>` + cloned JSON input).
5. Scheduler executes with mode policy:
   - sequential: limit 1, fail-fast
   - concurrent: limit `max_concurrency`, no fail-fast
6. Executor re-checks permissions and executes each tool; errors become `ToolResult` failures.
7. Engine maps outcome to `Completed/Failed/Cancelled` and builds `ExecutionReport`.

## Security model (current, code-verified)

- Default permissions: read-only (`filesystem_read` only).
- `filesystem_write` and `shell_execution` require explicit CLI grant.
- Permission enforcement is defense-in-depth (engine validation + executor re-check).
- Task JSON cannot grant permissions (`deny_unknown_fields`; no permission field).
- Filesystem tools confine paths through `Workspace::resolve`:
  - rejects NUL
  - lexical `.`/`..` normalization
  - rejects escaping above root / outside-root absolute paths
  - rejects symlink components (walks components via `symlink_metadata`)
  - read/list bounds (`read_file` size limits, `list_files` max entries)
- Shell tool:
  - deny by default allowlist
  - token-prefix matching (not shell parsing)
  - no shell interpreter (`sh -c` not used)
  - env cleared then selective passthrough
  - stdin null, stdout/stderr piped+capped
  - timeout kills child (`kill_on_drop` + explicit kill on timeout)

## Known technical debt / limitations (confirmed)

1. **No `write_file` tool** exists; `filesystem_write` permission is defined but unused.
2. **No per-operation timeout** field; only task-level `timeout_ms`.
3. **No retry mechanism** / retry policy metadata in task schema or runtime.
4. **No `depends_on` DAG dependencies**; scheduler only supports sequential/concurrent modes.
5. **No output passing** between operations.
6. **No progress event stream API** (`run_with_events` absent); CLI does not stream events.
7. **No execution history persistence** and no `forge history` / `forge replay`.
8. **No JSON Schema generation** / `forge inspect --schema`.
9. **Workspace TOCTOU** remains (validate then open/read pattern; documented in code/docs).
10. **Shell timeout kills direct child only**; no process-group/cgroup descendant cleanup.
11. **No resource limits** (CPU/memory/process/network) beyond time/output caps.
12. README test-count claim (99) is not currently reproducible in this environment due to missing toolchain.

## Tests and benchmark inventory (static)

### Existing automated tests (by location)
- CLI integration tests: `crates/forge-cli/tests/cli.rs` (14)
- Core unit tests: `error.rs` (2), `permissions.rs` (5), `result.rs` (4), `task.rs` (7), `tool.rs` (3)
- Runtime integration tests: `crates/forge-runtime/tests/engine.rs` (12)
- Tool unit tests: `calculator.rs` (7), `filesystem.rs` (17), `shell.rs` (16)

### Benchmarks
- `crates/forge-runtime/benches/scheduling.rs` (manual benchmark binary, not Criterion harness)
  - compares sequential/concurrent scheduling for sleep workload
  - measures no-op engine overhead

## Compatibility risks for planned work

- **Schema evolution risk (1.1/1.2):** adding fields (`timeout_ms` per operation, `retry`, `depends_on`) must preserve serde defaults and reject/accept behavior compatible with existing tasks.
- **Scheduler refactor risk (1.2):** DAG scheduling can break fail-fast semantics, ordering/reporting, and max-concurrency guarantees.
- **CLI behavior risk (1.3):** adding `history/replay/inspect --schema` must not break existing command outputs/exit codes.
- **Security regression risk:** write_file and output passing can accidentally bypass path/permission/validation checks.
- **Process behavior risk (1.3):** process-group changes may be platform-specific; Windows support must be handled carefully without unsafe code.
- **Observability risk:** event/history logging can leak sensitive inputs or secrets if not filtered.

## Recommended implementation order (dependency-aware)

1. **Unblock baseline execution** (install/locate Rust toolchain in environment) and capture real `test/fmt/clippy` baseline.
2. **V1.1.1 write_file** (new tool + permissions + tests) before retry/output features that may interact with side effects.
3. **V1.1.2 per-operation timeout** (schema + scheduler/executor/engine wiring) before retry.
4. **V1.1.3 retry** (depends on per-op timeout/deadline semantics and error classification).
5. **V1.1.4 compatibility/docs/release verification**.
6. **V1.2.1 depends_on schema + validation** (DAG parse/validate only).
7. **V1.2.2 DAG scheduler** (ready queue + join set + concurrency + deterministic reporting).
8. **V1.2.3 failure propagation / skip policy**.
9. **V1.2.4 output passing** (safe reference resolution + revalidation) after DAG semantics stabilize.
10. **V1.2.5 sequential compatibility/mode precedence + docs**.
11. **V1.3.1 progress events** (engine/CLI) before history replay UX extensions.
12. **V1.3.2 history/audit log + CLI commands**.
13. **V1.3.3 shell process-group isolation** (platform-aware, tests).
14. **V1.3.4 Workspace hardening (cap-std / capability-based approach)** with migration path from current `Workspace`.
15. **V1.3.5 JSON schema generation + `forge inspect --schema`**.
16. Per-release PR/self-review workflow after each release gate passes.

## Audit conclusion

The codebase matches the documented V1.0 architecture and known limitations closely. The main blocker before implementation is **missing Rust toolchain in this environment**, which prevents baseline test/fmt/clippy verification required by the mission. Phase One planning can proceed, but V1.1 implementation should not be claimed complete until baseline and new checks are executed in a toolchain-enabled environment.

## Addendum (2026-12-16, verified in this environment)

Toolchain discovered at `C:\Users\A1\.cargo\bin` and verified:
- `rustc 1.100.1 (00da6ba6b 2026-12-01)`
- `cargo 1.100.1 (34d507333 2026-12-01)`
- `rustfmt 1.11.0-stable (00da6ba6b 2026-12-01)`

Verified baseline commands (PATH override used):
- `cargo fmt --all --check` -> PASS
- `cargo clippy --workspace --all-targets -- -D warnings` -> PASS
- `cargo test --workspace` -> PASS (87 passed, 0 failed, 0 ignored)
  - forge-cli: 13 passed
  - forge-core: 21 passed
  - forge-runtime: 24 passed
  - forge-tools: 29 passed
  - doc-tests: 0

Note: README states "99 tests" passed in v0.1.0; this is not reproducible on the current code baseline in this environment (actual 87). V1.1 adds tests and the workspace total increases (see V1.1 verification).
