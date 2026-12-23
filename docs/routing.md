# Personal subscription routing

`deadline-route [--policy PATH] REQUEST.json` prints ranked recommendations and exclusions as JSON. Copy [route-policy.json](../examples/route-policy.json) to `~/.config/deadline/routing.json` for personal defaults, then run:

```sh
deadline-route examples/route-request.json
deadline-route --policy examples/route-policy.json examples/route-request.json
```

## Pools and eligibility

| Pool | Relative shares | Eligible tasks |
| --- | ---: | --- |
| `codex_cli` | 4 | General and code |
| `claude_cli` | 1 | General and code |
| `agy_gemini` | 1 | General and code |
| `agy_codex_claude` | 1 | General and code |
| `suno` | — | Music generation, manual decision |

Adjust the four positive shares in your policy. AGY Gemini has independent usage. Claude and Codex inside Antigravity use a single combined entry under `agy_codex_claude`. Keep direct Codex and direct Claude usage in their own entries.

For each eligible pool, provide a `usage` entry with `availability` (`ready`, `unavailable`, or `exhausted`), `settled_units`, and `pending_units`. Use a common accounting window and unit across all pools, such as a count of equivalent worker turns. Use zero when measured usage is zero. Supply a positive `estimated_units` for the request in the same units. A missing pool entry is excluded. Reconcile reservations into settled usage once, and include other already allocated work in pending usage.

The primary sort is ascending `(settled + pending + estimated) / shares`. For equally sized eligible jobs, this tends toward the configured relative shares across available pools. At equal pressure, higher reported minimum remaining fraction ranks first, followed by higher reported minimum remaining units and stable pool order. A known fresh value ranks ahead of an unknown value at that tie-break.

The local discovery check looks for `codex`, `claude`, and `agy` in absolute PATH entries and then `~/.local/bin`. On Windows it checks native executables and common CLI shims. Finding an executable checks installation visibility. Record sign-in, model access, and known exhaustion in the usage input. The route name identifies the AGY quota pool for the caller's provider selection.

To use a trusted CLI outside those locations, add an optional `executables` object to your private policy. It accepts absolute paths under the keys `codex`, `claude`, and `agy`. A configured path takes precedence over discovery. If the file is missing or no longer executable, the pool reports `executable_not_found` until you update or remove that entry.

On Windows, a Codex desktop session may put its bundled CLI on a process-specific PATH. If a standalone shell cannot find it, resolve the registered Store package in PowerShell:

```powershell
Get-AppxPackage -Name OpenAI.Codex | ForEach-Object {
    $cli = Join-Path $_.InstallLocation 'app/resources/codex.exe'
    if (Test-Path -LiteralPath $cli -PathType Leaf) { $cli }
}
```

Set `executables.codex` to the reported path in your private policy. Use forward slashes or escape backslashes in JSON. Run the same command to refresh a stale path after a Store update.

## Quota snapshots and admission

A pool may include multiple `quotas` observations, such as separate five-hour and weekly windows:

```json
{
  "observed_at_unix_seconds": 1798000000,
  "remaining_units": 12,
  "remaining_basis_points": 2500
}
```

Use the actual observation timestamp. Reports outside `quota_max_age_seconds` are ignored; future timestamps are rejected. Supply either or both remaining fields. Only provide `remaining_units` when that quota is measured in the request's accounting unit, using the provider balance before subtracting pending work. The tightest fresh absolute balance must cover pending plus proposed units. A fresh zero fraction also excludes the pool. One basis point is 0.01 percentage points. A positive percentage alone can break ranking ties; its absolute capacity remains unknown. An absent recent quota leaves capacity unknown.

Every result reports `budget_admission_required: true`. Submit the concrete worker allocation to Deadline budget admission before dispatch and update the next routing snapshot with its pending usage. The CLI does not dispatch, reserve, authenticate, query live quotas, or spend credits. A Suno recommendation has `route.kind = "manual"` and requires a separate decision before any credit spend. Use `general` for work such as writing a music prompt or lyrics without generating audio.

[route-request.json](../examples/route-request.json) is synthetic accounting data. Replace it with your own measured usage and availability. An empty recommendations array means no pool passed the supplied eligibility, availability, and capacity checks.
