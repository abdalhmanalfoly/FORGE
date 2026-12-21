# FORGE MINI Roadmap (V1.1 -> V1.4)

Status date: 2026-12-20  
Baseline: V1.0 was audited on `main` (`ea32303`). A Rust toolchain is available in this environment (`C:\Users\A1\.cargo\bin`), so fmt/clippy/tests are runnable and are required as release evidence.

## Release strategy

- Work in order: **V1.1 -> V1.2 -> V1.3**.
- One release branch / one PR per release (no mixed-release PRs).
- No feature work is marked complete without code + tests + verification evidence.
- Preserve V1.0 behavior and task JSON compatibility unless explicitly documented.

## V1.1 — Complete Missing Runtime Capabilities

**Goal:** Fill the missing core runtime features while preserving existing behavior.

### Scope
- `write_file` tool (uses existing `filesystem_write`, default still read-only)
- Per-operation `timeout_ms` (optional; bounded by remaining task deadline)
- Retry mechanism (opt-in, safe error classes only, deadline-aware)
- Compatibility/defaulting/docs/release verification

### Exit gate (must all pass before V1.2)
- All existing V1.0 tests pass
- All new V1.1 tests pass
- `cargo fmt --all --check` passes
- `cargo clippy --workspace --all-targets -- -D warnings` passes
- Security tests for write/symlink/path/permissions pass
- `filesystem_write` is never implicitly granted
- `docs/releases/V1.1.md` created with evidence

## V1.2 — Dependency-Aware DAG Execution

**Goal:** Support operation dependencies and safe data flow without breaking existing modes.

### Scope
- `depends_on` schema + graph validation (unknown IDs, duplicates, cycles, self-deps)
- DAG scheduler (ready queue, in-degree, JoinSet, max concurrency)
- Failure propagation to transitive dependents (`skipped` with reason)
- Safe output passing (`{{op.output...}}` limited reference mechanism; revalidated)
- Sequential/concurrent compatibility rules (including implicit sequential deps)

### Exit gate (must all pass before V1.3)
- V1.0 + V1.1 + V1.2 tests pass
- DAG validation happens before execution
- Diamond graph test passes
- Failure propagation skips dependents and preserves independent branches
- Max concurrency respected
- Output references resolve only from successful completed ops and are revalidated
- Existing V1.0 tasks remain valid

## V1.3 — Observability and Security Hardening

**Goal:** Improve operability and harden known security limitations (without false claims).

### Scope
- Progress events API (`run_with_events`) + CLI progress display
- Execution history (`.forge/history.jsonl`) + `forge history` / `forge replay`
- Shell process-group isolation and descendant cleanup (platform-aware, no unsafe)
- Workspace hardening using capability-oriented approach (`cap-std` migration path)
- JSON Schema generation / `forge inspect --schema`

### Exit gate
- V1.0 + V1.1 + V1.2 + V1.3 tests pass
- Events emitted in correct order and receiver-closed does not break execution
- History is safe (no secrets), robust to malformed/missing files, and does not corrupt on writes
- Shell descendant cleanup verified by tests where platform supports it
- Workspace traversal/symlink/TOCTOU mitigation tests added (with documented residual limits)
- Schema output matches actual validation and is machine-readable
- Docs updated with exact guarantees/limitations

## V1.4 — Execution Replay, Recovery & Runtime Extensibility (local, unreleased)

**Goal:** Add optional crash-recovery state, read-only replay/inspection, and explicit
tool capability metadata without changing V1.0–V1.3 behavior or crate boundaries.

### Scope
- Versioned, storage-agnostic execution state with no inputs/outputs/secrets/raw errors
- Optional filesystem checkpoint store: atomic writes, advisory locks, revision checks, immutable checkpoints
- Engine checkpoints on all success/failure/skip/panic/cancel/deadline paths
- Conservative recovery planning; `Uncertain` outcomes require explicit manual decision
- Read-only replay timeline and CLI inspection/recovery-plan/integrity commands
- Explicit tool capability metadata and idempotency ledger; conservative defaults
- State integrity checks and narrow, explicit version validation

### Exit gate (passed locally)
- `cargo fmt --all --check` PASS
- `cargo clippy --workspace --all-targets -- -D warnings` PASS (0 warnings)
- `cargo test --workspace` PASS — 196 tests (150 V1.3 baseline + 46 new)
- All V1.0–V1.3 tests and task JSON compatibility preserved
- No tool execution in replay/recovery/inspection paths
- No automatic retry of uncertain/side-effecting operations
- `docs/releases/V1.4.md` created with evidence and explicit limitations

### Deliberately out of scope
- Push, PR, merge, tag, GitHub Release, V1.5
- Exactly-once execution, full crash safety, automatic unsafe recovery
- Forward migration to unknown future schema versions

## Cross-cutting rules (all releases)

- Keep `unsafe_code = "forbid"`.
- No default permission widening.
- No silent overwrites in `write_file`.
- No retries for non-recoverable / unsafe side-effect cases without explicit opt-in policy.
- No secret logging (inputs/outputs/env/history/events).
- No "fixed" claim without regression tests and evidence.

## Status (current)

No toolchain blocker in this environment (cargo/rustc/rustfmt available under `C:\Users\A1\.cargo\bin`). V1.3 gate evidence, docs, PR self-review, owner merges, tag, and GitHub Release are complete (`v1.3`, `8fc053c`, 150 tests).

V1.4 is implemented and fully verified locally on `feature/forge-v1.4` (196 tests, fmt/clippy clean). It is **not pushed, not PR'd, not merged, and not published**. The next steps are owner-controlled: push the branch, open a reviewed PR, merge, then publish a tag/release. No V1.5 work was started.
