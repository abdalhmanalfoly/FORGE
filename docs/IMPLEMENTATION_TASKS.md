# FORGE MINI Implementation Tasks (V1.1-V1.3)

Status date: 2026-12-18  
Planning basis: `docs/DEVELOPMENT_AUDIT.md` (Phase Zero audit)  
Verification environment: Rust toolchain available at `C:\Users\A1\.cargo\bin`; gate commands are executed and recorded per release.

## Status legend
- `Pending` = not started
- `In Progress` = actively being implemented
- `Blocked` = cannot proceed due to dependency/external blocker
- `Completed` = code + tests + acceptance criteria verified

## Release V1.1 (Complete Missing Runtime Capabilities)

## Task FORGE-001
**Title:** Establish verifiable Rust baseline (toolchain + V1.0 checks)  
**Release:** 1.1 (gate prerequisite)  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** None  
**Files affected:** `docs/DEVELOPMENT_AUDIT.md`, `docs/RELEASE_STATUS.md`  
**Objective:** Run the real V1.0 baseline and record actual results before feature work.  
**Implementation plan:**
- Install/locate Rust toolchain compatible with workspace (`rust-version 1.85`, edition 2024).
- Run baseline commands and capture outputs.
- Compare actual results with README claim (99 tests).
- If baseline fails, investigate/document before feature coding.
**Acceptance criteria:**
- `cargo --version` and `rustc --version` recorded.
- Baseline test/fmt/clippy commands executed and results recorded.
- Any mismatch vs README claim documented with evidence.
**Tests required:** Existing suite only (baseline).  
**Security considerations:** No code changes; ensure no secrets in captured logs.  
**Verification command:** `cargo test --workspace`; `cargo fmt --all --check`; `cargo clippy --workspace --all-targets -- -D warnings`

## Task FORGE-002
**Title:** Add `write_file` tool schema and safe path handling  
**Release:** 1.1  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-001  
**Files affected:** `crates/forge-tools/src/filesystem.rs`, `crates/forge-tools/src/lib.rs`, `crates/forge-cli/src/commands.rs`, `crates/forge-core/src/error.rs` (if needed)  
**Objective:** Implement `write_file` with workspace confinement and explicit overwrite semantics.  
**Implementation plan:**
- Add `WriteFileTool` (`TypedTool`) requiring `Permission::FilesystemWrite`.
- Input schema: `path`, `content`, optional `overwrite` (default false).
- Reuse `Workspace` root resolution and reject traversal/absolute-outside/symlink escapes.
- Validate parent dir exists and is within workspace.
- Use `create_new` when `overwrite=false`; explicit overwrite path when `overwrite=true`.
- Ensure no silent overwrite and no policy bypass.
**Acceptance criteria:**
- `write_file` registered in CLI.
- Default remains read-only; write requires explicit `--grant filesystem_write`.
- Existing files are not overwritten unless `overwrite=true`.
- Symlink/path traversal/absolute escape attempts rejected.
**Tests required:** Unit/integration tests for create, reject existing, explicit overwrite, missing parent, traversal, absolute path, symlink, permission denied, empty content.  
**Security considerations:** TOCTOU remains possible in current Workspace model; document residual risk and design for cap-std migration.  
**Verification command:** `cargo test -p forge-tools --lib`; `cargo test -p forge-cli --test cli`

## Task FORGE-003
**Title:** Add per-operation timeout schema and validation  
**Release:** 1.1  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-001  
**Files affected:** `crates/forge-core/src/task.rs`, `crates/forge-core/src/error.rs`, `crates/forge-runtime/src/engine.rs`  
**Objective:** Support optional `timeout_ms` per operation with safe defaults and validation.  
**Implementation plan:**
- Extend `Operation` with optional `timeout_ms` (serde default/compat).
- Validate non-zero and <= remaining task budget constraints (where statically knowable).
- Preserve old task JSON compatibility.
- Update task normalization/validation logic and error messages.
**Acceptance criteria:**
- Existing tasks without `timeout_ms` still parse and run unchanged.
- Invalid per-op timeout values produce clear validation errors.
- Operation timeout never exceeds task deadline.
**Tests required:** Core serde/validation tests for missing/invalid/edge timeout values; engine validation tests for deadline interactions.  
**Security considerations:** Prevent denial-of-service via absurd timeout values; keep bounds consistent.  
**Verification command:** `cargo test -p forge-core`; `cargo test -p forge-runtime --test engine`

## Task FORGE-004
**Title:** Enforce per-operation timeout in scheduler/executor  
**Release:** 1.1  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-003  
**Files affected:** `crates/forge-runtime/src/scheduler.rs`, `crates/forge-runtime/src/executor.rs`, `crates/forge-runtime/src/engine.rs`, `crates/forge-core/src/result.rs` (if metadata needed)  
**Objective:** Apply operation-level timeouts during execution without breaking task-level timeout/cancellation.  
**Implementation plan:**
- Compute effective deadline per operation (`min(task_deadline, op_deadline)`).
- Wrap tool execution with timeout handling.
- Ensure timed-out operations produce consistent failure result/error.
- Preserve cancellation semantics and avoid orphaned tasks.
**Acceptance criteria:**
- Op finishes before timeout -> success.
- Op exceeds timeout -> timeout failure.
- Task deadline wins over longer op timeout.
- Concurrent ops have independent op deadlines.
- Cleanup occurs (no hanging background execution).
**Tests required:** Runtime async tests with paused time for timeout precedence and cleanup; concurrency tests with mixed timeout values.  
**Security considerations:** Timeout path must not leak partial privileged work; avoid retrying timed-out side effects automatically.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-005
**Title:** Add retry config schema and retry-safety policy  
**Release:** 1.1  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-003  
**Files affected:** `crates/forge-core/src/task.rs`, `crates/forge-core/src/error.rs`, `crates/forge-runtime/src/engine.rs`, `docs/SECURITY.md`  
**Objective:** Introduce retry metadata with explicit safety constraints.  
**Implementation plan:**
- Add optional `retry { max, backoff_ms }` to operations (serde defaults).
- Validate bounds (`max`, `backoff_ms`) and reject unsafe/invalid configs.
- Define retry-eligible error classes (initially `Io`, `CommandTimedOut`) and explicit non-retry classes (`InvalidInput`, `PermissionDenied`, validation errors).
- Document side-effect policy (shell/write retries opt-in only).
**Acceptance criteria:**
- Schema parses valid retry configs and rejects invalid ones.
- Policy is explicit in docs and code.
- No automatic retry for non-retryable errors.
**Tests required:** Core parsing/validation tests; policy unit tests for error classification.  
**Security considerations:** Retries can duplicate side effects; require opt-in and document clearly.  
**Verification command:** `cargo test -p forge-core`

## Task FORGE-006
**Title:** Implement retry execution with backoff and deadlines  
**Release:** 1.1  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-004, FORGE-005  
**Files affected:** `crates/forge-runtime/src/executor.rs`, `crates/forge-runtime/src/scheduler.rs`, `crates/forge-core/src/result.rs`, `crates/forge-cli/src/output.rs`  
**Objective:** Execute retry loops safely and expose attempts in reports.  
**Implementation plan:**
- Add retry loop around operation execution (or executor wrapper) respecting task/op deadlines.
- Apply backoff between attempts (cancellable).
- Stop on success, non-retryable error, or deadline exhaustion.
- Record attempt count / retry metadata in results/report.
**Acceptance criteria:**
- Retry happens only for allowed errors and configured ops.
- Backoff is applied and cancellable.
- Deadlines cap total retry time.
- Report includes retry attempts.
**Tests required:** Runtime tests for retry success/failure, non-retryable errors, deadline capping, cancellation during backoff.  
**Security considerations:** No retries for side-effecting ops unless explicitly configured; never retry permission/validation failures.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-007
**Title:** V1.1 compatibility, docs, and release gate verification  
**Release:** 1.1  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-002, FORGE-004, FORGE-006  
**Files affected:** `README.md`, `docs/SECURITY.md`, `docs/ARCHITECTURE.md` (if needed), `docs/releases/V1.1.md`, `docs/RELEASE_STATUS.md`, task examples/tests  
**Objective:** Finalize V1.1 without regressing V1.0 behavior.  
**Implementation plan:**
- Update docs/examples for `write_file`, per-op timeout, retry.
- Add migration/compat tests for old task JSON.
- Run full fmt/clippy/tests and capture evidence.
- Prepare V1.1 release notes.
**Acceptance criteria:**
- All V1.0 + V1.1 tests pass.
- fmt/clippy pass.
- No implicit `filesystem_write` grant.
- V1.1 release doc completed with evidence.
**Tests required:** Full workspace tests + targeted security/compat tests.  
**Security considerations:** Verify docs do not overclaim sandbox/TOCTOU fixes.  
**Verification command:** `cargo fmt --all --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`

## Release V1.2 (Dependency-Aware DAG Execution)

## Task FORGE-008
**Title:** Add `depends_on` schema and graph validation  
**Release:** 1.2  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-007  
**Files affected:** `crates/forge-core/src/task.rs`, `crates/forge-runtime/src/engine.rs`, `crates/forge-core/src/error.rs`  
**Objective:** Parse and validate operation dependency graphs before execution.  
**Implementation plan:**
- Extend `Operation` with `depends_on: Vec<String>` (default empty).
- Validate duplicate op IDs, unknown deps, self-deps, cycles.
- Use Kahn's algorithm (or documented equivalent) for topo validation/order metadata.
- Surface graph errors via existing rejection path.
**Acceptance criteria:**
- Invalid graphs rejected before any tool execution.
- Unknown/cycle/self-dependency errors are explicit.
- Existing tasks with no `depends_on` remain valid.
**Tests required:** Core parse/validation tests for graph cases (empty, unknown, duplicate, self, cycle).  
**Security considerations:** Prevent malformed graphs from triggering partial execution.  
**Verification command:** `cargo test -p forge-core`; `cargo test -p forge-runtime --test engine`

## Task FORGE-009
**Title:** Implement DAG-ready scheduler with concurrency limits  
**Release:** 1.2  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-008  
**Files affected:** `crates/forge-runtime/src/scheduler.rs`, `crates/forge-runtime/src/engine.rs`  
**Objective:** Execute dependency-aware operations using ready queue + in-degree tracking.  
**Implementation plan:**
- Build adjacency/dependents and in-degree maps.
- Seed ready queue with zero-dependency ops.
- Schedule ready ops in `JoinSet` respecting max concurrency.
- On success, decrement dependent in-degrees and enqueue newly ready ops.
- Preserve deterministic reporting/order rules as defined.
**Acceptance criteria:**
- Operations never start before dependencies complete successfully.
- Independent branches run concurrently within limit.
- Diamond graph passes (A first, B/C concurrent, D last).
**Tests required:** Scheduler/engine DAG tests including diamond graph and concurrency assertions.  
**Security considerations:** Ensure dependency gating cannot be bypassed by race conditions.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-010
**Title:** Dependency failure propagation and skip semantics  
**Release:** 1.2  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-009  
**Files affected:** `crates/forge-runtime/src/scheduler.rs`, `crates/forge-core/src/result.rs`, `crates/forge-cli/src/output.rs`  
**Objective:** Skip transitive dependents of failed ops while continuing independent branches.  
**Implementation plan:**
- On op failure, mark direct/transitive dependents as skipped.
- Record skip reason (which dependency failed / blocked chain).
- Continue scheduling independent ready ops.
- Integrate with retries/timeouts so final failure state is used.
**Acceptance criteria:**
- Failed op causes transitive dependent skips.
- Independent branches still execute.
- Reports clearly show skipped reason.
**Tests required:** Multi-level failure propagation tests; mixed success/failure DAG tests.  
**Security considerations:** Prevent skipped ops from partially executing after dependency failure.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-011
**Title:** Safe output passing between operations  
**Release:** 1.2  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-009  
**Files affected:** `crates/forge-runtime/src/engine.rs` (or new resolver module), `crates/forge-core/src/error.rs`, `crates/forge-core/src/tool.rs` (validation reuse), docs  
**Objective:** Resolve references from prior successful outputs into dependent op inputs safely.  
**Implementation plan:**
- Support limited placeholder syntax like `{{op_id.output.path}}` (JSON Pointer-like subset).
- Resolve only from completed successful dependencies.
- Preserve JSON types (no string coercion unless exact-string placeholder).
- Re-run tool input validation on resolved input before execution.
- Reject missing refs/invalid paths/type mismatches.
**Acceptance criteria:**
- Valid references resolve correctly.
- Invalid/missing references fail with clear errors.
- Resolved inputs still pass normal permission/tool validation.
- No template-engine features beyond documented scope.
**Tests required:** Unit tests for resolver; integration tests for valid/invalid refs and type preservation.  
**Security considerations:** Treat dependency outputs as untrusted; no bypass of schema/permission checks.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-012
**Title:** Sequential mode compatibility and DAG mode precedence  
**Release:** 1.2  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-009, FORGE-010, FORGE-011  
**Files affected:** `crates/forge-core/src/task.rs`, `crates/forge-runtime/src/engine.rs`, `docs/ARCHITECTURE.md`, `docs/releases/V1.2.md`  
**Objective:** Preserve V1.0 mode behavior while supporting explicit dependencies.  
**Implementation plan:**
- Define/implement precedence rules for `mode` + `depends_on`.
- For `sequential`, add implicit chain dependencies (while honoring explicit deps).
- For `concurrent`, run independent ops concurrently unless deps require ordering.
- Document compatibility and precedence.
**Acceptance criteria:**
- Existing V1.0 sequential/concurrent tasks behave unchanged.
- Explicit dependencies work in both modes.
- Precedence rules documented and tested.
**Tests required:** Compatibility regression tests with old examples/tasks; mixed mode+depends_on tests.  
**Security considerations:** Avoid accidental execution-order bypass when combining modes.  
**Verification command:** `cargo test --workspace`

## Task FORGE-013
**Title:** V1.2 verification, benchmarks, and release docs  
**Release:** 1.2  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-012  
**Files affected:** `docs/releases/V1.2.md`, `docs/RELEASE_STATUS.md`, `README.md` (if needed), benchmark notes  
**Objective:** Prove V1.2 readiness and document behavior/performance.  
**Implementation plan:**
- Run full verification suite and DAG-focused tests.
- Capture benchmark comparison (sequential/concurrent vs DAG scheduling overhead).
- Document limitations and compatibility.
**Acceptance criteria:**
- V1.0+V1.1+V1.2 tests pass.
- Benchmarks recorded with methodology/hardware caveats.
- Release doc completed.
**Tests required:** Full workspace tests; benchmark runs.  
**Security considerations:** Include output-passing and failure-propagation security notes.  
**Verification command:** `cargo fmt --all --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`

## Release V1.3 (Observability and Security)

## Task FORGE-014
**Title:** Add progress event types and `run_with_events` API  
**Release:** 1.3  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-013  
**Files affected:** `crates/forge-runtime/src/engine.rs`, `crates/forge-runtime/src/lib.rs` (or `events.rs`), `crates/forge-runtime/src/scheduler.rs`  
**Objective:** Emit structured execution progress events without breaking existing API.  
**Implementation plan:**
- Define typed events (`TaskStarted`, `OperationStarted`, `OperationFinished`, `TaskFinished`).
- Add `run_with_events(task, tx)` using `tokio::sync::mpsc`.
- Preserve existing `run()` API as wrapper.
- Handle closed receiver gracefully (no task failure solely due to observer drop).
**Acceptance criteria:**
- Events emitted in correct order for success/failure/cancel paths.
- Existing `run()` behavior unchanged.
- No secret-bearing payloads in events.
**Tests required:** Runtime tests for event ordering and closed receiver behavior.  
**Security considerations:** Event payloads must exclude sensitive inputs/outputs by default.  
**Verification command:** `cargo test -p forge-runtime --test engine`

## Task FORGE-015
**Title:** CLI progress rendering from event stream  
**Release:** 1.3  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-014  
**Files affected:** `crates/forge-cli/src/commands.rs`, `crates/forge-cli/src/output.rs`, `crates/forge-cli/tests/cli.rs`  
**Objective:** Show live progress in CLI while preserving final report output.  
**Implementation plan:**
- Subscribe to event channel in `run` command.
- Render concise progress lines to stderr/stdout according to UX choice (documented).
- Keep JSON output mode machine-safe (no progress noise on stdout unless explicitly designed).
**Acceptance criteria:**
- CLI shows progress for running tasks.
- JSON report output remains parseable.
- Existing CLI tests updated/extended.
**Tests required:** CLI integration tests for text/json modes with progress enabled.  
**Security considerations:** Do not print secrets or raw sensitive tool inputs.  
**Verification command:** `cargo test -p forge-cli --test cli`

## Task FORGE-016
**Title:** Execution history persistence (`.forge/history.jsonl`)  
**Release:** 1.3  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-014  
**Files affected:** `crates/forge-runtime/src/*` (history module), `crates/forge-cli/src/commands.rs`, `docs/SECURITY.md`  
**Objective:** Persist safe execution audit records.  
**Implementation plan:**
- Add history writer/reader for JSONL records.
- Record task/op IDs, tool names, statuses, durations, timestamps, granted permissions.
- Exclude secrets and sensitive raw inputs/outputs.
- Handle missing file, malformed lines, and append safely.
**Acceptance criteria:**
- History file created/appended correctly.
- Malformed lines do not crash listing.
- No secrets/sensitive inputs stored.
**Tests required:** Unit tests for serialization/parsing; integration tests for append/read behavior.  
**Security considerations:** Restrict permissions where supported; define retention/size behavior.  
**Verification command:** `cargo test -p forge-runtime`; `cargo test -p forge-cli --test cli`

## Task FORGE-017
**Title:** Add `forge history` and `forge replay <id>` commands  
**Release:** 1.3  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-016  
**Files affected:** `crates/forge-cli/src/commands.rs`, `crates/forge-cli/src/output.rs`, `crates/forge-cli/tests/cli.rs`, docs  
**Objective:** Expose history and safe replay UX.  
**Implementation plan:**
- Add CLI subcommands for history listing and replay.
- Replay should safely reconstruct/display original request; if re-execution supported, require explicit confirmation and revalidate permissions/policy.
- Ensure `history` never executes tools.
**Acceptance criteria:**
- `forge history` lists records.
- `forge replay <id>` behaves safely and predictably.
- No accidental execution during history display.
**Tests required:** CLI tests for history listing, missing ID, malformed history, replay confirmation path.  
**Security considerations:** Re-execution must not bypass grants/validation; avoid replaying secrets.  
**Verification command:** `cargo test -p forge-cli --test cli`

## Task FORGE-018
**Title:** Shell process-group isolation and descendant cleanup  
**Release:** 1.3  
**Priority:** P0  
**Status:** Completed (Unix implementation; Windows direct-child limitation documented)  
**Dependencies:** FORGE-013  
**Files affected:** `crates/forge-tools/src/shell.rs`, `Cargo.toml`/crate deps (if needed), docs/security notes  
**Objective:** Ensure timed-out/cancelled shell commands kill descendant processes safely.  
**Implementation plan:**
- Use process-group leadership (`process_group(0)` on supported Unix) and group kill on timeout/cancel.
- Preserve no-shell execution and allowlist model.
- Keep `unsafe_code = "forbid"` (use safe APIs/crates such as `rustix` only if justified).
- Add platform-specific handling/tests and document Windows limitations if any.
**Acceptance criteria:**
- Direct child and descendants are cleaned up on timeout/cancel (supported platforms).
- Existing shell behavior remains compatible.
- No unsafe code introduced.
**Tests required:** Shell tests for child + descendant timeout cleanup and cancellation.  
**Security considerations:** Avoid orphan processes and pipe-hang issues; do not claim unsupported OS guarantees.  
**Verification command:** `cargo test -p forge-tools --lib`

## Task FORGE-019
**Title:** Workspace hardening with cap-std (TOCTOU mitigation path)  
**Release:** 1.3  
**Priority:** P0  
**Status:** Completed (defense-in-depth; residual TOCTOU limits documented)  
**Dependencies:** FORGE-002, FORGE-013  
**Files affected:** `crates/forge-tools/src/filesystem.rs`, `crates/forge-tools/Cargo.toml`, `docs/SECURITY.md`, `docs/ARCHITECTURE.md`  
**Objective:** Reduce path/symlink race risk using capability-based filesystem APIs.  
**Implementation plan:**
- Introduce `cap-std`-backed workspace operations for read/write/list.
- Keep `Workspace` API compatible where practical.
- Preserve traversal/symlink rejection semantics.
- Document remaining platform-specific limits.
**Acceptance criteria:**
- Existing filesystem tests still pass.
- New adversarial symlink/race-oriented tests added.
- Security docs updated with mitigations and residual risks.
**Tests required:** Filesystem unit/integration tests (existing + new adversarial cases).  
**Security considerations:** Do not overclaim full TOCTOU elimination unless proven by design/platform guarantees.  
**Verification command:** `cargo test -p forge-tools --lib`

## Task FORGE-020
**Title:** JSON Schema generation and `forge inspect --schema`  
**Release:** 1.3  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-012  
**Files affected:** `crates/forge-core/src/tool.rs`, tool input types, `crates/forge-cli/src/commands.rs`, `crates/forge-cli/src/output.rs`, CLI tests, docs  
**Objective:** Expose machine-readable schemas for tool inputs.  
**Implementation plan:**
- Add `schemars` (or compatible) derives/metadata to tool input types.
- Provide schema access via tool metadata/registry.
- Add `forge inspect --schema` (and/or JSON mode support) for per-tool/all-tools schema output.
- Keep schema in sync with actual validation constraints.
**Acceptance criteria:**
- CLI outputs valid JSON schema for registered tools.
- Schemas reflect required/optional fields accurately.
- Invalid/valid sample inputs align with schema + runtime validation.
**Tests required:** CLI tests for schema output; schema-vs-validation consistency tests.  
**Security considerations:** Schema output must not expose secrets or unsafe internal paths.  
**Verification command:** `cargo test -p forge-cli --test cli`

## Task FORGE-021
**Title:** V1.3 verification, docs, and release gate  
**Release:** 1.3  
**Priority:** P0
**Status:** Completed
**Dependencies:** FORGE-015, FORGE-017, FORGE-018, FORGE-019, FORGE-020
**Files affected:** `docs/releases/V1.3.md`, `docs/RELEASE_STATUS.md`, `README.md`, `docs/SECURITY.md`  
**Objective:** Finalize V1.3 with evidence and honest limitations.  
**Implementation plan:**
- Run full fmt/clippy/tests and benchmarks.
- Validate event/history/shell/workspace/schema acceptance gates.
- Document exact guarantees, residual risks, and platform caveats.
**Acceptance criteria:**
- All release gates pass with evidence.
- Docs match actual behavior.
- No unresolved critical security regressions.
**Tests required:** Full workspace tests + target security/CLI/runtime tests + benchmarks.  
**Security considerations:** Explicitly document any non-portable guarantees (process groups, file permissions).  
**Verification command:** `cargo fmt --all --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`

## Cross-release PR / workflow tasks (mandatory)

## Task FORGE-022
**Title:** V1.1 PR + self-review workflow execution  
**Release:** 1.1  
**Priority:** P0  
**Status:** Completed (PR #1 merged by owner)
**Dependencies:** FORGE-007
**Files affected:** GitHub branch/PR metadata, `docs/RELEASE_STATUS.md`, `docs/releases/V1.1.md`  
**Objective:** Deliver V1.1 as reviewed PR (not merged).  
**Implementation plan:**
- Create/switch to `feature/forge-v1.1` from correct base.
- Commit/push verified changes.
- Open PR to default branch with required template content.
- Perform self-review on actual diff, fix issues, re-review.
- Post self-review comment and stop for maintainer merge.
**Acceptance criteria:**
- PR opened with verification/security/compat sections.
- Self-review comment posted with evidence-based recommendation.
- No merge performed.
**Tests required:** V1.1 gate commands completed before PR.  
**Security considerations:** No secrets in commits/PR/logs.  
**Verification command:** `git status --short --branch`; `gh pr view --json number,url,state,headRefName,baseRefName`

## Task FORGE-023
**Title:** V1.2 PR + self-review workflow execution  
**Release:** 1.2  
**Priority:** P0  
**Status:** Completed (PR #2 merged by owner; PR #3 follow-up merged)
**Dependencies:** FORGE-013, FORGE-022 (owner merge confirmation required before starting release work)
**Files affected:** GitHub branch/PR metadata, docs/status/release files  
**Objective:** Deliver V1.2 as reviewed PR (not merged).  
**Implementation plan:** Same workflow as FORGE-022 on `feature/forge-v1.2` after V1.1 merged.  
**Acceptance criteria:** PR opened, self-reviewed, not merged, owner notified.  
**Tests required:** V1.2 gate commands.  
**Security considerations:** Same as FORGE-022.  
**Verification command:** `gh pr view --json number,url,state,headRefName,baseRefName`

## Task FORGE-024
**Title:** V1.3 PR + self-review workflow execution  
**Release:** 1.3  
**Priority:** P0  
**Status:** Completed (PR #4 and PR #5 merged by owner; v1.3 tagged/released)
**Dependencies:** FORGE-021, FORGE-023 (owner merge confirmation required before starting release work)
**Files affected:** GitHub branch/PR metadata, docs/status/release files
**Objective:** Deliver V1.3 through reviewed PRs and publish the release after owner merge.
**Implementation plan:** Same workflow as FORGE-022 on `feature/forge-v1.3` after V1.2 merged.
**Acceptance criteria:** PRs opened, self-reviewed, owner merge confirmed, release published.
**Tests required:** V1.3 gate commands.  
**Security considerations:** Same as FORGE-022.  
**Verification command:** `gh pr view --json number,url,state,headRefName,baseRefName`

## V1.4 — Execution Replay, Recovery & Runtime Extensibility (local, unreleased)

All V1.4 tasks below are implemented and verified locally on `feature/forge-v1.4`.
No push, PR, merge, tag, release, or V1.5 work was performed.

## Task FORGE-025
**Title:** Versioned, storage-agnostic execution state model  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** V1.3 baseline (`8fc053c`)  
**Files affected:** `crates/forge-runtime/src/state.rs`  
**Objective:** Define a versioned state model that excludes inputs, outputs, secrets, and raw errors.  
**Implementation plan:** Lifecycle/operation status enums with explicit transitions; validation at load; conservative `side_effecting` default; `Uncertain` distinct from `Interrupted`.  
**Acceptance criteria:** `EXECUTION_STATE_VERSION = 1`; validation rejects unknown versions, duplicate/empty IDs, bad dependencies, and inconsistent states; no sensitive fields in the model.  
**Tests required:** State round-trip, invalid transition, completed-state consistency.  
**Security considerations:** Redaction by construction, not by serialization filtering.  
**Verification command:** `cargo test -p forge-runtime --lib state::tests`

## Task FORGE-026
**Title:** Execution state store trait and filesystem implementation  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-025  
**Files affected:** `crates/forge-runtime/src/store.rs`, `crates/forge-core/src/error.rs`  
**Objective:** Provide atomic, locked, revision-checked persistence without coupling `forge-core` to storage.  
**Implementation plan:** `ExecutionStateStore` trait; `FsExecutionStateStore` with temp+sync+rename writes, per-execution advisory locks, immutable checkpoints, strict restore with opt-in older-checkpoint fallback.  
**Acceptance criteria:** Conflict/corruption/incompatibility are typed errors; compatible checkpoints restore consistently; concurrent writers cannot both win at the same revision.  
**Tests required:** 13 store tests covering round-trip, immutability, conflicts, corruption, version/dependency mismatch, fallback, and concurrency.  
**Security considerations:** No secrets in persisted files; advisory locks are cooperative.  
**Verification command:** `cargo test -p forge-runtime --lib store::tests`

## Task FORGE-027
**Title:** Engine execution-start and terminal checkpoints  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-026  
**Files affected:** `crates/forge-runtime/src/engine.rs`, `crates/forge-runtime/src/lib.rs`  
**Objective:** Make persistence opt-in and record durable execution boundaries.  
**Implementation plan:** `ForgeEngine::with_state_store`; record terminal results defensively; never copy raw errors into state.  
**Acceptance criteria:** Without a store, V1.3 behavior is unchanged; with a store, start/terminal checkpoints exist and terminal lifecycle matches the task result.  
**Tests required:** Engine integration test for persisted state/checkpoints and secret redaction.  
**Security considerations:** Coarse error kinds only.  
**Verification command:** `cargo test -p forge-runtime --test engine state_store_records_checkpoints_without_sensitive_data`

## Task FORGE-028
**Title:** Per-operation checkpoints on all execution paths  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-027  
**Files affected:** `crates/forge-runtime/src/engine.rs`  
**Objective:** Cover spawn, success, failure, skip, pre-spawn failure, join error, panic, cancellation, deadline, and pending-fill paths.  
**Implementation plan:** `checkpoint_operation_started` / `checkpoint_operation_finished`; unknown outcomes become `Uncertain` for side-effecting tools.  
**Acceptance criteria:** Every operation has a durable terminal-or-uncertain state when a store is configured; no pending op is silently re-run.  
**Tests required:** Engine integration test asserting uncertain status after a side-effecting panic.  
**Security considerations:** Raw panic text is never stored.  
**Verification command:** `cargo test -p forge-runtime --test engine state_store_marks_panicked_side_effecting_operation_uncertain`

## Task FORGE-029
**Title:** Conservative recovery planner  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-025, FORGE-026  
**Files affected:** `crates/forge-runtime/src/recovery.rs`, `crates/forge-runtime/src/lib.rs`  
**Objective:** Produce a read-only plan from validated persisted state.  
**Implementation plan:** `plan_recovery`, `RecoveryDecision`, `RecoveryAction`, `RecoveryPlan`, coarse reason categories, no automatic retry by default.  
**Acceptance criteria:** Durable successes are reused; uncertain/running ops require manual decision; no plan executes a tool.  
**Tests required:** Unit tests for default options, retry opt-in, uncertain handling, and redaction.  
**Security considerations:** No tool dispatch from recovery code.  
**Verification command:** `cargo test -p forge-runtime --lib recovery::tests`

## Task FORGE-030
**Title:** Recovery policies and state settlement  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-029  
**Files affected:** `crates/forge-runtime/src/recovery.rs`  
**Objective:** Apply only non-fabricating bookkeeping and settle lifecycle safely.  
**Implementation plan:** `apply_recovery_plan`, `RecoveryAttempt` recording, `Interrupted`/`Uncertain` settlement.  
**Acceptance criteria:** Application never fabricates a success, never resumes a side effect, and records attempts.  
**Tests required:** Unit tests for read-only retry selection, interrupted running ops, and uncertain ops.  
**Security considerations:** Application is in-memory; the caller persists explicitly.  
**Verification command:** `cargo test -p forge-runtime --lib recovery::tests`

## Task FORGE-031
**Title:** Idempotency metadata and in-process ledger  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-025  
**Files affected:** `crates/forge-runtime/src/capabilities.rs`  
**Objective:** Provide identifier-only keys and a bounded in-process attempt guard.  
**Implementation plan:** `IdempotencyKey`, `IdempotencyLedger`, `IdempotencyDecision` with mutex-protected map and poison recovery.  
**Acceptance criteria:** Keys exclude inputs; delimiter-bearing identifiers cannot collide; limit is enforced.  
**Tests required:** Determinism/collision, first/duplicate/limit/forget tests.  
**Security considerations:** Explicitly not an exactly-once guarantee.  
**Verification command:** `cargo test -p forge-runtime --lib capabilities::tests`

## Task FORGE-032
**Title:** Explicit manual decision for uncertain operations  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-029, FORGE-030  
**Files affected:** `crates/forge-runtime/src/recovery.rs`  
**Objective:** Require an operator action to resolve `Uncertain`.  
**Implementation plan:** `resolve_uncertain_manually` with validated target states and recorded reason kind.  
**Acceptance criteria:** Invalid targets rejected; successful decision recorded; lifecycle settled conservatively.  
**Tests required:** Explicit resolution and invalid target tests.  
**Security considerations:** Reason kind is caller-supplied metadata; callers must not put secrets in it.  
**Verification command:** `cargo test -p forge-runtime --lib recovery::tests`

## Task FORGE-033
**Title:** Read-only replay timeline API  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-026  
**Files affected:** `crates/forge-runtime/src/replay.rs`, `crates/forge-runtime/src/lib.rs`  
**Objective:** Render validated checkpoints as a deterministic, redacted timeline.  
**Implementation plan:** `build_timeline`, `summarize_timeline`, `find_frame`, `render_timeline_text`, `timeline_json`.  
**Acceptance criteria:** No tool inputs/outputs/raw errors in any view; malformed/foreign checkpoints skipped and counted; no execution path.  
**Tests required:** Missing execution, sorted redacted timeline, malformed/foreign checkpoint, summary tests.  
**Security considerations:** Purely read-only.  
**Verification command:** `cargo test -p forge-runtime --lib replay::tests`

## Task FORGE-034
**Title:** CLI execution inspection and recovery planning commands  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-033, FORGE-029  
**Files affected:** `crates/forge-cli/src/commands.rs`, `crates/forge-cli/tests/cli.rs`, `crates/forge-cli/Cargo.toml`  
**Objective:** Expose read-only inspection without changing V1.3 commands.  
**Implementation plan:** `executions`, `execution`, `recovery-plan`, `recovery-verify`, and opt-in global `--state-store[=BOOL]`.  
**Acceptance criteria:** Commands never execute tools; output is text/JSON; invalid IDs are usage errors; V1.3 `replay` still works.  
**Tests required:** 28 CLI tests including opt-in store, read-only inspection, and invalid ID rejection.  
**Security considerations:** No secret values in CLI output.  
**Verification command:** `cargo test -p forge-cli --test cli`

## Task FORGE-035
**Title:** Tool capability metadata API  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-025  
**Files affected:** `crates/forge-runtime/src/capabilities.rs`, `crates/forge-runtime/src/lib.rs`  
**Objective:** Let tool authors declare side-effect/idempotency metadata explicitly.  
**Implementation plan:** `ToolMetadata`, `ToolCapabilities` (object-safe, no blanket impl), conservative constructors.  
**Acceptance criteria:** Missing declaration means side-effectful/unknown; metadata contains no inputs or secrets.  
**Tests required:** Explicit/object-safety and conservative default tests.  
**Security considerations:** Declarations are trusted metadata, not proofs.  
**Verification command:** `cargo test -p forge-runtime --lib capabilities::tests`

## Task FORGE-036
**Title:** Registry metadata registration and conservative defaults  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-035  
**Files affected:** `crates/forge-runtime/src/registry.rs`, `crates/forge-runtime/src/engine.rs`  
**Objective:** Wire capability declarations into state/recovery decisions additively.  
**Implementation plan:** `register_capable`, `register_with_metadata`, `register_arc_with_metadata`, `metadata`, `metadata_iter`, `side_effecting_map`.  
**Acceptance criteria:** Existing registration APIs unchanged; unregistered/unknown tools stay side-effectful.  
**Tests required:** Registry/default override tests.  
**Security considerations:** Unknown tools never considered safe to retry.  
**Verification command:** `cargo test -p forge-runtime --lib capabilities::tests side_effecting_map`

## Task FORGE-037
**Title:** Custom tool extensibility with explicit capabilities  
**Release:** 1.4  
**Priority:** P1  
**Status:** Completed  
**Dependencies:** FORGE-035, FORGE-036  
**Files affected:** `crates/forge-runtime/src/registry.rs`, `crates/forge-runtime/src/capabilities.rs`  
**Objective:** Allow locally authored tools to opt into metadata without changing core traits.  
**Implementation plan:** Public registration paths plus object-safe `dyn ToolCapabilities`; documented extension workflow.  
**Acceptance criteria:** A third-party tool can register with metadata; no blanket policy is imposed; crate boundaries unchanged.  
**Tests required:** Object-safety and registration tests.  
**Security considerations:** Capability declarations are supplied by the tool author.  
**Verification command:** `cargo test -p forge-runtime --lib capabilities::tests capabilities_are_explicit_and_object_safe`

## Task FORGE-038
**Title:** State integrity verification and explicit migration  
**Release:** 1.4  
**Priority:** P0  
**Status:** Completed  
**Dependencies:** FORGE-026  
**Files affected:** `crates/forge-runtime/src/integrity.rs`, `crates/forge-runtime/src/lib.rs`, `crates/forge-cli/src/commands.rs`  
**Objective:** Verify persisted state/checkpoints and accept only supported schema versions.  
**Implementation plan:** `verify_execution`, `IntegrityReport`, `migrate_state_json`; CLI `recovery-verify`.  
**Acceptance criteria:** Missing state is a report; corrupt checkpoints counted; incompatible versions rejected without silent discard.  
**Tests required:** 4 integrity tests including clean, missing, corrupt, and version rejection.  
**Security considerations:** Issue details contain coarse kinds and UUIDs only.  
**Verification command:** `cargo test -p forge-runtime --lib integrity::tests`
