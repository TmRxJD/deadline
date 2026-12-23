# Deadline administration

`deadline admin <journal> <queue>` evaluates an initialized journal once and
records changed notice state in the supplied queue. Add `--watch` for a
foreground process with a wake stream on standard input. A supervisor should
keep that stream open and send a newline after it appends a journal event.
Wakes may coalesce. Deadline also wakes for the next known checkpoint or
deadline transition. Closing standard input performs a final evaluation and
exits. A journal producer that cannot send wakes can invoke the one-pass
command after a write.

Queue files are local JSONL. The first line binds `deadline-admin/v1` to the
canonical journal path, plan ID and opening timestamp. Each later line has a
queue revision, source journal sequence, current active notice keys and the
new proposals in that transition. Proposal IDs stay stable throughout an
observed occurrence of a notice. A proposal retains the original message,
source sequence, task ID, notice category and route. Use the journal identity
and proposal ID together when linking external records.

The administration route covers time and milestone notices, unchanged
verification and unverified model identity. Retry and hard-blocked notices
stay on the worker route. These routes are deterministic. A queue entry
records an observation. A separate caller may use an explicit administrative
failure record for advisory classification or a rewrite draft. Any draft and
requester decision belong in separately linked records.

The queue is the durable output. One admin process may hold its exclusive
queue lock. Complete records are synced and an interrupted trailing record
is recovered when the queue reopens. Foreign identities and corrupt complete
records produce an error. On restart the process compares the current journal
report with the last recorded active notices. It preserves proposals and
does not duplicate a still-active notice. State changes that begin and end
between evaluations may be absent. Review the source journal for event history.
A deployment can choose queue placement, process supervision and wake
delivery. The command requires no provider connection.
