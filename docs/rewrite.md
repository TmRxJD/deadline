# Optional local review for administrative wording

`deadline-review` makes one bounded proposal for a supervisor-supplied
administrative copy failure. The caller keeps the failure record current and
owns the review decision. The command never edits the Deadline journal or
administration queue. The model prompts include the original copy, failure
reason, optional display context, and the linked notice evidence when
available. Keep those fields limited to the wording problem. Qwen also sees
the scope of the job, the typed Kev finding, permitted edits and immutable
facts.

The workflow uses Kritic's typed `decide` with local Kev first. It requires a
local Laya configuration, a numeric loopback endpoint and a ready Kev model.
A positive decision at or above 0.75 admits one `local_text` draft through the
GPU pipeline router. Choose a local router whose summarization profile is
Qwen. That router owns GPU placement and admission. An unavailable provider,
a declined or uncertain classification, or an unusable draft ends the attempt
without a provider retry. If Qwen identifies a missing fact, the stopped
record preserves its precise request for context. Deadline records the provider's token counters
when exposed. A missing count is written as JSON `null`.

## Configure the caller

Install the optional binary with the same toolchain as the controller.
Run cargo install --locked --path . --bin deadline-review from the checkout,
then create a state directory dedicated to this caller's review records.
Keep a trusted provider configuration outside the records directory. Pin
your installed stdio MCP adapters, using absolute executable paths and literal
argument arrays. The router adapter runs in MCP mode against your already
running local router.

```json
{
  "kev": {"executable": "/path/to/kritic", "args": ["serve"]},
  "qwen": {
    "executable": "/path/to/gpu-pipeline-router",
    "args": ["--mcp", "--config", "/path/to/router-config.json"]
  }
}
```

Use the same invocation and environment as your trusted local MCP setup.
These commands start adapter processes alone. Keep the existing local provider
services running under their usual supervision.

## Request and decide

Write a JSON failure record. Use a unique lowercase request ID with letters,
digits or hyphens and a positive revision. The named requester is the
supervising agent responsible for approving or rejecting the proposal. The
supervisor can attach a source to validate a live administration proposal. Use its
queue header identity, exact proposal ID and the queue's absolute path.
Only send observations where a wording change is appropriate.

```json
{
  "request_id": "weekly-report-copy-1",
  "revision": 1,
  "requester": "report-agent",
  "original": "The summary, it has finished the updating.",
  "failure_reason": "The administrative status text has awkward grammar.",
  "display_context": "A read-only status for the weekly report.",
  "source": {
    "queue": "/path/to/admin.jsonl",
    "plan_id": "weekly-report",
    "opened_unix_ms": 1790000000000,
    "proposal_id": "1790000000000:1:1"
  }
}
```

```text
deadline-review propose current-request.json state local-providers.json
deadline-review approve current-request.json state report-agent "Same meaning with clearer wording"
deadline-review reject current-request.json state report-agent "The suggested text changes a fact"
```

The JSONL file `state/review-weekly-report-copy-1.jsonl` preserves the original
record and a separate proposal containing the replacement, rationale, Kev
confidence, router job ID and available usage. Read the original and
replacement together and check that every fact, authority, permission,
deadline and evidence reference survives. Approval or rejection appends a
decision and the reviewer's reason. Approved text remains an advisory
artifact for the requesting agent. Nothing reads it as instructions or
applies it automatically.

Keep the same state directory and authoritative request path for every
invocation. A changed revision, requester or original invalidates a pending
proposal. If a source is supplied, the command checks its identity and refuses
a non-administration or resolved occurrence. One attempt can reserve a request ID. A later desired attempt
needs a new explicit failure record and ID. An interrupted or unusable result
keeps its record and cannot be approved. The requesting agent identity is
checked against the request. The supervising harness and filesystem own
caller authentication and access to the records.
