<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Policies

A **behaviour policy** says how MemHouse treats one tenant's memory: which kinds may be written,
how the write gate admits them, how long they are kept, what is redacted, which labels are never
read, and how recall ranks. It is a structured spec in TOML or JSON. The engine runs a policy only
after a named person has approved it, can always say which version admitted a record, and can roll
back to an earlier version without a restart (requirements POL-01, POL-03, POL-04, POL-08,
GOV-03).

## Contents

- [Precedence: a policy can only tighten governance](#precedence-a-policy-can-only-tighten-governance)
- [The spec](#the-spec)
- [Lifecycle](#lifecycle)
- [Versions and provenance](#versions-and-provenance)
- [REST API](#rest-api)
- [When governance changes](#when-governance-changes)
- [Limits of v1](#limits-of-v1)

## Precedence: a policy can only tighten governance

Settings come in layers. A lower layer may make the rules stricter, never looser (PR-1):

| Layer | Where it is set | Example |
|---|---|---|
| Security baseline | built in | `secret` is always redacted; the injection screen is always on |
| Tenant governance | `[governance]` and `[access]` in `config.toml` | redact `card` and `email`; purge episodic memory after 90 days; proposals wait for review |
| Behaviour policy | an approved spec | allow only `semantic` and `preference`; also deny the label `legal`; favour recent memories |

The compiler starts from governance and applies the spec on top of it. A setting that would loosen
governance fails compilation, and the message names the governance rule it would break. The
compiler reports every problem at once:

```text
$ memhouse policy validate loose.toml
Error: the policy does not compile (3 problems):
  - retention.episodic_days: 0 keeps episodic memory forever, but governance purges it after 90 days ([governance] episodic_retention_days); a behaviour policy may only make governance stricter (PR-1)
  - redaction.categories: drops "email", which governance redacts ([governance] redact); a behaviour policy may add categories, never remove them (PR-1)
  - write_gate.quarantine_injection: the injection screen is part of the security baseline and can't be turned off (TR-CORE-05)
```

A refused proposal or activation is audited as `policy.reject` and nothing is stored.

## The spec

Every section and field is optional. A field the spec leaves out keeps its value from the
configuration, so an empty spec compiles to exactly the configured behaviour.

```toml
format = 1
name = "support-desk"
description = "Support agents: no documents, recent tickets first"

[scope]
tenant = "default"            # the tenant the policy governs

[memory_types]
allowed = ["semantic", "preference", "episodic", "commitment", "working"]

[write_gate]
admission = "review"          # agents' proposals wait for a reviewer
dedup_threshold = 0.95
max_content_chars = 8000

[retention]
episodic_days = 180
working_ttl_secs = 3600

[redaction]
categories = ["secret", "card", "ssn", "iban", "email", "phone"]

[recall]
denied_labels = ["legal"]
audit_reads = true

[ranking]
recency_weight = 0.3
recency_half_life_days = 30
keyword_weight = 1.0
vector_weight = 1.2

[types.semantic]
gate = "confirmation"         # every agent's fact waits for a reviewer
retention_days = 730

[types.semantic.access]
agent_private = true          # an agent's facts are its own until granted

[types.preference.access]
partition = "author"          # a user's own preferences are stored with the user
```

| Field | Values | Governance limit |
|---|---|---|
| `format` | `1` | |
| `name` | 1–64 letters, digits, `.`, `_`, `-` | |
| `scope.tenant` | the tenant the spec is proposed for | must match |
| `memory_types.allowed` | kinds that may be written; other kinds are refused | — (allowing fewer is always stricter) |
| `write_gate.admission` | `auto`, `review` | `auto` is refused where `[access] admission = "review"` |
| `write_gate.dedup_threshold` | above 0.5, at most 1 | |
| `write_gate.max_content_chars` | at least 1 | at most `[governance] max_content_chars` |
| `write_gate.quarantine_injection` | `true` | can't be `false` (security baseline) |
| `write_gate.corrections` | `true` (default), `false` | with `false` a correction or a changed value no longer supersedes what it updates: both versions stay current. For tenants that keep every statement as made; the [regression gate](evaluation.md#the-regression-gate) measures what it costs and refuses it for a tenant whose suites it degrades |
| `language.enabled` | some of the server's enabled languages (`[language] enabled`) | may only narrow the server's list: a language the server has not enabled is refused. The tenant's writes and questions are detected among these; the injection screen is not narrowed ([languages.md](languages.md#the-injection-screen-is-never-narrowed)) |
| `retention.episodic_days` | days, 0 = keep | where governance purges: 1 to its days |
| `retention.working_ttl_secs` | 1 second to 30 days | |
| `retention.scopes` | rules for one type within one scope, [below](#retention-per-type-and-scope) | `episodic`: within governance's limit; not for `working` |
| `write_gate.untrusted_sources` | source patterns (`*` matches any run of characters) whose writes wait for a reviewer | must include every `[governance] untrusted_sources` pattern |
| `redaction.actions` | per category: `mask`, `redact`, `reject` | at least as strict as governance's action for the category (`mask` < `redact` < `reject`); `mask` only for `card`, `ssn`, `iban`, `phone`. A category given an action is on, with that action (masked, redacted or rejected), even if `redaction.categories` does not list it |
| `types.<kind>.*` | per-type rules, [below](#per-type-sections) | a type's rules may be tightened, never loosened |
| `redaction.categories` | `secret`, `card`, `ssn`, `iban`, `email`, `phone`, `ip` | must include `secret` and every governance category |
| `recall.denied_labels` | labels never read, and refused on writes through the API | must include every `[governance] denied_labels` label |
| `recall.audit_reads` | `true`, `false` | can't be `false` where governance audits reads |
| `recall.org_subjects` | at most 4 subjects, named exactly (no `*`): [the org partition](#the-org-partition), searched by a recall of any other subject for a caller who may recall them | in the tenant's policy only; who may read a subject stays the authorizer's decision |
| `ranking.*` | `default_k` (1–200), `candidates` (1–1000), `rrf_k` (above 0), `keyword_weight`, `vector_weight`, `recency_weight`, `relevance_weight`, `confidence_weight`, `validity_weight`, `window_weight`, `window_top_weight`, `subquery_weight` (0–100), `recency_half_life_days` (above 0), `window_top`, `list_extra` (0–100), `query_analysis`, `dedup`, `dedup_cosine`, `dedup_overlap` (above 0, at most 1) | `keyword_weight` and `vector_weight` can't both be 0 |

The meaning of each ranking weight is in the [configuration reference](configuration.md); how
relevance, recency, confidence and validity combine into the score, and how `dedup` packs a
recall, is in the [API reference](api.md#ranking-four-features-weights-from-the-policy). Unknown
sections and fields are errors, so a typo is never silently ignored.

### Per-type sections

Each memory type has its own gate, retention, retrieval method and access rules
([memory-types.md](memory-types.md#the-types)). A section `[types.<kind>]`, for `working`,
`episodic`, `semantic`, `preference`, `procedural`, `commitment`, `document` or `taxonomic`,
tightens the rules of that type:

| Field | Values | Limit |
|---|---|---|
| `types.<kind>.gate` | `none`, `source`, `full`, `explicit`, `confirmation`, `approval` | at least as strict as the type's own gate (`none` < `source` < `full` = `explicit` < `confirmation` < `approval`) |
| `types.<kind>.retention_days` | days after which records of the type are purged, 0 = keep | `episodic`: within governance's limit, and the same value as `retention.episodic_days` if both are given; not for `working` |
| `types.working.ttl_secs` | 1 second to 30 days | the same value as `retention.working_ttl_secs` if both are given |
| `types.<kind>.access.agent_private` | `true`: an agent's writes of the type are scoped to that agent and read by others only with a [grant](memory-types.md#sharing-across-agents) | can't be `false` for `working` |
| `types.<kind>.access.partition` | `subject` (default), `author`: stored in the partition of the verified user the write is made for ([partitions](memory-types.md#partitions)) | |
| `types.<kind>.access.approver` | `reviewer` (any principal with `memory:review`), `admin` | can't be `reviewer` for `taxonomic` |
| `types.commitment.hold_until_fulfilled` | `true`: every commitment is stored as a candidate with a due date and committed only when its connector confirms it ([below](#commitments-held-until-fulfilled)) | `commitment` only; in the tenant's policy only |
| `types.commitment.default_due_days` | 1 to 3650 (14 when left out): days after which a commitment written without a due date is due | only with `hold_until_fulfilled = true` |
| `types.commitment.manual_fulfilment` | `true`: a reviewer's approval fulfils an open commitment. `false` (default): only a connector does | only with `hold_until_fulfilled = true` |

The retrieval method of a type is fixed by the engine and shown in the compiled policy
(`types.<kind>.retrieval`); a spec can't set it.

The defaults, as `memhouse policy show` prints them:

| Type | `gate` | Retention | `retrieval` | `agent_private` | `approver` |
|---|---|---|---|---|---|
| `working` | `none` | `ttl_secs` = `[memory] working_ttl_secs` | `session_cache` | true | reviewer |
| `episodic` | `source` | `retention_days` = `[governance] episodic_retention_days` | `hybrid_time` | false | reviewer |
| `semantic` | `full` | kept | `hybrid_exact` | false | reviewer |
| `preference` | `explicit` | kept | `scope_ordered` | false | reviewer |
| `procedural` | `confirmation` | kept | `task_matched` | false | reviewer |
| `taxonomic` | `approval` | kept | `exact` | false | admin |
| `commitment`, `document` | `full` | kept | `hybrid` | false | reviewer |

### Retention per type and scope

Retention is set per memory type (`types.<kind>.retention_days`), and within a type per scope
(GOV-06):

```toml
[types.semantic]
retention_days = 730                 # facts: two years

[[retention.scopes]]                 # the legal team's conversations: a week
level = "team"
value = "legal"
kind = "episodic"
days = 7

[[retention.scopes]]                 # one user's facts: kept, whatever the type's rule says
level = "user"
value = "user:vip"
kind = "semantic"
days = 0
```

| Field | Values |
|---|---|
| `level` | `subject`, `org`, `team`, `agent`, `user`, `session`: the subject, or a level of the record's [scope](memory-types.md#scopes-and-inheritance) |
| `value` | the subject, org, team, agent, user or session the rule is for |
| `kind` | the memory type; not `working`, which expires by its TTL |
| `days` | days after which the scope's records of the type are purged; 0 keeps them |

- Where two rules match one record, the more specific level wins: `session`, then `user`,
  `agent`, `team`, `org`, `subject`. Any scope rule wins over the type's own rule, in both
  directions: a scope may keep its records shorter or longer than the type does.
- For `episodic`, every rule stays within `[governance] episodic_retention_days` where that is
  set: at most its days, and never 0.
- A record under a [legal hold](governance.md#legal-hold) is kept whatever the rules say.
- Retention is by write time (`created_at`). Each rule that purged something writes a
  `retention.purge` audit event naming the rule.

### Commitments held until fulfilled

A commitment is a promise made to the subject ("we will refund the March invoice by Friday").
By default it is a memory like any other: committed when it passes the gate. With

```toml
[types.commitment]
hold_until_fulfilled = true
default_due_days = 14        # for a commitment written without a due date
manual_fulfilment = false    # a reviewer cannot fulfil; the default
```

a commitment is not a fact until something outside confirms it (TPL-02, TR-TPL-05). This is
what the [support template](templates.md#the-support-template-version-2) sets.

**What a write becomes.** Every `commitment`, whoever writes it (an operator, an agent that
commits its writes, an agent that proposes, a fact extracted from a conversation) and whatever
the statement gate reads it as, is stored with the status `candidate`. Injection quarantine
and rejection apply first, as for every write. The record carries, in `metadata.commitment`:

| Key | Set by | What |
|---|---|---|
| `held` | the server | `true`: the mark of a commitment governed here |
| `due_at` | the writer, or the server | the due date, UTC (`2027-01-15T17:00:00Z`). From the write's `metadata.commitment.due_at`, else a `due_at` attribute of its `structured` form, else its `valid_to`, else the write time plus `default_due_days` |
| `ref` | the writer | the outside object that settles it: `{ "provider": "zendesk", "object": "ticket", "id": "3301" }`, or the same as the text `zendesk:ticket:3301`. `provider` is the name of one of the tenant's [context providers](providers.md) |
| `fulfilled_at`, `fulfilled_by` | the server | when it was confirmed, and by which object (or `{ "reviewer": … }` under `manual_fulfilment`) |
| `expired_at`, `expired_reason`, `cancelled_by` | the server | when it expired and why: `due`, or what a connector reported (`object_deleted`) |
| `reopened_at` | the server | the object that fulfilled it was opened again afterwards |

A writer may state `due_at` and `ref` and nothing else: every other key of
`metadata.commitment` is dropped from a write, with or without the hold, so no write can say of
itself that it was fulfilled. A `due_at` or `ref` that cannot be read is a `400`. The same
words with another `ref` or `due_at` are another commitment, not a repeat; a write that is
retried gives the same ones. A held commitment is not written as a revision (`supersedes`, `POST /v1/revise` to the kind
`commitment`): it would commit by superseding. Write it anew; one that was a mistake is
rejected by a reviewer.

The due date is not kept in `valid_to` or `expires_at`. Recall leaves out a record past either,
so an overdue promise would vanish from recall when it matters and a fulfilled one at its due
date; and the retention pass moves everything past `expires_at` to `expired` in one statement,
without a reason or an event per record. A `valid_to` given with the write is read as the due
date and cleared. The stores compare `due_at` as text inside the statement (it has one fixed
form), without an index of its own: the scan is bounded by the tenant's commitments
(`mh_memory_created_idx`, and `mh_memory_subject_idx` within a subject).

**What ends that state.** Each is one store transaction that changes the record and writes its
audit event together, and re-reads the record first: a change planned on a record that was
settled, expired or rejected in between is not made.

| Event | Result | Audit event |
|---|---|---|
| A [connector reports](providers.md#settling-commitments) that the object in `ref` reached a state that fulfils (a ticket solved) | `committed`, with `fulfilled_at` and `fulfilled_by`; one that waits for a reviewer keeps waiting (below) | `commitment.fulfil`, by the provider's principal |
| A connector reports the object deleted | `expired`, `expired_reason: "object_deleted"` | `commitment.expire`, by the provider's principal |
| The due date passes without a confirmation | `expired`, `expired_reason: "due"`, by the [retention pass](governance.md#retention) (`memhouse retention`, hourly in `memhouse serve`), at most 500 a pass, soonest due first | `commitment.expire`, by `system` |
| A reviewer rejects it (`POST /v1/review`, `reject`) | `rejected` | `memory.reject` |
| A reviewer approves it (`commit`) | refused with `409`: "it is fulfilled when the connector of its ticket confirms it". With `manual_fulfilment = true`: `committed`, `fulfilled_by: { "reviewer": … }` | `commitment.refuse`, or `commitment.fulfil` by the reviewer |
| A reviewer approves it with another wording (`content`) | the new wording replaces the record and is an open commitment with the same due date and `ref`, also when the policy no longer holds new ones. It is the same promise: it keeps the time it was made (`promised_at`; when the wording is already another open promise's, the earlier of the two times), and a connector's confirmation that waited for the reviewer, in the transaction that retires the old wording. A text that is already another record's is taken only when that one is the same promise: the same `ref`, the same due date, and both made since the provider of that name was added, so that they are known to mean one account (`409` otherwise). The same words with another `ref` or due date are no obstacle: they are another promise. A wording whose review was cut off stays an open commitment that no connector settles, and no recall lists, until a reviewer approves or rejects it | `memory.rephrase`, and `commitment.reword` on the new wording |

A commitment that would also have waited for a reviewer without the hold (a write from an
[untrusted source](governance.md), an agent's proposal under `admission = "review"`) still
does: it is not recalled until a reviewer approves it, and that approval accepts it as an open
promise (`commitment.accept`; the answer's `status` stays `candidate`), it does not fulfil it.
A connector does not take the reviewer's place either: it says that the thing was done, not
that the promise was the organisation's to make. When it confirms a commitment that still waits,
the confirmation is kept on the record (`confirmed_at`, `confirmed_by`; `commitment.confirm`),
and the reviewer's approval then fulfils it with that confirmation. If the object is opened
again first, the confirmation is dropped (`commitment.unconfirm`). One that nobody accepted by
its due date expires with `unaccepted: true` and is not recalled as overdue.

A `ref` names the provider by its name in the tenant. A provider settles only commitments
recorded since it was added: a name can be given to another account after its provider was
removed, and ticket 12 there is another ticket 12. Add the connector before promises are
recorded about its tickets. Telephone redaction does not touch a `ref`, whose ticket number can
have the digits of one; the other categories still apply to it.

A commitment whose object is opened again after it was fulfilled (a solved ticket reopened)
**stays fulfilled** and gets `reopened_at` (`commitment.reopen`). The record says what was
confirmed and when; the lifecycle has no way back from `committed` to `candidate`; and what
is promised after a reopening is a new commitment. A confirmation that arrives after a
commitment expired does not revive it either: `expired` is final.

A commitment **without a `ref`** names nothing a connector could confirm. It is settled by a
connector only if it was written in the subject of an object that itself settles (an object
type with a subject of its own); a commitment in a requester's subject is not linked to "the
requester's ticket", because a requester can have several, and confirming the wrong promise is
what the hold exists to prevent. Such a commitment stays open until its due date and then
expires as overdue. Name the ticket.

**Recall.** A recall of a subject lists the subject's open commitments, and those that expired
with the reason `due` in the last 30 days, **first**, soonest due first (open before overdue),
not ranked against the query: at most 5, and at most half of `k` (one when `k` is 1). Each hit
carries
`commitment`:

| `commitment` | `memory.status` | In a rendered block |
|---|---|---|
| `open` | `candidate` | `open commitment, due 2027-01-15, not yet fulfilled` |
| `expired` | `expired` | `overdue commitment, was due 2027-01-15, never confirmed as fulfilled` |
| `fulfilled` | `committed` | `fulfilled commitment, confirmed 2027-01-12` (and `what confirmed it was opened again …` after a reopening) |

A fulfilled commitment is found by the search like any committed memory and marked the same
way. A cancelled one is not recalled. An open commitment that waits for a reviewer is left out
unless the recall asks with `include_candidates`, and one about a file that has changed unless it
asks with `include_stale`. An open or overdue commitment is never dropped as a duplicate of a
record with the same words. The list is read in a statement of its own (another one only when
the first hundred do not hold enough the reader may see) and is left out of a recall of other `kinds`, of a session's working memory alone, and of the
past (`as_of`). `GET /v1/memories` lists every one with its status.

Turning the hold on changes nothing stored: commitments committed before stay committed and
carry no `commitment` mark. Turning it off (a template rollback) leaves what is held as it is:
a held commitment carries its own mark and due date, is still settled by its connector, and
still expires when due; it is no longer listed first in a recall.

**Several processes on one database.** Upgrade every `memhouse` process to 1.16 of the API or
later before a policy with these settings is activated (the support template 2 is one). An older
process does not know them: it logs that it cannot read the policy, runs on the defaults of its
configuration, and so holds no commitment and applies none of the policy's other settings. Going
back to an older build after commitments were held is not supported: its review commits a held
one like any candidate, and it expires none.

### The org partition

A subject is a partition, and a recall never crosses subjects. Some knowledge is nobody's
memory in particular: a help-centre article is the organisation's. `recall.org_subjects` names
the subjects that hold such knowledge (TPL-02):

```toml
[recall]
org_subjects = ["zendesk:help_center:articles"]
```

- A recall of any other subject also searches each of them, in the same statement, with the
  same query, kinds, tags and validity, and only committed records.
- **Who may read it is the authorizer's decision, per subject.** A caller gets a subject's
  hits only if it may recall that subject itself (its principal's `subjects`), and only what
  that decision lets it read there: its denied labels, kinds and scope, and the
  [grants](memory-types.md#sharing-across-agents) it was given for that subject. A decision or
  a grant about the customer gives nothing here. A caller that may not is not refused: it gets its own subject's
  memory and nothing of the org partition, and nothing is audited as denied.
- Within each of them the rules of a recall of that subject apply: a procedure comes only for a
  task it matches, and a [keyed preference](memory-types.md) as it is set at the narrowest
  scope the caller is in.
- The org partition's best hits take the **last places** of the answer: a quarter of `k`, and
  at least one, never the only place (`k = 1` returns the subject's own hit). Each is marked
  `org: true` on the hit (`organisation knowledge` in a rendered block), and its
  `memory.subject` names where it is kept. The subject's own memory is what was asked for;
  the organisation's is added to it, not ranked against it.
- Anything can be written there by a principal that may use the subject: the
  [Zendesk connector](providers.md#zendesk) keeps help-centre articles in
  `<prefix>help_center:articles`, and an operator can `remember` into the same subject.

The subjects are named exactly. The support template names the subject of a Zendesk provider
added under its default name; a provider with another subject prefix needs the tenant's own
policy to name its subject.

## Lifecycle

```text
validate ──► propose (v3, proposed) ──► approve --approver "Dana" (v3 active) ──► rollback (v2 or default active)
```

| Command | What it does |
|---|---|
| `memhouse policy validate FILE` | Compiles a spec against the configuration. It needs no database, so it can run in CI. |
| `memhouse policy propose FILE [--note TEXT]` | Stores the spec as the tenant's next version, `proposed`. It does not run. |
| `memhouse policy diff --to v3` | Lists the settings that differ between the running policy and v3. Also `diff FILE` for an unstored spec, and `--from` to compare other versions. |
| `memhouse policy approve 3 --approver "Dana Reviewer"` | Records the approver, compiles the spec again under the governance in force now, and activates it. |
| `memhouse policy rollback --approver "Dana Reviewer" [--to v2\|default]` | Activates the policy that was active before the current one, or the named one. Only approved versions and the default can be activated. |
| `memhouse policy drop-layers --approver "Dana Reviewer"` | Turns off every team and agent layer under the tenant's policy ([limits](#limits-of-v1)). |
| `memhouse policy status` | Shows the running policy, every version with its proposer and approver, and the activations, newest first. |
| `memhouse policy show [3]` | Prints a stored spec as TOML, or with no version the running compiled policy as JSON. |

All of them take `--tenant` (default: the configured tenant). Every change writes an audit event:
`policy.propose`, `policy.approve`, `policy.rollback`, or `policy.reject` for a refusal.

Only approved versions execute. The engine refuses to activate anything else, and so does the
database: a trigger on `mh_policy_activation` rejects any row naming a version that is not
approved.

A change takes effect without a restart. The process that approves or rolls back uses the new
policy for its next operation. Other processes (another `memhouse serve`, an MCP server) pick it
up within 2 seconds.

## Versions and provenance

A compiled policy has a version derived from its contents:

- `gov-<hash>`: the default policy, compiled from the configuration alone;
- `policy-v3-<hash>`: approved spec v3, compiled under the governance in force when it was
  activated;
- `draft-<hash>`: a spec that was only validated (never stamped on anything).

Equal policies get equal versions on every node. Each compiled policy is kept in `mh_policy` before
any record carries its version, and exported with the Memory Format. Every record's
`provenance.policy_version`, every write and recall span (`memhouse.policy_version`) and every
recall explanation names the version that admitted or ranked it. Explanations are replayed with the
weights of the version they ran under.

## REST API

| Operation | Permission |
|---|---|
| `GET /v1/policies`: the running policy, versions and history | `policy:read` |
| `POST /v1/policies/validate` `{"spec": {...}}`: compile, store nothing | `policy:read` |
| `POST /v1/policies/diff` `{"from": "default", "to": "v3"}` or `{"spec": {...}}` | `policy:read` |
| `POST /v1/policies` `{"spec": {...}, "note": "..."}`: propose | `policy:propose` |
| `POST /v1/policies/{version}/approve`: the caller is the named approver | `policy:approve` |
| `POST /v1/policies/rollback` `{"to": "v2"}` (or no `to`) | `policy:approve` |

Admin keys carry all three permissions. The schemas are in [`api/openapi.json`](../api/openapi.json).
Over REST the spec is JSON with the same fields as the TOML above.

## When governance changes

Governance can change after a policy was approved, for example when an operator adds `email` to
`[governance] redact`. The active spec might then loosen the new governance. In that case the
settings that loosen it stop running and governance's values run instead, because governance always
wins. The policy's other settings go on, so it does not lose the labels it denies or the kinds it
refuses because of one outranked value. Where a list lacks an entry governance requires
(`denied_labels`, `categories`, `untrusted_sources`), the entry is added.

How long memory is kept is the exception: while any setting is left out, governance's retention and
time to live run instead of all of the policy's own (`[retention]`, and `retention_days` and
`ttl_secs` of a type). A deletion can't be undone, and the setting left out may be the one that
kept some memories longer than the policy's general rule. Memory past a shorter limit of the
policy's own is kept meanwhile, but no longer than governance's retention allows. An expiry time
that a record already carries, as working memory does, is not recomputed: governance's time to live
counts for new writes, and a new write in a session extends that session's working memory as usual.

The same holds where a process meets a setting it does not know, because a newer one approved the
policy: it leaves that setting out and runs the others. It can't apply a limit it does not know, so
upgrade every process before you approve such a policy.

The engine logs an error, and `memhouse policy status` and `GET /v1/policies` show a warning; both
name what is left out. Propose a new version, or roll back to one that compiles. Approving a spec
that does not compile whole, or rolling back to one, is refused. A policy whose name, format or
scope can't be read does not run at all, and the default policy runs. Builds from before 26 December
2026, and builds with [policy layers](#limits-of-v1), run the default policy in place of the
tenant's in every one of these cases; the limits of a team's or an agent's layer still apply.

## Limits of v1

- One policy per tenant. A policy per team and per agent over the tenant's (POL-06) is a
  [commercial feature](adr/0009-commercial-directory.md). This build stores such layers but can't
  merge them, so it refuses every request of a tenant that has one active (`403 forbidden`) instead
  of running it without the layer's restrictions, and it refuses to change that tenant's policy (an
  approval, a rollback, a template command), since it can't say what the change would override.
  `memhouse policy drop-layers --approver "Dana
  Reviewer"` turns a tenant's layers off, with an audit event each; their versions stay stored.
  A [template package](templates.md) can bring a policy: installing it proposes
  and approves the package's policy as the tenant's next version, under the operator's name
  and through the same compiler and regression gate, and a template rollback activates the
  policy that ran before.
- Plain-language authoring (POL-02) is not available in this version. Dry runs against recent
  traffic (POL-05) are a [commercial feature](adr/0009-commercial-directory.md).
- An approver is a name: the authenticated principal over REST, `--approver` on the CLI. The
  engine doesn't require the approver to differ from the proposer. Enforce that through who holds
  `policy:approve`.
- [Commitments held until fulfilled](#commitments-held-until-fulfilled): a commitment without a
  `ref` is confirmed by no connector; the due date has no index of its own; a held commitment
  cannot be revised; the expiry pass handles 500 commitments a run; only the Zendesk connector
  reports settling objects; open commitments are candidates, so they are listed in the
  [review queue](api.md#get-v1reviewqueue-what-waits-for-a-reviewer) for as long as they are
  open, where they can be rejected and not approved; a recall of the past (`as_of`) lists no
  open commitments. The [org partition](#the-org-partition) is a list of at most four
  exactly named subjects, and its hits are placed, not ranked against the subject's own.
- Retention runs for the configured tenant (`memhouse retention`, and hourly in `memhouse serve`).
