# Security

> FORGE MINI is **not production-secure**. It demonstrates sound habits
> (least privilege, deny by default, bounded resources) but it is not a sandbox.

## Threat model

**Assets:** files on the host, the host's processes, secrets in the environment.

**Actors and inputs:**

| Input | Trust |
|---|---|
| Task JSON (operations, tool inputs) | **Untrusted in content.** In the future it may be produced by an LLM that was prompt-injected. It chooses *which* tools run and with *what* input. |
| Command-line flags (`--grant`, `--allow-command`, `--workspace`) | **Trusted.** They are the policy; whoever controls them controls the boundary. |
| Files inside the workspace | Untrusted data, but an allowed command may *execute* them (see shell). |

**Goals:** a task may only (a) use granted permissions, (b) touch files inside the
workspace, (c) start commands that match the allowlist, (d) consume bounded
time and output.

**Non-goals:** defending against a malicious *allowlisted program*, a malicious
local user racing the filesystem, kernel/container escapes, denial of service
through CPU or memory use by an allowed command.

## Permission boundaries

* Each tool declares the permissions it needs (`TypedTool::PERMISSIONS`).
* The granted set comes only from configuration. **Default: `filesystem_read`.**
  `filesystem_write` and `shell_execution` must be granted explicitly.
* Enforcement happens twice: `ForgeEngine::validate` rejects the *whole task*
  before anything runs, and `executor::execute_one` re-checks each operation.
* Task files cannot grant permissions to themselves: there is no such field, and
  unknown fields are rejected.

`filesystem_write` is defined and enforced. In v1.1 the built-in `write_file` tool uses it and is deny-by-default (requires explicit grant).

## Filesystem restrictions

`Workspace` opens the canonical workspace root once as a `cap-std` directory
capability (`Dir::open_ambient_dir`) and performs read/list/write operations
through that handle. Path validation still happens before I/O:

1. Relative paths, or absolute paths that start with the (canonical) workspace
   root, are accepted; any other absolute path is rejected.
2. `.` and `..` are resolved lexically; a path that climbs above the root is
   rejected (`path '…' is outside the workspace`). `a/../b` inside the root is fine.
3. Each component is checked with `symlink_metadata`; **a symlink anywhere in the
   path is rejected**, even one that points inside the workspace. Listing reports
   symlinks as `symlink` without following them.
4. NUL bytes are rejected.
5. Reads are size-limited (default 1 MiB, max 16 MiB) and must be valid UTF-8;
   listings are capped at 10 000 entries.

`resolve_for_write` applies the same confinement rules for write targets:
- rejects traversal/absolute-outside paths and symlink components in existing ancestors
- requires parent directory to exist (no implicit directory creation)
- rejects symlink target/final component
- default mode is **no overwrite** (`create_new` semantics); overwrite happens only
  when the task explicitly sets `overwrite: true`
- writes UTF-8 text content only (tool input schema)

The cap-std handle is a defense-in-depth hardening step: even if validation and
open are separated, path resolution during the syscall is relative to the opened
workspace directory capability rather than an ambient host path. The
capability-level recheck covers the target component; it is not an atomic
recheck of every ancestor.

Covered by tests: `../` traversal (several shapes), absolute paths outside,
symlinks to files and directories outside and inside, missing files, wrong kinds,
write create/overwrite/deny cases, permission gating, and a capability-level
symlink rejection test.

**Known limits**

* **TOCTOU is reduced, not eliminated.** Validation and open are not one atomic
  kernel operation. A local attacker who can swap path components between checks
  and use may still win a race. The cap-std directory handle prevents escape
  outside that opened root during handle-relative resolution, but it does not by
  itself prove absence of every same-root race/symlink condition.
* **Symlinked final files inside the workspace** are rejected by policy; the
  runtime does not follow them.
* Hard links, bind mounts and special files are not specially handled.
* Case-insensitive or Unicode-normalising filesystems are not considered.
* Filesystem reads/writes are performed in blocking worker threads (`spawn_blocking`)
  to avoid stalling the async executor; this is an execution detail, not a sandbox.

## Shell execution limitations

What is enforced:

* **No shell interpreter.** `std::process::Command::new(program).args(args)`; the
  command string is only split on whitespace. `; | && $() * >` are literal text.
  There is no quoting, so arguments containing spaces cannot be expressed.
* **Deny by default.** With no `--allow-command` rules every command is refused.
  Rules are token prefixes (`cargo test` allows `cargo test --workspace`, not
  `cargo install`). The program token must match exactly (`/bin/ls` ≠ `ls`).
* Explicit working directory (the workspace root).
* Environment **cleared**, then only `PATH, HOME, LANG, LC_ALL, TMPDIR,
  CARGO_HOME, RUSTUP_HOME, RUSTUP_TOOLCHAIN` are passed through.
* stdin is closed. stdout/stderr are captured and capped (256 KiB each).
* Timeout/cancellation: the child is killed and reaped (`kill_on_drop` + explicit
  kill on timeout). On Unix the child is started in its own process group
  (`process_group(0)`) and the runtime also sends `SIGKILL` to that process group
  so descendants are cleaned up in the normal timeout/cancel paths.

**An allowlist alone is not a complete security sandbox.** In particular:

* An allowed program can do anything *that program* can do. `cargo test`
  compiles and runs `build.rs` scripts, proc macros and tests from the
  workspace, i.e. **arbitrary code with your user's privileges**. `git` can run
  hooks, `find -exec` runs commands, `ls`/`cat` can read anywhere your user can,
  because path restrictions apply to the filesystem *tools*, not to child processes.
* Arguments are not inspected. `cargo test` + `--manifest-path /elsewhere` is
  allowed because only the prefix is matched.
* **Windows limitation:** process-group descendant cleanup is not implemented on
  Windows in v1.3; the runtime keeps the previous direct-child kill behavior.
  Do not claim descendant cleanup there.
* On Unix, descendants that deliberately escape the process group / session or
  survive SIGKILL via kernel mechanisms are outside this guarantee.
* No CPU, memory, file-descriptor or process-count limits; no network isolation;
  `PATH` is trusted (a writable directory early in `PATH` can shadow a program).

**Recommendations for real deployments:** allow only specific, fully-argumented
commands you have reviewed; run the whole runtime in a container/VM with no
secrets and a read-only root; add `rlimit`s, a process group/cgroup, seccomp or
a user namespace; or replace the shell tool with purpose-built tools.

## Dependency graph and output passing (v1.2)

* `depends_on` is validated before execution (unknown IDs, self-deps, duplicates, cycles rejected).
* Output references (`{{op_id.output...}}`) are limited and resolved only from successful dependency outputs.
* An operation that references another operation's output must declare that dependency in `depends_on` (validated).
* Resolved inputs are re-validated by the tool before execution; dependency outputs are treated as untrusted data.
* If a dependency fails, dependents are skipped with explicit reasons; independent branches may continue.

## Timeouts and retries (v1.1)

* Task timeout remains the global budget (`timeout_ms`, default 30s, max 1h).
* Operations may set an optional per-operation `timeout_ms`. The effective
  deadline is `min(task_deadline, operation_deadline)`.
* Retries are **opt-in** per operation (`retry.max`, `retry.backoff_ms`).
* Only recoverable tool errors are retried automatically: `ToolError::Io` and
  `ToolError::CommandTimedOut`.
* Never retried: permission/validation/input errors (`InvalidInput`,
  `PermissionDenied`, `PathOutsideWorkspace`, `SymlinkNotAllowed`, etc.).
* Side-effect safety policy (v1.1): operations using side-effecting tools
  (`filesystem_write`, `shell_execution`) are rejected at validation when
  `retry` is configured. This avoids accidental duplicate writes/commands.
* Cancellation/deadline are respected between attempts and during backoff.

## Other notes

* The project forbids `unsafe` (`unsafe_code = "forbid"` at workspace level).
* Tool panics are contained and reported; they do not crash the runtime.
* Logging uses `tracing` on stderr. Operation *inputs and outputs* are not
  logged at the default level, but command lines are logged at `debug`.
* The number of operations (≤ 1000), the task timeout (≤ 1 h), concurrency
  (≤ 256), file size and listing size are all bounded.
* `write_file` is not atomic and remains subject to TOCTOU race limitations.
* No dependency audit (`cargo audit`/`cargo deny`) was run in this environment.

## V1.4 — persistence, recovery and replay (local, unreleased)

### What is persisted

Execution state and checkpoints contain task/operation IDs and names, tool names,
dependency edges, statuses, attempt/timing metadata, and coarse `error_kind` /
`message_kind` categories. **Tool inputs, tool outputs, credentials, secrets, and
raw error text are not persisted.** Redaction is structural: those fields do not
exist in the state/replay types.

`ToolMetadata.notes` and `RecoveryAttempt.message` / operator `reason_kind` are
free-form metadata supplied by callers. The runtime does not scrub arbitrary
operator text; callers must not put secrets in those fields.

Filesystem state lives under `<workspace>/.forge/executions/` when
`--state-store[=true]` is enabled. It is disabled by default. No Unix permission
hardening is applied to this new V1.4 directory beyond the existing workspace
constraints; protect the workspace accordingly.

### Recovery guarantees and non-guarantees

* Planning and inspection never execute tools. There is no tool dispatch path
  from `recovery`, `replay`, `integrity`, or the new CLI commands.
* Interrupted side-effecting operations are recorded as `Uncertain`, not
  `Pending`, and require an explicit manual decision. They are never silently
  retried.
* Read-only retries require `allow_retry_read_only` and succeeded dependencies;
  even then the runtime only marks them `RetrySafe` — a caller must drive any
  later execution through the normal validated task path.
* `IdempotencyLedger` is process-local and cannot deduplicate across restarts.
  `IdempotencyClass` is a tool-author declaration, not a runtime proof.
* Recovery application mutates in-memory state and is not transactional with the
  store; callers must persist decisions explicitly.
* **No exactly-once execution, no full crash safety, no automatic unsafe
  recovery is claimed.** A crash between a side effect and its terminal
  checkpoint can leave `Uncertain` state; that is reported, not resolved.

### Store integrity

* Writes use temp+sync+rename and advisory per-execution locks. Revision
  conflicts and stale writes are rejected rather than merged.
* Checkpoint IDs are immutable; an existing checkpoint cannot be overwritten
  with different content.
* Loading/restore/replay validate schema version, execution identity, IDs,
  dependencies, and lifecycle consistency. Unknown versions are rejected;
  incompatible state is never silently discarded.
* Fallback to an older checkpoint is opt-in (`allow_fallback_to_older`). It may
  roll back progress and never fabricates missing effects.
* Advisory locks are cooperative: a process that ignores them can still race.
  Durability of `fsync`/directory sync is filesystem-dependent.

### Operational recommendations

* Treat `.forge/executions` as sensitive operational data and restrict access.
* Back up state/checkpoints together; do not hand-edit versioned JSON files.
* Review `RecoveryPlan` output and manually resolve `Uncertain` operations only
  after checking the real external system.
* Do not grant side-effecting tools unless needed; undeclared tools are already
  treated as side-effectful by recovery.
