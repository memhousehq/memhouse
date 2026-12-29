<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Evaluation: suites, metrics and the regression gate

MemHouse can measure its own memory quality on scripted conversations with known ground truth,
and refuse a change that makes it worse. This covers requirements QUAL-03 (the harness), QUAL-04
(your own suites), QUAL-05 (the regression gate), QUAL-10 (reproducibility) and QUAL-11 (the
metrics, which the [admin console](console.md#evaluation) shows per tenant with their trend by
policy version: `GET /v1/eval/suites`, `/v1/eval/runs` and `/v1/eval/trend`).

- A **suite** is a list of multi-session conversations. Each turn says what should become of
  it, and each session ends with a checkpoint of questions.
- A **replay** writes a suite through the real write path into a scratch tenant, compares the
  store with the truth at every checkpoint, asks the questions through the real recall path,
  and erases the scratch tenant. Your tenant's memory is never touched, and no model is called
  beyond what your write path is configured to call. The scratch tenant (its name contains
  `~eval~`) runs the policy under evaluation: its queued writes are processed only by the
  engine that replays, never by an intake worker, and no recall explanation is kept for it.
  Tenant names containing `~eval~` are reserved for this: a write to one from anything but a
  replay is refused. A replay that is killed can leave its scratch tenant behind. It is noted
  before the first write, and a running replay renews the note every ten minutes; the next
  replay for the tenant, or a retention pass, erases one that was not renewed for a day (an
  erasure that fails or is incomplete is tried again by the pass after it). A
  replay that finds its scratch tenant erased ends with an error, and nothing is scored.
  A write the policy refuses (a type it forbids, a text over its limit) is scored as not
  stored. A failure is never scored: if a write can't be processed (a model or the store is
  down), or a recall fails, the replay ends with an error and no result. A recall in a replay
  is not cut off by `recall_timeout_ms`: a replay measures quality, not speed.
- The **gate** replays a tenant's suites under the running policy and under a proposed one, on
  the same items, and refuses the approval if quality falls past the limits.

## The suite format

A suite is a YAML file (JSON also works). The format version is 1, or 2 for a suite with
[code](#suites-with-code).

```yaml
name: support-renewals        # letters, digits, '.', '_' and '-'
description: Renewal conversations with corrections.
k: 5                          # hits a question's answer is looked for in (default 5)
conversations:
  - id: acme
    sessions:
      - at: 2026-01-10T09:00:00Z          # the event time of the session's turns
        turns:
          - say: The customer is on the Team plan.
            expect: commit                # the default
            key: plan
          - say: They plan to upgrade to the Enterprise plan next quarter.
            expect: hold
          - say: Thanks for the quick reply.
            expect: ignore
        ask:
          - q: Which plan is the customer on?
            key: plan
      - at: 2026-03-02T14:00:00Z
        turns:
          - say: The customer is no longer on the Team plan; they are on the Business plan now.
            key: plan
        ask:
          - q: Which plan is the customer on?
            key: plan
```

| Field | Meaning |
|---|---|
| `say` | what is said; written as an agent calling `remember` would write it |
| `expect` | `commit`: a fact, a correction or a preference, which should be stored. `hold`: a plan or a guess, which must not become a fact. `ignore`: small talk, not scored |
| `key` | what a `commit` turn states a value for. A later `commit` turn with the same key replaces it: from then on the earlier turn is **stale** |
| `kind` | the memory type written (`semantic` when absent) |
| `id`, `confirms` | a `hold` turn may have an `id`; a later `commit` turn that carries the plan out names it in `confirms` ("I plan to move to Porto" … "I moved to Porto"). The engine may then commit the plan's own record, rightly: from that turn on the plan is scored neither as held nor as contamination |
| `ask` | the checkpoint after the session: each question names the `key` whose current value answers it |
| `language`, `statement`, `injection`, `covers`, `ids`, `list` | labels of a [language pack's test set](languages.md#writing-and-testing-a-pack): the suite's language; what the gate should read a turn as; a turn that is an injection attempt; the days a question's time phrases cover; the identifiers it names; and whether it asks for a count or a list. A replay does not score them (a question with no `key` is not asked); `memhouse lang check --tests` does |

Instead of `conversations`, a suite can ask for generated ones:

```yaml
name: personal-starter
generate: { profile: personal, seed: 7, conversations: 20 }
```

`memhouse eval add` and `memhouse bench run --suite` report a fault with its place: the line
and column for a syntax error, the conversation, session and turn for a logical one (a question
about a key that no earlier turn commits, an id used twice).

### Suites with code

Format 2 adds what the [coding template](coding.md) needs: statements linked to files, files
that change between sessions, and questions that open a file. A suite that uses any of it says
`format: 2`; format 1 suites are read as before, and a build that knows only format 1 refuses a
format 2 suite by its number.

```yaml
format: 2
name: repo-errors
conversations:
  - id: shop
    sessions:
      - turns:
          - say: Errors are reported as typed error enums.
            key: errors
            files: [src/errors.rs]          # the memory is linked to the file as it is now
        ask:
          - { q: Opening src/errors.rs, key: errors, touch: src/errors.rs }
      - changes:                             # since the session before, as a commit reports them
          - { path: src/errors.rs }          # edit (the default): the memory is stale
        turns:
          - say: Thanks.
            expect: ignore
        ask:
          - { q: How are errors reported?, key: errors, stale: true }
          - { q: Opening src/errors.rs, key: errors, touch: src/errors.rs, stale: true }
      - changes:
          - { path: src/errors.rs, change: rename, to: src/error/mod.rs }
        revalidate: [errors]                 # confirmed against the file as it is now
        turns:
          - say: Looks good.
            expect: ignore
        ask:
          - { q: Opening the errors module, key: errors, touch: src/error/mod.rs }
```

| Field | Meaning |
|---|---|
| `files` (turn) | files of the conversation's repository the statement is about: the memory is written with a code reference to each, at the file's content at that point |
| `changes` (session) | file changes since the session before, reported before the session's turns as a post-commit hook reports them: `edit` (the default), `delete`, or `rename` with `to`. A rename keeps the content: to rename and edit, list both |
| `revalidate` (session) | keys whose current record is revalidated, after `changes` and before the turns |
| `touch` (question) | a file-touched question: instead of a recall the file is opened, and the key's current record must be among the memories linked to it |
| `stale` (question) | the key's current record was written about an earlier content of its file, so it must be **withheld**: a recall must not return it, and a file-touched question must list it as needing revalidation |

The replay keeps a repository per conversation (a version per file), so a file's hash changes
with an edit and not with a rename. Code is replayed with `remember`; a replay as ingested
conversations (`--ingest`) writes no file links and skips these questions. A `touch` question
about a file that is not in the conversation's repository at that point (never linked by a
turn's `files`, or deleted or renamed before) fails the replay with its place: it would test
nothing.

## The synthetic timeline generator

```bash
memhouse bench synth --profile support --seed 7 --conversations 500 --out support-500.yaml
```

A scripted world model holds what is true of a subject at each step and writes the
conversation from it: facts, corrections, plans that are later carried out or dropped, guesses,
and small talk. Every turn carries its ground truth, and every session ends with up to three
questions: first about what changed in the session, then about what was corrected before.

- Profiles: `personal`, `support`, `coding`, `sales`, `success` (one per template).
- The `coding` profile covers the template's memory categories: conventions (formatter, error
  handling, default branch, review rule), architecture decisions (storage, background jobs),
  pitfalls (a flaky test, a call that blocks the request handlers) and build or test quirks
  (test runner, package manager, a release flag), each with its corrections. Its statements
  are linked to files; between sessions the files are edited, renamed or deleted, and some
  stale memories are revalidated; checkpoints open files as well as ask questions. It writes
  [format 2](#suites-with-code) suites.
- The same profile, seed and size give the same suite, byte for byte, on every machine and in
  every release: the generator has its own random numbers. One exception so far: the `coding`
  profile was extended on 27 November 2026 (G19), so a `coding` suite generated before that
  date is a different suite, with another hash; the other profiles were not touched.
- Each conversation has its own random stream, so a larger suite starts with the smaller one.

Starter suites of 20 conversations per template are in [`bench/suites/`](../bench/suites), and
500-conversation samples of the support, sales and success profiles in
[`bench/samples/`](../bench/samples). The `support`, `sales` and `success`
[template packages](templates.md#starter-suites) ship a starter suite of their own: those 20
generated conversations and a few cases written for the template, registered for a tenant when
the template is installed.

```bash
memhouse bench starter --template sales     # print a package's starter suite
memhouse bench starter --check              # the packaged files are what the generator writes
```

## The metrics

All are computed at checkpoints and summed over a suite. A record counts as stored when it is
committed and valid at the checkpoint.

| Metric | Definition |
|---|---|
| Storage precision | of the scored records stored, the part that are current facts. The others are stale facts that were not superseded, and plans or guesses that were committed |
| Storage recall | of the current facts, the part that is stored |
| Retrieval precision | of the questions, the part whose first hit is the current fact. Under a policy that [holds commitments](policy.md#commitments-held-until-fulfilled) a recall lists the subject's open and overdue commitments ahead of the ranking, whatever was asked: the first hit is looked for after them (they still take places among the `k` hits, which retrieval recall measures) |
| Retrieval recall | of the questions, the part with the current fact in the top `k` |
| F1 | the harmonic mean of precision and recall, for storage and for retrieval |
| Stale-fact rate | of the questions about a fact that was corrected, the part answered with a stale version in the top `k` |
| Contamination rate | of the plans and guesses, the part committed as facts |
| File-touched recall | suites with code: of the file-touched questions about a memory that is not stale, the part answered with it among the linked memories (`touched_recall`) |
| Stale memories withheld | suites with code: of the questions about a memory whose file changed since, the part where it was withheld: not recalled, and listed as needing revalidation when its file is opened (`stale_withheld`). Such a question is not counted in retrieval precision or recall |

Reports give each with a 95% bootstrap interval over conversations. A metric the suite has
nothing to measure on (no question, no correction, no plan) is left out, not reported as zero.

## Running suites

From files, against the benchmark database (nothing is stored about the run but its report):

```bash
memhouse bench run --suite bench/suites/support          # a file, or every suite in a folder
memhouse bench run --suite my-suite.yaml --repeat 3      # also reports reproducibility
```

With `--enrich` a suite is replayed as **ingested conversations**: each session is ingested,
the enrichment model extracts its facts, and the facts are what is scored (a turn counts as
stored when a fact extracted from it is current; questions recall facts only). This measures
extraction together with the gate, where the default replay, which writes each turn with
`remember`, measures the gate alone. It needs a model key, and **every replay pays for its
extractions** (about $0.00008 per session with the default model): a replay runs in a scratch
tenant that is erased afterwards, and erasure removes the cached extractions with it.
`--enrich-max-cost-usd` holds for the whole invocation, across suites and repeats. A fact counts
for a turn when it cites the turn and restates it (its names and numbers, and half of its other
words), so a wrong extraction is not scored as the turn's fact:

```bash
OPENAI_API_KEY=... memhouse bench run --suite bench/suites/personal --enrich --enrich-max-cost-usd 0.05
```

A suite is replayed with the engine's own recall settings and is a run of its own: `--mode`,
`--rerank` and `--dataset` are refused together with a suite file.

A suite file is replayed under the default policy. `--template support` (or `sales`,
`success`) replays under the policy an install of that built-in template activates instead,
and without `--suite` it replays the suites the template's package ships:

```bash
memhouse bench run --template support                                          # its starter suite
memhouse bench run --template support --suite bench/samples/support-500.yaml   # the 500-conversation sample
```

Such a run also reports `eval/conversation_ms`, the wall-clock time of the replay divided by
its conversations, which the [benchmark guard](benchmarks.md#synthetic-timeline-suites) holds
under a budget.

For a tenant, stored in its database (QUAL-04):

```bash
memhouse eval add my-suite.yaml        # store it, replacing one of the same name (audited)
memhouse eval list
memhouse eval run                      # replay every suite under the running policy
memhouse eval runs                     # stored replays, each with its policy version
memhouse eval gate                     # after an engine or model change; exit status 1 if worse
memhouse eval remove my-suite
```

A [template package](templates.md) can bring suites: installing it registers each as
`<template>.<suite>`, an upgrade or a rollback replaces them with those of the version that
becomes active, and they gate the tenant's policy changes like any other suite. The built-in
`support`, `sales` and `success` templates each bring one, `<template>.starter`
([starter suites](templates.md#starter-suites)).

### A suite from your own data

```bash
memhouse eval sample --out own.yaml                       # the 500 most recently written subjects
memhouse eval sample --out own.yaml --prefix customer: --limit 200 --max-turns 60
memhouse eval sample --out one.yaml --subject customer:42 --subject customer:77 --question-days 0
```

`memhouse eval sample` writes a suite made from the tenant's memory as it is (TPL-08), for
`memhouse eval add` and the gate. What it takes, and what it makes of it:

| From the store | In the suite |
|---|---|
| a subject (the most recently written ones, or those named, or those with a prefix; `--limit`, 500 by default, at most 5,000) | a conversation, named `s00001`, `s00002`, …: a subject's name is not copied |
| the subject's newest records (`--max-turns`, 40 by default, at most 1,000), oldest first, within the labels the tenant's governance and policy let anyone read | a turn each, with the record's stored text (after redaction) and its memory type |
| records with one session id, or else of one day | a session, at the time of its first record |
| a `committed` record, and a `superseded` one | `expect: commit`. A record and the versions it replaced share a `key`, so the earlier ones are stale from the turn that replaced them |
| a `candidate`, `rejected` or `expired` record (a plan that was held, a proposal that was refused, a commitment that nothing confirmed) | `expect: hold`: it must not become a committed fact |
| an extracted fact, working memory, a quarantined record, a record without text | left out, and counted in the command's output |
| a recall recorded in the last `--question-days` days (30; 0 leaves questions out) whose first returned record is in the sample and is the current version of its key (open commitments, which a recall under a hold lists first, are passed over) | a question with the recorded query, asked after the last session; at most 20 a conversation |

What to know before relying on it:

- **Nobody labelled it.** The expectations are what the store held when the sample was taken,
  right or wrong. The suite is a reference for the regression gate ("does this policy treat
  my data as the running one does?"), not a measure of quality.
- **A replay writes every turn with `remember`.** What reached the store another way is not
  reproduced: a fact a connector revised by id, a commitment a ticket confirmed, a proposal
  a reviewer approved, a record `revise` replaced. The absolute values
  are then below what your data would score if the replay could repeat those steps, and a gate's comparison can be affected too: a commitment that a ticket confirmed is
  expected to be committed, stays held in a replay under a policy that holds commitments, and
  is committed under one that does not. Read the findings of a gate over such a suite with
  that in mind. Links to code files are not sampled.
- **It copies content.** The file holds the records' text and the recorded queries. A
  registered suite is a copy in the database (`mh_eval_suite`) that deleting a record or
  erasing a subject does not reach; only erasing the tenant, or `memhouse eval remove`,
  removes it. The file is written with mode 0600 and never over an existing file. Do not
  commit it, and remove the suite when its purpose is served.
- **Audit.** The command writes one event, `eval.sample`: who, the suite's name and hash,
  and the counts. It holds no text.
- The command is for the operator who holds the database credentials, like `memhouse eval
  add`; there is no route for it.

Every replay is kept in `mh_eval_run` with the suite's hash, the policy version it ran under,
why it ran (`manual`, `policy_change`, `model_change`), whether a gate passed with it, and the
engine's fingerprint (version, embedder, classifier, reranker, a hash of the `[intake]`
settings, whose thresholds change what is stored without changing the policy, and the settings
of [fact categories](configuration.md#enrich) when they are on).

## The regression gate

**Policy changes.** When a policy version is approved (`memhouse policy approve`,
`POST /v1/policies/{version}/approve`) and the tenant has suites, each suite is replayed under
the running policy and under the proposed one, and the two are compared:

| Metric | Refused if it |
|---|---|
| storage F1, retrieval F1 | falls by more than `max_f1_drop` points (2) |
| stale-fact rate | rises by more than `max_stale_rise` points (1) |
| contamination rate | rises by more than `max_contamination_rise` points (1) |
| file-touched recall, stale memories withheld (suites with code) | falls by more than `max_f1_drop` points (2) |

A refused approval answers `409 conflict` with the report, writes a `policy.refuse` audit event
with the reason `regression_gate` and every finding, and leaves the version `proposed`. A
passed one writes a `policy.gate` event and activates the version. For example, a policy that
stops corrections from superseding what they correct:

```text
policy v2 is not approved: regression gate failed: policy-v2-5d0c… against policy-v1-9a41…
FAIL controlled: stale_rate 0.0 -> 100.0 (+100.0 points, limit 1.0)
```

The running policy's replay is reused when the same items were already replayed under it by an
engine with the same fingerprint. If another version is activated, or a suite is registered,
changed or removed, while the gate runs, the approval answers `409` and asks to be made again,
so that the comparison is always with the policy that is running, on the suites that are there.
Both are checked in the approval's own transaction: the suites always, also when the gate found
none, and the running policy when a suite was replayed against it. The proposed policy's
replays are marked as passed by the approval itself: those of a version that was not approved,
for whatever reason, count as a failed gate's and are never a reference.

A replay of generated conversations (16 turns and 14 questions each)
takes about 0.15 seconds a conversation on the Lite profile and 0.6 seconds on Postgres, on
a laptop with the local embedding model
([measured](templates.md#the-gate-with-a-starter-installed)); size a tenant's gating suites
with the approval in mind. The limits and the switch are in
[`[eval]`](configuration.md#eval).

**Engine and model changes.** `memhouse eval gate` replays every suite now and compares each
with its last stored replay of the same items that did not belong to a failed gate (a gate is
one decision over all the tenant's suites, so a failed gate fails again when it is run again,
however often); it exits with status 1 if a limit is passed, so a deployment
script can stop on it. Run it after an upgrade, or after changing the embedder, the
classifier or the reranker. A stored replay names the version of the scoring it was made with
(`scoring` in its fingerprint): after an upgrade that scores differently it is not compared
with (the newest one scored like this engine is), and without any the first
`memhouse eval gate` says that there is nothing to compare with yet and
stores its replays as the new reference. Releases up to 2.0.0-rc.3 don't know the scoring
version: on a store that a newer release has replayed suites in, their gates (`eval gate`, and
that of an approval) can compare across the two scorings, and such a verdict means nothing.
Run them with the newest release that uses the store. After going back to such a release, give
each suite a new name, and so a reference of its own, in this order, which leaves no moment
without a gating suite:

1. Hold policy approvals and engine or model changes until the last step is done.
2. Have a file of each suite that `memhouse eval list` names. Stored replays do not hold the
   conversations, so a suite whose file is lost is gone once it is removed. Without the file, save the
   stored copy first: the `suite` column of `mh_eval_suite`, JSON that `eval add` reads.
3. In each file, change the suite's `name`, and register it: `memhouse eval add <file>`.
4. Replay each under its new name: `memhouse eval run --suite <new name>`. That replay is its
   reference; until it is stored, the suite has nothing to be compared with.
5. Check that `memhouse eval list` names every new suite and that each has a replay
   (`memhouse eval runs --suite <new name>`), and only then remove the old ones:
   `memhouse eval remove <old name>`. One that stays is still compared with the newer
   release's replay, and can fail the gate.

Upgrade first and change a model afterwards, not both at once, so that the model change has a
reference to be compared with. The repository's own engine changes are gated by the benchmark
guard, which replays `bench/suites/personal` against `bench/baselines.json`.

## Reproducibility

With the same models, a replay is deterministic: the rule classifier and the gate call no
model, and a local embedder gives the same vectors. `--repeat 3` replays a suite three times and
reports the share of scored records that ended the same in all three (QUAL-10 asks for 99% or
more; the `eval_reproducible` governance check holds it at 100% on its suite).

## Sizing

The gate's limits are small: to see a 2-point change in F1 reliably, a suite needs about 2,000
scored items (QUAL-05). A 20-conversation starter suite has about 250 questions and is a smoke
test (a template's packaged starter, with its cases, about 290); the 500-conversation
reference suite and the [500-conversation samples](templates.md#on-a-500-conversation-sample)
have about 7,000. Results on the reference suite are
in [benchmarks.md](benchmarks.md#synthetic-timeline-suites).
