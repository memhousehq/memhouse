<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Policies

A **behaviour policy** says how MemHouse treats one tenant's memory: which kinds may be written,
how the write gate admits them, how long they are kept, what is redacted, which labels are never
read, and how recall ranks. It is a structured spec in TOML or JSON. The engine runs a policy only
after a named person has approved it, can always say which version admitted a record, and can roll
back to an earlier version without a restart (requirements POL-01, POL-03, POL-04, POL-08,
GOV-03). A tenant's policy can have a [layer per team and per agent](#layers-tenant-team-agent)
under it, which may only tighten it (POL-06).

## Contents

- [Precedence: a policy can only tighten governance](#precedence-a-policy-can-only-tighten-governance)
- [The spec](#the-spec)
- [Layers: tenant, team, agent](#layers-tenant-team-agent)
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
validate ──► propose (v3, proposed) ──► approve --approver "Dana" (v3 active) ──► rollback (v2 or default active)
```

| Command | What it does |
|---|---|
| `memhouse policy validate FILE` | Compiles a spec against the configuration. For the tenant-wide policy it needs no database, so it can run in CI; a team's or agent's spec is also compared with the layers above it, which are in the database. |
| `memhouse policy propose FILE [--note TEXT]` | Stores the spec as the tenant's next version, `proposed`. It does not run. |
| `memhouse policy diff --to v3` | Lists the settings that differ between the running policy and v3. Also `diff FILE` for an unstored spec, and `--from` to compare other versions. |
| `memhouse policy approve 3 --approver "Dana Reviewer"` | Records the approver, compiles the spec again under the governance in force now, and activates it. With `--accept-conflicts` also when it [overrides settings of lower layers](#conflicts). |
| `memhouse policy rollback --approver "Dana Reviewer" [--to v2\|default]` | Activates the policy that was active before the current one, or the named one. Only approved versions and the default can be activated. |
| `memhouse policy status` | Shows the running policy, every version with its proposer and approver, and the activations, newest first. |
| `memhouse policy show [3]` | Prints a stored spec as TOML, or with no version the running compiled policy as JSON. |
| `memhouse policy conflicts` | Lists every field two active [layers](#layers-tenant-team-agent) set differently, with the winning rule. |
| `memhouse policy effective --principal ID` | Prints the merged policy of a principal and the layer each setting comes from. |

All of them take `--tenant` (default: the configured tenant), and `--team` or `--agent` for a
[layer](#commands-for-layers). Every change writes an audit event: `policy.propose`,
`policy.approve`, `policy.rollback`, or `policy.reject` for a refusal. Each names its `layer`
(`org`, `team:<id>`, `agent:<id>`) and lists the conflicts found (field, layers, rule and
winner; the values stay in the specs); an approval that accepted conflicts lists them as
`accepted_conflicts`.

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
- Plain-language authoring (POL-02) and dry runs against recent traffic (POL-05) come in G24.
- An approver is a name: the authenticated principal over REST, `--approver` on the CLI. The
  engine doesn't require the approver to differ from the proposer. Enforce that through who holds
  `policy:approve`.
- Retention runs for the configured tenant (`memhouse retention`, and hourly in `memhouse serve`).
