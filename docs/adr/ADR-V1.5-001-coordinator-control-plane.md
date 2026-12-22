# ADR-V1.5-001 — Coordinator-owned control plane

- Status: Proposed (planning)
- Date: 2026-12-22
- Related tasks: FORGE-040, FORGE-044, FORGE-045, FORGE-054

## Context
V1.5 adds multi-agent coordination on top of deterministic V1.4 runtime primitives. Agent-to-agent direct mutation would make replay/recovery unsafe and nondeterministic.

## Decision
The Coordinator owns session/workflow/message/context transitions. Agents are deterministic step executors that return structured results (messages, context patches, tool-request intents, completion/block). Agents do not mutate shared persisted state directly.

## Consequences
- Deterministic audit/replay.
- Clear failure boundaries and lease ownership.
- Slightly more coordinator code, but lower safety risk.

## Non-claims
No autonomous agent control plane, no distributed coordinator consensus.
