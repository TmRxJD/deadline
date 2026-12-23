---
name: deadline
description: Manage time and effort when work has a deadline, a resource cap, several dependent tasks, or a stalled verification loop. Use for critical-path forecasts, bounded assignments, incremental delivery, and honest closeout.
---

# Deadline

Keep routine work light. Hold the requested outcome and the next relevant check in mind, then do the work. Load the controller when a real deadline, budget, dependency, handoff, or repeated failure needs durable state.

## Plan from completion

- Translate intent into the smallest independently useful outcomes. Give each task a scope, an owner, acceptance evidence, prerequisites, and a remaining-time estimate. Include integration and required verification in the plan.
- Treat a user-set cutoff as hard. Use a soft time budget for an internal checkpoint that can move on evidence. Recompute the critical path when an estimate, dependency, or blocker changes. Count parallel work only when the host and owners can actually run it in parallel.
- Protect time, tokens, cost, and iterations for completion. Where bounded, account at project and task level for parent calls and delegated work. Reserve integration, verification, and closeout before assigning optional work. Reallocate only explicitly within the authorized total. Keep unknown usage visible and retain the host's admission and permission gates.
- Compare realistic alternatives when the plan will miss. Include time to switch, added cost, and the outcome displaced. Narrow optional scope first when authorized. Bring a material scope or deadline decision to the requester with the best verified slice ready to deliver.

## Run and close

- Use the least effort that can meet the evidence bar. Assign one atomic outcome with named checks and a stopping point. Treat the assignment as binding. Verify the actual model or mark it unknown. Record a model, owner, or scope change and its reason through the relevant host mechanism before continuing.
- Key failed or interrupted verification to its input and evidence. Before retrying, identify what changed or what distinct diagnosis the next attempt can establish. A second failure on unchanged input calls for a pivot, narrower check, or explicit blocker. Carry each required check to a verified result or an evidenced open blocker.
- Deliver independently usable results as soon as they pass their checks. Retain the exact evidence, the remaining checks, and the next decision so a successor can resume. Keep required verification in the forecast after partial delivery.
- When using the local controller, record material events and read its forecast at decision points. Watch notices can surface drift and stale checks. Resolve them through the owner and host.
- Use `deadline-route auto --units N --id ID` to select and hold an eligible CLI pool with native quota reports and the shared local usage ledger. Use a fresh ID for each worker and a consistent unit across pools. Submit the selected work for Deadline budget admission before host dispatch. Settle measured route units afterward, or cancel a verified unused hold. Use supplied snapshots for manual routing and Suno. For an administrative wording failure, use the optional Kev classification and Qwen draft, then have the named requester record their approval or rejection. Keep any resulting proposal separate from the journal and administration queue.

The [README](README.md) shows the local controller and installation. Load [administration](docs/administration.md), [telemetry](TELEMETRY.md), [budgets](docs/budget.md), [routing](docs/routing.md), or [optional administrative wording review](docs/rewrite.md) as the task requires.
