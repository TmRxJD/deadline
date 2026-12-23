# Personal subscription routing

## Automatic CLI routing

Run `deadline-route auto --units N --id ID` before selecting a host for general or code work. The command reads existing subscriptions and uses the four CLI pools and weights shown below. Local agents sharing the same subscriptions should use the same state file. The default is `~/.config/deadline/routing-state.json`. Supply `--state PATH` on every command to use a separate ledger, for example when jobs use a different set of accounts. Keep the state file and its companion files on a local filesystem.

```sh
deadline-route auto --units 1 --preview
deadline-route auto --units 1 --id integration-review-1
deadline-route settle --id integration-review-1 --actual 1
```

`--preview` shows recommendations, exclusions and quota inputs. It can refresh the quota cache and leaves the work ledger untouched. With `--id`, the first recommendation and its hold are recorded under one exclusive file lock. The response includes the selected `reservation` or `null` when no pool qualifies. Check the returned pool and pending status before dispatch. A replay with the same ID and units returns the original reservation, even when the ranked list changes. Reconcile host state before retrying dispatch. A conflicting replay fails.

Run the actual worker allocation through the Deadline budget journal and the host's permission, authentication, and dispatch checks. If admission fails and the worker never started, release its unused hold with `deadline-route cancel --id integration-review-1`. Once work starts, settle measured local units with `settle --actual N`, including failed work. Repeating the same settlement is safe. A conflicting outcome fails. Keep the hold when usage is unknown. Rolling actuals cover the preceding seven days. The router retains closed IDs for 28 days and expects a unique ID per real job. Budget and routing holds are independent, so record both closeouts.

Choose a common local unit across pools, such as one turn or measured input-plus-output tokens. Fallback orders pools by `(settled + pending + estimated) / shares`. Pools with unknown quota retain their weighted positions. Pools with fresh quota share the other positions, favoring higher remaining headroom in the tightest window. Open holds reduce priority in proportion to proposed work and pool shares, so separate callers account for already reserved work. At equal priority, greater headroom and then an earlier known reset rank first. A provider-reported zero excludes that pool while the window is fresh. Provider percentages inform ranking. They do not measure local capacity in task units.

### Live quota sources

| Pool | Read | When no usable window is observed |
| --- | --- | --- |
| Direct Codex | Codex app-server `account/rateLimits/read` for the explicit Codex bucket | Weighted fallback |
| Direct Claude | Existing Claude Code statusline data piped to `deadline-route ingest-claude` | Weighted fallback |
| Antigravity Gemini | `agy usage --json` Gemini weekly and five-hour buckets | Weighted fallback |
| Antigravity Codex + Claude | The same Antigravity call's combined third-party weekly and five-hour buckets | Weighted fallback |

The Codex and Antigravity reads use the signed-in clients and start no agent turns. The router shares one Antigravity read across its two pools. Provider reads are capped at five seconds and 256 KiB each. Attempts are cached for up to 60 seconds, or until the configured freshness bound or an observed reset calls for a new read. The built-in quota freshness bound is 300 seconds. A private policy can set `quota_max_age_seconds`. The report shows observation times, latest attempt status, normalized remaining basis points, and reset times when available. Expired or future observations contribute no pressure. After a failed refresh, a prior measurement remains usable only within its age and reset limits. Missing resets and unreported limits remain unknown. [Codex app-server protocol](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md) · [Antigravity usage command](https://antigravity.google/docs/cli/commands/usage/#checking-usage-from-your-shell)

Claude capture is optional. Configure the command to receive Claude Code's existing statusline JSON on standard input. If you already render a statusline, chain the collector in your wrapper and pass the same input to the renderer. For a collector-only setup, set the command to the absolute `deadline-route` binary followed by `ingest-claude`. If the executable is on PATH, use:

```json
{
  "statusLine": {
    "type": "command",
    "command": "deadline-route ingest-claude"
  }
}
```

The collector emits no statusline text and saves only normalized quota data. An existing Claude session supplies the optional quota fields after a response. An identical or older observation cannot renew window freshness. For the same reset the collector accepts a newly lower remaining percentage. A later reset starts a new observation. Windows age independently. [Claude Code statusline quota fields](https://code.claude.com/docs/en/statusline#rate-limit-usage)

## Supplied snapshots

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

### Manual quota snapshots and admission

A pool may include multiple `quotas` observations, such as separate five-hour and weekly windows:

```json
{
  "observed_at_unix_seconds": 1798000000,
  "remaining_units": 12,
  "remaining_basis_points": 2500
}
```

Use the actual observation timestamp. Reports outside `quota_max_age_seconds` are ignored; future timestamps are rejected. Supply either or both remaining fields. Only provide `remaining_units` when that quota is measured in the request's accounting unit, using the provider balance before subtracting pending work. The tightest fresh absolute balance must cover pending plus proposed units. A fresh zero fraction also excludes the pool. One basis point is 0.01 percentage points. A positive percentage alone can break ranking ties; its absolute capacity remains unknown. An absent recent quota leaves capacity unknown.

Every result reports `budget_admission_required: true`. Submit the concrete worker allocation to Deadline budget admission before dispatch and update the next routing snapshot with its pending usage. Supplied-snapshot mode reads the request and reports advice without a provider call or route hold. A Suno recommendation has `route.kind = "manual"` and requires a separate decision before any credit spend. Use `general` for work such as writing a music prompt or lyrics without generating audio.

[route-request.json](../examples/route-request.json) is synthetic accounting data. Replace it with your own measured usage and availability. An empty recommendations array means no pool passed the supplied eligibility, availability, and capacity checks.
