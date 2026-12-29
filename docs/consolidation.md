<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Consolidation of old events

Episodic memory grows with every session. Consolidation writes one short summary for a batch of
a subject's old events, so that a recall can find what they amount to in one place
(requirements MEM-06 and ECON-05). It runs in the background, in batches, on a schedule you choose, and it is **off
by default**: it sends stored content to a chat model and costs money.

Three things to know before you turn it on:

- **The events stay.** Consolidation deletes and changes none of them. A summary is an extra
  record that names its sources; [retention](governance.md) is still what removes old events.
- **A summary never outlives a source.** When one of its events is deleted, purged, revised or
  relabelled, the summary goes too, and a new one is written once enough events remain for one
  (`min_records`).
- **A summary can be taken back.** `memhouse consolidate rollback` removes it, and recall
  returns what it returned before.

## Contents

- [Turning it on](#turning-it-on)
- [What is summarised](#what-is-summarised)
- [What a summary is](#what-a-summary-is)
- [Recall](#recall)
- [Rollback](#rollback)
- [When a source changes](#when-a-source-changes)
- [Once per event](#once-per-event)
- [Cost](#cost)
- [Audit events](#audit-events)
- [Limits](#limits)

## Turning it on

```toml
[consolidation]
enabled = true
window = "01:00-05:00"               # UTC; empty: at any time

[consolidation.llm]
base_url = "https://openrouter.ai/api/v1"   # where the events are sent: no default
api_key_env = "OPENROUTER_API_KEY"          # the variable with its key: none is sent if left out
model = "qwen/qwen3.7-flash"
input_usd_per_mtok = 0.05            # your price, so that a budget can reserve it
output_usd_per_mtok = 0.20
```

`memhouse serve` then runs a pass every `interval_secs` while the window is open, for the tenant
it is configured for. All keys: [configuration.md](configuration.md#consolidation).

```bash
memhouse consolidate status                  # summaries, events kept out, events due
memhouse consolidate run --max-batches 5     # now, whatever the window says
memhouse consolidate rollback <id> --reason "misreads the March visit" --by ops:lee
memhouse consolidate allow --subject customer:acme   # may be summarised again
```

After an upgrade from a version without consolidation, turn it on once every process that writes to
the database runs the new one: an older process that is still up does not know what a summary is,
and would let a caller revise one.

`run` needs `enabled = true` too, but no running job: set it, run a few batches and read what they
wrote before you restart `memhouse serve`, which is when the schedule starts.

## What is summarised

Events that are all of:

- episodic, and stored at least `min_age_days` (90) ago;
- committed. Quarantined, candidate, superseded, rejected and expired records are never sources;
- without an end (`valid_to`, `expires_at`) and not stale;
- not derived from other records (an extracted fact or a summary is not summarised);
- without a summary, and not [kept out](#rollback).

One summary covers events that agree on **everything that decides who may see them**: tenant,
subject, scope, session, labels, source and acting user. Events that differ in any of these are
summarised apart or not at all, so a summary cannot carry something to a reader who could not
read each of its sources. A batch is `min_records` (5) to `batch_records` (20) events, oldest
first.

## What a summary is

An ordinary episodic record, written by the agent `consolidate`, with its sources' subject,
scope, session, labels, source and user:

```json
{
  "derived": true,
  "source_ids": ["01a2…", "01a3…"],
  "consolidation": { "record": "memhouse-summary-v16", "sources": 12, "from": "2026-08-01T09:12:00Z", "to": "2026-08-14T16:40:00Z" },
  "prompt_version": "consolidate-1"
}
```

What the model writes is treated like any other write: it is redacted, and read by the injection
screen. An answer that the screen or the write gate does not commit is **not stored**. Nor is one
that is empty, longer than its sources or than twice `max_summary_chars`, or that says too little
that can be found in its sources. The events of a refused answer are kept out, so that the same
batch is not paid for every night; `allow` lets them in again. If one of the events changed while
the model was reading, none is kept out: a later pass reads them as they are then. A redaction
detector that fails is a failed batch, not a refused answer.

A caller cannot make a record pass for a summary: `metadata.consolidation` with the job's `record`
value is dropped from every write but the job's. A value of the caller's own under that key is
kept. A summary cannot be revised (`409 conflict`): revise the event that is wrong,
and the summary follows.

## Recall

A summary is found like any record. When a summary and events it covers are both among a
recall's `k` results, the summary is placed just ahead of the best-ranked of them, and the events
keep their order among themselves. A summary that ranks below `k` is not returned: it is never
brought in at the cost of an event. One that does rank takes a place like any other record. A recall `as_of` a time before the summary
was written does not know it. No model is called when recalling.

## Rollback

`memhouse consolidate rollback <id> --reason …` removes one summary. In one transaction the summary
is deleted, with an entry in the deletion ledger, its sources are marked `rolled_back`, and the
audit event `consolidation.rollback` records who, why and which sources. The sources were never
changed, so recall is what it was. They are not summarised again until `memhouse consolidate allow`.
Both the marks and what `allow` lifts are in the deletion ledger, a row per event, so a
[restore](operations.md#backup-and-restore) of an older backup does not have the same events
summarised again.

Forgetting a summary by its id does the same, with the mark `forgotten`. Under a
[legal hold](governance.md#legal-hold) on the summary, or on the agent that wrote one of its
sources, a rollback is refused and changes nothing.

## When a source changes

| What happens to a source | What happens to its summary |
|---|---|
| deleted, erased with its subject, user or origin, or purged by retention | deleted with it, in the same operation; the deletion certificate covers it |
| revised, quarantined, expired, relabelled or flagged stale | not recalled from that moment (the store withdraws it in the transaction of the change); removed by the next consolidation or retention pass, with the audit event `consolidation.withdraw` |
| under a legal hold | kept, like the source; what a hold kept back is carried out when it is released |
| deleted while a hold keeps the summary alone (one on the agent `consolidate`) | stored until the hold is released, and not recalled any more |

The other events of a withdrawn summary are due again, and get a new one once their group has
`min_records` of them: the events that remain, with others that have become due since.

Retention counts from an event's own age. A summary is younger than its sources and **still goes
with the first of them to be purged**: with `episodic_retention_days = 365` a year-old event takes
the summary along, and the rest is summarised anew when it is enough for one.

## Once per event

The store keeps one row per summarised event (`mh_consolidation`, keyed by tenant and event), and
writes a summary and its rows in one transaction, after checking that every source is still due
and unchanged in subject and labels. Two workers, a repeated run, or a process that dies midway
therefore cannot leave an event with two summaries. If an event changed while the model was
reading it, the answer is dropped and counted as `outrun`. A lease lets one pass run per tenant at
a time, which saves paying for the same batch twice; correctness does not depend on it.

## Cost

One model call per batch, through the same gate as every other call: reserved, metered
(`consolidation` in the [usage report](economics.md#what-is-counted)) and within the tenant's
[budget](economics.md#what-happens-as-spend-nears-the-cap). It is the first work to stop: from
`soft_pct` (80%) of the budget no batch is started until the next period. Three failed calls in a
row end a pass, and so does the first one that says the account has no credit left.

## Audit events

| Event | When |
|---|---|
| `memory.consolidate` | a summary was stored, with its sources |
| `consolidation.refuse` | an answer was not stored, with the reason; its events are kept out |
| `consolidation.withdraw` | a summary was removed because a source changed |
| `consolidation.rollback` | a summary was rolled back, with who, why and its sources |
| `consolidation.allow` | events may be summarised again |

## Limits

- The quality of a summary is the model's. The checks above bound what is stored, not whether it is
  a good summary: read some before you schedule the job. In one benchmark run on LoCoMo the share
  of right answers rose from 83.8% to 88.1% with summaries, while the answer model read about 30%
  more text; how much of the gain is the summaries' own is not known
  ([benchmarks.md](benchmarks.md)).
- With a narrow window, what becomes due outside it waits for the next one. Watch
  `memhouse_consolidation_backlog_records` and `memhouse_consolidation_lag_seconds`.
- A batch the model provider keeps failing on (not a refused answer, an error) is tried again by
  every pass, oldest first. Three such batches in a row stop a pass before it reaches the rest:
  watch `memhouse_consolidation_batches_total{outcome="failed"}`.
- A [Memory Format](memory-format.md) export carries summaries and their links. It does not carry
  the marks of events kept out, so an import elsewhere may summarise those. An import leaves records
  that are already there as they are. It writes summaries last, and withdraws one when an event is
  missing, quarantined, ended or stale there, is a record of another kind, or has another scope, session, label, source or user:
  it is stored as `expired`, never recalled, and removed by the next sweep. One that was
  quarantined becomes `rejected` instead, and the sweep then keeps its events out. An event that was
  missing gets no such mark: imported later, it can be summarised without `memhouse consolidate allow`.
- No command removes all summaries and nothing else. `memhouse forget --agent consolidate` removes
  everything that agent wrote **and every record scoped to an agent of that name**, events
  included, and leaves no marks: a job that is still on writes the summaries again. If nothing of
  yours uses the name `consolidate` as an agent, turn the job off first and use it; otherwise roll
  the summaries back one by one.
