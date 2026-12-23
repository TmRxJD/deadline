# Deadline telemetry

Telemetry receipts contain counters and identifiers. Record the Deadline task ID
when a worker starts or when the collector marks a task boundary. A host session
ID identifies a counter stream and cannot identify a task on its own.

## Record a task interval

1. Set a host-qualified stream ID for the native counter scope. Use the same
   stream and epoch for every view of that counter. Choose one authoritative
   usage representation per stream and epoch.
2. Capture a cumulative snapshot immediately before the task starts. Its
   attribution and previous sequence are null.
3. Capture the next snapshot after the task`s work. Its previous sequence names
   the prior snapshot and its attribution names the task that owns the whole
   interval. Supply the model only when the entire interval used that model.
4. Reuse the receipt ID and sequence when importing the same native observation
   again. Choose distinct IDs and sequences for distinct observations. Pass
   receipts for all tasks to the summarizer so shared-session baselines survive.
5. Open a new epoch and capture its baseline when the host resets counters.
   Capture a fork`s baseline in a new stream, even if it inherited counters.

If overlapping jobs share one cumulative counter, keep the mixed interval as
an unattributed snapshot and obtain attributable per-request receipts from a
source that distinguishes those jobs. A model change can use a boundary
snapshot or retain the task attribution with a null model. A baseline from a
different stream, epoch, or snapshot interval cannot support a delta.

The following is a pair of receipt objects. Put each separately in an event
object of the form `{"kind":"telemetry","receipt":{...}}` and record it with
`deadline record journal.ndjson telemetry-event.json`. Read `tasks[].telemetry`
from `deadline status journal.ndjson`. The pair represents a Codex interval of 37 tokens, of
which 30 are input, 15 of those were cache reads, and 7 are output. The
reasoning counter is a subset of output and is unavailable in this example.

~~~json
[
  {
    "source": "codex",
    "stream_id": "codex/local/thread-41",
    "epoch": 0,
    "receipt_id": "line-105",
    "sequence": 105,
    "observation": {
      "kind": "snapshot",
      "attribution": null,
      "previous_sequence": null,
      "counters": {
        "total_tokens": 169,
        "input_tokens": 150,
        "cached_input_tokens": 75,
        "uncached_input_tokens": 75,
        "output_tokens": 19,
        "reasoning_output_tokens": null
      }
    }
  },
  {
    "source": "codex",
    "stream_id": "codex/local/thread-41",
    "epoch": 0,
    "receipt_id": "line-108",
    "sequence": 108,
    "observation": {
      "kind": "snapshot",
      "attribution": {"task_id": "review-17", "model": "model-a"},
      "previous_sequence": 105,
      "counters": {
        "total_tokens": 206,
        "input_tokens": 180,
        "cached_input_tokens": 90,
        "uncached_input_tokens": 90,
        "output_tokens": 26,
        "reasoning_output_tokens": null
      }
    }
  }
]
~~~

## Native field mappings

- **Codex.** Deserialize rollout `token_count` payload `info.total_token_usage`
  or app-server `thread/tokenUsage/updated` payload `tokenUsage.total` into
  `CodexTotals`, then call `.counters()`. These are cumulative values.
  Rate-limit notifications may repeat usage. Their unchanged cumulative
  values contribute zero additional tokens. Join completed turns and tool
  invocation IDs separately. Do not use context-window size or remaining
  capacity as a usage counter.
  [OpenAI token accounting](https://github.com/openai/symphony/blob/main/elixir/docs/token_accounting.md)
  [Repeated token-count event](https://github.com/openai/codex/issues/14489)
- **Hermes.** Deserialize the metadata counters from a local canonical usage
  row into `HermesTotals`, then call `.counters()`. The canonical
  `input_tokens` field excludes cache reads and writes. Deadline`s cached
  input means cache reads. Uncached input includes tokens written to the
  cache, with cache writes also reported separately when available.
  `api_call_count` measures model calls, which can include multiple calls
  for a user turn. Session totals can include background calls. Only assign
  an interval to a task when its source or collection boundary isolates it.
  [Hermes canonical usage](https://github.com/NousResearch/hermes-agent/blob/main/agent/usage_pricing.py)
  [Hermes session counter updates](https://github.com/NousResearch/hermes-agent/blob/main/agent/turn_usage.py)

For a typed activity receipt, set `kind` to `activity` and set `metric` to
`turns`, `tool_calls`, or `model_visible_bytes`. Use an individual turn or
invocation ID for an observed count of one. Measure bytes from the actual
model-visible payload under a consistent local policy. Transcript file size,
context-token estimates, and user-visible response bytes serve different
purposes. When a payload cannot be observed, submit a null value if that
observation was in scope. Content can stay in the native runtime.

## Interpret coverage

`known` is the sum of measured observations. `measured_receipts` and
`unknown_receipts` describe how many receipts contributed or lacked that
counter. A value of zero means a measured zero, while null means no measured
value. A missing metric means no applicable receipt was captured. A summary may
contain known usage and additional unmeasured observations. `by_model` keeps
unknown model attribution in its own bucket. `by_source` exposes the source of
each measured or unmeasured value. `unresolved_intervals` counts attributed
snapshots with an unavailable predecessor or an unmarked counter reset.

Overall task coverage depends on the collection boundary. Omitted work has no
receipt, so observed totals alone cannot establish a complete lifetime count.
No collector, database query, live provider probe, or transcript import is
required by the telemetry library.
