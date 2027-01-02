<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Developer guide

For people changing MemHouse itself: how the code is laid out, how to build and test it, and how to
extend it with a new store, model, transport, governance rule, template or data source.

## Contents

- [Crate layout](#crate-layout)
- [Build](#build)
- [Test](#test)
- [Request lifecycle in code](#request-lifecycle-in-code)
- [Extension points](#extension-points)
  - [Add a store adapter](#add-a-store-adapter)
  - [Add an embedding or rerank provider](#add-an-embedding-or-rerank-provider)
  - [Add a chat model for enrichment](#add-a-chat-model-for-enrichment)
  - [Add a REST route or MCP tool](#add-a-rest-route-or-mcp-tool)
  - [Add a redaction or injection rule](#add-a-redaction-or-injection-rule)
  - [Add a template](#add-a-template)
  - [Feed data from other systems (context providers)](#feed-data-from-other-systems-context-providers)
- [Change the API](#change-the-api)
- [The SDKs](#the-sdks)
- [Change the schema](#change-the-schema)
- [Benchmark a change](#benchmark-a-change)
- [Conventions](#conventions)

## Crate layout

```mermaid
flowchart BT
    core[memhouse-core<br/>engine · types · config · gate · query · enrich · templates · traits]
    pg[memhouse-store-postgres<br/>Store impl · DDL · hybrid SQL · audit chain]
    models[memhouse-models<br/>local ONNX embedder/reranker · OpenAI-compatible embeddings · chat models, ChatGPT sign-in, agent CLIs]
    server[memhouse-server<br/>axum REST · MCP stdio + HTTP · admin console]
    bench[memhouse-bench<br/>datasets · runner · metrics · governance suite · reports]
    cli[memhouse-cli<br/>the memhouse binary: up · init · connect · doctor · …]
    lite[memhouse-store-sqlite<br/>Store impl on one SQLite file · FTS5 · exact vector scan · backup]
    lite --> core
    server --> lite
    kit[memhouse-conformance<br/>adapter kits · profile suite]
    kit --> core
    prov[memhouse-providers<br/>sync engine · HubSpot, Zendesk, Salesforce, Shopify · importers · mock accounts]
    prov --> core
    server --> prov
    bench --> prov
    cli --> prov
    bench --> kit
    pg --> core
    models --> core
    server --> core & pg & models
    bench --> core & pg & models & server
    cli --> core & pg & models & server & bench
```

`memhouse-core` depends on no adapter. It only knows the traits in
[`traits.rs`](../crates/memhouse-core/src/traits.rs), which is what lets another store or model
replace the defaults without touching the engine.

| File | What lives there |
|---|---|
| `core/src/engine.rs` | `Engine`: remember, ingest, recall, update, forget, erase, retention |
| `core/src/gate.rs` | redaction rules and injection patterns (deterministic, unit-tested) |
| `core/src/dating.rs` | which dates of an extracted fact stand: the user's words worked out by rules, and the dates in its text |
| `core/src/query.rs` | query analysis: time expressions → windows; "A or B" sub-queries; `event_dates`, the rules that resolve a statement's relative time phrases to the day, week, month or year they name |
| `core/src/pack.rs` | the last steps of a recall: scoring by policy weights, near-duplicate removal, the token budget, rendering (plain, Markdown, XML, and the `context` block with the answer instructions) |
| `core/src/enrich.rs` | enrichment workers, prompt, robust JSON parsing, cost tracking |
| `core/src/consolidation.rs` | consolidation of old events: the pass, the prompt, what is refused, rollback, the schedule and its job ([consolidation.md](consolidation.md)). Store side: `store-postgres/src/consolidation.rs`, `store-sqlite/src/consolidation.rs` (the links, the triggers); checks: `bench/src/consolidation_checks.rs` |
| `core/src/reembed.rs`, `handover.rs` | changing the embedding model ([operations.md](operations.md#changing-the-embedding-model)): the gate, the backfill and the switch; the second engine a process carries for `[embedding.next]`, and when it takes over. Checks: `bench/src/reembed_checks.rs` |
| `core/src/terms.rs` | taxonomic memory in use: the names of a term, a text in the form they are looked for in, the terms an extraction prompt names ([memory-types.md](memory-types.md#taxonomic-memory)). Store side: the `terms` probe of `search_many`; checks: `bench/src/term_checks.rs` |
| `core/src/economics.rs` | the usage meter (counters in memory, the flush, the estimates of tokens and turns avoided), tenant budgets and quotas (limits, periods, the decision on a reservation, the stages), `ModelGate`, the one way to a chat model (reserve, call, settle, meter), and the usage report ([economics.md](economics.md)). Store side: `store-postgres/src/economics.rs`, `store-sqlite/src/economics.rs`; checks: `bench/src/economics_checks.rs` |
| `core/src/templates.rs`, `template_pkg.rs`, `template_install.rs` | the five built-in templates as embedded packages (`core/templates/<name>/`); the package format, its digest, Ed25519 signatures and the local registry; install, upgrade and rollback for a tenant ([templates.md](templates.md)) |
| `core/src/config.rs` | every config key, its default and its environment override |
| `store-postgres/src/lib.rs` | schema, the single-statement hybrid search, the audit chain, cascading deletes |
| `server/src/lib.rs` / `mcp.rs` | routes, auth middleware, MCP tools |
| `core/src/policy.rs` | policy specs, the compiler and its precedence checks, the per-type rules (gate, retention, retrieval, access), versions, diff, approval and rollback |
| `core/src/commitment.rs` | commitments held until fulfilled (TPL-02, TR-TPL-05): what a writer may state and what is the server's in `metadata.commitment`, the gate's hold, the changes (fulfil, expire, reopen, accept) each with its audit event, the engine's settle operation for a connector event and the expiry pass ([policy.md](policy.md#commitments-held-until-fulfilled)) |
| `core/src/working.rs` | the session cache of working memory |
| `core/src/preference.rs`, `promote.rs`, `sharing.rs` | scope-ordered preferences, promotion between types, grants between agents |
| `bench/src/governance.rs` | the governance suite (133 checks); the Governance II checks (legal hold, source purge, certificates, retention, restore, row-level security, partitions, anchors, SIEM, evidence, detection: `gov2_checks.rs`, `gov2_ops_checks.rs`) and the API, identity, intake, schema, telemetry, policy, memory-type, packing, evaluation, language, tier, conformance, migration, embedded-transport and coding-template checks are in `*_checks.rs` next to it |
| `core/src/staleness.rs` | git-aware staleness: the rules for a file seen changed, deleted or renamed (one pure function every store applies), the git blob hash, file-touched recall and revalidation |
| `server/src/hook.rs`, `cli/src/hook.rs` | the harness hook adapters (`memhouse hook file-opened`, `file-edited`, `post-commit`) and their installers ([coding.md](coding.md)) |
| `store-sqlite/src/*.rs` | the Lite profile's store: schema, FTS5 and the exact half-precision vector scan, the queues, migrations with a pre-upgrade copy, backup and restore ([lite.md](lite.md)) |
| `conformance/src/*.rs` | the conformance kits, one per adapter type, and the profile suite with its ways in: REST, MCP, the command line, and a child process for the SDKs ([conformance.md](conformance.md)) |
| `xtask/src/version.rs`, `site.rs` | the product version in lockstep (`cargo xtask version`), and the documentation site rendered from `docs/` (`cargo xtask site`) |
| `Dockerfile`, `deploy/helm/memhouse`, `install.sh`, `packaging/`, `scripts/release/` | packaging and the release pipeline's scripts ([install.md](install.md), [release.md](release.md)) |
| `xtask/src/sdk.rs`, `sdk/` | the SDK generator, and the Python and TypeScript SDKs it writes the low-level clients of ([sdk.md](sdk.md)); not Rust crates, so outside the workspace |
| `core/src/lang.rs`, `langcheck.rs` | language packs: the format, validation, compilation to patterns, detection; a pack's labelled test set. The packs are in `languages/`, their test sets in `languages/tests/` |

## Build

Requirements: Rust 1.94+, and Docker for `memhouse up` and the tests that need Postgres.

The checkout needs symbolic links: `crates/memhouse-core/languages`,
`crates/memhouse-bench/languages` and `crates/memhouse-bench/memory-format` are links to the
repository's `languages/` and `memory-format/` (each crate embeds those files, and a crate
published to crates.io must hold what it embeds). Linux and macOS check them out as links. A
checkout without them (`core.symlinks=false`, the default of Git for Windows) does not build:
the two crates' build scripts stop with a message that says so. Windows is not a supported
build platform yet; with Developer Mode, `git clone -c core.symlinks=true` gives the links.

```bash
cargo build --release -p memhouse-cli          # → target/release/memhouse
```

The `local` feature of `memhouse-models`, on by default, bundles ONNX Runtime for the offline
embedder and reranker. It isn't exposed as a CLI feature yet, so every `memhouse` binary includes
it. A remote-only build needs `default-features = false` on `memhouse-models` in the workspace
`Cargo.toml`.

macOS: if linking fails to find system headers, point `SDKROOT` at the Command Line Tools SDK,
e.g. `export SDKROOT=$(xcrun --show-sdk-path)`.

Use your own home directory for development so you never touch `~/.memhouse`:

```bash
export MEMHOUSE_HOME=$PWD/.dev-home            # gitignored
./target/release/memhouse up --name memhouse-dev --port 54331
```

## Test

One command runs everything, in order, and stops at the first failure:

```bash
cargo xtask ci
```

| Step | What it runs | Needs |
|---|---|---|
| ee: fmt, dependency policy, clippy, tests | the same four checks for the commercial workspace `ee/` ([its README](../ee/README.md)), if the checkout has it; its tests use Postgres too when `MEMHOUSE_TEST_POSTGRES_URL` names a server | — |
| fmt | `cargo fmt --all -- --check` (settings in `rustfmt.toml`) | — |
| spdx headers | `cargo xtask spdx`: every source and doc file carries the licence its path requires | — |
| licence boundary | `cargo xtask boundary`: no crate outside `ee/` depends on it, no link leads into it, and its crates are not publishable ([ADR 0009](adr/0009-commercial-directory.md)); hosted CI also compiles and tests the workspace, default features on Linux, with `ee/` deleted | — |
| versions | `cargo xtask version`: every place that states the product version agrees with `[workspace.package]` ([release guide](release.md#versioning)) | — |
| secret scan | `cargo xtask secrets`: no credentials or credential files in the tree ([secrets.md](security/secrets.md)) | — |
| generated SDKs | `cargo xtask sdk --check`: the generated clients in `sdk/` are what `api/openapi.json` gives ([the SDKs](#the-sdks)) | — |
| dependency policy | `cargo deny check -D unmatched-wrapper`: permissive licences only, no known vulnerabilities, crates.io only, no bundled CA lists (`deny.toml`) | `cargo install cargo-deny --locked` |
| clippy | `cargo clippy --workspace --all-targets --release -- -D warnings` (MSRV in `clippy.toml`) | — |
| unit tests | `cargo test --workspace --release`: gate (including `proptest` properties), query analysis, enrichment parsing, metrics, batching, SQL quoting, plan checker | — |
| release build | `cargo build --release -p memhouse-cli` | — |
| e2e | `scripts/e2e.sh`: up → CLI → REST → MCP → doctor → audit, in a throwaway home and container | Docker |
| benchmark guard | `memhouse bench guard`: the governance suite plus the T1 benchmark runs, compared with `bench/baselines.json` | a benchmark database (`memhouse up` once) and the datasets (`memhouse bench download longmemeval-s`, `locomo`) |

It takes about 5 minutes on a laptop. Options: `--tier 2` (adds LoCoMo with cached enrichment,
about $0.01), `--fix` (apply rustfmt, add missing SPDX headers and regenerate the SDK clients), `--skip-build` (only the steps before clippy) or `--skip-sources` (only clippy and later), `--skip-e2e` (no Docker), `--only-ee` (the steps of `ee/` alone), `--skip-guard` (no benchmark
database), `--skip-latency` (report the guard's timings without failing on them, for a machine
known to be busy; `MEMHOUSE_CI_SKIP_LATENCY=1` does the same for the pre-push hook, which passes no
options). `scripts/ci.sh` is the same command.

Hosted CI (`.github/workflows/ci.yml`) runs every step on each pull request except the benchmark
guard, in five jobs:

| Job | Runs |
|---|---|
| `checks` | the DCO sign-off of every commit, `cargo xtask ci --skip-build`, then with `ee/` deleted `cargo xtask ci --skip-sources --skip-e2e --skip-guard`, and the secret scan of the whole history |
| `end-to-end and governance suite` | `scripts/e2e.sh`, which includes the governance suite; then the README's quickstart in a clean container, with a ten-minute limit (`scripts/quickstart-test.sh`) |
| `SDKs, embedded bindings and adapters` | builds and tests the embedded bindings (`bindings/python/test.sh`; `pnpm install --frozen-lockfile && pnpm build && pnpm test` in `bindings/node`), then `scripts/sdk-conformance.sh --embedded` ([below](#the-sdks)) |
| `commercial features (ee/)` | `cargo xtask ci --only-ee`, with a Postgres server beside it. The other jobs delete `ee/` before they compile |
| `packaging checks` | shellcheck and actionlint, the Helm chart (`scripts/helm-check.sh`), `install.sh` against a made-up release (`scripts/install-test.sh`), the release tag verification (`scripts/release/verify-tag-test.sh`), the check that no artefact holds anything from `ee/` (`scripts/release/open_source_only.py --self-test`), and the documentation site (`cargo xtask site`) |

The packaging scripts are run apart from `cargo xtask ci`, like the SDK tests: they need Docker
or tools `cargo xtask ci` does not ask for. `scripts/release/tools.sh <dir> helm shellcheck
actionlint syft cosign` installs those tools at the versions the pipeline pins, with checked
downloads; `scripts/container-test.sh <image>` checks a built image, and
`scripts/release-dry-run.sh` makes every release artefact this machine can
([release guide](release.md#dry-run)).

All but the first start when `checks` has passed. None holds a secret or makes a paid call.
Benchmarks need the public datasets
(LoCoMo is licensed for non-commercial use only) and, for paid tiers, an LLM key, so they run on a
maintainer's machine, on demand, and their results are published with the commands that produced
them ([benchmarks.md](benchmarks.md#where-benchmarks-run)).

Install the hooks once per clone:

```bash
cargo xtask install-hooks
```

| Hook | Runs | Skip once |
|---|---|---|
| pre-commit | `cargo xtask secrets --staged` | `git commit --no-verify` (false positives only) |
| commit-msg | requires a DCO `Signed-off-by` line (`git commit -s`, see [CONTRIBUTING.md](../CONTRIBUTING.md)) | — |
| pre-push | `cargo xtask ci` | `git push --no-verify` |

The hooks check the checkout git is working on: in a worktree they build `xtask` from that
worktree and check its tree, not the main checkout's.

`cargo xtask install-hooks --repo ../other-repo` installs the pre-commit and commit-msg hooks in
another repository.

### The benchmark guard

```bash
memhouse bench guard              # tier 1: free, a few minutes
memhouse bench guard --tier 2     # adds cached enrichment
memhouse bench guard --next-model # the model in [embedding.next], by the default model's baselines
```

It runs the governance suite (every check must pass, and there must be at least as many checks as
the baseline), LongMemEval_S on a 50-question sample, LoCoMo, the synthetic starter suites
`bench/suites/personal` and `bench/suites/coding` ([evaluation.md](evaluation.md)) and the starter suite of each
of the `support`, `sales` and `success` templates under its own policy, with a budget on the
time a replay takes per conversation ([templates.md](templates.md#starter-suites)), then prints a table of each
metric against its baseline and threshold (see
[roadmap section 3](roadmap.md#3-the-benchmark-guard)). The
report is also written to `bench-results/guard/`.

- **Quality metrics are deterministic**: the same code gives the same numbers, so any drop is real.
- **Timings are not.** Latency is gated on the SQL search time with generous limits (+50% or
  +5 ms), and total recall time only catches large regressions (+100%). A run where only timings
  fail is repeated once. On a machine you know is busy, `--skip-latency` reports timings without
  failing on them.
- **A recall that did not finish is not a miss.** A recall that passes its deadline answers an
  empty result flagged `degraded` ([configuration](configuration.md#memory)), and one whose
  reranking ran out of time returns the fused results flagged `rerank_skipped`
  ([configuration](configuration.md#rerank)). `memhouse bench run` counts both (the second in a
  run with `--rerank`), writes the count to `summary.json` and `report.md`, and refuses the run:
  no quality values, a non-zero exit. A slow machine therefore cannot lower a quality number
  unnoticed. `--allow-degraded` scores them as they came back and says so in the report; the
  guard fails on a run with degraded recalls either way, in a row of its own.
- **Check that the guard can fail** by passing a bad setting to every run:
  `memhouse bench guard -- --vector-weight 0` fails on nDCG and round recall.
- **Before a change of embedding model**, `memhouse bench guard --next-model` runs everything with
  the model of `[embedding.next]` (without that table, of `[embedding]`) and its own prefixes,
  in a benchmark database of its own (for a model behind an endpoint, one for each endpoint).
  A plain guard always uses the model the baselines were measured with, whatever is configured.
  Quality and governance are gated by the default model's baselines, timings are only reported, and `--update` is refused, as is an `--embedding-model`
  among the extra arguments or in a run of the baselines file.
- **After a deliberate improvement**, record the new values with `memhouse bench guard --update`
  (thresholds are kept) and commit `bench/baselines.json` with the change.

The governance suite includes three checks that guard the recall statement itself: its query plan
never reads outside the subject (`recall_plan_scoped`, TR-RQ-01), vector top-K equals brute force
(`exact_topk`, TR-RQ-02) and random sequences of writes, revisions and deletions stay consistent
with a reference model (`invariants`).

`scripts/e2e.sh` on its own keeps its container with `KEEP=1`, and takes `BIN`, `PORT`, `PG_PORT`,
`CONTAINER` and `MEMHOUSE_MODEL_CACHE` (reuse downloaded models) overrides.

## Request lifecycle in code

A recall, from the HTTP handler to Postgres and back:

```mermaid
sequenceDiagram
    participant H as server::recall
    participant C as Caller::recall
    participant E as Engine::recall
    participant Q as query::analyze
    participant M as Embedder
    participant S as Store::search_many
    participant R as Reranker
    H->>C: RecallRequest, principal of the key
    C->>E: authorized: tenant, scope, denied labels
    E->>Q: query, reference_time
    Q-->>E: QueryPlan {windows, subqueries}
    E->>M: embed(query, Query)
    E->>S: all probes in one statement (main, and one per window)
    S-->>E: fused hits per probe
    E->>E: fuse probes (window_weight, window_top)
    opt rerank enabled
        E->>R: rerank(query, top candidates)
    end
    E->>E: score by policy weights, drop near-duplicates, token budget, render (pack.rs)
    E->>E: optional audit (audit_reads)
    E-->>H: RecallResult {hits, timings, plan}
```

Writes go `server::remember` → `Caller::remember` (authorize) → `Engine::remember` (redact, exact
duplicate) → `IntakeQueue`, which is when the caller gets its answer; then the pipeline in
[`intake.rs`](../crates/memhouse-core/src/intake.rs) gates, routes and embeds the proposal, and
`Store::apply_intake` writes the records, the supersessions and the audit events in one transaction
([architecture.md](architecture.md#write-path)).

## Extension points

### Add a store adapter

Implement `memhouse_core::Store` ([`traits.rs`](../crates/memhouse-core/src/traits.rs)). The
contract the engine relies on:

| Method group | Must guarantee |
|---|---|
| `search` | filters on tenant, subject, `status = committed`, kinds, tags, denied labels, validity at `valid_at`, event time ≤ `as_of`, and windows; returns RRF-fused hits with per-retriever ranks |
| `insert`, `set_superseded`, `set_status` | atomic per call |
| `delete`, `delete_subject` | remove derived data too (cached vectors, facts whose `source_ids` contain the id, enrichment jobs, cached extractions) and write a ledger row, all in one transaction; leave what an active legal hold matches (`governance::HELD_SQL` says which rows), and finish a deletion whose record is gone but whose held dependents were kept |
| `purge` | one retention rule (`PurgeSpec`: a kind, an age or "expired", a scope and its exceptions) with the cascade of a deletion, in batches; each batch is one transaction that also adds its count to the rule's job run, so a purge that is killed and run again removes and counts every record once |
| `legal_hold_*`, `held_count`, `deletion_*`, `canaries`, `canary_probe` | holds and deletion requests are stored with their audit event in one transaction; a completed request is never changed; a canary is looked for in every representation the store keeps |
| `usage_*`, `tenant_storage` | a flush adds to a counter (`value = value + delta`), also when one call names a counter twice; a storage sample is replaced only by a newer one; rows are read by tenant and window |
| `budget_*`, `enrich_defer` | a reservation is decided and written in one transaction under a lock on the tenant's period row, from the budget, spend and open reservations read inside it (`economics::decide`): of callers at once only those that fit are granted. A settlement charges the period the reservation was made in; a lapsed reservation is charged in full once, with its audit event, and a late settlement replaces that charge by the real cost; a mark is set once with its audit event; a budget change is stored with its audit event, clears the period's marks and makes the tenant's deferred jobs due, and a job put back for a refusal under an older budget is due at once. An error is returned as an error: the engine treats it as "no call", never as "no limit" |
| `job_*` | at most one unfinished run per tenant and job; a step is marked done and its audit event written in one transaction, once |
| `ledger_export`, `ledger_apply` | a ledger row already present is not applied twice; an unknown kind of row is refused before anything is applied; legal holds do not stop a replay |
| `audit`, `audit_verify` | a linear hash chain (serialise inserts); the same `audit_hash` field order |
| `enrich_claim` | never hands one job to two live workers; re-offers jobs whose lease has expired |
| `embed_cache_*`, `llm_cache_*` | content-addressed get/put; deletions purge them |

Skeleton:

```rust
pub struct SqliteStore { /* pool */ }

#[async_trait::async_trait]
impl memhouse_core::Store for SqliteStore {
    async fn migrate(&self, dim: usize, embedder_id: &str) -> anyhow::Result<()> { todo!() }
    async fn insert(&self, records: &[NewMemory]) -> anyhow::Result<()> { todo!() }
    async fn search(&self, q: &SearchQuery) -> anyhow::Result<Vec<Hit>> { todo!() }
    // … every other method in the trait
}
```

Then wire it into `memhouse_server::build_engine` (selected by the URL scheme, for example) and
run the governance suite against it. **The suite is the acceptance test for a store:** every
check that applies to it must pass (a check of something only another store has says so and is
reported not applicable). The [store conformance kit](conformance.md) covers the obligations up
to G21; those of Governance II above are checked by the suite's `legal_hold`, `held_descendant`,
`deletion_count`, `source_purge`, `deletion_certificate`, `retention_scopes`, `retention_resume`,
`restore_replay` and `restore_keeps_erasures`.

### Add a context provider

A connector to an outside system implements `ContextProvider`
([`core/src/provider.rs`](../crates/memhouse-core/src/provider.rs)): `descriptor`, `pull(cursor,
limit)` and, when the system does not report deletions, `snapshot`. It only reads; the sync
engine in [`memhouse-providers`](../crates/memhouse-providers/src/sync.rs) writes what it
returns through `Caller` as the provider's principal, so a new provider adds no write path
and needs no governance check of its own. Put it in `memhouse-providers`, reach the network
only through `http::Api` (the `HttpClient` seam), register the kind in `build` and
`descriptor`, add its API's routes to `testing::MockAccount`, and run the
[provider kit](conformance.md#the-provider-kit) on it in `tests/kit.rs`. No test may call a
real service. [providers.md](providers.md#writing-a-provider) has the contract.

Three things the kit cannot see are the connector's to get right (the HubSpot connector
shows each):

- **Owners.** When an object lives in the subject of another (`ExternalItem::owner`), the
  owner's type stays in `descriptor()` also when the configuration leaves it out of the
  object types to pull, and its deletions are still handed over. Otherwise the sync engine
  skips the object, or the owner's deletion never erases the subject.
- **The cursor under another configuration.** A provider's stored cursor is kept when its
  configuration changes. A cursor that counts through the selected object types says which
  selection it was made for, and starts its round again (with its per-type watermarks) when
  it is read under another.
- **Watermarks.** Where the API's listing of changes trails the system (a search index), the
  watermark stays behind the newest change seen, on every path that moves it: the end of a
  listing, a restart where the API stops paging, a set of objects with one timestamp. The
  HubSpot connector keeps one rule for all of them (`SEARCH_LAG_MS` in `hubspot.rs`): a page
  whose changes all lie more than the margin back is complete; from the first page that
  reaches into the margin on, the watermark stays the margin behind that reading, and where
  that would stop a listing from getting on, the listing ends for the round and is asked
  again in the next. A set of objects with one timestamp that is larger than the API pages
  through needs a second key to page by. The rule takes for granted that a page holds
  everything that sorts into it, which paging by offset does not give when objects change
  between two pages (one that changes moves to the end of the order, and another can fall
  between the pages however old its change is). The mock account shows that; what HubSpot's
  search does under concurrent changes is not established. A margin by age is no remedy for
  it: page by a key that does not move where the API offers one.

### Add an embedding or rerank provider

Implement `Embedder` (`id`, `dim`, `embed(texts, kind)`) or `Reranker` (`id`, `rerank(query, docs)`)
in `memhouse-models`, and add a `provider` arm in `build_embedder` / `build_reranker`.
`OpenAiEmbedder` in [`models/src/lib.rs`](../crates/memhouse-models/src/lib.rs) is a complete
example in about 60 lines.

Rules:
- `id()` must be stable and include the provider and model (`"cohere:embed-english-v3.0"`). It is
  stored with every record and is part of the embedding-cache key.
- Return vectors in input order, exactly `dim()` long.
- Treat `EmbedKind::Query` and `Passage` differently if the model wants prefixes or input types.

### Add a chat model for enrichment

`ChatModel` has two methods:

```rust
#[async_trait]
pub trait ChatModel: Send + Sync {
    fn id(&self) -> String;                                   // part of the LLM-cache key
    async fn chat(&self, system: &str, user: &str) -> anyhow::Result<(String, LlmUsage)>;
}
```

An optional third method, `paused`, says how long the model is out of reach (a usage limit);
workers claim no job meanwhile, and a call that fails with `ModelUnavailable` costs the job no
attempt. The subscriptions ([subscriptions.md](subscriptions.md)) use both: the code is
`memhouse-models/src/chatgpt.rs` (Sign in with ChatGPT) and `cli.rs` (agent command lines), and their
models and terms are data in `memhouse-core/src/harness.rs`.

Any OpenAI-compatible or Anthropic endpoint already works through `memhouse_models::Llm`, so a new
implementation is only needed for a different protocol. Include the endpoint in `id()` (the
built-in one uses `provider:model@host`). Otherwise answers cached from one endpoint are served
for another. Fill in `LlmUsage` (tokens, `cost_usd` if known, `ms`, `attempts`) so cost reports
stay right. `StubExtractor` in
[`bench/src/governance.rs`](../crates/memhouse-bench/src/governance.rs) is a deterministic test
double.

If you change the extraction prompt in `enrich.rs`, bump `PROMPT_VERSION`. It is part of the
cache key, so old answers aren't reused for the new prompt.

### Add a REST route or MCP tool

Both transports call the engine and nothing else. Business logic belongs in `Engine` so that
REST, MCP, the CLI and the benchmark behave the same way.

1. Add the method to `Engine` (with an audit event if it changes data).
2. REST: add a handler and `.route(…)` in [`server/src/lib.rs`](../crates/memhouse-server/src/lib.rs),
   inside the `api` router so the auth middleware applies.
3. MCP: add the tool's JSON schema to `tools()` and a match arm in `call_tool` in
   [`server/src/mcp.rs`](../crates/memhouse-server/src/mcp.rs). Set `readOnlyHint` or
   `destructiveHint`. Write the description for the agent: say *when* to call the tool.
4. Document it in [api.md](api.md).

### Add a redaction or injection rule

Rules live in [`gate.rs`](../crates/memhouse-core/src/gate.rs). A rule has a category, a regex, a
replacement and an optional validator (cards use Luhn to avoid false positives).

```rust
Rule {
    category: "nhs",                                   // UK NHS number, checked with mod 11
    re: r(r"\b\d{3} ?\d{3} ?\d{4}\b"),
    replacement: "[REDACTED:nhs]",
    check: Some(nhs_mod11_ok),
},
```

Add a unit test with true positives **and** look-alikes that must survive (order numbers, dates,
version strings). For an injection pattern, also add the benign phrasing it must not catch to
`flags_injection` and to the `false_quarantine` check. The categories a deployment uses are set in
`[governance] redact`, so a new category is opt-in until you add it to the defaults.

### Add a template

A template is a [package](templates.md): a directory with a manifest, the agent's guidance and,
optionally, a policy and evaluation suites. You do not need to change MemHouse to add one:
write the directory, sign it and install it.

```bash
mkdir hr && cd hr
cat > template.yaml <<'YAML'
format: 1
name: hr
version: 1.0.0
title: HR assistant
subject_hint: "employee:<hris-id>"
default_subject: "employee:unknown"
redact: [secret, card, ssn, iban, email, phone]
recency_weight: 0.02
tags: [benefit, leave, policy-question, case]
YAML
cat > guidance.md <<'MD'
The subject is the employee. Remember open cases and promised follow-ups as `commitment`,
benefit choices as `semantic`. Never store health details or compensation figures.
MD
cat > policy.yaml <<'YAML'
ranking:
  recency_weight: 0.02
redaction:
  categories: [secret, card, ssn, iban, email, phone]
YAML
cd ..
memhouse template pack ./hr                       # checks it and prints its digest
memhouse template sign ./hr --key ~/keys/templates.key
memhouse template install ./hr
```

`guidance.md` is sent to the agent in MCP `initialize`, so write it as an instruction to the
agent. The policy can only make governance stricter; `memhouse template install` says which
setting a refused one would loosen.

To add a **built-in** template, add its directory under
[`crates/memhouse-core/templates/`](../crates/memhouse-core/templates) and list it in
`EMBEDDED` in [`templates.rs`](../crates/memhouse-core/src/templates.rs). `memhouse up
--template hr`, `memhouse agents` and `memhouse template list` then pick it up. The tests of
that file read every built-in package and compile its policy.

### Feed data from other systems (context providers)

For HubSpot, Zendesk, Salesforce and Shopify, use the [context providers](providers.md) that ship.
For another system, [add a provider](#add-a-context-provider), or run a **sync job** of your own
that writes through the public API. That way imported records pass the same gate and audit as everything else.

```mermaid
flowchart LR
    CRM[(CRM / helpdesk)] -->|"changed records<br/>since cursor"| J[sync job]
    J -->|"POST /v1/remember, or /v1/revise<br/>of the previous id"| MH[MemHouse]
    J <-->|"external id → memory id<br/>+ cursor"| KV[(small state file / table)]
```

The rules that keep it correct:

- **One subject per external entity** (`account:<crm-id>`).
- **Revise, don't append.** Keep a map from external field to memory id, and `revise` that id
  when a value changes, so recall never sees two plans for one account.
- **Send an idempotency key** made of the external id, the field and its change time, so a job
  that crashes and runs again writes nothing twice.
- **Set `source`** to the system (`hubspot`) and `actor` to the job, so audits show where a fact came from.
- **Set `occurred_at`** to the record's change time, not the sync time.
- **Propagate deletions:** when the CRM deletes a contact, erase the subject.

A minimal HubSpot-style example:

```python
import json, os, pathlib, httpx

MH = httpx.Client(base_url="http://127.0.0.1:7077",
                  headers={"authorization": f"Bearer {os.environ['MEMHOUSE_API_KEY']}",
                           "x-memhouse-actor": "hubspot-sync"})
STATE = pathlib.Path("hubspot-sync.json")
state = json.loads(STATE.read_text()) if STATE.exists() else {"cursor": None, "ids": {}}

def facts(deal):
    yield "stage",  f"Deal '{deal['name']}' is in stage {deal['stage']}"
    yield "amount", f"Deal '{deal['name']}' is worth {deal['amount']} {deal['currency']}"
    yield "close",  f"Deal '{deal['name']}' is expected to close on {deal['close_date']}"

for deal in fetch_changed_deals(since=state["cursor"]):          # your CRM client
    subject = f"account:{deal['account_id']}"
    for field, text in facts(deal):
        key = f"{deal['id']}:{field}"
        prev = state["ids"].get(key)
        if prev and prev["text"] == text:
            continue                      # unchanged: nothing to write
        body = {"content": text, "tags": ["deal", field], "source": "hubspot", "occurred_at": deal["updated_at"]}
        retry_safe = {"idempotency-key": f"hubspot:{key}:{deal['updated_at']}"}
        if prev:
            r = MH.post("/v1/revise", json={"id": prev["id"], **body}, headers=retry_safe)
        else:
            r = MH.post("/v1/remember", json={"subject": subject, "kind": "semantic", **body}, headers=retry_safe)
        state["ids"][key] = {"id": r.raise_for_status().json()["id"], "text": text}
    state["cursor"] = deal["updated_at"]
    STATE.write_text(json.dumps(state))
```

A context provider does the same inside the server: cursor-based `pull`, the id map in the store and
a scheduler, under the same rules. Move a job to a provider when it needs those.

## Change the API

API v1 is frozen ([stability policy](api-stability.md)). Within v1 a change may only add.

1. Change the request or response type in `memhouse-core/src/types.rs`. Doc comments become the
   field descriptions in the OpenAPI document and in the MCP tool schemas, so write them for API
   users.
2. For a new route, add the handler in `memhouse-server/src/lib.rs` and the operation in
   `openapi::ops`. For a new MCP tool, add it in `mcp::build_tools` with the REST body's
   properties it offers.
3. Regenerate the published document: `MEMHOUSE_WRITE_OPENAPI=1 cargo test -p memhouse-server
   openapi`. Commit `api/openapi.json` with the change.
4. `cargo test -p memhouse-server` fails on any breaking change against
   `api/baseline/openapi-1.0.0.json`. If it fails, the change needs a new field or route, not an
   edit to the old one.
5. Cover the behaviour in the governance check `api_contract` (`crates/memhouse-bench/src/api_checks.rs`).
   It fails if a documented operation is never called.
6. Regenerate the SDK clients: `cargo xtask sdk`. Commit the two generated files with the
   change; `cargo xtask ci` fails while they differ from the specification.

Deprecating a route: add it to `openapi::DEPRECATED` with its successor. The server then sends
the deprecation headers, and the document marks it. List it in the deprecation table of the
stability policy.

## The SDKs

The Python and TypeScript SDKs are in `sdk/` ([sdk.md](sdk.md)). Their low-level clients are
generated from `api/openapi.json` by `xtask/src/sdk.rs`:

```bash
cargo xtask sdk            # write sdk/python/src/memhouse/_generated.py and sdk/typescript/src/generated.ts
cargo xtask sdk --check    # fail if they differ from what the specification gives (a step of `cargo xtask ci`)
```

Never edit the generated files: change the generator or the specification. The generator's own
tests are `cargo test -p xtask`.

The SDKs' tests need `uv` and `pnpm`, which `cargo xtask ci` does not ask for, so they are run
apart from it (hosted CI runs them in its `SDKs, embedded bindings and adapters` job, on Node 20
and with the embedded bindings built):

```bash
(cd sdk/python && uv run pytest)                        # offline; Python 3.9+
(cd sdk/python && uv run --python 3.12 --extra openai-agents --extra langgraph pytest)   # with the framework adapters
(cd sdk/typescript && pnpm install && pnpm test)        # type check and build (tsc), then node --test
scripts/sdk-conformance.sh                              # both, with the live tests and the profile scenario
```

`scripts/sdk-conformance.sh` builds nothing in Rust but the conformance test: build the binary
first (`cargo build --release -p memhouse-cli`). It starts a throwaway Lite deployment, runs
the [profile scenario](conformance.md#the-sdks) through REST, both SDKs and the two
[framework adapters](sdk.md#framework-adapters), and then each SDK's tests with the live ones:
the hooks give the same governance outcome as the bare client. Run it after a change to an SDK,
an adapter, the generator, or the API.

## Change the schema

The logical model is [docs/schema.md](schema.md); change it there first. The Postgres DDL is
`schema_v1_ddl` plus one block per later version (`SCHEMA_V2_DDL`), run in order by
`PgStore::migrate` ([`store-postgres/src/lib.rs`](../crates/memhouse-store-postgres/src/lib.rs)).

- Expand, backfill, switch, contract: only **additive** DDL (`CREATE TABLE/INDEX IF NOT EXISTS`,
  `ALTER TABLE … ADD COLUMN IF NOT EXISTS`, nullable columns), a batched idempotent backfill, and
  removals only in a later version. Old and new binaries must share a database during a rolling
  restart; the `schema_upgrade` governance check proves it for v1 → v2.
- Bump `memhouse_core::format::SCHEMA_VERSION`, extend the upgrade check, and say what changed in
  the commit message.
- A new field that belongs to a record goes into [Memory Format](memory-format.md) too
  (`RecordLine`, the spec, a conformance vector), or export → import loses it; the
  `format_roundtrip` check fails until it does.
- New tables holding subject data must be covered by `delete` and `delete_subject`, with a
  governance check that proves it.
- Don't add an approximate vector index to `mh_memory`. Per-subject recall is exact by design
  (SCALE-03).

## Benchmark a change

Every ranking change is judged by the benchmark, not by intuition.

For routine changes, `memhouse bench guard` is enough. For a ranking experiment, compare runs
directly:

```bash
memhouse bench download longmemeval-s
memhouse bench run --dataset longmemeval-s --stride 10 --label before     # 50 questions, ~1 min
# … make the change, rebuild …
memhouse bench run --dataset longmemeval-s --stride 10 --label after
memhouse bench report bench-results/*before* bench-results/*after*        # side-by-side with CIs
```

```mermaid
flowchart LR
    A[idea] --> B["stride-10 sample<br/>(free, ~1 min)"] --> C{"better and<br/>outside the CI?"}
    C -- no --> A
    C -- yes --> D["full retrieval run<br/>(free, all 500 + LoCoMo)"] --> E["governance suite"] --> F{"QA impact?"}
    F -- yes --> G["paid QA run<br/>--qa --max-cost-usd N"] --> H[update benchmarks.md]
    F -- no --> H
```

- Retrieval runs need no LLM and cost nothing. Run them as often as you like.
- QA runs (`--qa`) call paid models. Use them only to confirm a change, and always set
  `--max-cost-usd`. Each report records its tokens and spend.
- Tune on a sample, then confirm on the full set, so you don't overfit the sample.
- See [benchmarks.md](benchmarks.md#reproduce) for the commands behind every published number.

## Conventions

- **Errors:** `anyhow` with context. Messages say what to do ("run `memhouse init`", "use a new
  database"). The REST layer maps "not found" to 404 and "required", "limit is", "empty" and
  "expected" to 400, so keep that wording for client errors.
- **No LLM on the hot path.** Write and recall must stay deterministic and fast; LLM work happens
  in background workers.
- **Every data change writes an audit event**, and every new kind of derived data is purged on
  deletion.
- **Config:** every new key gets a default in `config.rs`, a doc comment, and a row in
  [configuration.md](configuration.md).
- **Comments** explain *why*, and cite the requirement id (`TR-…`, `GOV-…`) when there is one.
