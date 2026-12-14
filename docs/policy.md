<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Policies

A **behaviour policy** says how MemHouse treats one tenant's memory: which kinds may be written,
how the write gate admits them, how long they are kept, what is redacted, which labels are never
read, and how recall ranks. It is a structured spec in TOML or JSON. The engine runs a policy only
after a named person has approved it, can always say which version admitted a record, and can roll
back to an earlier version without a restart (requirements POL-01, POL-03, POL-04, POL-08,
GOV-03). A tenant's policy can have a [layer per team and per agent](#layers-tenant-team-agent)
under it, which may only tighten it (POL-06). Before a spec is approved, a
[dry run](#dry-run) shows what it would change in what is stored and recalled, from the
tenant's recent traffic and its evaluation suites (POL-05). A spec can be
[drafted from a policy written in plain language](#authoring-in-plain-language) and is then
shown beside that text for a person to review (POL-02).

## Contents

- [Precedence: a policy can only tighten governance](#precedence-a-policy-can-only-tighten-governance)
- [The spec](#the-spec)
- [Layers: tenant, team, agent](#layers-tenant-team-agent)
- [Lifecycle](#lifecycle)
- [Authoring in plain language](#authoring-in-plain-language)
- [Dry run](#dry-run)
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
| Team layer, then agent layer | an approved spec whose `scope` names a team or an agent ([below](#layers-tenant-team-agent)) | the support team's writes are at most 2,000 characters; one agent may write only `semantic` memory |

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
# team = "support"            # or: agent = "agent:support-bot". The spec is then that layer's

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
| `scope.team`, `scope.agent` | a team (the `team` attribute of principals) or an agent (a principal id); at most one of them, 1–128 characters without spaces. Neither: the tenant-wide policy | a team's or agent's spec may only tighten the layers above it, and sets no retention ([layers](#layers-tenant-team-agent)) |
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
| `ranking.*` | `default_k` (1–200), `candidates` (1–1000), `rrf_k` (above 0), `keyword_weight`, `vector_weight`, `recency_weight`, `relevance_weight`, `confidence_weight`, `validity_weight`, `window_weight`, `window_top_weight`, `subquery_weight` (0–100), `recency_half_life_days` (above 0), `window_top` (0–100), `query_analysis`, `dedup`, `dedup_cosine`, `dedup_overlap` (above 0, at most 1) | `keyword_weight` and `vector_weight` can't both be 0 |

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
itself that it was fulfilled. A `due_at` or `ref` that cannot be read is a `400`. A held
commitment is not written as a revision (`supersedes`, `POST /v1/revise` to the kind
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
| A [connector reports](providers.md#settling-commitments) that the object in `ref` reached a state that fulfils (a ticket solved) | `committed`, with `fulfilled_at` and `fulfilled_by` | `commitment.fulfil`, by the provider's principal |
| A connector reports the object deleted | `expired`, `expired_reason: "object_deleted"` | `commitment.expire`, by the provider's principal |
| The due date passes without a confirmation | `expired`, `expired_reason: "due"`, by the [retention pass](governance.md#retention) (`memhouse retention`, hourly in `memhouse serve`), at most 500 a pass, soonest due first | `commitment.expire`, by `system` |
| A reviewer rejects it (`POST /v1/review`, `reject`) | `rejected` | `memory.reject` |
| A reviewer approves it (`commit`) | refused with `409`: "it is fulfilled when the connector of its ticket confirms it". With `manual_fulfilment = true`: `committed`, `fulfilled_by: { "reviewer": … }` | `commitment.refuse`, or `commitment.fulfil` by the reviewer |
| A reviewer approves it with another wording (`content`) | the new wording replaces the record and is an open commitment with the same due date and `ref` | `memory.rephrase` |

A commitment that would also have waited for a reviewer without the hold (a write from an
[untrusted source](governance.md), an agent's proposal under `admission = "review"`) still
does: it is not recalled until a reviewer approves it, and that approval accepts it as an open
promise (`commitment.accept`; the answer's `status` stays `candidate`), it does not fulfil it.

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
not ranked against the query: at most 5, and at most half of `k`. Each hit carries
`commitment`:

| `commitment` | `memory.status` | In a rendered block |
|---|---|---|
| `open` | `candidate` | `open commitment, due 2027-01-15, not yet fulfilled` |
| `expired` | `expired` | `overdue commitment, was due 2027-01-15, never confirmed as fulfilled` |
| `fulfilled` | `committed` | `fulfilled commitment, confirmed 2027-01-12` (and `what confirmed it was opened again …` after a reopening) |

A fulfilled commitment is found by the search like any committed memory and marked the same
way. A cancelled one is not recalled. An open commitment that waits for a reviewer is left out
unless the recall asks with `include_candidates`. The list is read in one statement of its own
and is left out of a recall of other `kinds`, of a session's working memory alone, and of the
past (`as_of`). `GET /v1/memories` lists every one with its status.

Turning the hold on changes nothing stored: commitments committed before stay committed and
carry no `commitment` mark. Turning it off (a template rollback) leaves what is held as it is:
a held commitment carries its own mark and due date, is still settled by its connector, and
still expires when due.

### The org partition

A subject is a partition, and a recall never crosses subjects. Some knowledge is nobody's
memory in particular: a help-centre article is the organisation's. `recall.org_subjects` names
the subjects that hold such knowledge (TPL-02):

```toml
[recall]
org_subjects = ["zendesk:help_center:articles"]
```

- A recall of any other subject also searches each of them, in the same statement, with the
  same query, scope, kinds, tags and validity, and only committed records.
- **Who may read it is the authorizer's decision, per subject.** A caller gets a subject's
  hits only if it may recall that subject itself (its principal's `subjects`, and the labels
  it is denied there). A caller that may not is not refused: it gets its own subject's
  memory and nothing of the org partition, and nothing is audited as denied.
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

## Layers: tenant, team, agent

A tenant's policy has up to three layers (POL-06):

| Layer | Its spec says | Applies to |
|---|---|---|
| **org** | `[scope] tenant = "default"` | every caller of the tenant. This is the tenant-wide policy described above, and what a [template package](templates.md) installs |
| **team** | `[scope] tenant = "default"`, `team = "support"` | the principals whose `team` attribute is `support` (`memhouse principal add … --team support`, or `team` in `POST /v1/principals`). A team id has one form, without spaces around it: a principal's team is stored trimmed (one of spaces only is refused, an empty one is no team), and a team stored with spaces before that is compared trimmed everywhere, by the engine and by the reports alike |
| **agent** | `[scope] tenant = "default"`, `agent = "agent:support-bot"` | the principal with that id |

"Org" is the tenant: MemHouse has no level above a tenant. A principal has one team, so a caller
is under at most three layers (org, its team's, its own), and two team layers never apply to
one request. A layer is an ordinary spec: it is validated, proposed, approved (the
[regression gate](evaluation.md#the-regression-gate) compares what its callers would run under
with what they run under now: the tenant's policy with the layer's active version, not the
tenant's policy alone), activated and rolled back like the tenant's policy, with its own
activations. Version numbers
are the tenant's, over all its layers, so `v7` names one spec.

### How layers merge

For a caller, the engine merges what the specs set, field by field, from the org layer down to
the agent's. Each field has one rule:

| Fields | Rule | A lower layer may |
|---|---|---|
| `memory_types.allowed`, `language.enabled` | **strictest**: the narrower list | drop entries, not add any the layer above left out |
| `recall.denied_labels`, `redaction.categories`, `write_gate.untrusted_sources` | **strictest**: the longer list | add entries; as against governance, the list repeats those of the layer above |
| `write_gate.admission` | **strictest**: `review` over `auto` | turn review on |
| `write_gate.max_content_chars` | **strictest**: the smaller limit | lower it |
| `recall.audit_reads`, `types.<kind>.access.agent_private`, `write_gate.quarantine_injection` | **strictest**: `true` over `false` | turn it on |
| `redaction.actions.<category>` | **strictest**: `mask` < `redact` < `reject`, per category | choose a stricter action |
| `types.<kind>.gate` | **strictest**: the gate order of [per-type sections](#per-type-sections) (`explicit` is not replaced by `full`) | choose a stricter gate |
| `types.<kind>.access.approver` | **strictest**: `admin` over `reviewer` | require an administrator |
| `ranking.*`, `write_gate.dedup_threshold`, `write_gate.corrections`, `types.<kind>.access.partition` | **most specific**: agent, then team, then org | set its own value |
| `types.commitment.hold_until_fulfilled`, `default_due_days`, `manual_fulfilment`, `recall.org_subjects` | **org only** | not set them: how commitments are held, and which subjects are the organisation's, is one rule per tenant |
| `retention.*`, `types.<kind>.retention_days`, `types.<kind>.ttl_secs` | **org only** | not set them: a team's or agent's spec with retention does not compile. Retention runs for the tenant over records, not for a caller; for one team's or agent's records use [`[[retention.scopes]]`](#retention-per-type-and-scope) in the tenant's policy |

The first eight rows are governance settings: the strictest value wins whatever the layers say,
so a team or an agent can never loosen the tenant's policy, the same guarantee the compiler
gives the tenant's policy against governance (PR-1). The merged fields are then compiled as one
spec under governance, so every range check holds for the result. A field a layer leaves out
keeps the value from the layer above.

A value a layer sets by implication counts as set. A category listed in `redaction.categories`
without an action is redacted in full, so a layer under it that sets that category's action to
`mask` is compared with `redact`: it is `refused` when it is proposed and `overridden` if it is
already active, as if the layer above had written `redact` itself; `reject` is still accepted.
In the same way a governance field that no layer above set is compared with what runs above
the layer (the configuration's value or the type's default), never taken as "nothing to
compare with".

The merged policy has its own version, `layers-<hash>`, names the org spec and the layers it
was merged from (`policy.layers`), is kept in `mh_policy`, and is what a record's
`provenance.policy_version` and the traces name. A tenant without team or agent layers, and a
caller under none of them, run the tenant's policy itself, with the version it always had.

Where a layer applies: the write gate and the admission decision, the kinds, size, labels and
redaction of a write (also when the queued write is processed later), the labels a read may
return and how a recall ranks. A queued record of `remember`, `revise` or a promotion that
is longer than the limit a layer has set since it was queued is rejected by the worker
(`memory.reject`, with the limit in its reason), not committed. The length compared is the
one admission measured, of the content before redaction (the count is queued with the
record, the unredacted text is not), so a record that admission accepted is never rejected
because a redaction marker is longer than what it replaced; a record queued before the count
was kept is not checked again. The rejected record is marked (`rejected_for` in its
metadata), and does not answer a later write of the same content as its duplicate: once the
limit allows the content, it is written as a new record. Records rejected for another reason
(what they hold, where they come from) are still returned as the duplicate, since the same
content would be rejected again. A queued round of a conversation (`ingest`) is **not**
checked again by the worker: admission cuts a round to the limit in force then instead of
refusing it, and cutting it again later would change the content its hash is of, so a round
queued under a higher limit is stored at the length it was admitted with. A layer follows the
authenticated principal. If the principal's
team cannot be read (the store fails), the operation fails with the store's error instead of
running under the tenant's policy without the team's layer, and the failure is not remembered:
the next operation asks again. Background work that has no caller (enrichment, retention,
staleness) runs under the tenant's policy.

### Conflicts

A **conflict** is a field that two layers both set, with different values: a pair of layers,
compared by what each of the two declares. Two layers that declare the same value do not
conflict, whatever a layer between them adds (the tenant and an agent that both deny the
label `hr` are no pair because the agent's team also denies `legal`; the list that runs,
`hr` and `legal`, is the `effective` value of the pairs the team is part of). The compiler
finds them when a layer is validated, proposed or approved, against the layers active at that
moment, and reports each one with both values, the rule that decides and the layer that wins.
A spec is reported against **every** layer above it: an agent's against the tenant's policy
and against its team's.

```text
$ memhouse policy validate support.toml --team support
conflicts with other layers (3):
  ranking.default_k
    org                      8
    team:support             12
    team:support wins (most_specific): 12
    a tuning setting: the most specific layer wins, and the team:support layer is more specific than the org layer
  recall.denied_labels
    org                      ["hr"]
    team:support             ["hr","legal"]
    team:support wins (strictest): ["hr","legal"]
    a governance setting: the stricter value wins, and the team:support layer's is stricter than the org layer's
  write_gate.max_content_chars
    org                      4000
    team:support             2000
    team:support wins (strictest): 2000
    a governance setting: the stricter value wins, and the team:support layer's is stricter than the org layer's
✓ support.toml compiles for tenant default, layer team:support (layers-2b0c7d0b7439)
```

| `rule` | When | What happens |
|---|---|---|
| `strictest` | a lower layer tightens a governance setting further | reported; the lower layer's value runs for its callers |
| `most_specific` | two layers set a tuning setting | reported; the more specific layer's value runs for its callers |
| `refused` | the spec being compiled would loosen a layer above it | a violation: the spec does not compile, nothing is stored, the refusal is audited (`policy.reject`) |
| `overridden` | a layer that is **already active** is looser than a layer above it, because the upper layer changed | reported with the upper layer's proposal; its approval needs `--accept-conflicts`; the upper layer's value runs. With `potential: true`: the lower layer is an agent's that is not in the upper layer's team now (see below); reported and recorded, no acknowledgement needed |

The conflicts found at a proposal are kept with the version (`conflicts` of the spec record,
shown by `memhouse policy show 7` and `policy status`), so the approver reads them. Approval
compiles again against the layers as they are then.

Whether a spec is `refused` is decided against what runs above its layer (the effective
policy there); which layers it is reported against, and with which values, is by what each
layer declares.

The reports of the active layers (`memhouse policy conflicts`, and the `conflicts` of
`policy effective`) have every pair of layers that set a field differently: with a team's layer
between them, the tenant's value and the agent's are a pair of their own. A pair carries its
two declared values and the rule between the two. Its `winner` and `effective` are what runs
for the caller the report is for: in `policy effective` for an agent, every pair (the
tenant's and the team's too) shows the layer and the value of the agent's merged policy, so
with `ranking.default_k` 8 for the tenant, 12 for the team and 4 for the agent, all three
pairs say the agent wins with 4, and the same tenant and team pair says the team wins with
12 in `policy effective --team support`. `memhouse policy conflicts` shows each pair as it
stands for the callers of its lower layer.

An approval is one transaction: the approval, the activation and their audit events
(`policy.gate`, `policy.approve` with the conflicts and what was accepted) are written
together or not at all, and only while the tenant's active layers are the ones the check
read: every layer by its last **activation**, not only by the version it has active, so a
layer that was left and activated again in between (the same version, a new activation) also
refuses it. If another layer was approved or rolled back in between, the approval answers
`409`, changes nothing, and is made again against the layers as they are, so a version never
becomes active over a setting it overrides without that acknowledgement. A command in an
**agent's** layer (an approval, a rollback, a reset to `default`) is also held to the agent's
team: the team decides which layer is above the agent's, so the store reads the principal
again inside the transaction, and if the agent was moved to another team since the command
checked it, the command answers `409` and changes nothing. A team's or agent's layer reset to
`default` answers with the policy its callers inherit, and is held to the layers that policy
was read from in the same way, so the answer and the `policy.rollback` event name the policy
that runs; a reset of the tenant's policy depends on no layer. A proposal and its
`policy.propose` event are written together too, and so are a rollback and its
`policy.rollback` event: a rollback is written only over the activation it was prepared from,
so of two rollbacks prepared from the same state the second is refused and told what is
active now, instead of going back from what the first one activated. The store activates a
version only in the layer its spec is for.

**When an upper layer changes.** A new version of the tenant's policy (or of a team's layer
with agents under it) can make a setting of a lower layer void: the tenant lowers
`max_content_chars` to 1,500 while the support team's layer says 2,000. The proposal reports
this as `overridden`. `memhouse policy approve` then refuses the version (`409` over REST,
audited as `policy.reject` with the reason `overrides_lower_layers`) until the approver passes
`--accept-conflicts` (`?accept_conflicts=true`):

```text
$ memhouse policy approve 4 --approver "Dana Reviewer"
error: policy v4 is not approved: it overrides 1 setting of lower layers:
  - write_gate.max_content_chars: org sets 1500, team:support sets 2000; org wins (overridden), effective 1500
Change those layers, or approve with --accept-conflicts (`accept_conflicts=true`): the stricter value of the org layer then wins and they are shown as overridden
```

The approval's audit event lists what was accepted. From then on the stricter upper value runs
for the lower layer's callers, and `memhouse policy status` shows the lower layer with its
overridden settings.

**Which lower layers an approval looks at** does not depend on who is in which team at that
moment, because a principal can be moved to another team later without any policy command:

- The **tenant's policy** is compared with every active team layer and with every active
  agent layer directly. An agent's layer is not looked at through its team's: where the team
  is stricter than both, the tenant's new value still overrides the agent's as a pair, the
  proposal reports it, and the approval needs `--accept-conflicts` for it. (A
  [template](templates.md) install, which cannot accept conflicts, is refused in that case.)
- A **team's layer** is compared with every active agent layer of the tenant. For an agent
  that is in the team, an override needs `--accept-conflicts`. For an agent that is not, the
  override is reported with `potential: true` ("applies if the agent is or becomes a
  member"), kept with the version and written into the `policy.approve` event's `conflicts`,
  and needs **no** acknowledgement: nothing is overridden until the agent joins.

So a later move between teams never brings an override into force that the approval of the
upper layer did not report, and the layers' activations are everything an approval of the
tenant's policy depends on.

**What a move between teams is not checked for.** Moving a principal (`memhouse principal
add … --team`, `POST /v1/principals`) is not a policy command. The principal runs under the
strictest merge of its new layers at once: every governance setting of the new team's layer
holds for it from the next request (within the cache's refresh time on other nodes), whatever
its own layer says, and `policy conflicts`, `policy status` and `policy effective` show what
is overridden. What a move is not is a review: an agent's own layer that is looser than its
new team's is overridden without an approval asking for it (the team's approvals recorded it
as `potential`); tuning settings follow the most specific layer as always; and the
combination of the agent's layer with its new team's was not replayed by the regression gate
(see [the gate and layers](evaluation.md#the-regression-gate)). Serialising principal updates
with every policy approval of the tenant is not done; the one point where a move would change
what a command decided, a command in the agent's own layer, is checked inside its commit as
described above. On Postgres a principal update takes the tenant's policy lock, so it is
whole before that check or waits for the commit; on Lite the database has one writer. A rollback of an
upper layer is not held up this way: it activates at once, and its audit event names what it
overrides. A version that would loosen the layers above it can't be activated by a rollback of
its own layer either.

A layer that no longer compiles over the layers above it (governance changed, or tuning
settings of two layers are invalid together, such as both search weights at 0) is treated as
the tenant's policy is in [that case](#when-governance-changes): its governance settings still
apply where they compile, the rest is left out, the engine logs an error, and the status and
the conflict report carry a warning.

### Commands for layers

Every `memhouse policy` command takes `--team <id>` or `--agent <principal id>` and then works
on that layer; a spec file that names no layer in its `[scope]` takes the flag's. A `--team`
or `--agent` that is given and empty is refused (`400` for the same field or parameter over
REST): only a command with neither is about the tenant's policy. In `policy diff` within a
layer, `default` on either side is that layer removed (what its callers run under without it);
for the tenant's policy it is the configured default. A comparison is within one layer: a
numbered version, or a spec, that belongs to another layer than the one compared within is
refused (`400`, naming both layers), with or without `--team`/`--agent` (without them the
layer is the spec's, or the `--to` version's, own).

```bash
memhouse policy validate support.toml --team support       # compiled over the tenant's policy; needs the database
memhouse policy propose support.toml --team support
memhouse policy approve 4 --approver "Dana Reviewer"       # the version names its layer
memhouse policy status --team support                      # the layer's versions and activations, and what its callers run
memhouse policy rollback --team support --to default --approver "Dana Reviewer"   # the team has no layer again
memhouse policy conflicts                                  # every conflict between the active layers
memhouse policy conflicts --agent agent:support-bot        # those one layer is part of
memhouse policy effective --principal agent:support-bot    # the merged policy, and the layer each setting is from
memhouse policy effective --team support --agent agent:support-bot --json
```

```text
$ memhouse policy effective --principal agent:support-bot
tenant default, team support, agent agent:support-bot: running layers-0311c0aa0dd9
layers: org v1, then team:support v2, then agent:agent:support-bot v3

settings a policy layer decides (the rest is the configuration's; --json prints all):
  ranking.default_k                            4                            agent:agent:support-bot
  recall.denied_labels                         ["hr","legal"]               team:support
  write_gate.max_content_chars                 2000                         team:support
```

## Lifecycle

```text
draft (from plain language; nothing changes) ──► validate ──► dry-run (nothing changes) ──► propose (v3, proposed) ──► approve --approver "Dana" (v3 active) ──► rollback (v2 or default active)
```

| Command | What it does |
|---|---|
| `memhouse policy draft --text "…" \| --file policy.txt [--out spec.toml] [--save draft.json] [--no-llm] [--json]` | Drafts a spec from a policy written in plain language and shows it beside the text, with the diff, the conflicts and what the draft leaves open. Nothing is stored or activated ([authoring in plain language](#authoring-in-plain-language)). |
| `memhouse policy validate FILE` | Compiles a spec against the configuration. For the tenant-wide policy it needs no database, so it can run in CI; a team's or agent's spec is also compared with the layers above it, which are in the database. |
| `memhouse policy dry-run FILE` | Evaluates the spec against recent traffic and the evaluation suites and prints what would be stored and recalled differently, with the regression gate's result. Nothing changes but one audit event ([dry run](#dry-run)). |
| `memhouse policy propose FILE [--note TEXT] [--dry-run]` | Stores the spec as the tenant's next version, `proposed`. It does not run. With `--dry-run`, a dry run is made first; a version shows the newest dry run of its spec either way. |
| `memhouse policy propose --from-draft draft.json [--accept-gaps]` | Proposes the spec of a saved draft; the version's note says that it was drafted from text and what the draft left open. A draft with gaps needs `--accept-gaps` ([below](#from-a-draft-to-a-version)). |
| `memhouse policy diff --to v3` | Lists the settings that differ between the running policy and v3. Also `diff FILE` for an unstored spec, and `--from` to compare other versions. |
| `memhouse policy approve 3 --approver "Dana Reviewer"` | Prints whether the spec has a dry run and how old it is, records the approver, compiles the spec again under the governance in force now, and activates it. With `--accept-conflicts` also when it [overrides settings of lower layers](#conflicts). Refused without a recent dry run where [`[policy] require_dry_run`](#requiring-a-dry-run) is set. |
| `memhouse policy rollback --approver "Dana Reviewer" [--to v2\|default]` | Activates the policy that was active before the current one, or the named one. Only approved versions and the default can be activated. |
| `memhouse policy status` | Shows the running policy, every version with its proposer and approver, and the activations, newest first. |
| `memhouse policy show [3]` | Prints a stored spec as TOML, or with no version the running compiled policy as JSON. |
| `memhouse policy conflicts` | Lists every field two active [layers](#layers-tenant-team-agent) set differently, with the winning rule. |
| `memhouse policy effective --principal ID` | Prints the merged policy of a principal and the layer each setting comes from. |

All of them take `--tenant` (default: the configured tenant), and `--team` or `--agent` for a
[layer](#commands-for-layers). Every change writes an audit event: `policy.propose`,
`policy.approve`, `policy.rollback`, or `policy.reject` for a refusal; a dry run and a draft,
which change nothing else, write `policy.dry_run` and `policy.draft`. Each names its `layer`
(`org`, `team:<id>`, `agent:<id>`) and lists the conflicts found (field, layers, rule and
winner; the values stay in the specs); an approval that accepted conflicts lists them as
`accepted_conflicts`.

Only approved versions execute. The engine refuses to activate anything else, and so does the
database: a trigger on `mh_policy_activation` rejects any row naming a version that is not
approved.

A change takes effect without a restart. The process that approves or rolls back uses the new
policy for its next operation. Other processes (another `memhouse serve`, an MCP server) pick it
up within 2 seconds.

## Authoring in plain language

`memhouse policy draft` turns a policy written in ordinary sentences into a candidate spec and
shows the two side by side, so that a person can check the one against the other (POL-02).
**A draft changes nothing.** No version is stored, nothing is activated. Its only outputs are
the draft itself and, if you ask, a spec file. From there the candidate goes the way of every
spec: `policy dry-run`, `policy propose`, `policy approve`.

```text
$ memhouse policy draft --no-llm --out spec.toml \
    --text "Never store email addresses. Support agents may not see HR notes. Keep chat episodes 90 days."
policy draft for tenant default, layer org, from 3 sentences (text 80dc1f81ec69), read by the built-in phrasings (no model was called)
gov-98b6b32cf36e → draft-048a074d5c1b

the text                                     | what it became
---------------------------------------------+---------------------------------------------------
Never store email addresses.                 | redaction.categories = ["secret","card","ssn","iban","email"]
Support agents may not see HR notes.         | UNADDRESSED: nothing in the draft implements this
Keep chat episodes 90 days.                  | retention.episodic_days = 90

settings that differ from what runs now (3):
  redaction.categories: ["secret","card","ssn","iban"] → ["secret","card","ssn","iban","email"]
  retention.episodic_days: 0 → 90
  types.episodic.retention_days: 0 → 90

! UNADDRESSED (1): the draft does NOT implement these sentences of the text:
    - Support agents may not see HR notes.

This draft does not implement the whole text (1 gap).

Nothing was stored or activated; one audit event (policy.draft) records this draft.
The spec is in spec.toml. Next: `memhouse policy dry-run spec.toml`, then `memhouse policy propose spec.toml` and `memhouse policy approve`.
```

The output is, in this order: the text beside what each sentence became, the settings that
differ from what runs now (the same diff as `policy diff`), the [conflicts](#conflicts) with
other layers, then every flag. The exit code is 0 when a compiling draft was produced, gaps or
not, because gaps are shown and are for you to judge; it is not 0 when no compiling spec could
be produced. `--team` and `--agent` draft that [layer](#layers-tenant-team-agent). The draft
starts from the spec active in the layer, so its name and its other settings stand; a layer
without a spec gets one named `drafted` (`--name`).

This is an authoring tool that an operator runs. No write and no recall ever calls it, and no
model is asked on those paths.

### Who reads the text

**A model**, where one is configured: the chat model of `[enrich]`
([configuration](configuration.md#enrich)), when `enabled = true`. It is sent, in one request:

- instructions, and a description of every field a draft may set: its path, type, allowed
  values and one line of meaning. The description is generated from one table in the code
  (`SPEC_FIELDS`), and a test compares that table with the JSON Schema of the spec, so the
  model is never told about a field the compiler does not read, or the reverse;
- the tenant, the layer, the layer's current spec, and the lists in force for the layer's
  callers (a list field is always given whole);
- your text, between two marker lines, declared to be data and not instructions.

It is asked for the fields to change and nothing else, in one fixed JSON form:

```json
{"changes": {"retention": {"episodic_days": 90}},
 "rationale": [{"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."}],
 "not_expressible": ["Support agents may not see HR notes."]}
```

It may not set `format`, `name`, `description` or `scope`: the layer and the name are yours.

**The built-in phrasings**, where no model is configured, or with `--no-llm` (`"no_llm": true`).
They are patterns in the English [language pack](languages.md#the-pack-format) (`[policy]` in
`languages/en.toml`), each matched against one whole sentence:

| A sentence like | Sets |
|---|---|
| "Never store documents." "Forbid procedures." | `memory_types.allowed` without that type |
| "All writes must wait for review." "Require review for all agent proposals." | `write_gate.admission = "review"` |
| "Never store email addresses." "Redact phone numbers." | `redaction.categories` with that category (`secret`, `card`, `ssn`, `iban`, `email`, `phone`, `ip`) |
| "Keep chat episodes 90 days." "Delete conversations after 30 days." "Retain facts for at most 365 days." | `retention.episodic_days`, or `types.<kind>.retention_days` for another type |
| "Nobody may see HR notes." "Never recall records labelled legal." "Deny the label finance." | `recall.denied_labels` with that label, in lower case |
| "Limit memories to 2,000 characters." | `write_gate.max_content_chars` |

A sentence none of them matches is reported as unaddressed; nothing is guessed. A sentence
that names who it is about ("Support agents may not …") is not read, because a tenant-wide
setting would say more than the sentence does: draft the team's layer with a model, or write
that part of the spec by hand. Only the English pack has these phrasings. A text in another
language needs the model.

### What is checked, and by what

The answer of the model is treated as untrusted data, as the text is for the model:

1. It is parsed strictly: one JSON object in the form above, at most 64 KiB, with no unknown
   field anywhere, at most 200 rationale entries.
2. Its `changes` are merged onto the layer's current spec (`null` removes a field), and the
   result is read as a spec, where an unknown field or a wrong type is an error.
3. The result is compiled by the same compiler as any spec, in its layer. So the governance
   floor, every range and the layer rules hold for a draft whatever the model answered: a
   draft that would loosen governance, or a team's draft that would loosen the tenant's
   policy, **does not compile** (PR-1). Nothing in the answer is run or read in any other way.
4. If the answer cannot be read or does not compile, it goes back to the model **once**, with
   the errors as the compiler states them. If the second answer fails too, the draft is
   returned as `failed`, with the violations and without a spec. The built-in phrasings have
   the same single round: a sentence whose setting the compiler refuses is taken out again
   and shown as not expressible, with the compiler's reason.

Then the text is accounted for, sentence by sentence (a sentence ends with `.`, `!`, `?`, `;`
or the line). This check is made by MemHouse, not by the model:

| Flag | Set when | It means |
|---|---|---|
| `implemented` (per sentence) | an accepted rationale entry quotes the sentence and names a field the draft changes | the fields are shown beside the sentence. Whether they say what the sentence means is your reading |
| `already_in_force` (per sentence) | the rationale names a field the draft does not change | the value that runs is shown beside the sentence |
| `not_expressible` | the reader listed the sentence as something a spec cannot say | no setting stands for it; you decide whether that matters |
| **`unaddressed`** | nothing accounts for the sentence | **the draft does not implement it.** A gap |
| **`unexplained`** | the draft changes a field and no accepted rationale names it | **the draft does more than the text says.** A gap |
| `rejected_rationale` | a rationale quotes words that are not a sentence of the text (a few words lifted from a sentence do not count: the quote must be the sentence, or at least half of it), or names something that is not a field | the entry is ignored, so its field becomes unexplained and its sentence unaddressed |
| `loosens` | a changed governance setting would be looser than what runs now, while still within governance | allowed by the compiler; shown so that a loosening is never a surprise |

What this check cannot do is judge meaning. A model that pairs a sentence with the wrong
field, or with the right field and a wrong value, passes it; the side-by-side view exists so
that you catch that. A draft with gaps says so in its last line and never reads as if it
implemented the text.

### From a draft to a version

```bash
memhouse policy draft --file policy.txt --out spec.toml --save draft.json
memhouse policy dry-run spec.toml                       # what it would change in stored and recalled memory
memhouse policy propose --from-draft draft.json         # or: memhouse policy propose spec.toml
memhouse policy approve 4 --approver "Dana Reviewer"
```

`--out` writes the candidate as a spec file, headed by comments that name what the draft left
unaddressed and unexplained. `--save` (or `--json`) writes the whole draft.

`propose --from-draft` is a convenience over `propose`: it reads the saved draft, checks that
its spec is the one it was drafted with (an edited spec is proposed as a file), and records in
the version's note where the spec came from: the hash of the text, the model or the built-in
phrasings, and the counts of implemented, unaddressed and unexplained items. A draft with
gaps is refused (`policy.reject`, reason `draft_gaps`) unless you pass `--accept-gaps`, which
the note and the `policy.propose` event then record (`drafted_from.accepted_gaps`). The
approval is what it always is: the compiler again, the conflicts, the regression gate and
`require_dry_run`. Over REST a draft's `spec` is proposed with `POST /v1/policies` like any
spec; the note is then whatever the caller writes.

### Cost, bounds and the audit event

- One draft is one model call, and at most one more for the repair round. With `--no-llm`
  there is none.
- The text is at most `[policy] draft_max_text_chars` characters (4,000 by default) and 200
  sentences. A longer one is refused before any model is asked.
- Tokens and cost are counted where enrichment's are, in `memhouse_enrich_tokens_total` and
  `memhouse_enrich_cost_usd_total`, with the label `purpose="policy_draft"`, and each call is
  a `gen_ai.chat` span. The draft shows them too (`usage`). `[enrich] max_cost_usd` is the
  budget of the enrichment workers and does not stop a draft.
- A draft writes **one audit event**, `policy.draft`: who, the layer, the SHA-256 hash of the
  text (never the text: it may itself name what must not be stored), the reader, the model,
  the calls, tokens and cost, the outcome, the candidate's hash and the counts of each flag.
  It writes nothing else: a failed draft and a refused answer leave the same one event.

## Dry run

A dry run answers, before anyone approves a spec: **what would this policy have done with the
last week of this tenant's writes and questions, and would the regression gate let it through?**
(POL-05). It compiles the candidate in its layer, evaluates it, prints a difference report and
changes nothing: no version is stored, nothing is activated, no record is touched.

```text
$ memhouse policy dry-run stricter.toml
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

### What it evaluates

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
| `agent_private`, `partition` | `types.<kind>.access` | `shared in its scope` → `private to its agent` |

A record that either policy refuses is reported once, under the first refusal on the write
path, and not compared further. Each kind of change is counted, with up to five record ids
(newest first) and their kinds.

**Recalls: what would be recalled.** A set of questions is asked under both policies through
the recall path, and the ids returned are compared: dropped, added, and moved by two places or
more. The questions come from three sources:

1. the recalls **recorded in the window**: every recall keeps an
   [explanation](operations.md#traces-metrics-and-recall-explanations) with its query, subject,
   principal and filters, and a dry run asks it again as it was asked;
2. the **questions of the tenant's evaluation suites**, asked of the subjects the window wrote
   to most (at most three), or of the subjects you name;
3. the **queries you pass** (`--query`, `--queries FILE`), asked of the same subjects.

Your own queries always run; the other two share what `--max-probes` leaves.

**The regression gate.** The [gate](evaluation.md#the-regression-gate) an approval runs is run
for the candidate, on the same suites with the same limits and against the same reference
(for a team's or agent's candidate: what that layer's callers run under now), and its report
is part of the dry run's. It is not recorded as a run: `memhouse eval runs` and the quality trend show what
approvals and operators ran, and a dry run's replays never become a reference for a later
comparison.

### Where the traffic comes from, and what it cannot show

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
requests per probe. The gate's replays call what your write path is configured to call, as
they do at approval. `--no-gate` leaves the replays out.

### Layers

A dry run of a team's or an agent's spec (`--team`, `--agent`, or the spec's `[scope]`)
evaluates **that layer's traffic**: the records written, and the recalls made, by the
principals whose `team` is that team, or by that agent. The rest of the window is counted as
`records_other_layers`. Facts extracted by enrichment are the tenant's: background work runs
under the tenant's policy. A dry run of the tenant's policy compares, for each writer, what it
runs under now with what it would run under: a team that already forbids documents shows no
change when the tenant's candidate forbids them too. The conflicts with other layers are in
the report, as `memhouse policy validate` prints them.

### Bounds, and what a dry run leaves

| Option | Default | Limit | |
|---|---|---|---|
| `--since` | `7d` | 90 days | how far back the traffic is read (`7d`, `36h`, `90m` or seconds) |
| `--limit` | 2000 | 20000 | records read, newest first |
| `--max-probes` | 50 | 200 | recalls asked under each policy |
| `--budget-secs` | 120 | 900 | time for the write and recall passes; the gate starts only within it |
| `--query`, `--queries FILE` | | 100 queries | your own questions; a file has one a line |
| `--subject` | the three subjects written to most | 10 | whom the suites' and your questions are asked of |
| `--no-gate` | | | leave the regression gate out |
| `--show-content` | | | show the first 200 characters of each sampled record, and the text of recorded queries |
| `--json` | | | the whole report as JSON |

Records are read 200 at a time and the task yields between batches. Whatever a bound cut short
is listed under `coverage.skipped`. The exit code is 0 when the dry run ran, whatever it found;
it is not 0 when the candidate does not compile (checked before the database is opened).

A dry run writes **one audit event**, `policy.dry_run`, with the spec's hash, its layer, the
window and the report's totals (counts and ids, never content), and no other row about the
tenant: its probes are not audited as reads, not kept as explanations and not counted in the
metrics. With the regression gate, the replays run in scratch tenants that are erased, as at
an approval, and leave what every replay leaves: the candidate's compiled body in `mh_policy`,
the scratch tenants' erasure in the deletion ledger and the audit log under their own names,
and embeddings in the embedding cache. `--no-gate` writes the one event and nothing else.

A report with **no evidence** says so: when the window holds no record of the layer, no probe
could be asked and no suite was replayed, `outcome` is `no_evidence` and the report is not a
pass. `outcome` is `gate_failed` when the gate would refuse the candidate, else `evaluated`.

### The report

`--json` and `POST /v1/policies/dry-run` return the report:

| Field | |
|---|---|
| `layer`, `name`, `spec_hash` | the candidate; the hash is the one a proposal of the same spec is stored with |
| `current`, `candidate` | the compiled policy the layer's callers run under now, and would run under (`draft-…`, `layers-…`) |
| `settings` | the settings that differ between the two |
| `conflicts` | the [conflicts](#conflicts) with other layers |
| `outcome` | `evaluated`, `gate_failed` or `no_evidence` |
| `coverage` | `since`, `until`, `limit`, `records_read`, `records_examined`, `records_other_layers`, `reevaluable`, `not_reevaluable` and `not_reevaluable_reasons`, `skipped` (what a bound cut), `notes` (what no dry run covers), `embedder` |
| `writes` | `changed`, `would_refuse`, `would_review`, `would_redact`, and `changes`: per `class`, `from` and `to`, the `count` and a `sample` of record ids with their kinds |
| `recall` | `probes` and their `sources`, `changed`, `dropped`, `added`, `reordered`, `errors`, and `differences`: per probe its `source`, `subject`, the ids `dropped` and `added`, `moved` |
| `gate` | `status` (`passed`, `failed`, `not_run`, `error`), `reason`, and the gate's `report` with every metric it compared |

**Content.** The report holds ids and kinds, not text. `--show-content` adds the start of each
sampled record. Over REST it needs `memory:read` beside `policy:propose`, and a record is
shown only if the caller's own access decision lets it read that record (its labels, kinds and
scope); the text of a recorded query is shown only to the operator on the command line. The
audit event lists the records whose content was shown (`content_shown`).

### With the proposal

A version shows the newest dry run of its spec: `dry_run` on the spec record (`GET
/v1/policies`, the answer of a proposal), and a line in `memhouse policy status`, `policy show`
and before every `policy approve`:

```text
$ memhouse policy approve 4 --approver "Dana Reviewer"
dry run 3 h ago by cli:ada: 1840 records examined (13 not re-evaluable), 131 would change (58 refused, 41 to review, 32 redacted further); 7 of 50 probe recalls differ; gate passed
✓ v4 approved by Dana Reviewer and active for tenant default: policy-v4-41c0d2aa9b17
```

The dry run is found by the spec's hash, so it counts for a proposal made before or after it,
and not for a spec that was edited since. It is not stored with the version: it is the dry
run's audit event, read when the version is.

### Requiring a dry run

```toml
[policy]
require_dry_run = true         # default false
dry_run_max_age_secs = 86400   # default: a day
```

With `require_dry_run`, an approval is refused (`409`, audited as `policy.reject` with the
reason `no_dry_run`) unless the spec has a dry run younger than `dry_run_max_age_secs`. Any
dry run of the spec counts, whatever it found: the option makes sure the approver had a
report, and reading it stays the approver's work. A template install approves its package's
policy under another name than the package's `policy.yaml` has, so it cannot be dry-run
beforehand: keep the option off for a tenant that installs templates, or approve the policy
with `memhouse policy`.

## Versions and provenance

A compiled policy has a version derived from its contents:

- `gov-<hash>`: the default policy, compiled from the configuration alone;
- `policy-v3-<hash>`: approved spec v3, compiled under the governance in force when it was
  activated;
- `draft-<hash>`: a spec that was only validated (never stamped on anything);
- `layers-<hash>`: the tenant's policy with a team's or agent's [layer](#how-layers-merge)
  merged over it.

Equal policies get equal versions on every node. Each compiled policy is kept in `mh_policy` before
any record carries its version, and exported with the Memory Format. Every record's
`provenance.policy_version`, every write and recall span (`memhouse.policy_version`) and every
recall explanation names the version that admitted or ranked it. Explanations are replayed with the
weights of the version they ran under.

## REST API

| Operation | Permission |
|---|---|
| `GET /v1/policies`: the running policy, versions, history and the tenant's layers; with `?team=` or `?agent=`, that layer's | `policy:read` |
| `POST /v1/policies/validate` `{"spec": {...}}`: compile, store nothing; `conflicts` lists those with other layers | `policy:read` |
| `POST /v1/policies/diff` `{"from": "default", "to": "v3"}` or `{"spec": {...}}`, with `team` or `agent` for a layer | `policy:read` |
| `POST /v1/policies/draft` `{"text": "...", "team": "...", "no_llm": false}`: a spec [drafted from plain language](#authoring-in-plain-language), for review; stores nothing (preview) | `policy:propose` |
| `POST /v1/policies/dry-run` `{"spec": {...}, "since_secs": 604800, "limit": 2000, "queries": [...], "subjects": [...], "gate": true}`: the [dry run](#dry-run) of a spec; `show_content` also needs `memory:read` (preview) | `policy:propose` |
| `GET /v1/policies/conflicts` (`?team=`, `?agent=`): the conflicts between the active layers (preview) | `policy:read` |
| `GET /v1/policies/effective?principal=ID` (or `?team=&agent=`): the merged policy and where each setting is from (preview) | `policy:read` |
| `POST /v1/policies` `{"spec": {...}, "note": "..."}`: propose; the spec's `scope` names its layer | `policy:propose` |
| `POST /v1/policies/{version}/approve` (`?accept_conflicts=true`): the caller is the named approver | `policy:approve` |
| `POST /v1/policies/rollback` `{"to": "v2"}` (or no `to`), with `team` or `agent` for a layer | `policy:approve` |

Admin keys carry all three permissions. The permissions are the tenant's: whoever may propose
or approve the tenant's policy may propose or approve any of its layers, and no permission lets
a layer loosen the one above it. The schemas are in [`api/openapi.json`](../api/openapi.json).
Over REST the spec is JSON with the same fields as the TOML above.

## When governance changes

Governance can change after a policy was approved, for example when an operator adds `email` to
`[governance] redact`. The active spec might then loosen the new governance. In that case it stops
running and the default policy runs instead, because governance always wins. The engine logs an
error, and `memhouse policy status` and `GET /v1/policies` show a warning. Propose a new version, or
roll back to one that compiles. Rolling back to a version that no longer compiles is refused.

## Limits of v1

- A [template package](templates.md) can bring a policy: installing it proposes and approves
  the package's policy as the tenant's next version, at the org layer, under the operator's
  name and through the same compiler and regression gate, and a template rollback activates
  the policy that ran before. An install that would override settings of a team's or agent's
  layer is refused like any such approval; `memhouse template install` has no
  `--accept-conflicts`, so change the layer first, or propose and approve the package's policy
  with `memhouse policy`.
- Layers: a principal has one team; there is no layer above the tenant and none per user or
  session. Retention is the org layer's. Policy permissions are per tenant, not per layer.
  Background work without a caller, and the choice of who may commit a candidate of a type
  (`types.<kind>.access.approver`, read when a candidate is reviewed), follow the tenant's
  policy, not the layer of the record's author. A principal that changes teams is under its
  new team's layer within 2 seconds.
- [Plain-language authoring](#authoring-in-plain-language): the check of a draft against its
  text is about coverage (every sentence accounted for, every change explained), not about
  meaning, which is the reviewer's. The built-in phrasings are English and few; other
  languages and anything less plain need a model. The quality of a real model's drafts has
  not been measured: the author was built and tested with scripted stand-ins. A draft is one
  request, not a conversation: to refine one, change the text and draft again. A draft is
  proposed with its origin only from the command line (`--from-draft`). The console has no
  page for it.
- A [dry run](#dry-run) evaluates stored traffic: it cannot show a write the running policy
  refused, nor what an already redacted text held; it does not re-run deduplication or
  supersession for stored records; it reads writers as the principals are now. It is one
  request, bounded in records, probes and time, not a job that can be resumed. The console has
  no page for it.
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
