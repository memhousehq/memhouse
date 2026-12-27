<!-- SPDX-License-Identifier: LicenseRef-MemHouse-Commercial -->
# Policy layers

A tenant's [policy](../../docs/policy.md) can have a layer per team and a layer per agent, merged
for each caller (POL-06). A lower layer can only tighten what governs, and every field that two
layers set differently is reported with the rule that decides it.

Layers need the program `memhouse-ee`, which is `memhouse` with the features of this directory
([how to build it](../README.md#building-and-testing)). It runs on the same database, with the same
configuration.

- [The three layers](#the-three-layers)
- [How layers merge](#how-layers-merge)
- [Conflicts](#conflicts)
- [Commands](#commands)
- [REST](#rest)
- [Going back to the open source build](#going-back-to-the-open-source-build)
- [Before the first layer](#before-the-first-layer)

## The three layers

A tenant's policy has up to three layers:

| Layer | Its spec says | Applies to |
|---|---|---|
| **org** | `[scope] tenant = "default"` | every caller of the tenant. This is the [tenant-wide policy](../../docs/policy.md) of the open source engine, and what a [template package](../../docs/templates.md) installs |
| **team** | `[scope] tenant = "default"`, `team = "support"` | the principals whose `team` attribute is `support` (`memhouse principal add … --team support`, or `team` in `PUT /v1/principals/{id}`). A policy layer knows a team by its id without spaces around it. A principal's `team` itself is stored exactly as given (an empty one is no team): it is also the principal's scope for record access, compared exactly with the team on records. The trimmed id is computed from the stored value wherever a layer is looked up, reported or held to by a commit. So principals whose stored teams are `" support "` and `"support"` run under the same layer, `team:support`, and are still two teams to record access: neither reads the other's team-scoped records. A team of spaces only names no layer |
| **agent** | `[scope] tenant = "default"`, `agent = "agent:support-bot"` | the principal with that id |

"Org" is the tenant: MemHouse has no level above a tenant. A principal has one team, so a caller
is under at most three layers (org, its team's, its own), and two team layers never apply to
one request. A layer is an ordinary spec: it is validated, proposed, approved (the
[regression gate](../../docs/evaluation.md#the-regression-gate) compares what its callers would run under
with what they run under now: the tenant's policy with the layer's active version, not the
tenant's policy alone), activated and rolled back like the tenant's policy, with its own
activations. Version numbers
are the tenant's, over all its layers, so `v7` names one spec.

## How layers merge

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
| `types.<kind>.gate` | **strictest**: the gate order of [per-type sections](../../docs/policy.md#per-type-sections) (`explicit` is not replaced by `full`) | choose a stricter gate |
| `types.<kind>.access.approver` | **strictest**: `admin` over `reviewer` | require an administrator. It binds the reviewers under the layer, not the records its members write |
| `ranking.*`, `write_gate.dedup_threshold`, `write_gate.corrections`, `types.<kind>.access.partition` | **most specific**: agent, then team, then org | set its own value |
| `retention.*`, `types.<kind>.retention_days`, `types.<kind>.ttl_secs` | **org only** | not set them: a team's or agent's spec with retention does not compile. Retention runs for the tenant over records, not for a caller; for one team's or agent's records use [`[[retention.scopes]]`](../../docs/policy.md#retention-per-type-and-scope) in the tenant's policy |
| `recall.org_subjects`, `types.commitment.hold_until_fulfilled` (with `default_due_days` and `manual_fulfilment`) | **org only** | not set them: which subjects are the organisation's, and whether commitments wait for their connector, is one answer for the tenant |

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
was kept is not checked again. A queued record, or a round of a conversation, with a label that a
layer has denied since is rejected in the same way. The rejected record is marked (`rejected_for`
in its metadata, with the setting; the key is the engine's own, and one a caller sends is dropped
at admission), and does not answer a later write of the same content as its duplicate: once the
policy allows the write, it is written as a new record. Records rejected for another reason
(what they hold, where they come from) are still returned as the duplicate, since the same
content would be rejected again. A queued round of a conversation (`ingest`) is **not**
checked again by the worker for its length: admission cuts a round to the limit in force then instead of
refusing it, and cutting it again later would change the content its hash is of, so a round
queued under a higher limit is stored at the length it was admitted with. A layer follows the
authenticated principal. If the principal's
team cannot be read (the store fails), the operation fails with the store's error instead of
running under the tenant's policy without the team's layer, and the failure is not remembered:
the next operation asks again. The tenant's policy and the layers over it are read together, so
an operation never runs under one from before an activation and the other from after it. A write
that a worker has already begun to process when a layer is activated is finished under the policy
it began with, like a request that is being answered at that moment. That holds also when the
worker takes so long that another one takes the write over: the first of the two to store it
decides, and that can be the one that began under the older policy. A write processed after the
activation is checked against the new policy: at once on the server that activated it, and on
another server within the policy cache's refresh interval, two seconds, during which a worker
there can still finish a write under the policy it has in its cache.
Background work that has no caller (enrichment, retention, staleness) runs under the tenant's policy.

**A caller can't manage its way out of its layer.** A caller that may manage principals and API keys
(`principal:manage`) and runs under a layer itself manages only principals the layer holds too:

- under its team's layer, principals of the same team, and it can't move them, or itself, to
  another team or to none, nor take a principal of another team, or of none, into its own;
- under a layer of its own, itself alone.

Managing is: changing or disabling the principal, creating, rotating and revoking its keys, and
issuing a token for it. A user that may only issue tokens (`token:issue`) is held to the same rule
for the agents it names. An agent's own token request, for itself, is not managing: the token acts
as the agent, under the agent's layers. Anything else is `403 forbidden`. If the caller or the principal is moved
to another team while any of these is being done, it is refused with a conflict and changes
nothing: no key or token is handed out. A move ends no credential the principal has already: a
key or a token acts as its principal, under the layers the principal is under at the time of each
request, so whoever moves a principal revokes the keys the old team should not keep. A caller under no layer, and the operator's own commands
(`memhouse principal`, `memhouse key`), are not limited.

## Conflicts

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
$ memhouse-ee layers validate support.toml --team support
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

The conflicts found at a proposal are answered with it and named in its `policy.propose` audit
event. They are not stored with the version: `memhouse-ee layers show 7` compares the version with
the layers as they are active now, so the approver reads what an approval would meet. Approval
compiles and compares again.

Whether a spec is `refused` is decided against what runs above its layer (the effective
policy there); which layers it is reported against, and with which values, is by what each
layer declares. Where no single declared value shows the loosening (the value that runs
above the layer is one several layers combine into), the refusal is an entry of its own with
`upper: "combined"` and that running value as `upper_value`; the pairs of declared values
stay as they are.

A redaction category counts as on in a layer that lists it in `redaction.categories` or
gives it an action in `redaction.actions`. With the tenant listing `["secret", "card"]`, a
team's spec that lists `["secret"]` and sets `card = "reject"` tightens and is accepted; the
same spec without the action leaves `card` off and is refused. The report shows the lists
as written.

A pair's `effective` is the field's value in the compiled policy, exactly as `fields` of
`layers effective` shows it: a list is in the compiler's order (sorted where the compiler
sorts it), not in the order a spec wrote it.

The reports of the active layers (`memhouse-ee layers conflicts`, and the `conflicts` of
`layers effective`) have every pair of layers that set a field differently: with a team's layer
between them, the tenant's value and the agent's are a pair of their own. A pair carries its
two declared values and the rule between the two. Its `winner` and `effective` are what runs
for the caller the report is for: in `layers effective` for an agent, every pair (the
tenant's and the team's too) shows the layer and the value of the agent's merged policy, so
with `ranking.default_k` 8 for the tenant, 12 for the team and 4 for the agent, all three
pairs say the agent wins with 4, and the same tenant and team pair says the team wins with
12 in `layers effective --team support`. `memhouse-ee layers conflicts` shows each pair as it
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
checked it, the command answers `409` and changes nothing. An approval in a **team's** layer is held
to the teams of all agents with an active layer in the same way, since they decide which overrides
need the acknowledgement. A team's or agent's layer reset to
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
this as `overridden`. `memhouse-ee layers approve` then refuses the version (`409` over REST,
audited as `policy.reject` with the reason `overrides_lower_layers`) until the approver passes
`--accept-conflicts` (`?accept_conflicts=true`):

```text
$ memhouse-ee layers approve 4 --approver "Dana Reviewer"
error: policy v4 is not approved: it overrides 1 setting of the layers under it:
  - write_gate.max_content_chars: org sets 1500, team:support sets 2000; org wins (overridden), effective 1500
Change those layers, or approve with `memhouse-ee layers approve --accept-conflicts` (`accept_conflicts=true`): the stricter value of the tenant's policy then wins and they are shown as overridden
```

The approval's audit event lists what was accepted. From then on the stricter upper value runs
for the lower layer's callers, and `memhouse-ee layers status` shows the lower layer with its
overridden settings.

**Which lower layers an approval looks at** does not depend on who is in which team at that
moment, because a principal can be moved to another team later without any policy command:

- The **tenant's policy** is compared with every active team layer and with every active
  agent layer directly. An agent's layer is not looked at through its team's: where the team
  is stricter than both, the tenant's new value still overrides the agent's as a pair, the
  proposal reports it, and the approval needs `--accept-conflicts` for it. (A
  [template](../../docs/templates.md) install, which cannot accept conflicts, is refused in that case.)
- A **team's layer** is compared with every active agent layer of the tenant. For an agent
  that is in the team, an override needs `--accept-conflicts`. For an agent that is not, the
  override is reported with `potential: true` ("applies if the agent is or becomes a
  member"), and written into the `policy.approve` event's `conflicts`,
  and needs **no** acknowledgement: nothing is overridden until the agent joins.

So a later move between teams never brings an override into force that the approval of the
upper layer did not report, for every agent layer that was active when that approval was
made, and the layers' activations are everything an approval of the tenant's policy depends
on.

The limit of that: a team's approval can only report the agent layers that exist then. An
agent's layer that is approved **later**, while the agent is outside the team, is checked
against the tenant's policy only (the team is not above it at that moment), so no approval
of the team's layer has it in its audit event, not even as `potential`. If the agent is then
moved into the team, the team's stricter values override the agent's looser ones all the
same (the merge never loosens), and `layers conflicts`, `layers status` and `layers effective` show it, but no approval reported that override beforehand.

**What a move between teams is not checked for.** Moving a principal (`memhouse principal
add … --team`, `PUT /v1/principals/{id}`) is not a policy command. The principal runs under
the strictest merge of its new layers within the policy cache's refresh interval, two
seconds: at once on the server node that handled the `PUT` (it forgets the team it
remembered for the principal), and within the interval on every other node, which remember a
caller's team between two reads of the layers. A move made with `memhouse principal add` is
written by the CLI's own process, so every server sees it within the interval. From then on
every governance setting of the new team's layer holds for the principal, whatever its own
layer says, and `layers conflicts`, `layers status` and `layers effective` show what is
overridden. (The scope the principal's credentials may name for record access follows the
credential cache: up to 5 seconds, as for a revoked key, see [governance](../../docs/governance.md).) What a move is not is a review: an agent's own layer that is looser than its
new team's is overridden without an approval asking for it (the team's approvals recorded it
as `potential` if the agent's layer was active then, see above); tuning settings follow the most specific layer as always; and the
combination of the agent's layer with its new team's was not replayed by the regression gate
(see [the gate and layers](../../docs/evaluation.md#the-regression-gate)). Serialising principal updates
with every policy approval of the tenant is not done; the one point where a move would change
what a command decided, a command in the agent's own layer, is checked inside its commit as
described above. On Postgres a principal update takes the tenant's policy lock, so it is
whole before that check or waits for the commit; on Lite the database has one writer. A rollback of an
upper layer is not held up this way: it activates at once, and its audit event names what it
overrides. A version that would loosen the layers above it can't be activated by a rollback of
its own layer either.

**When the configuration changes under a layer** (a restart with stricter governance, or with
another ranking), an approved layer may no longer compile. Of the tenant's policy, the settings
that still compile run, as [without layers](../../docs/policy.md#when-governance-changes), and the
other layers are merged over them. A team's or an agent's layer never loses its restrictions for
that:

1. A governance setting that is now looser than the configuration runs with the configuration's
   value; lists the layer extends (`denied_labels`, `redaction.categories`) keep its entries and
   gain the configuration's.
2. If it still does not compile, because tuning settings are invalid together (such as both search
   weights at 0), its tuning is left out and its governance settings stay.
3. If that is not enough either (it allows only languages the server no longer reads, or names a
   redaction category that only a newer version knows), the requests
   of the layer's callers are refused with `403 forbidden` until the layer is replaced or rolled
   back. Callers it does not apply to are not affected.

A team's or an agent's layer with a field that this version does not have, because a newer one
approved it, can't be read at all. What it forbids is then not known, so every request of the tenant
that needs a policy is refused, not only those of the layer's callers. Upgrade every process before
you approve such a layer.

Each of the three cases logs an error, and the status and the conflict report carry a warning that
says which one it is.

## Commands

`--team <id>` or `--agent <id>` names the layer; with neither, a command is about the tenant's
policy. `--tenant` names another tenant than the configured one. A spec may name its layer itself, in
`[scope]`; a flag that names another layer than the spec is an error.

| Command | What it does |
|---|---|
| `memhouse-ee layers status` | What runs in the layer, its versions and its activations; for the tenant's policy, also every layer under it |
| `memhouse-ee layers validate FILE` | Compiles a spec over the other layers, stores nothing |
| `memhouse-ee layers diff --to v3` | Lists the settings that differ from what runs in the layer. Also `diff FILE`, and `--from`. `default` is the layer removed; a version of another layer is refused |
| `memhouse-ee layers draft --text TEXT` | Drafts a spec from a policy in [plain language](policy-authoring.md), for review. Also `--file`; stores and activates nothing |
| `memhouse-ee layers dry-run FILE` | What the spec would have done with recent writes and recalls, and whether the regression gate would pass it ([policy dry run](policy-dry-run.md)) |
| `memhouse-ee layers propose FILE [--note TEXT]` | Stores the spec as the tenant's next version, `proposed`. Also `--from-draft draft.json` |
| `memhouse-ee layers approve 3 --approver "Dana Reviewer" [--accept-conflicts]` | Approves the version and activates it in its layer |
| `memhouse-ee layers rollback --approver "Dana Reviewer" [--to v2\|default]` | Activates the version that was active before, or the named one; `default` removes the layer |
| `memhouse-ee layers show 3` | Prints a stored version, its newest dry run, and its conflicts with the layers active now |
| `memhouse-ee layers conflicts` | Every pair of active layers that set a field differently |
| `memhouse-ee layers effective --principal agent:support-bot` | The merged policy of a principal, with the layer each setting comes from. Also `--team` and `--agent`, and `--json` for the whole policy |

`memhouse-ee policy …` stays what `memhouse policy …` is: the tenant-wide policy alone. An approval
with it is compared with the layers too, and refused if it overrides one of their settings.

```text
$ memhouse-ee layers effective --principal agent:support-bot
tenant default, team support, agent agent:support-bot: running layers-0311c0aa0dd9
layers: org v1, then team:support v2, then agent:agent:support-bot v3

settings a policy layer decides (the rest is the configuration's; --json prints all):
  ranking.default_k                            4                            agent:agent:support-bot
  recall.denied_labels                         ["hr","legal"]               team:support
  write_gate.max_content_chars                 2000                         team:support
```

## REST

These routes are in addition to the [open source API](../../docs/api.md), and not in
`api/openapi.json`. `team` and `agent` are query parameters of a `GET` and fields of the body of
`diff` and `rollback`.

| Route | Permission |
|---|---|
| `GET /v1/policy-layers`: the status of a layer | `policy:read` |
| `GET /v1/policy-layers/{version}` | `policy:read` |
| `GET /v1/policy-layers/conflicts` | `policy:read` |
| `GET /v1/policy-layers/effective?principal=…` | `policy:read` |
| `POST /v1/policy-layers/validate` `{"spec": {...}}` | `policy:read` |
| `POST /v1/policy-layers/diff` | `policy:read` |
| `POST /v1/policy-layers/draft` `{"text": "...", "team": "support"}`: a [draft](policy-authoring.md) from plain language | `policy:propose` and `policy:read` |
| `POST /v1/policy-layers/dry-run` `{"spec": {...}, "since_secs": 604800, "queries": [...]}`: the [dry run](policy-dry-run.md) | `policy:propose`, and `memory:read` with `show_content` |
| `POST /v1/policy-layers` `{"spec": {...}, "note": "..."}`: propose | `policy:propose` |
| `POST /v1/policy-layers/{version}/approve[?accept_conflicts=true]` | `policy:approve` |
| `POST /v1/policy-layers/rollback` `{"team": "support", "to": "v2"}` | `policy:approve` |

## Going back to the open source build

The open source build stores the layers but can't merge them. It refuses the requests of a tenant
that has a layer active, because running them under the tenant's policy alone could allow what the
layer forbids. Turn the layers off first, with either program:

```bash
memhouse policy drop-layers --approver "Dana Reviewer"
```

Every layer turned off has its `policy.rollback` audit event, and the versions stay stored. The
command ends with success only when no layer is active any more; if layers are activated while it
runs, it says so and is run again. It does not keep a layer from being activated after it ended, so
let nobody approve layers from before you run it until the open source build has taken over.

Until then the open source build also refuses to change the tenant's policy (an approval, a
rollback, a template command): it can't say what the change would override.

## Before the first layer

Layers came with schema version 17. A process of an older version that is still running when the
database is upgraded does not know them: it takes the tenant's newest activation, a layer's
included, for the policy of every caller. Stop every process older than version 17 **before you
approve the first layer**. `drop-layers` is the way back to the open source build of this version,
not to an older one: an older build refuses the database whatever layers it has, so going back
further means restoring the backup taken before the upgrade.
