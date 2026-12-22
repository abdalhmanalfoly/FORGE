# ADR-V1.5-005 — Cross-store consistency, HITL, and lease fencing

- Status: Proposed (planning)
- Date: 2026-12-22
- Related tasks: FORGE-048, FORGE-050, FORGE-056, FORGE-057, FORGE-060

## Context
V1.5 introduces CoordinationStateStore alongside ExecutionStateStore. Without a transaction manager, partial success is possible.

## Decision
- No distributed transaction. Use ordered durable checkpoints and reconciliation.
- CoordinationStore is source of truth for session/message/HITL lifecycle; ExecutionStore for tool execution.
- Side-effecting child dispatch uses: coordination requested checkpoint -> engine execution -> coordination linked/terminal checkpoint.
- HITL uses dispatch_state guard; approval never re-executes Completed/Uncertain/Dispatched(side-effect-possible) actions.
- Single active coordinator per session enforced by lease (`owner_id`, `lease_epoch`, heartbeat/expiry); stale writers fenced.

## Failure behavior
| Case | Behavior |
|---|---|
| requested checkpoint fails | no dispatch |
| execution succeeds, linkage checkpoint fails | Blocked/NeedsReconciliation, never redispatch side effect |
| ambiguous dispatch/execution state | Blocked/manual decision |

## Non-claims
No exactly-once, no automatic unsafe recovery.
