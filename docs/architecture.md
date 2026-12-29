<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Architecture

How MemHouse is built: one binary with one engine, on your own Postgres (the Standard profile) or
on a single SQLite file (the [Lite profile](lite.md)). Everything is built so that the planned
Scale profile can replace adapters, not rewrite the engine (TR-CORE-01).

## Components

| Component | Where | Notes |
|---|---|---|
| Engine | `memhouse-core::Engine` | One implementation of write gate, routing, ranking, supersession, deletion and audit events. Every transport (REST, MCP stdio, MCP HTTP, CLI, benchmark) calls it. |
| Store adapters | `memhouse-store-postgres`, `memhouse-store-sqlite` | Two implementations of the `Store` trait: Postgres + pgvector (Standard) and one SQLite file (Lite). Sharded Postgres can be added behind the same trait. |
| Model adapters | `memhouse-models` | `Embedder` / `Reranker` traits: local ONNX (offline), any OpenAI-compatible endpoint. `ChatModel` for enrichment: any OpenAI-compatible or Anthropic endpoint, or [your own subscription](subscriptions.md). |
| Context providers | `memhouse-providers` | The sync engine, the connectors (HubSpot, Zendesk, Salesforce, Shopify) and the [importers](importers.md) ([below](#context-providers)). |
| Gateway | `memhouse-server` | axum REST and MCP-over-HTTP, bearer-key auth, the [admin console](console.md)'s pages and session. |
| MCP stdio | `memhouse-server::mcp` | JSON-RPC 2.0, protocol 2025-06-18 (also accepts 2025-03-26 and 2024-11-05). |
| Validation tool | `memhouse-bench` | Public datasets, governance gates, statistics, reports. |
| Conformance kits | `memhouse-conformance` | One test suite per adapter type, and the profile suite ([conformance.md](conformance.md)). |

## Data model

This is the Postgres layout; the Lite store holds the same [logical schema](schema.md) in SQLite.
One table, `mh_memory`, holds every kind of memory. Key columns:

- `tenant`, `subject`: the partition. Every query filters on both, so recall never leaves the subject.
- `kind`, `status` (`candidate`, `committed`, `superseded`, `quarantined`, `rejected`, `expired`), `content` (already redacted).
- `tsv`: a generated `tsvector` for full-text search, with a GIN index.
- `embedding vector(D)`: exact per-subject scoring. There is deliberately no ANN index on subject data (SCALE-03), so top-k is exact.
- `occurred_at` (event time), `valid_from` / `valid_to` (validity window), `supersedes` / `superseded_by`.
- `labels`, `tags`, `source`, `confidence`, `metadata`, `content_hash` (for dedup).
- `scope_org`, `scope_team`, `scope_agent`, `scope_user`, `scope_session`: where the record applies inside the subject. Reads filter on them inside the recall statement (scope inheritance, MEM-04).

Supporting tables:

- `mh_embed_cache`: content-addressed embedding cache. Re-ingesting text costs nothing; deleting a memory deletes its cached vector.
- `mh_audit`: append-only, hash-chained. Each event stores `prev_hash` and `hash = sha256(prev ‖ fields)`; `memhouse audit --verify` recomputes the chain.
- `mh_deletion_ledger`: what was deleted and when; `memhouse restore` re-applies it to a restored database before it serves (TR-WF-03).
- `mh_legal_hold`, `mh_deletion_request`, `mh_job_run` (schema v12): legal holds, each forget from its request to its completion certificate, and the durable runs of the retention pass ([governance.md](governance.md#legal-hold)).
- `mh_meta`: schema version, embedding dimension, embedder id. A dimension mismatch is refused at start-up.
- `mh_intake`: the write pipeline's queue (schema v6): redacted proposals until the insert stage, then only their ids and outcome until pruned.
- `mh_structured`: the queryable rows of structured records, answered by exact query (HYB-02).
- `mh_grant`: grants that let one agent read another agent's agent-scoped records (INT-06, schema v7).
- `mh_code_ref`, `mh_link`: the files a record depends on, and links between subjects.
- `mh_principal`, `mh_api_key`, `mh_signing_key`, `mh_session`: who may call, and the console's sessions.
- `mh_policy_spec`, `mh_policy_activation`, `mh_template_install`, `mh_eval_suite`, `mh_eval_run`: a tenant's policy versions, installed template, evaluation suites and their runs.
- `mh_enrich_job`, `mh_llm_cache`, `mh_recall`: the enrichment queue and cache, and the stored explanation of each recall.
- `mh_provider`, `mh_external_id`: configured context providers, and which record holds which outside fact (schema v13).
- `mh_usage`, `mh_usage_storage`, `mh_tenant_budget`, `mh_budget_period`, `mh_budget_reservation`: the usage meter and tenant budgets ([economics.md](economics.md), schema v15).

[schema.md](schema.md#postgres-mapping) lists every table.

### Memory types

The kind of a record selects its rules from the compiled policy (`policy.types.<kind>`, MEM-01):
the write gate the pipeline applies, its retention, how it is retrieved and who may read and
approve it. The pipeline and the recall path are the same code for every type; they read the
type's rules where behaviour differs:

| Where | What the type decides |
|---|---|
| caller layer (`caller.rs`) | how the write enters (commit, propose and admit, or propose and wait), whether it is scoped to the writing agent, and whose partition it lands in |
| gate stage (`intake.rs`) | whether the statement classifier runs, whether a reviewer is waited for, whether an inferred signal is held |
| resolve stage | whether the record is checked against stored ones (duplicates, corrections), always within its own scope |
| recall (`engine.rs`) | working memory of the recall's session comes first, from the session cache (`working.rs`); a keyed preference gives way to the one at a narrower scope (`preference.rs`) |
| retention | the kinds with `retention_days` are purged; working memory expires |

Promotion (`promote.rs`) is a write through the same pipeline whose metadata names its source
records; grants (`sharing.rs`) add the granting agents to the scope filter of a read. The whole
model is described in [memory-types.md](memory-types.md).

## Recall: one statement for all probes

0. **Query analysis** (`query.rs`, no LLM): time expressions are resolved against `reference_time` (or `as_of`, or now) into generous windows. If there are any, a second probe runs the same query restricted to them. All probes go to Postgres as one statement (their searches under `UNION ALL`), so a recall is exactly one round trip (PERF-02, checked from the trace by `recall_round_trip`).
1. **Filter:** tenant, subject, `status = committed` (and `candidate` with `include_candidates`), kinds and tags, denied labels, validity at `as_of` (or now), event time ≤ `as_of`, and for the window probe, event time inside a window.
2. **Keyword candidates:** BM25 (k1 = 1.2, b = 0.75) computed in SQL from the stored `tsvector`: term frequencies from lexeme positions, document frequencies from the matched rows.
3. **Vector candidates:** exact cosine distance with pgvector, the better of the round vector and the user-only vector.
4. **Fusion:** weighted reciprocal rank fusion (`k = 60`) inside each statement, then across probes (window probe: 0.15 for every in-window hit, +1.0 for its top 3). Only the top `k` fused ids are then fetched, each by primary key and still filtered on tenant and subject, so no step of the statement reads another subject's rows.
5. **Exact probe** (HYB-03): when the request has `exact`, or the query names a record identifier ("order A-1001"), structured records are matched exactly on their attributes (one more statement) and put first, marked `exact`.
6. **Engine side** (`pack.rs`, no model and no further statement): optional cross-encoder reranking of the top candidates blended with the fused rank; the final score, which combines relevance, recency, confidence and validity with the compiled policy's weights (HYB-05); near-duplicate removal by vector cosine and text shingles, with the freed places filled from a small reserve fetched in the same statement (ECON-03); the token budget as a hard cap on the hits and on the rendered block (PERF-06); and the block itself, as plain text, Markdown or XML (INT-04).

The query embedding and the SQL statement are the whole hot path. On a laptop, p50 recall is a few milliseconds plus query embedding. The recall's explanation record (`mh_recall`) is written off that path, after the response.

## Language packs

The rules that read text (the statement gate, query analysis, the injection screen) hold no
words of their own. Every word list and phrase pattern comes from a **language pack**
(`core/src/lang.rs`, [languages.md](languages.md)): one TOML file per language, built into the
binary for the 24 official EU languages, replaceable from `[language] packs_dir`. Packs are
validated and compiled to regular expressions once, at start. With several languages enabled,
the language of each write and question is detected from the packs' own function words (no
model), recorded on the record, and picks the markers, the time phrases and the Postgres
text-search configuration. The injection screen ignores the detection: it applies every enabled
pack's phrases, and the built-in English ones, to every write.

## Write path

Every write (`remember`, `revise`, `ingest`, and the facts enrichment extracts) goes through one
staged pipeline (G10, TR-IN-04), in this order:

```mermaid
flowchart LR
    subgraph request
        A[1 authorize<br/>Caller + Authorizer] --> R[2 redact<br/>text and structured attributes] --> D{exact<br/>duplicate?} -- no --> Q[(3 queue<br/>mh_intake)]
    end
    D -- yes --> X[existing id]
    Q -. "candidate" .-> C[answer]
    subgraph pipeline [pipeline: the request's own task, or a worker]
        G[4 gate<br/>injection check, statement classifier] --> RT[5 route<br/>narrative · fact · structured · relationship · code] --> E[6 embed] --> I[7 insert<br/>duplicates, corrections, confirmations;<br/>records, supersessions, audit: one transaction]
    end
    Q --> G
```

1. **Authorize** (the caller layer): a denial is audited and nothing is queued.
2. **Redact** (`PiiDetector`, rules today): the text and every string attribute of a structured
   form. The queue only ever holds redacted text; the `intake_candidates` check looks for PII
   canaries in it.
3. **Queue** (`IntakeQueue`; Postgres: the `mh_intake` table, ADR 0004): the redacted proposal is
   inserted, and the write is answered `candidate` once that commits (durable acknowledgement,
   TR-LT-05). A queue that can't take it refuses the write as retryable (`503 unavailable`).
   Workers claim proposals with `FOR UPDATE SKIP LOCKED`, one subject at a time and in the order
   they were queued, so a correction lands after what it corrects. A claim is a lease
   (`lease_secs`): a crashed worker's proposals are claimed again when it expires. Finished
   proposals drop their content at once and are pruned after `keep_done_secs`, so the pending
   index stays small.
4. **Gate**: the injection screen (matches are `quarantined`), then the statement classifier
   (`Classifier`: deterministic rules, or a small chat model behind the same interface) reads each
   statement as a fact, event, correction, plan, speculation, preference or instruction
   (QUAL-02). Plans and speculation are held as `candidate`, invisible to default recall (PR-7),
   with an expiry (`valid_to`, else `plan_ttl_days`). A proposal from an agent under review
   admission stays `candidate` for its reviewer. Conversation rounds are screened, not
   classified.
5. **Route** (HYB-01): structured records (a `structured` form, or JSON content with a
   `record_type`) also get a row in `mh_structured`; code is tagged `code`; the route is kept in
   `metadata.route`.
6. **Embed** through the content-addressed cache (rounds also get their user-only vector).
7. **Insert** (`Store::apply_intake`): against what is stored, a near-duplicate (cosine ≥ 0.97,
   same kind, not for structured records) is `rejected` with `metadata.duplicate_of`; an explicit
   revision supersedes its predecessor or is rejected if that is no longer current; a statement
   whose text has a correction marker supersedes the closest older record of its kind it
   corrects (cosine ≥ `marked_correction_threshold`, a shared content word, not newer than
   itself; below `correction_threshold` the two must also be about the same one: no relative or
   animal word on one side only, and a name that either statement leads with must be in the
   other) and any further older version halfway to `correction_threshold` or closer, each with
   its own audit event, and a statement that restates a record with a
   changed value supersedes the closest such record (cosine ≥ `correction_threshold`);
   enrichment facts only supersede enrichment facts, only at `correction_threshold`, and only the
   closest record (the marked-correction rule is for direct writes); a completed
   event commits the unexpired held plans in its scope it fulfils (`metadata.confirmed_by`;
   speculation and candidates waiting for a reviewer are never confirmed this way). Then one transaction locks
   the proposal, writes the records and structured rows, the supersessions and confirmations, the
   enrichment job of an ingested session, the proposal's completion and the audit events. The
   record ids are the proposal's idempotency key, so a proposal takes effect exactly once
   (TR-IN-03) even when two workers hold it; an erasure deletes queued proposals in the same
   transaction as the subject's records, waiting for an insert in progress, so no write
   acknowledged before the erasure began lands after it. A write that overlaps the erasure is
   ordered before it (erased) or after it (kept), depending on when it commits.

A proposal that keeps failing is retried with backoff and, after `max_attempts`, set aside as
`dead` with its records stored as `quarantined` (`intake_failed`) for a reviewer, so it never
blocks its subject (TR-IN-07). Each attempt runs under the tenant's policy in force at that
moment: a write queued under an older policy is redacted again with the current categories,
and one of a kind the policy no longer allows is rejected before any model sees it, without a
vector. Stages 4 to 7 run in the request's own task right after the
answer (a write is recallable in tens of milliseconds, PERF-04), or before it with `wait: true`;
the `JobRunner` workers (`[intake] workers`) pick up anything left. The `intake_restart`,
`intake_poison` and `intake_freshness` checks cover these paths.

`ingest` groups messages into rounds (a user message plus the replies to it, each stored whole;
the round's vector is made from the text up to `assistant_chars` into the first long reply), or
one record per message for multi-party chats, deduplicates them
by hash against the subject's stored rounds, and queues them as one proposal; each round gets
both vectors (`embedding_alt`, cache key in `alt_hash` so deletion purges it too).

**Recall degrades, never errs, on a failed dependency** (PERF-07): retrieval that fails or takes
longer than `recall_timeout_ms` (450 ms) answers, within 500 ms, an empty result with `degraded` set; a refused
caller still gets `403` and no data. Reranking, when on, has a deadline of its own
(`[rerank] timeout_ms`, 5 s); past it, or when the reranker fails, the recall returns the fused
results with `rerank_skipped` set. The default covers one recall at a time on a laptop CPU
(about 1.6 s); with four at once they queue for the one model, and most pass it
([benchmarks](benchmarks.md#latency): p95 5.9 s without a deadline).

## Enrichment: asynchronous LLM fact extraction (optional)

With `[enrich] enabled = true`, the insert stage of an ingested session also writes one row to
`mh_enrich_job`, in the same transaction; nothing on the write or read path waits for an LLM.
Turns that arrive one by one join the waiting row of their conversation, so one call reads about
2,000 tokens of it (`gather_tokens`).
Enrichment is a later stage of the write pipeline, run by the same `JobRunner`.

1. **Workers** (`[enrich] workers`, default 8, in `memhouse serve` and `memhouse bench`) claim
   jobs with `FOR UPDATE SKIP LOCKED` and a 5-minute lease, so several processes can share the
   queue and a crashed worker's job is picked up again. A subject's sessions are enriched one at
   a time, in order, so a fact that corrects an earlier one finds it stored. Failures back off (2^attempt seconds) and
   are marked `failed` after `max_attempts`.
2. **Extraction:** the session's committed rounds go to a small chat model (default
   `qwen/qwen3.7-flash` on OpenRouter, about $0.00008 per session; any OpenAI-compatible endpoint
   works, including a local Ollama). User text is sent in full and assistant replies are cut to
   `assistant_chars` (300). Sessions with less than `min_user_chars` of user text are skipped
   without a call. The model returns short, self-contained facts (events, facts, preferences,
   plans), each with the rounds it came from. A fact about an event says when in its text, as
   an absolute date worked out from the time its round was said ("on 14 July 2023", never
   "last Friday"), and returns that date; when the time cannot be worked out ("a while ago", "recently") it returns
   none. With each date the model copies the user's words that give it, and
   MemHouse works the date out from those words again, by rules (`core/src/dating.rs`): a date
   stands only when the rules arrive at it. It is as precise as the words ("last month" is a
   month, "last week" its seven days), and it is corrected where the words have one meaning and
   the model's date is another. Words that name no exact time ("a few weeks ago", "about a month
   ago", "last summer") give no date; they stand in the text where the model put one: 'The user
   got a dog ("a few weeks ago", said on 27 May 2023).' A date nobody stated is cut out of the
   text. A plan that quotes something past ("the game I saw last month") keeps that date in its
   text only. Dates in the text are read in the English forms the prompt asks for ("on 27 May 2023",
   "in the week of 22 May 2023"); when a refused date stands in another form or language, or the
   sentence needs it, the fact is not stored (its round still is).
   The words are looked for in the rounds the fact cites, and then in the others of the session;
   a round that a date was taken from becomes a source of the fact (`source_ids`), so erasing it
   erases the fact; so does the round whose time a round without one was read against. "Yesterday", said on two days, dates a fact only when one of them agrees with
   the model's date. A time only the assistant's reply names dates no event.
   A time from one date to another ("Jan 2015 - May 2017") is stored whole, not as its first
   day. "Around 3 May" and "before 3 May" date nothing, and stand in the text only as said.
   The session date is what a round without a time of its own is read against: in a session
   that began on 10 July, "yesterday" in a round of 15 July is 14 July. A line of the
   user's own that begins with `assistant:` is stored with a space before it, so that it is not
   taken for the reply. A reply under a speaker name other than `assistant` is not told from the user's words; such a round is
   shown no further than the part its vector is made from. The organisation's approved
   [terms](memory-types.md#taxonomic-memory) that the session names are listed by name, without
   their definitions, except those with a label or a scope.
3. **Cache:** answers are stored in `mh_llm_cache` under
   sha256(prompt version, model, endpoint, prompt), so a repeated session is never paid for twice.
4. **Same stages as every write:** each fact is redacted, deduplicated per session, then goes
   through the gate (injection screen; the classifier, with the extractor's own reading as a
   hint: extracted plans are held as candidates, corrections supersede the extracted fact they
   correct), routing, embedding and the insert stage, as a `semantic`, `preference` or `commitment` memory with
   `metadata.derived = true`, `source_ids` (the rounds it came from) and `observed_at` (when
   it was said: the time of the round it cites, the latest of them when it cites several or
   none). A resolved event date becomes the fact's `occurred_at` (what
   date-window recall filters on) and `metadata.event_date`. It is never later than the day it
   was said, in the day or in the time of day (noon of the day it names, or the time it was
   said if that is earlier): a later date is the model's mistake, and the fact is
   stored without it; in a session without any time there is nothing to
   judge a date against, and none is kept; a fact without a
   date is dated by when it was said and carries no `event_date` (the `event_dates` check). A
   plan keeps the day it is planned for as `planned_for`, and so does a fact about what is still
   to come ("deadlines in the next two weeks"). "I just finished it" names no time: the fact says
   "shortly before" the day it was said, and has no event date. Its `session_id` and `turn_ref` are
   the source rounds', so retrieval metrics and citations still point at the conversation.
   The rules resolve the same phrases without a model: a statement written directly gets
   `event_date` when exactly one relative phrase in it resolves ("last Friday", "three days
   ago", "last month"; `query::event_dates`, with the time phrases of its language pack), and
   the `context` block of a recall resolves the phrases of each excerpt as it renders it.
   In a round, for the extractor and in the `context` block, only the user's words are read for
   such phrases, never the assistant's reply: "I just got back" is not dated by a reply that
   says "three weeks ago".
5. **Recall** finds facts and rounds in the same hybrid search. Facts become searchable when
   their job finishes (p50 a few seconds); until then recall serves the raw rounds.

Deletion covers the derived path: forgetting a round deletes facts whose `source_ids` contain it,
their cached vectors, the jobs that read it and their cached extraction; erasing a subject
removes its jobs and cached extractions too. Two governance checks (`enrich_async_gate`,
`enrich_deletion`) verify this with a deterministic stub model. `max_cost_usd` stops LLM calls
once a process has spent that much; `GET /v1/enrich/status` shows the queue.

## Context providers

A [context provider](providers.md) is a connector to an outside system (HubSpot, Zendesk,
Salesforce, Shopify). It is one more *reader*, not one more write path:

- the provider (`ContextProvider` in `memhouse-core`, implementations in
  `memhouse-providers`) only pulls: changes after its cursor, through the `HttpClient` seam;
- the sync engine turns each change into the calls an agent would make (`remember`,
  `revise`, `forget`) on `Caller`, as the provider's own principal, so everything on the
  [write path](#write-path) above applies: authorization, redaction, the injection screen,
  the policy, the audit log;
- the external-id map (`mh_external_id`) remembers which record holds which fact of which
  outside object. It is what makes a changed value a revision (the new record supersedes the
  old) and a deletion outside an erasure of the right subject, and its tombstones keep a
  deleted object from being written again;
- scheduled syncs are a job of the same `JobRunner` as the pipeline's workers: a worker
  leases the provider that is due first, pulls a bounded number of pages and saves the
  cursor after each.

[Importers](importers.md) for Mem0 and Zep exports and chat logs use the same route once:
they map a file to `remember` and `ingest` calls and report what they could not map.

## Governance defaults

| Control | Default |
|---|---|
| Redaction | secrets/API keys, payment cards (Luhn-checked), SSNs, IBANs. Optional: email, phone, IP. |
| Injection screening | on; matches are stored as `quarantined` and never recalled. |
| Audit | every write, update, delete, subject erase and import; reads optional (`audit_reads`). |
| Retention | per memory type: working memory expires after its session, episodic memory is purged after `episodic_retention_days` (0 keeps it), other types are kept until superseded or deleted unless a policy sets `retention_days`; a policy may also set a rule for one type within one scope. Expired working memory is purged. Applied hourly by `memhouse serve` or on demand with `memhouse retention`, as a run that resumes after a restart; a purge cascades to derived facts, jobs and caches like a deletion, and skips what a legal hold keeps. |
| Auth | REST and HTTP MCP need a bearer key (generated by `up`/`init`). There is no unauthenticated mode. stdio MCP runs as the local user. |

## Not built yet (from the plan)

- Relationship-based authorizer and access-policy decision register (ACC, D-01..D-07)
- Sharded Scale profile and Temporal workflows

The adapter traits are where these attach.
