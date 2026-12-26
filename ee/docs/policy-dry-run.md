<!-- SPDX-License-Identifier: LicenseRef-MemHouse-Commercial -->
# Policy dry run

A dry run answers, before anyone approves a spec: **what would this policy have done with the
last week of this tenant's writes and questions, and would the regression gate let it through?**
(POL-05). It compiles the candidate in its layer, evaluates it, prints a difference report and
changes nothing: no version is stored, nothing is activated, no record is touched.

It is a command of `memhouse-ee` ([how to build it](../README.md#building-and-testing)), for the
tenant's [policy](../../docs/policy.md) and for the [layers](policy-layers.md) over it.

- [What it evaluates](#what-it-evaluates)
- [Where the traffic comes from, and what it cannot show](#where-the-traffic-comes-from-and-what-it-cannot-show)
- [Layers](#layers)
- [Bounds, and what a dry run leaves](#bounds-and-what-a-dry-run-leaves)
- [The report](#the-report)
- [With the proposal](#with-the-proposal)
- [Requiring a dry run](#requiring-a-dry-run)
- [Limits](#limits)

```text
$ memhouse-ee layers dry-run stricter.toml
dry run of support-desk for tenant default, layer org: gov-5d0c1f0e7a21 → draft-9b1f6c1d2e40
window 2026-12-06 09:12 to 2026-12-13 09:12: 1840 records read, 1840 examined (0 of other layers), 1827 fully re-evaluated, 13 not
  not re-evaluable: 13 already_redacted

settings that differ (4):
  memory_types.allowed: ["working","episodic","semantic","preference","procedural","commitment","document","taxonomic"] → ["semantic","preference","episodic","working"]
  …

what would be stored: 131 of 1840 records change (58 refused, 41 to review, 32 redacted further)
  class          now                                candidate                              records  sample
  gate           committed                          candidate (review)                          41  0193b2c4-… (semantic), …
  kind           stored                             refused: kind not allowed                   52  0193b2a1-… (document), …
  label          stored                             refused: label denied                        6  0193b2f0-… (semantic), …
  redaction      email kept                         email redacted                              32  0193b301-… (semantic), …

what would be recalled: 7 of 50 probe recalls differ (9 records dropped, 0 added, 0 recalls reordered); probes: 2 operator, 36 recorded, 12 suite
  recorded  recall 0193b3aa-… of customer:acme: 8 → 7 returned, 0 moved
      - 0193b2f0-…
  …

regression gate passed: draft-9b1f6c1d2e40 against gov-5d0c1f0e7a21
ok   support-starter: storage_f1 91.7 -> 91.7 (+0.0 points, limit 2.0)
…
```

## What it evaluates

**Writes: what would be stored.** Every record written in the window is read, newest first, in
every state (committed, candidate, quarantined, rejected, superseded, expired). For each one
the decisions of the write path that depend on the policy are taken twice: under the policy
its writer runs under now, and under the one it would run under with the candidate active.
They are taken by the functions the write path itself uses, on the same stored record, so a
difference is the policy's:

| Class | The decision | Reported as |
|---|---|---|
| `label` | `recall.denied_labels`: a write that carries a denied label is refused | `stored` → `refused: label denied` |
| `kind` | `memory_types.allowed` | `stored` → `refused: kind not allowed` |
| `length` | `write_gate.max_content_chars`: a write over it is refused, a conversation's round is cut | `stored` → `refused: over max_content_chars`, or `stored whole` → `cut at max_content_chars` |
| `redaction` | `redaction.categories` and `redaction.actions`: the detector runs with the policy's rules over the stored text and metadata | `email kept` → `email redacted`, `card masked` → `card redacted`, `stored` → `refused: holds ssn (reject)` |
| `gate` | `write_gate.admission`, `types.<kind>.gate`, `types.<kind>.access.approver`, `write_gate.untrusted_sources`: how the write enters and what the gate stage decides | `committed` → `candidate (review)`, `committed` → `candidate (untrusted source)`, `committed` → `candidate (plan)` |
| `ttl` | `types.working.ttl_secs` | the two expiries |
| `retention` | `types.<kind>.retention_days` and `retention.scopes`: the rule that matches the record | `kept` → `90 days` |
| `agent_private`, `partition` | `types.<kind>.access` | `shared in its scope` → `private to its agent` (not for a record that already names its agent) |

A record that either policy refuses is reported once, under the first refusal on the write
path, and not compared further. Each kind of change is counted, with up to five record ids
(newest first) and their kinds.

**Recalls: what would be recalled.** A set of questions is asked under both policies through
the recall path, and the ids returned are compared: dropped, added, and moved by two places or
more. The questions come from three sources:

1. the recalls **recorded in the window**: every recall keeps an
   [explanation](../../docs/operations.md#traces-metrics-and-recall-explanations) with its query, subject,
   principal and filters, and a dry run asks it again as that principal, with what it may read
   now. The newest 1,000 are looked at, and each question of a principal is asked once. One
   whose recall is erased before its turn is not asked, and counted in `coverage.skipped`;
2. the **questions of the tenant's evaluation suites**, asked of the subjects the window wrote
   to most (at most three), or of the subjects you name;
3. the **queries you pass** (`--query`, `--queries FILE`), asked of the same subjects.

Your own queries are asked first, and the other two share what they leave of `--max-probes`. They
count toward that limit and stop at the time budget like the rest: what was left out is in
`coverage.skipped`.

**The regression gate.** The [gate](../../docs/evaluation.md#the-regression-gate) an approval runs is run
for the candidate, on the same suites with the same limits and against the same reference
(for a team's or agent's candidate: what that layer's callers run under now), and its report
is part of the dry run's. It is not recorded as a run: `memhouse eval runs` and the quality trend show what
approvals and operators ran, and a dry run's replays never become a reference for a later
comparison.

## Where the traffic comes from, and what it cannot show

A dry run reads only what the store already holds. It records nothing to feed itself.

- **A refused write left no record.** A write the running policy refused before it was queued
  (a forbidden kind, a text over the limit, a category under `reject`, a denied label) is not
  stored, so a candidate that would *accept* it cannot show that. A dry run measures a
  tightening well and a loosening only on what was stored.
- **Stored text is the text after redaction.** Where the two policies treat a category
  differently and the stored text was already redacted for it, the text cannot show what the
  other policy would have kept, nor how long the original was. Such a record is counted as
  **not re-evaluable** (`already_redacted`, `length_unknown`) and never guessed. One case is
  known all the same: a candidate that sets the category to `reject` would have refused the
  write, since the redaction mark says the text held it.
- **No model is called for the write pass.** The statement the gate read when a record was
  written is kept with it and used again. A record that has none (its type's gate did not
  judge statements) is read by the deterministic rules; where the classifier is a model
  (`[intake] classifier = "llm"` or `"tiered"`), it is counted as `needs_model`.
- **A removed content** (a promotion whose source was erased) is counted as `content_removed`.
- **The audit log holds no content and no query text**, by design, so it is not a source of
  traffic. Recall explanations are kept for `[telemetry] explanation_retention_days` (30 by
  default) and deleted with their subject or user: a window that reaches further back finds
  fewer recalls than were made.
- **Not re-run for stored records:** deduplication, corrections and supersession
  (`write_gate.dedup_threshold`, `write_gate.corrections`), and structured attributes (only
  the text and the metadata are read). The gate's replays measure these.
- **A writer is read as the principal is now**: its team, its commit grant, its role's
  permissions. A writer that is not a stored principal (the CLI, an embedded engine's
  free-form actor) is read as the operator.

The probes go through the real recall path, so they embed each query with the configured
embedder and rerank where reranking is on: with a remote embedder a dry run makes two embedding
requests per probe. A dry run asked for over the API does not rerank its probes: a probe may read
more than the caller who asked for it, and a remote reranker would be sent the text. The
report's `notes` say so. The gate's replays call what your write path is configured to call, as
they do at approval. `--no-gate` leaves the replays out.

## Layers

A dry run of a team's or an agent's spec (`--team`, `--agent`, or the spec's `[scope]`)
evaluates **that layer's traffic**: the records written, and the recalls made, by the
principals whose `team` is that team, or by that agent. The rest of the window is counted as
`records_other_layers`. Facts extracted by enrichment are the tenant's: background work runs
under the tenant's policy. A dry run of the tenant's policy compares, for each writer, what it
runs under now with what it would run under: a team that already forbids documents shows no
change when the tenant's candidate forbids them too. The conflicts with other layers are in
the report, as `memhouse-ee layers validate` prints them.

## Bounds, and what a dry run leaves

| Option | Default | Limit | |
|---|---|---|---|
| `--since` | `7d` | 90 days | how far back the traffic is read (`7d`, `36h`, `90m` or seconds) |
| `--limit` | 2000 | 20000 | records read, newest first |
| `--max-probes` | 50 | 200 | recalls asked under each policy |
| `--budget-secs` | 120 | 900 | time for the write and recall passes and the gate, which begins no further suite after it; a suite that has started is finished |
| `--query`, `--queries FILE` | | 100 queries | your own questions; a file has one a line |
| `--subject` | the three subjects written to most | 10 | whom the suites' and your questions are asked of |
| `--no-gate` | | | leave the regression gate out |
| `--show-content` | | | show the first 200 characters of each sampled record, and the text of recorded and suite queries |
| `--json` | | | the whole report as JSON |

Records are read 200 at a time and the task yields between batches. Whatever a bound cut short
is listed under `coverage.skipped`. The exit code is 0 when the dry run ran, whatever it found;
it is not 0 when the candidate does not compile.

A dry run writes **one audit event**, `policy.dry_run`, with the spec's hash, its layer, the
window and the report's totals (counts and ids, never content), and no other row about the
tenant: its probes are not audited as reads, not kept as explanations and not counted
in the metrics or the usage meter. With the regression gate, the replays run in scratch tenants that are erased, as at
an approval, and leave what every replay leaves: a note of the open scratch tenants in `mh_meta`, the
candidate's compiled body in `mh_policy`,
the scratch tenants' erasure in the deletion ledger and the audit log under their own names,
and embeddings in the embedding cache. `--no-gate` writes the one event and nothing else.

A report with **no evidence** says so: when the window holds no record of the layer, no probe
could be asked and no suite was replayed, `outcome` is `no_evidence` and the report is not a
pass. `outcome` is `gate_failed` when the gate would refuse the candidate, else `evaluated`.

## The report

`--json` and `POST /v1/policy-layers/dry-run` return the report:

| Field | |
|---|---|
| `layer`, `name`, `spec_hash` | the candidate; the hash is the one a proposal of the same spec is stored with |
| `current`, `candidate` | the compiled policy the layer's callers run under now, and would run under (`draft-…`, `layers-…`) |
| `settings` | the settings that differ between the two |
| `conflicts` | the [conflicts](policy-layers.md#conflicts) with other layers |
| `outcome` | `evaluated`, `gate_failed` or `no_evidence` |
| `coverage` | `since`, `until`, `limit`, `records_read`, `records_examined`, `records_other_layers`, `reevaluable`, `not_reevaluable` and `not_reevaluable_reasons`, `skipped` (what a bound cut), `notes` (what no dry run covers), `embedder` |
| `writes` | `changed`, `would_refuse`, `would_review`, `would_redact`, and `changes`: per `class`, `from` and `to`, the `count` and a `sample` of record ids with their kinds |
| `recall` | `probes` and their `sources`, `changed`, `dropped`, `added`, `reordered`, `errors`, and `differences`: per probe its `source`, `subject`, the ids `dropped` and `added`, `moved` |
| `gate` | `status` (`passed`, `failed`, `not_run`, `error`), `reason`, and the gate's `report` with every metric it compared |

**Content.** The report holds ids and kinds, not text. `--show-content` adds the start of each
sampled record. The sampled records are read again when the report is written, and one that was
erased meanwhile is neither named nor shown. Over REST it needs `memory:read` beside `policy:propose`. A record is named there,
by its id or its text, only if the caller's own access decision lets it read that record (its
labels, kinds and scope), and a subject only if the caller named it or may read it: the counts are
of all records, and `withheld` says how many ids a recall's difference leaves out. The id of a recorded recall is given
to the principal that made it and to an auditor, like its explanation. A caller with
`policy:propose` alone gets counts, and of the gate whether it passed (the suites' names and metrics
need `ops:read`, as they do in `/v1/eval`); the text of a recorded query or a suite's question, which the error of a
failed replay may quote too, is shown only to the operator on the command line. The
audit event lists the records whose content was shown (`content_shown`).

## With the proposal

A version shows the newest dry run of its spec: `dry_run` in the answer of a proposal and of
`GET /v1/policy-layers/{version}`, `dry_runs` by version in `GET /v1/policy-layers`, and a line in
`memhouse-ee layers status`, `layers show` and before every `layers approve`:

```text
$ memhouse-ee layers approve 4 --approver "Dana Reviewer"
dry run 3 h ago by cli:ada: 1840 records examined (13 not re-evaluable), 131 would change (58 refused, 41 to review, 32 redacted further); 7 of 50 probe recalls differ; gate passed
✓ v4 approved by Dana Reviewer and active for tenant default: policy-v4-41c0d2aa9b17
```

The dry run is found by the spec's hash, so it counts for a proposal made before or after it,
and not for a spec that was edited since. It is not stored with the version: it is the dry
run's audit event, read when the version is. If the events cannot be read, or not within two seconds, the version is shown
all the same, with `dry_runs_unread: true` and a line that says so. On the Lite store the time
is looked at after each 500 events, so one slow read can take longer. The limit is for showing only: an
approval that requires a dry run looks for it again, without the limit, and is refused if the
events can't be read or hold no recent one.

## Requiring a dry run

```toml
[extensions.policy_layers]
require_dry_run = true         # default false
dry_run_max_age_secs = 86400   # default: a day
```

With `require_dry_run`, an approval is refused (`409`, audited as `policy.reject` with the
reason `no_dry_run`) unless the spec has a dry run younger than `dry_run_max_age_secs`. Any
dry run of the spec counts, whatever it found: the option makes sure the approver had a
report, and reading it stays the approver's work.

The tenant's policy is held to it however it is approved with `memhouse-ee`: by `layers approve`, by
`policy approve` and its route, and by a [template](../../docs/templates.md) install that brings a
policy. An install names the package's policy itself, so there is no file to dry-run beforehand: keep
the option off while you install templates. A rollback is not held to it. The open source program
does not read this setting. A key it does not know under `[extensions.policy_layers]` refuses every
approval, since the one misspelt may be the one that asks for a dry run.

## Limits

- It evaluates stored traffic: it cannot show a write the running policy refused, nor what an
  already redacted text held.
- It does not re-run deduplication or supersession for stored records, and reads writers as the
  principals are now.
- It is one request, bounded in records, probes and time, not a job that can be resumed. If a layer
  is approved or rolled back while it reads the layers, it answers `409` and is run again.
- A recall that takes longer than `memory.recall_timeout_ms` under one of the policies counts as an
  error, not as a difference.
- The console has no page for it.
