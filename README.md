# Deadline

The deadline is at five. The build is green. The integration check still needs an hour.

Deadline puts that last hour in the plan. It is a standalone agent skill with an optional local Rust controller. Use the skill for small decisions. Use the journal when estimates, dependencies, and checks need to survive a handoff.

## What it tracks

- **The date and the path.** Use an explicit cutoff or a soft time budget. Forecast the dependency path through integration and verification, with estimates revised from evidence.
- **The next usable result.** Break work into independently accepted outcomes. Compare a scope cut or reassignment by transition time, added cost, and what it displaces. Keep the owner, requested model, verified identity, and assignment changes visible.
- **The checks still owed.** Record results by input. A repeat on unchanged input surfaces as a notice. Keep interrupted and failing checks open until a verified result or a documented blocker.
- **The resources left to finish.** Account for time, tokens, cost, and iterations across the parent and workers. Reserve completion capacity and record reallocations. Enforcement applies at enrolled request boundaries. Unattributed or uncovered work remains an observation gap. See [Resource budgets](docs/budget.md).
- **Drift between turns.** The local admin watch wakes on journal notifications and known time transitions, then writes durable notice proposals. Optional local model review can propose wording for the requester to approve.
- **Who can do the work?** Choose an available, authorized worker that can finish within the remaining budget. Count the handoff too.

## Install the skill

Copy `SKILL.md`, `README.md`, `TELEMETRY.md`, and the `docs/` directory into a folder named `deadline` under the chosen host’s skill directory. The skill works without a binary. The controller needs a binary on the agent's PATH.

| Host | Skill directory | Invoke |
| --- | --- | --- |
| Codex | `~/.agents/skills/deadline/` or `.agents/skills/deadline/` in the project | `$deadline`. [Codex skill locations](https://learn.chatgpt.com/docs/build-skills) |
| Claude Code | `~/.claude/skills/deadline/` or `.claude/skills/deadline/` in the project | `/deadline`. [Claude Code skill locations](https://code.claude.com/docs/en/skills) |
| Hermes Agent | `~/.hermes/skills/deadline/` or the active profile's skills directory | `/deadline`. [Hermes skill placement](https://hermesagent.com/docs/guides/work-with-skills) |

## Try the controller

Use Rust 1.89 or newer. From the repository root, install with `cargo install --locked --path . --bin deadline`. Cargo may fetch dependencies on the first build. The controller runs locally without a provider.

Run these in order from the checkout. Start with a fresh journal path.

```sh
deadline init journal.ndjson examples/plan.json
deadline record journal.ndjson examples/start.json
deadline status journal.ndjson
deadline admin journal.ndjson admin.ndjson
```

`status` returns a forecast and open notices. Use the output to decide whether to continue, change the plan, or deliver an accepted slice. Add `--watch` to the admin command when a supervisor can keep stdin open and send a newline after a journal write. See [administration and queue format](docs/administration.md).

For usage attribution, capture receipts at actual task boundaries. A shared cumulative counter cannot identify which overlapping job spent its tokens. See [telemetry receipts and coverage](TELEMETRY.md). Keep local journals with their project and reference evidence the worker can access.

The controller forecasts a lower bound through dependencies using your remaining-time estimates. A deadline or budget does not stop work started outside the controller. Have each enrolled caller reserve its maximum before it starts, then settle actual usage with the available evidence. See [binding resource budgets](docs/budget.md) for a complete reserve, record, settle, and transfer example.

### Worked token budget

The [budget example](docs/budget.md#example) starts with 10,000 project tokens. Protect 3,000 for verification, allocate 5,000 to the draft and 2,000 to coordination. Before dispatch, the draft worker requests a 2,000-token maximum. The journal preflight checks project and task allocations, open holds, and the protected completion reserve. Wait for admission before starting the worker.

After the worker reports 210 actual input-plus-output tokens, the settlement charges the matching receipt once and releases the unused 1,790-token hold. An owner-approved transfer can move another 500 unused draft tokens to verification for an extra run. The project remains capped at 10,000. Record unknown consumption as unknown and keep its hold until a receipt can reconcile it. The journal accounts for enrolled callers, and the host controls external execution.

## Who should take the next task?

Imagine you have five minutes left.
A specialist needs four minutes to get started.
Your current model can finish the check in two.

Use the current model if its role permits it.
If your host requires delegation, assign an available worker or report what is missing.

Before assigning work, compare capability, access, setup time and cost.
Keep enough budget to verify the result and deliver it.
Record who actually ran the task and why any assignment changed.

Use your host's native selection, your own router, or [Model Router](https://github.com/TmRxJD/model-router).
Deadline works without any of them, even with a single model.

## Optional review of administrative wording

Install with `cargo install --locked --path . --bin deadline-review`. Set up the local adapters, then submit one named wording failure. Kev classifies the request before a qualifying case receives one Qwen draft. The named requester can approve or reject that draft. The original text, proposed replacement, rationale, and available usage stay in separate local review records. See [review setup and example](docs/rewrite.md).

## Use it with your existing tools

The controller works independently. Bring in a companion when its evidence can change the next decision.

| Companion | What it contributes |
| --- | --- |
| [Kritic](https://github.com/TmRxJD/kritic) | Advisory review findings to verify against code or runtime evidence before closeout. |
| [Jiminy](https://github.com/TmRxJD/jiminy) | One evidence-backed next action at a material checkpoint. |
| [ACS](https://github.com/TmRxJD/acs) | Source-linked evidence and bounded recall for the next owner. |
| [WSNH](https://github.com/TmRxJD/wsnh) | A narrower implementation plan that reuses existing evidence and capabilities. |
| [Researcher](https://github.com/TmRxJD/researcher) | Source verification for a claim on the critical path. |
| [Ungrep](https://github.com/TmRxJD/ungrep) | Source-backed dependency and architecture observations in Rust repositories. |
| [Session Discipline](https://github.com/TmRxJD/session-discipline) | Follow-up scope decisions and orderly worker closeouts. |
| [2MP](https://github.com/TmRxJD/2mp) | The next discriminating test for a surprising result. |

[Apache License 2.0](LICENSE)
