# ADR-V1.5-002 — Separate coordination state from ExecutionState

- Status: Proposed (planning)
- Date: 2026-12-22
- Related tasks: FORGE-040, FORGE-047, FORGE-055, FORGE-056

## Context
V1.4 `ExecutionState` is task/operation checkpoint state with strict schema/version and redaction guarantees. V1.5 needs session/agent/message/context/HITL state.

## Decision
Introduce a separate versioned `CoordinationState` (`COORDINATION_STATE_VERSION=1`) and `CoordinationStateStore`. ExecutionStateStore remains source of truth for task execution; coordination stores only redacted execution references.

## Consequences
- No V1.4 schema coupling/regression.
- Requires explicit cross-store consistency rules (see ADR-V1.5-005).

## Alternatives rejected
Extending ExecutionState with optional coordination fields (higher blast radius, ambiguous ownership).
