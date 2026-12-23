# Binding resource budgets

Attach a `budget` to the immutable plan when tasks share spending limits. Every planned task needs an allocation. The optional `_coordinator` allocation accounts for project-level orchestration and planning. List the integration and verification task IDs in `completion_tasks`.

| Resource | Unit |
| --- | --- |
| `actor_time_ms` | Elapsed milliseconds for the reserved actor or job. Concurrent actors' time is additive. The plan deadline independently measures elapsed wall time. |
| `tokens` | Full input plus full output. Cached input and reasoning output are included once through their respective parent counters. |
| `cost_micros` | Millionths of the policy currency. Supply provider receipts or separately verified rates as evidence. |
| `iterations` | Actual work units such as a dispatch, check, or retry. Use at least one per started reservation and keep the unit consistent across the project. |

A project currency applies throughout. Use one task and one actor per reservation and identify the activity as orchestration, worker, tool, check, retry, integration, or verification. Partition child work and parent work to avoid claiming the same time or consumption twice. Tag cost and time with the same underlying work boundary as the token meters. A jobless covered phase can reserve a bounded slice for its own planning or tool work.

## Lifecycle

1. **Reserve** a measured maximum for all four resources before starting work. Wait for the append to succeed. Put that ID in the reservation field on Started or Resumed for a budgeted task. A rejected reservation requires a narrower scope, cancellation of a verified unused hold, or an authorized transfer. Reservations include in-flight allocations when testing capacity, so competing writers share the same remainder.
2. **Settle** observed consumption, including failed, interrupted, and over-budget work. The journal records an overrun and makes it visible. An ID may be retried unchanged after an uncertain journal response. An actual retry of the activity gets its own reservation.
3. Record `null` when an amount is unknown. Known amounts move from held to spent. Unknown amounts keep their original slice held and block new reservations and transfers. **Reconcile** with later evidence to supply missing values while preserving measured ones. **Cancel** only an open hold whose work never started, with supporting evidence. An interrupted or lost actor requires settlement, even when its usage is unknown.
4. **Transfer** unused allocation with a reason and recorded authority. Use a null endpoint to represent the project’s unallocated pool. The project cap and protected completion reserve are immutable. A transfer cannot move an active hold or spent capacity.
5. **Record progress** in basis points from 0 through 10000, with evidence. The report extrapolates a task’s measured spend at the reported progress rate when coverage permits. This estimate assumes a comparable remaining mix of work and price. The ledger warns when extrapolated spend outruns the task allocation.

Ordinary tasks cannot allocate or reserve the dedicated completion slice. Integration and verification consume completion capacity through their own allocations. The project cap still applies across every actor and phase. When a real overrun runs into protected capacity, it stays visible in the ledger.

## Native telemetry

For measured tokens, record telemetry first. In the settlement, set `actual.tokens` to null and list the exact `stream_id`, `epoch`, and `receipt_id` for the covered usage. The journal computes the full input plus output, verifies task attribution and permits each usage receipt to be charged once. Snapshot receipts need their preceding baseline. Imported attributable usage blocks further reservations until assigned. Orchestrator and subagent streams need their own valid meter boundaries. Use manual actuals with evidence when no native meters cover the operation. A reconciled late match can associate a receipt with a fully measured manual settlement when the tokens agree.

The ledger is cooperative outside Deadline. A caller must wait for the journal admission before dispatching, configure any host-side time, rate, or token enforcement, and send complete observations. External calls can happen outside the CLI. Different IDs describing the same real work require consistent collector identity and attribution. A writable journal must be protected by host permissions. Replay rejects invalid histories and conflicting duplicate IDs. An authorized writer can rewrite coherent history.

## Example

Run from the repository root with an unused journal path in your workspace. The usage receipt is illustrative. It records 210 tokens for the settled draft and includes 50 cached input and 20 reasoning output tokens within those 210.

```sh
deadline init example-budget.ndjson examples/budget-plan.json
deadline record example-budget.ndjson examples/budget-reserve.json
deadline record example-budget.ndjson examples/budget-start.json
deadline record example-budget.ndjson examples/budget-telemetry.json
deadline record example-budget.ndjson examples/budget-settle.json
deadline record example-budget.ndjson examples/budget-progress.json
deadline record example-budget.ndjson examples/budget-transfer.json
deadline status example-budget.ndjson
```
