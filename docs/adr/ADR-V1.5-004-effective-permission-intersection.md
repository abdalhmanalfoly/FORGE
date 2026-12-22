# ADR-V1.5-004 — Effective tool permission intersection

- Status: Proposed (planning)
- Date: 2026-12-22
- Related tasks: FORGE-040, FORGE-046, FORGE-056

## Context
Multi-agent routing increases risk of privilege confusion.

## Decision
Effective permission for any tool call is:

`effective = runtime_granted ∩ agent_allowed ∩ tool_constraints`

- `runtime_granted` is the ceiling and source of truth.
- Agent capabilities may only narrow.
- Tool metadata/declared permissions/constraints may further narrow.

## Consequences
- No privilege escalation by agent/session/workflow.
- Denials are explicit and auditable.

## Failure behavior
Any missing/unknown permission or constraint mismatch denies dispatch before tool execution; engine re-check remains defense in depth.
