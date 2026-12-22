# ADR-V1.5-003 — In-process message delivery semantics (no exactly-once)

- Status: Proposed (planning)
- Date: 2026-12-22
- Related tasks: FORGE-040, FORGE-042, FORGE-054, FORGE-050

## Context
V1.5 needs agent communication but must remain deterministic and local.

## Decision
Use in-process coordinator-mediated delivery with explicit states: `Created`, `Accepted`, `Delivered`, `Processed`, `Rejected`, `Failed`. Persist state transitions in coordination checkpoints.

## Guarantees
- No silent drop: every message reaches a terminal state.
- Per-session sequence ordering; per-recipient FIFO by sequence.
- Dedup key `(session_id, message_id)`.

## Non-guarantees
- **No exactly-once delivery or processing.**
- No distributed queue/broker semantics.

## Recovery rule
Ambiguous Delivered/Processed boundary after crash => manual review or safe deterministic re-evaluation only for idempotent/read-only handlers.
