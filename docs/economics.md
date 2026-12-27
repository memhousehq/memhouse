<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Usage, budgets and quotas

What a tenant and its agents use, what the models it runs on cost, and how an operator limits
both (requirements ECON-01 and ECON-06). Two things, kept apart on purpose:

- **The usage meter** counts what happens: memory operations, model calls with their tokens and
  cost, the tokens recall injected, what the tenant stores, and two estimates of value. It is
  read with `GET /v1/usage` and `memhouse usage`. It is cheap and slightly lossy.
- **The budget** limits model spend and storage per tenant. It is exact where it has to be:
  the spend it enforces a cap against is counted in the database at every model call, not by
  the meter.

Neither holds memory content or query text: only numbers, principal ids, operation names and
times.

## Contents

- [The usage meter](#the-usage-meter)
  - [What is counted](#what-is-counted)
  - [How it is written, and what can be lost](#how-it-is-written-and-what-can-be-lost)
  - [The estimates](#the-estimates)
- [Budgets and quotas](#budgets-and-quotas)
  - [Setting a tenant's limits](#setting-a-tenants-limits)
  - [What happens as spend nears the cap](#what-happens-as-spend-nears-the-cap)
  - [What is never affected](#what-is-never-affected)
  - [How spend is counted: reserve, then settle](#how-spend-is-counted-reserve-then-settle)
  - [The storage quota](#the-storage-quota)
- [Reading `GET /v1/usage`](#reading-get-v1usage)
- [Limits](#limits)

## The usage meter

### What is counted

Per tenant, per principal and per hour (UTC):

| What | Counted as | Notes |
|---|---|---|
| Memory operations | `remember`, `recall`, `revise`, `forget`, `ingest`, `promote`, `review` by the principal that made them, and `enrich` (one per extraction job) by `enrich`; each with its outcome: `ok` or an [error code](api.md#errors) | a write refused at the storage quota is `quota_exceeded`; a job the budget put back is `enrich` with outcome `deferred` |
| Model spend | calls, input tokens, output tokens and cost in micro-USD, by purpose (`enrichment`, `classification`, `consolidation`) and tier (`small`, `large`) | every chat-model call the service makes goes through one gate, which is where it is counted |
| Calls without a cost | `unpriced_calls` | a call that reports tokens and no cost, or no usage at all, is **never added to the cost as zero**: it is counted apart, and the report says so |
| Calls that failed, calls that were refused | `failed_calls`, `refused_calls` | a refused call was not made: the budget did not allow it, or its text was erased before the first request. One given up between two requests counts as failed |
| Recall | recalls, and the tokens of what each returned (`tokens_injected`) | counted for every recall, also where recall explanations are off; the query and the content are not kept |
| Storage | the tenant's records (every state: a superseded version takes room) and the bytes of their content | a sample taken when the meter is flushed, at most every five minutes per tenant and process (counting reads the tenant's records), one per hour kept; `GET /v1/usage` for a window that ends now reads it live. It is content bytes, not the size of the database on disk |
| Estimates | tokens avoided and turns avoided | see [The estimates](#the-estimates) |

"Per principal" is the meter's "per agent": an agent's key or token names its principal, and a
person's does too. Model calls no principal asked for (extraction runs in the background) are
counted under `enrich`. An evaluation replay runs in a scratch tenant of its own: its operations
are not counted, and what its model calls cost is counted for, and charged to, the tenant that
owns the replay.

A model's cost comes from the provider when it reports one, else from the price you configure
for the model (`input_usd_per_mtok` and `output_usd_per_mtok` on its
[model table](configuration.md#enrich)). With neither, its calls are unpriced.

### How it is written, and what can be lost

An operation does not write to the database for the meter. Each process adds to counters in its
memory and writes them every `[usage] flush_secs` (10 by default) and once more when it shuts
down. A flush **adds** to the stored counters, so the processes of one deployment add up, and
`memhouse` commands flush what they counted before they exit.

- **Loss bound.** A process that is killed loses what it counted since its last flush: at most
  `flush_secs` of operation, token and estimate counts. The budget does not depend on this
  (below).
- **A flush that fails** keeps its counts and tries again at the next interval. If the database
  refuses flushes for long, the process holds at most `[usage] max_pending` distinct counters
  (20,000); past that, counts for *new* counters are dropped and counted in
  `memhouse_usage_dropped_total`, and the usage report of that process says so. Counters it
  already holds keep adding.
- **Erasing a tenant** removes its meter rows, storage samples, budget, period rows and
  reservations, in the transaction that finishes the erasure. The process that ran the erasure
  drops what it still had in memory for the tenant; another process of the deployment may
  write the counts of its last interval afterwards (numbers only).
- `memhouse migrate` carries the meter, the budgets, the period rows and the open reservations.

### The estimates

`tokens_avoided` and `turns_avoided` are **estimates from counts**, labelled as such wherever
they appear (`estimates.estimate` is always `true`). They are not measurements: the comparison
of real traffic against a no-memory holdout (ECON-02) is a later part of the roadmap, and until
it exists these numbers say what memory plausibly saved, not what it did.

Both are worked out by the engine when a recall returns, from what it has in hand: no model is
asked and no statement is added to the recall.

**Tokens avoided, per recall:**

```
tokens_avoided = min(avoided_tokens_cap, max(0, source_tokens − tokens_injected))
```

- `tokens_injected`: the tokens of what the recall returned (content bytes / 4, rounded up: the
  same count the token budget of a recall uses).
- `source_tokens`: the tokens of the material the returned memories stand for. A fact that
  enrichment extracted stands for the rounds it cites; their size is written on the fact when
  it is extracted (`metadata.source_tokens`). Only the engine writes that size: one sent with a
  `remember` or a `revise` is dropped, and a revised fact stands for itself. Of several returned facts of one session only the
  largest counts, because they may cite the same rounds. Every other memory (a round itself, a
  memory written directly) stands for itself, so it adds as much to the source as to what was
  injected: nothing avoided.
- `avoided_tokens_cap` (`[usage]`, 4,000): no single recall is credited with more.

Assumptions, each of which makes the number smaller than a generous reading would: without
memory the agent would have needed the cited rounds in its context, and nothing else; facts
extracted before this version carry no size and count as standing for themselves; two facts of
one session never add up.

**Turns avoided:** the number of recalls that returned at least one *committed* memory the
caller did not write in the session the recall runs in: a memory of another session, when the
recall names its session (`scope.session`); otherwise a memory at least
`[usage] turn_min_age_secs` old (1,800). The reading: a question the user would otherwise have
had to answer again. It counts recalls, not facts, and at most one per recall.

The report gives the inputs beside the results (`estimates.inputs`: recalls, tokens injected,
source tokens, recalls cut at the cap, the cap and the age in force), and the formula in
`estimates.method`.

## Budgets and quotas

A tenant has three limits:

| Limit | Unit | Default (`[budgets]`) |
|---|---|---|
| Model spend per period | USD | `spend_usd`, 0 = no limit |
| Records stored | records of every state | `max_records`, 0 = no limit |
| Content stored | bytes of record content | `max_bytes`, 0 = no limit |

The period is a calendar month in UTC (`[budgets] period`: `month`, `week` from Monday, or
`day`). A limit on operations per period is not offered: enforcing one would need a database
write on every operation.

### Setting a tenant's limits

The defaults apply to every tenant. A tenant gets limits of its own with an operator's command,
at run time, with no restart:

```bash
memhouse budget set --tenant acme --spend-usd 25 --reason "contract 2027-014"
memhouse budget set --tenant acme --max-records 2000000 --max-bytes unlimited --reason "plan change" --by ops:lee
memhouse budget show --tenant acme
```

Each limit is an amount, `default` (follow `[budgets]`) or `unlimited`. A limit the command
does not name stays as it was. A change needs a reason; it is stored with who made it and
written to the audit log as `budget.set` with the limits before and after, in the transaction
that changes them.

**Where budgets live, and why.** In a table of their own (`mh_tenant_budget`), not in the
tenant's policy. A budget is an operator's limit *on* a tenant: a policy is proposed by the
tenant's administrators, and nothing they can propose should be able to raise what the
operator allows the tenant to spend. Like legal
holds, budgets are changed with a command run by whoever operates the deployment; there is no
REST route that changes one. Reading the state is `GET /v1/usage` (`ops:read`).

### What happens as spend nears the cap

In this order (ECON-06). "Spend" here is what is settled plus what is reserved for calls in
flight.

| Stage | When | What changes |
|---|---|---|
| `normal` | below `soft_pct` (80%) | nothing |
| `soft` | at `soft_pct` | one audit event (`budget.soft_threshold`) for the period. **Deferrable background work is refused**: it waits for the next period. That is [consolidation](consolidation.md), which asks `Engine::budget_allows` before each batch. The model calls of a [commercial extension](adr/0009-commercial-directory.md), such as a drafted policy, stop here too: a request whose first call is refused gets `budget_exceeded`, and a draft whose repair call is refused is returned as failed and says why. No other deferrable model-spending work exists in this version |
| `lowered` | at `lower_tier_pct` (90%) | **the large model is not used**: an unsure session keeps the small model's facts, and its job's record says why (`outcome.budget`); the tiered write gate stops at the small model. Audited once (`budget.tier_lowered`) |
| `capped` | a call no longer fits under the cap | **no model is called for the tenant** until the period ends or the budget is raised. Audited once (`budget.cap_reached`) |

At the cap:

- **Extraction.** A session's job is put back to wait for the next period, with the reason on
  its row (`mh_enrich_job.deferred_reason`); `enrich/status` and `GET /v1/usage` count it as
  `deferred`. Its rounds are stored and recalled meanwhile, as they are before any extraction.
  A session whose answer is in the extraction cache, or that is too short for a model, is
  completed as ever: neither costs anything. A budget change makes the waiting
  jobs due in the same transaction, and a job that was running meanwhile is due as soon as it is
  put back.
- **The write gate's model classifier** (`intake.classifier = "llm"` or `"tiered"`) is not
  asked. The rules read the statement instead, and the record's `reason` says so. See below.
- **Recall, writes, deletion and everything else** do not call a chat model and are not
  affected.

Each of the audit events is written once per period, in the transaction that first met the
stage. Raising the budget clears them, so a stage reached again under the new budget is audited
again.

### What is never affected

**No governance step is skipped at any budget state.** The budget stands between the service
and its *chat models*. It is not consulted by, and cannot stop:

| Step | Why the budget cannot reach it |
|---|---|
| The injection screen and quarantine | rules of the language packs; no model |
| Redaction of personal data and secrets | deterministic detectors; no model |
| Labels, denied labels, type gates, access checks | decided from the policy and the principal; no model |
| The statement gate (plans and guesses are held) | **the rules are its fallback**. When the budget keeps a model classifier from being asked, the rules read the statement, as they do when the model is down. So the gate runs on every write; what is lost at the cap is the model's reading, never the gate. (A model that does answer is taken at its word, also where the rules would have held the statement) |
| The audit log | written with each change, in its transaction |
| Retention, deletion requests and their certificates, legal holds | database work; no model |

The decision for the one governance step that can use a model, the statement classifier, is
therefore: **its model spend is metered and capped, and it falls back to the deterministic
rules**. The alternative (metering it without a cap) would leave a tenant able to spend without
limit by writing. The governance check `budget_never_skips_governance` runs these steps on a
tenant whose budget is zero and fails if any of them behaves differently, or if a model is
called.

A storage quota refuses a write *before* the gate. Nothing is stored, so there is nothing to
redact, screen or label; the refusal is audited.

### How spend is counted: reserve, then settle

"Spend stops at the cap" has to hold with several workers and several processes, so the count
the cap is enforced against does not go through the meter:

1. **Reserve.** Before a model is called, the call's largest possible cost is reserved in the
   database. In one transaction, under a lock on the tenant's row for the period, the store
   reads the tenant's budget, what is spent and what is reserved, decides, and writes the
   reservation. Two workers cannot both take the last room. A reservation that does not fit is
   refused, and the model is not called.
2. **Call** the model.
3. **Settle.** The reservation is removed and the actual cost added to the period, in one
   transaction. A call that failed is settled at nothing.

The largest cost of a call, with a configured price: the prompt and the model table's `extra` at
one token per byte (a token is never less than a byte, so this cannot be under) plus the answer
at the token limit of the request as it is sent: `max_tokens`, or what `extra` puts in its place
(`max_tokens`, `max_completion_tokens`, times `n` answers). A request without any limit has no
largest cost, nor has one with input that is not known before the call, or one to another model
than the prices are for. So a model table that has prices is refused when its `extra` removes
the limit, names a model (`model`, `models`), or sets a field that replaces the prompt or brings
input of its own: `messages`, `system`, `tools`, `functions`, `plugins`, `web_search_options`,
`mcp_servers`, `container`.
Without a configured price: `[budgets] unpriced_call_usd` (0.01). A call on the user's own
[subscription](subscriptions.md) costs $0: the plan covers it.

A call that would fit but for what calls in progress have reserved is refused too. Extraction
is then tried again after a minute, since those calls settle soon and usually below what they
reserved; work that the spend itself keeps out waits for the next period.

**The bound.** Settled plus reserved spend never exceeds the cap. So:

- With configured prices, a tenant's spend does not exceed its cap. Because a reservation is
  an upper estimate, spend usually stops a little *below* the cap: by less than one call's
  reservation.
- With a cost that only the provider reports, a call can cost more than `unpriced_call_usd`.
  The excess is charged when it settles, so spend can pass the cap by that excess, once per
  call that was in flight. Set prices, or set `unpriced_call_usd` to what a call can cost.
- A call that reports **tokens and no cost**, or answers with **no usage at all** (also when a
  price is configured: there are no tokens to price), is charged its reservation and counted as
  unpriced. It is never free.
- A call that **fails** is charged nothing. What a provider bills for a request it did not
  answer (a timeout) is not known to the service and not counted.
- A reservation is for one answer. A model adapter that retries inside one call reports the
  tokens of every attempt; the excess over the reservation is charged at settlement. The same holds
  for the soft threshold: it bounds what deferrable work reserves, and such an excess can pass it.

**A process that dies between a call and its settlement** leaves a reservation. It keeps
counting against the cap, and after `[budgets] reservation_timeout_secs` (900) the next flush
of any process **charges it in full**, with an audit event
(`budget.reservation_expired`); `GET /v1/usage` shows the amount as `expired_usd`. Charged, not
released: the call may have been made, and the budget must never be under what was spent.

**A settlement the database does not take** is kept in the process with what the call really
cost, and tried again with each flush; the reservation stands until then. A settlement that
comes after the reservation lapsed (a call slower than the timeout) replaces the charge in full
by the real cost, with an audit event (`budget.reservation_settled_late`), for a day after the
lapse. What a process still held when it died stays charged at the reservation.

**A limit binds the processes that know it.** During a rolling upgrade from a version without
budgets, a process of the old version keeps writing and calling models without asking. Set
limits when every server, worker and embedded process that uses the database runs the new
version; what the old ones did before that is not charged to the budget.

**A call that straddles the end of a period** is spend of the period it was reserved in.

**If the budget cannot be read or the reservation cannot be written** (a database error), the
model is not called: the cap fails closed. Nothing else waits on a reservation: a write, a
recall, a deletion and every governance step run as they do without a budget. The storage quota
is a limit of its own: a process that cannot read it (it asks at most once per
`[usage] flush_secs`, also when no quota is set) refuses new writes with a retryable `503` until
it can.

**Work that began before its tenant was erased** makes no model call afterwards, in any process:
its reservation is refused, so no budget row of the tenant comes back.

### The storage quota

At `max_records` or `max_bytes`, **new writes are refused** with `507 quota_exceeded`:
`remember`, `ingest`, `revise` (a revision is a new version beside the old one) and `promote`.
The first refusal of a period is audited (`budget.quota_reached`, with the counts); every
refusal is counted in the meter and in `memhouse_quota_refusals_total`. A request repeated with
its `Idempotency-Key` gets the answer it got before, also when that write filled the quota. One
exception: the key is stored after the write it belongs to, and if that fails (the log says so)
the repeated request is a new one, which a full quota refuses.

Recall, `forget`, erasure and every governance step work at the quota. A deletion frees room at
once, and so does a raised quota.

So that a write does not count the tenant's records each time, a process reads what the tenant
stores at most once per `[usage] flush_secs` and adds what it has admitted since. A refusal is
always decided on a fresh read. What can exceed a quota is therefore bounded: the last admitted
request (an `ingest` of many messages is one request), the requests in flight at the moment the
store is read, the facts enrichment derives from sessions already stored, and what other processes admit within one interval. An extraction job
of a tenant at its quota waits an hour instead of paying for facts there is no room for.

If the quota cannot be read, the write is refused with `503 unavailable` (retry): a quota that
cannot be read is not "no quota".

## Reading `GET /v1/usage`

```bash
curl -H "Authorization: Bearer $KEY" "http://127.0.0.1:7077/v1/usage?group_by=agent"
memhouse usage --by-agent
memhouse usage --from 2026-12-01T00:00:00Z --to 2026-12-08T00:00:00Z --json
```

Needs `ops:read`. It reports the caller's own tenant. `from` and `to` are RFC 3339 times
(default: the current budget period up to now); counts are kept per hour, so the window is
widened to whole hours.

| Field | What it says |
|---|---|
| `totals.operations[]` | `{op, outcome, count}` |
| `totals.model[]` | per purpose and tier: `calls`, `input_tokens`, `output_tokens`, `cost_usd`, `unpriced_calls`, `failed_calls`, `refused_calls` |
| `totals.model_cost_usd`, `totals.unpriced_calls` | the cost of the calls that had one, and how many had none. When `unpriced_calls` is not 0, the cost is not the whole spend |
| `totals.recalls`, `totals.tokens_injected` | recall's counts |
| `totals.estimates` | `estimate: true`, `tokens_avoided`, `turns_avoided`, their `inputs` and the `method` |
| `by_agent[]` | with `group_by=agent`: the same totals per principal |
| `storage` | `records`, `bytes` (content), `sampled_at`, and `source`: `live` or `sample` |
| `budget.period_start`, `budget.period_end` | the current period. `budget` is always the state **now**, whatever the window |
| `budget.spend` | `limit_usd` (absent: no limit) and where it comes from (`tenant`, `default`, `unlimited`); `spent_usd`, `reserved_usd`, `expired_usd`, `used_pct`; the thresholds; `calls`, `unpriced_calls`, `failed_calls`, `refused_calls` as the budget counted them |
| `budget.stage` | `normal`, `soft`, `lowered` or `capped` |
| `budget.deferring_since`, `lowered_since`, `capped_since` | since when deferrable work waits, the large model is not used, no model is called; absent when it is not so now |
| `budget.deferred_jobs` | extraction jobs waiting for the next period or for room under the quota |
| `budget.quota` | `max_records`, `max_bytes` (absent: no limit), `records`, `bytes`, `exceeded`, `refused_since` |
| `coverage` | the window as read (widened to whole hours, but not past now), `metered_since` (the first hour the meter has anything for the tenant), `flush_secs`, and `notes`: what the report cannot say |

`totals.model_cost_usd` (from the meter) and `budget.spend.spent_usd` (from the budget's own
counter) measure the same calls two ways and normally agree for the current period. They
differ when a process lost counts, when calls were unpriced (the budget charges them, the
meter's cost leaves them out), or when a reservation lapsed.

## Limits

- The estimates are estimates. No holdout, no measurement of answers or of turns.
- One period length for the whole deployment; a tenant cannot have a period of its own.
- A budget is per tenant. There is no budget per agent, team or model: the meter reports per
  agent, and the limit is the tenant's.
- No quota on operations per period.
- Embedding and reranking models are not metered as spend: they run locally by default, and an
  embedding API's cost is not counted.
- The benchmark's answer and judge models (`memhouse bench --qa`) are not part of the service
  and are not metered here; the benchmark reports their cost itself.
- `[enrich] max_cost_usd` is a different, older limit: a per-process stop for enrichment as a
  whole, in memory. It still applies; a tenant's budget is the durable, per-tenant one.
- Prometheus has no per-tenant series for any of this (cardinality): it has counts of tenants
  per stage and totals. Per-tenant numbers are in `GET /v1/usage`
  ([operations.md](operations.md#usage-and-budgets)).
