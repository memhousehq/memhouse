<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Memory types, scopes, promotion and sharing

A memory has a **type** (`kind`), and each type has its own write gate, retention, retrieval
method and access rules (MEM-01). A memory also has a **scope** inside its subject, and scopes
inherit from broad to narrow (MEM-04). Memories move between types by **promotion** (MEM-05),
and between agents by **grants** (INT-06). This page describes all four; the request and
response fields are in the [API reference](api.md), the settings in [policy.md](policy.md) and
[configuration.md](configuration.md).

## Contents

- [The types](#the-types)
- [Working memory and sessions](#working-memory-and-sessions)
- [Scopes and inheritance](#scopes-and-inheritance)
- [Preferences](#preferences)
- [Procedural memory](#procedural-memory): promotion by confirmation or repeated correction, task-matched retrieval
- [Promotion](#promotion)
- [Sharing across agents](#sharing-across-agents)
- [Partitions](#partitions)
- [What is checked](#what-is-checked)

## The types

| Type | Holds | Write gate | Retention | Retrieval | Access |
|---|---|---|---|---|---|
| `working` | the state and scratchpad of the current task | `none`: committed as written | until the session's last write plus `ttl_secs` (24 hours) | the session cache: first in the session's recalls | session-local; private to the writing agent |
| `episodic` | what was said and what happened, with its time | `source`: the writer and source are on the record | `retention_days` (governance's `episodic_retention_days`; 0 keeps it) | hybrid search with a probe for the time the question names | the subject |
| `semantic` | facts about users, entities and the organisation | `full`: the statement gate | until superseded or deleted | hybrid search plus exact lookup of structured records | the subject |
| `preference` | likes, dislikes and ways of working | `explicit`: a stated preference commits, an inferred signal waits for a repeat | until superseded or deleted | scope-ordered lookup | the subject |
| `procedural` | how something is done | `confirmation`: an agent's proposal waits for a reviewer, or for the same correction to be given again | until superseded or deleted | [task-matched](#task-matched-retrieval): hybrid search, returned only for a task it matches | the subject |
| `taxonomic` | the organisation's own terms and classifications | `approval`: only an administrator commits | until superseded or deleted | [by name](#taxonomic-memory): exact match of the term in the question; also hybrid search | the subject; approved by an admin |
| `commitment`, `document` | open items; reference text | `full` | until superseded or deleted | hybrid search | the subject |

The injection screen and redaction are not part of a type's gate: they apply to every write of
every type (security baseline).

A policy can hold `commitment` memory until it is fulfilled: every commitment is then a
candidate with a due date, committed only when the connector of the ticket it names confirms
it, and recalled as what it is (open, overdue or fulfilled). That is
[`types.commitment.hold_until_fulfilled`](policy.md#commitments-held-until-fulfilled), which
the support template sets. `document` memory in a subject the policy names as its
[org partition](policy.md#the-org-partition) (help-centre articles) is read in recalls of
other subjects too.

**Gates**, loosest first:

| Gate | What a write must pass |
|---|---|
| `none` | Nothing more: no statement classifier, no duplicate check, no review. A plan noted in a scratchpad is a note, not a claim. |
| `source` | The writing principal and a source label are on the record; a record without them is `rejected`. What was said is not judged. |
| `full` | The [statement gate](api.md#post-v1remember-propose-a-memory) (QUAL-02): plans and speculation are held as candidates, near-duplicates rejected, corrections supersede. |
| `explicit` | The statement gate, and only explicit statements commit. A write marked as an inferred signal (`"metadata": {"signal": true}`) is held as a candidate until the same signal has been seen `[intake] preference_signals` times (2), in the same scope and, for a keyed preference, under the same key; the repeat commits the held record (which then replaces the value its key had in that scope) and is not stored twice. The stricter gates hold signals the same way; where the write also waits for a reviewer, repeats are counted on the one held record and only the reviewer commits it. |
| `confirmation` | The statement gate, and a proposal from an agent without a commit grant waits for [`POST /v1/review`](api.md#post-v1review-commit-or-reject-a-candidate), also where `admission = "auto"`. A user's, an admin's or a trusted agent's own write is the confirmation. For procedural memory there is a second way in: [the same correction given repeatedly](#procedural-memory). |
| `approval` | The statement gate, and only the type's approver commits: everyone else's write is a candidate until the approver reviews it. |

A [policy](policy.md#per-type-sections) may give a type a stricter gate, a shorter retention or
tighter access rules, never looser ones. The gate in force when a write is processed decides:
a write still queued when a policy raises its type to `confirmation` or `approval` waits for a
reviewer, whatever it was allowed when it was queued. `GET /v1/policies` shows the rules in force under
`running.policy.types`.

## Taxonomic memory

The organisation's own terms: what "ARR", "red desk" or "enterprise account" mean here. Anyone
may propose a term; it is a candidate, and not in use, until an administrator approves it
(MEM-03). An approved term is used in two places, both by exact match of its name, without a
model:

- **In a question.** A recall whose question names a term returns its definition ahead of the
  ranked memories, with `"exact": true`: at most 3, and at most a quarter of `k` (one when `k`
  is below 8, none when it is 1). Terms of the recalled subject and of the policy's
  [org partition](policy.md#the-org-partition) count; the longest name comes first, and the
  subject's own before the organisation's. The reader's labels, scopes, grants, tags and `as_of`
  apply as to any memory. Terms are looked for as part of question analysis, so not with
  `"analyze": false`, and not when the request asks for attributes with `exact`.
- **In a session.** When facts are [extracted](architecture.md#enrichment-asynchronous-llm-fact-extraction-optional) from a conversation, the terms it
  names are given to the model with their definitions (at most 20, each up to 300 characters), so
  it keeps the term and understands it. A definition is the record's text, with the `meaning` of a
  structured record when the text does not give it. A fact can be read by everyone who may read the
  subject, so a term with a label or a scope is never given to the model. **Label a definition
  that not every reader of every subject may know.** A session that names no term is extracted
  with the prompt it always had.

**Deleting a term** deletes what extraction may have taken from its definition. A fact that does not
stand in the conversation word for word ("The user" it begins with and a resolved date it ends
with aside), or that has a word of a definition besides the term's name, is tied to every term the model was given: they are listed in its `source_ids`, with
the rounds, and in `term_ids`. This errs on the side of deletion, so a fact the model merely put in
other words goes too; the conversation stays, and so does a fact that quotes it and says nothing of
what the term means. The model's answer is not cached when it was given a
definition, and a term deleted while the model reads it makes the session be read again without
it. Erasing the whole subject that holds the organisation's terms does not reach facts of other
subjects: delete its terms one by one first. Revising a term leaves the facts as they are.

**What a term is called** is worked out when it is written, and kept in
`metadata.memhouse_term_names_v16` (the server's: what a caller puts there is replaced):

| Written as | Names |
|---|---|
| a structured record: `{"record_type": "term", "term": "Net revenue retention", "aliases": ["NRR"], "meaning": "..."}` | `term` and each of `aliases` |
| a definition: "Annual recurring revenue (ARR) means ...", "An enterprise account is ..." | what stands before "means", "is", "stands for" and the like in the record's [language](languages.md), without its article, and what it gives in parentheses |
| "Release days: Friday", "P1 = an outage", "Red desk - the escalation team" | what stands before the colon, or before an equals sign or a dash with spaces around it |

A text that defines nothing has no name, and is found by hybrid search only; so is a name of more
than eight words.

**A name matches as whole words**, whatever the capitals: "ARR" in "our arr", "ARR's" and
"ARR-based", not in "arrival". There is no stemming: "enterprise accounts" is not "enterprise
account", so give the plural as an alias where it matters. An abbreviation spelled like an
everyday word ("IT", "US") matches only in capitals.

A period, `?`, `!` or `;` between two words keeps them from being one name; the periods of "U.S."
or of an initial do not.

A term written before the version that added this has no names, whatever its metadata holds, also
when it is approved later: revise it once.

## Procedural memory

A procedure is how something is done: "use pnpm for every install in this repository". It is
promoted, that is committed and recalled, only on **explicit confirmation or repeated
correction** (MEM-02):

| How it arrives | What happens |
|---|---|
| Written by a user, an admin or an agent with a commit grant | committed: the writer's own write is the confirmation |
| Proposed by an agent | a candidate until a reviewer commits it ([`POST /v1/review`](api.md#post-v1review-commit-or-reject-a-candidate)); proposing it again changes nothing |
| Proposed by an agent **as a correction** | a candidate that counts how often the correction is given. At `[intake] procedural_corrections` (3) it is committed without a reviewer |

A correction is a procedural write with `"metadata": {"correction": true}`: the agent sets it
when the user corrects how it works ("no, use pnpm here"). A write the statement gate itself
reads as a correction (it carries a correction marker such as "correction:" or "no longer") is
counted too. A repeat is the same correction in the same scope, at or above
`[intake] confirm_threshold` similarity; it is counted on the one held record
(`metadata.signals`) and is not stored twice. A different correction is a different procedure
and counts for itself.

```bash
# The third time the user has had to say it:
curl -s $MH/v1/remember -H "authorization: Bearer $AGENT_KEY" -H 'content-type: application/json' -d '{
  "subject": "repo:shop", "kind": "procedural", "wait": true,
  "content": "Use pnpm for every install in this repository, never npm.",
  "metadata": {"correction": true}}'
# {"id":"01a2…","status":"committed","deduplicated":true,"note":"the same signal as 01a2…, now seen 3 times"}
# The id is the held record's: the first and second time it answered "status": "candidate".
```

What bounds it:

- **One occurrence never promotes.** `procedural_corrections = 1` is read as 2. `0` turns
  promotion by repetition off: then only a reviewer commits an agent's procedure.
- **Only under the `confirmation` gate.** A tenant whose policy raises procedural memory to
  `approval` gets no promotion by repetition: repeats are counted and only the approver commits.
  A policy can't lower the gate, and the threshold is server configuration, not policy.
- **The count is of proposals, and an agent makes them.** The server can't tell a correction a
  person gave from one an agent says it was given: an agent that repeats a correction three
  times promotes it. A deployment that does not accept that sets the key to `0`.
- **A plan or a guess is not a correction.** A write the statement gate reads as a plan or as
  speculation waits for its reviewer whatever mark it carries; repeating it commits nothing.
- **A correction that is also marked as an inferred signal** (`"signal": true`) is counted as
  a correction.
- **A repeat counts only on a held record with its own labels and scope.** A held correction
  (and a held preference signal, and a held plan an event would confirm) is matched by a
  write that carries exactly its labels, in exactly its scope. A caller that is denied a
  label writes none of it, so it can neither count on, commit, nor be told the id of a
  record held under that label: its repeat starts a record of its own.
- **Audited.** Each counted repeat writes `memory.signal`, and the promotion `memory.admit`,
  with `reason` (`repeated_correction: …`), `corrections` (the count) and `threshold` in the
  detail. The injection screen and redaction apply to every one of these writes.

### Task-matched retrieval

A procedure is returned by a recall only for a task it matches. Similarity alone never brings
one in: the vector retriever always has a nearest record, however unrelated, and a procedure
that turns up in every answer is noise. A committed procedural record that the hybrid search
found is kept when one of these holds, and left out otherwise:

1. **A file of the task**: the recall names `paths`, and the procedure has a code reference to
   one of them.
2. **A requested tag**: the recall filters by `tags` (the procedure then has one of them).
3. **Two words in common**: the query and the procedure (its text and tags) share two content
   words, or the query's only content word. A content word has four letters or more (or a
   digit) and is not a stop word of an enabled language; two words count as the same when
   they are equal or share their first five letters ("releases", "release").

The rule is deterministic and asks no model. A procedure that was left out is listed in the
recall's [explanation](api.md#get-v1recallsidexplanation-why-a-recall-returned-what-it-did)
with the reason `task`. The places such procedures took are filled from what is ranked below
them, a matching procedure included: one more search, four times the first one's limit and
sixteen further (in every retriever, whatever `ranking.candidates` is), so a match ranked
below that many others is still missed. `as_of` recalls
are not filtered this way. A policy that sets another
`retrieval` for procedural memory can't be written: the method is fixed per type.

The limit: a procedure worded quite differently from the question about it ("how do I ship
this?" against "tag the release after the changelog is updated") is not returned unless a path
or a tag connects them. [File-touched recall](coding.md) passes the files of the task, which
is how a coding agent gets the procedures of the code it is working on.

## Working memory and sessions

A session is named by the caller: `scope.session` on a write and on a recall.

```bash
# Note something for the task at hand
curl -s $MH/v1/remember -H "authorization: Bearer $KEY" -H 'content-type: application/json' -d '{
  "subject": "customer:acme", "kind": "working", "scope": {"session": "ticket-4411"},
  "content": "Waiting for the seat count before I can draft the renewal quote"}'
# {"id":"01a1d0c2-…","status":"committed","deduplicated":false}

# Recall inside the session: its working memory comes first
curl -s $MH/v1/recall -H "authorization: Bearer $KEY" -H 'content-type: application/json' -d '{
  "subject": "customer:acme", "scope": {"session": "ticket-4411"}, "query": "renewal quote"}'
# {"hits":[{"memory":{"kind":"working",…},"working":true,…},{"memory":{"kind":"semantic",…},…}],…}
```

- **Write.** Working memory in a session answers with the gate's decision (it always waits, so
  the session reads its own note back at once). No classifier holds it and no reviewer is asked;
  the injection screen still quarantines.
- **Lifetime.** A note lives until the session's last working-memory write plus the type's
  `ttl_secs`: every write in the session moves the session's notes to the new expiry. A note
  written with its own `expires_at` keeps it, and a revised note keeps following its session.
  Past its expiry a note is never recalled or promoted; the retention pass marks it
  `expired` and purges it, with its cached vectors (since G22; a record promoted from it
  stays, under its own type's retention).
- **Recall in the session.** The session's notes come first, newest first, marked
  `"working": true`; they are not ranked against the query. A recall of mixed types keeps at
  least half of its `k` places for ranked memories. A recall of `"kinds": ["working"]` is
  answered from the session cache alone: no query embedding, no database statement (one
  statement when it asks for more notes than the cache keeps per session).
- **Session-local.** A recall returns a session's working memory only when it names that
  session. The list operations take no session, so they never return a session's working memory
  to a caller that isn't an admin; use a recall with `"kinds": ["working"]`. A note is still
  read by its id. (Records of other types scoped to a session are also returned to a request
  that names no session, as in API 1.4; see [scopes](#scopes-and-inheritance).)
- **Private to its agent.** An agent's working memory is scoped to that agent
  (`scope.agent`); another agent in the same session reads it only with a
  [grant](#sharing-across-agents).
- **Outside a session.** Working memory written without `scope.session` is found by hybrid
  search until it expires, as before.

### The session cache

Each server process keeps the working memory of the sessions it serves (PERF-05): up to
`working_cache_items` notes per session and `working_cache_sessions` sessions, the least
recently used session evicted first. The cache holds nothing the database doesn't. It is loaded
on a session's first recall (while the query is being embedded, so a miss adds no latency),
updated by the writes that go through the process, dropped by a deletion, revision, relabel or
retention pass, and read again after `working_cache_secs` (5), so a change made through another
process shows within that time. Something read from the database before a deletion or relabel
is never put into the cache after it. Access rules are applied to what the cache returns on
every read. `working_cache_secs = 0` turns it off. The metric `memhouse_working_cache_total` counts
hits and misses.

## Scopes and inheritance

A record's `scope` names where it applies inside its subject: any of `org`, `team`, `agent`,
`user` and `session`. A record with no scope applies to the whole subject (the tenant level).
The levels, broadest first:

```mermaid
flowchart LR
    T[tenant] --> O[org] --> TM[team] --> A[agent] --> U[user] --> S[session]
```

**Inheritance is one rule**, applied to every read: a reader sees a record when, at every
level, the record either names nothing or names the reader's own value. So a session sees its
own records and those of its user, agent, team, org and tenant. Nothing flows the other way: a
teammate does not see another user's records, another team does not see the team's, and one
session does not see another's.

One exception is kept for API v1. A recall or list that names **no** session still returns
records scoped to a session, as it did in 1.4, unless they are working memory. Strict
inheritance at the session level (no session, no session records) would change what a 1.x
client gets, so it waits for the next major API version ([roadmap](roadmap.md), G37). A
session's own preference never overrides anything outside that session.

The reader's own scope is not taken from the request. The server sets the org and team from the
principal, the agent from the authenticated agent, and the user from the verified user
(`GET /v1/whoami` shows it as `scope`); a caller without one of them sees only records that
don't set it. Only the session comes from the request. An admin reads every scope. A write may
name a scope the caller is in, never another one (`403`).

The same words written in two scopes are two records: a write is deduplicated against, and
supersedes, only records of exactly its own scope.

## Preferences

A preference has a **key** when it is written with the structured form
`{"record_type": "preference", "attrs": {"key": "...", ...}}`:

```bash
curl -s $MH/v1/remember -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' -d '{
  "subject": "workspace:acme", "kind": "preference", "scope": {"org": "acme"},
  "content": "Reply in English",
  "structured": {"record_type": "preference", "attrs": {"key": "reply_language", "value": "en"}}}'
```

- In one scope a key has one value: writing the key again in the same scope supersedes the old
  value (the old version is kept, as for any revision).
- Across scopes the value at the **narrowest level the reader is in** wins: session, then user,
  agent, team, org, tenant. A user's preference overrides the team's, which overrides the
  organisation's.

`GET /v1/subjects/{subject}/preferences` returns the preferences that apply to the caller: per
key the winning record with its `level` and the ids it `overrides`, and preferences without a
key as they are. `?key=` asks for one key, `?session=` adds a session's own preferences.

```json
[{"key":"reply_language","level":"user","memory":{"id":"01a1d0c9-…","content":"Reply in Portuguese",…},
  "overrides":["01a1d0c7-…","01a1d0c5-…"]}]
```

Recall applies the same order: when a hit is a keyed preference that a narrower scope overrides,
the one that applies takes its place, and the [explanation](api.md#get-v1recallsidexplanation-why-a-recall-returned-what-it-did)
lists the other as `overridden`.

## Promotion

`POST /v1/promote` turns memories into a memory of another type: a note in working memory into a
fact, a run of events into a procedure.

```bash
curl -s $MH/v1/promote -H "authorization: Bearer $KEY" -H 'content-type: application/json' -d '{
  "sources": ["01a1d0c2-…"], "kind": "semantic", "reason": "confirmed by the customer", "wait": true}'
# {"id":"01a1d0d4-…","status":"committed","deduplicated":false,"statement":"fact","route":"fact"}
```

| Field | Notes |
|---|---|
| `sources` | 1 to 50 committed, unexpired records of one subject, which the caller can see |
| `kind` | required. `semantic`, `preference`, `procedural` or `taxonomic`; `episodic` for working memory. Promotion moves towards durable memory: never into `working`, never to the same kind (that is `revise`) |
| `content` | the promoted memory's text; required for several sources, for one it defaults to the source's text. A single source's structured form carries over only with its own text: give `structured` with new text |
| `scope` | defaults to the sources' common scope without its session: the promoted memory leaves the session but keeps the sources' other levels. A note an agent wrote stays scoped to that agent (and its user), so another agent reads it only with a grant; name a broader `scope` to share it |
| `reason`, `tags`, `labels`, `structured`, `valid_to`, `request_key`, `wait` | as for `remember`; `labels` are added to the sources' own |

The promoted record is a new record. It goes through the write pipeline, so **the target type's
gate applies**: an agent's promotion to procedural memory waits for confirmation like any other
procedural proposal. It keeps the ids and kinds of its sources in `metadata.promoted_from` and
`metadata.promoted_from_kinds`, the union of their labels, and the earliest of their event
times. The sources stay as they are. The insert and a `memory.promote` audit event (sources,
kinds, target type, scope, reason) are written in one transaction. A plain `remember` can't
claim a `promoted_from`: the key is removed. A promotion whose text and scope equal an
existing promoted record's creates no second record: its sources, kinds and labels are added to
that record, with the `memory.promote` event, in one transaction (the answer has
`deduplicated: true`). If the identical record was written independently, it is left as it is.

Deleting a source with `forget` deletes what was promoted from it, and what was promoted from
that in turn, as it deletes extracted facts; a promotion still in the intake queue when its source is forgotten is not written.
Retention is different, and deliberately so: when a source ages out under its type's retention,
the promoted record stays, under its own type's retention. That is what promotion is for (a
fact outlives the conversation it came from), and the record's `promoted_from` then names a
source that is gone. A type kept in its author's partition (below) can't be the target of a
promotion from another subject: write it with `remember`.

The CLI equivalent is `memhouse promote <id>… --kind semantic [--content …]`.

## Sharing across agents

A record scoped to an agent (`scope.agent`) is read by that agent only. An agent's working
memory always is; a policy can make any type private to its agent
(`[types.semantic.access] agent_private = true`), and a write can set `scope.agent` itself.
Everything else in a subject is shared by the agents that may use the subject.

A **grant** makes one agent's agent-scoped memory readable to another:

```bash
curl -s $MH/v1/grants -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' -d '{
  "grantor": "agent:research", "grantee": "agent:support-bot", "subjects": "customer:*", "kinds": ["semantic"]}'
# {"id":"01a1d0e1-…","grantor":"agent:research","grantee":"agent:support-bot","subjects":"customer:*","kinds":["semantic"],…}
```

| Operation | Returns |
|---|---|
| `POST /v1/grants` `{grantor, grantee, subjects?, kinds?, expires_at?}` | the grant; `subjects` is an exact subject, a prefix ending in `*`, or `*` (default); `kinds` empty means all |
| `GET /v1/grants` | every grant, newest first, revoked and expired ones included |
| `DELETE /v1/grants/{id}` | `{"revoked": id}` |

All three need `grant:manage`, a permission of admins. A grant gives **read access only**
(recall, get, list, preferences): the grantee can't revise, forget or promote the grantor's
records. It ends at `expires_at` or when revoked. Grants and revocations apply at once in the
process that made them and within 2 seconds in others, and are audited (`grant.create`,
`grant.revoke`). The CLI equivalent is `memhouse grant add|list|revoke`.

## Partitions

A subject is a partition: a note about a patient is stored in the patient's subject, with the
writer and the acting user in its provenance (`provenance.agent`, `provenance.user`), whoever
wrote it and through whichever agent (ACC-10).

Some memories are about their author, not about the subject at hand: a clinician's own
preferences and procedures. A policy can keep a type in its author's partition:

```toml
[types.preference.access]
partition = "author"
[types.procedural.access]
partition = "author"
```

A write of such a type made for a verified user is then stored in that user's own subject (the
user's id, for example `user:dr-lee`), whatever subject the request named. The user needs no
subject pattern for the write, nor to read, revise or forget by its id a record they wrote
there; searching or listing that subject follows the usual subject rules. A revision or a
promotion stays in its record's subject, so neither can turn a record of another subject into a
type kept in its author's partition (`400`): write it with `remember`.

## What is checked

The governance suite (`memhouse bench run --suite governance`) proves these properties on every
change:

| Check | What it proves |
|---|---|
| `memory_types` | the type-specific scenario suite: each type's gate, retention, retrieval and access rule, and that a policy can only tighten them (MEM-01) |
| `working_session` | cached recall p95 of 20 ms or less, working memory first, no extra latency in a session, read-your-writes, deletions and expiry honoured (PERF-05) |
| `scope_inheritance` | 20 preferences set at three levels in every order resolve user over team over org for every reader; readers inherit broader scopes only (MEM-04) |
| `promotion` | 100 promotions, each linked to its sources and audited; the target gate still applies (MEM-05) |
| `agent_grants` | agent A writes, agent B recalls with and without a grant, by kind, by subject, after revocation and expiry (INT-06) |
| `partitions` | 1,000 mixed writes land in the right partition with the right author, directly and through an agent (ACC-10) |
