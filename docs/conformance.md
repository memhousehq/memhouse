<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Conformance kits

MemHouse's engine talks to the outside through a few interfaces: a store, an intake queue, an
embedder, a reranker, a chat model, a context provider and an authorizer. An **adapter** is an implementation of one
of them. A **conformance kit** is a reusable test suite for one adapter type: an adapter that
passes its kit can replace the default one without a change to the engine (requirements
TR-CORE-02 and DEP-02). The **profile suite** checks the other direction: that every way into a
deployment (REST, MCP, the command line) gives the same outcomes, because one engine answers
behind each (PROF-01, TR-CORE-01).

The kits are the crate `memhouse-conformance`. The Postgres profile runs all of them in the
governance suite, in CI.

## The kits

Each kit is one function that takes the adapter and returns a report. It never panics on a
faulty adapter: an error or a wrong answer is a failed check that says what was expected and
what the adapter did.

| Adapter | Interface | Kit | What it checks |
|---|---|---|---|
| Store | `memhouse_core::Store` | `run_store_kit(store)` | migration is repeatable; a write reads back; an exact duplicate is not stored twice; of several records with one content hash the lookup by hash gives the committed one, else the candidate, however the rows were written and updated; keyword and vector search; subjects and tenants are isolated; a revision keeps the old version, superseded and linked; held candidates are hidden; denied labels are filtered inside the store; **deleting a round deletes the facts extracted from it**; erasing a subject removes its records, derived facts and queued extraction jobs; the audit chain verifies; the embedding cache and idempotency keys round-trip; a file seen changed, deleted or renamed marks the code references to it stale, and their records with them, in its tenant and subject only, and the stored hash seen again clears it; a stale record is left out of search unless the query asks for it; revalidation gives a reference its new hash, and the marks are exported and imported with their record; a context provider's row reads back with its audit event, a due provider is leased to one claimant at a time and only the holder of the lease saves its progress, a change of its configuration or of `enabled` leaves its state, schedule and lease as stored (one exception: turning on a provider that has no due time makes it due at the time given, and one that has a due time keeps it), a sync's write to the external-id map is refused once its lease is no longer held, and the external-id map is upserted by its key and read by object, by page and by status; a template command is one transaction (its policy version stored, approved and activated, its suites, its install rows and its audit events are written together and read back whole); each of its conditions (the tenant's active install, its active policy version, each suite it writes or removes) refuses it by itself, as a conflict that leaves every table as it was; so do a row in another state than the change names, a policy version number that is taken and a second active install whatever the caller asked for, each after the other writes of the transaction were made; a rollback activates the earlier policy again and moves the active install; the list is the newest rows and the active one; and none of it reads or writes another tenant's rows; commitments held until fulfilled are read by subject, status, the object they name, what fulfilled them and their due date, soonest due first, only those that carry the server's mark, and a change of one is made together with its audit event, only while the record is still what the change was planned on, and under a provider's lease only while that lease is held; a flush adds to the usage meter's counters, a storage sample is replaced only by a newer one, and rows are read by tenant and window; of budget reservations asked at once that together exceed a tenant's cap only those that fit are granted, a refusal is counted, each stage is marked once with one audit event, the tiers stop in order (deferrable work, the large model, everything), a settlement lower or higher than the reservation is charged as it is, a reservation that lapses is charged in full once with its audit event, and one settled after its period ended is charged to that period; a budget change is one audited step that keeps the limits it does not name and clears the period's marks; a tenant's storage is its own, and erasing it removes its meter rows, budget, period rows and reservations and no other tenant's; an extraction job put back to wait is counted as deferred, not claimed before its time and not a failed attempt; the events due for [consolidation](consolidation.md) are the committed, old enough ones without a summary, grouped by everything that decides who sees them; a summary is written only with sources that are all still due, and of two written at once for the same events one is stored; a source that is deleted, relabelled or leaves `committed` takes its summary out of recall, and a sweep removes it with an audit event; a rollback leaves the sources as they were and keeps them out until they are allowed again, and the events of a refused summary are kept out only if all of them are still as they were read |
| Intake queue | `memhouse_core::traits::IntakeQueue` | `run_intake_queue_kit(queue)` | a queued record reads back as a candidate, in its tenant only; the queued commitments about an outside object are found by it; a subject's proposals are handed out one at a time and in order; leased work is not handed out twice, and other subjects are not blocked; a failed attempt is retried; a finished proposal keeps its outcome; an expired lease is taken over, and the stale worker's report changes nothing; a poison proposal is set aside; erasure drops queued writes; pruning removes only finished proposals |
| Embedder | `memhouse_core::Embedder` | `run_embedder_kit(&embedder)` | vectors of the declared size, finite and not zero; one per text, in order; the same text gives the same vector, alone or in a batch; a paraphrase is closer than an unrelated text; a question is closer to the passage that answers it; no text gives no vectors |
| Reranker | `memhouse_core::Reranker` | `run_reranker_kit(&reranker)` | one finite score per document, following the documents' order; the document that answers the query scores highest; the same input gives the same scores; no documents give no scores |
| Chat model | `memhouse_core::ChatModel` | `run_chat_kit(&model)` | a stable id; an answer to a plain instruction, in the JSON format asked for; consistent usage (a cost is never negative) |
| Context provider | `memhouse_core::provider::ContextProvider` | `run_provider_kit(&fixture)` | see [the provider kit](#the-provider-kit): pulls in pages, replays, changes and deletions after a cursor, rate limits and server errors as the errors a sync acts on, and a credential that is never shown, and no settlement of a commitment the outside system did not return |
| Authorizer | `memhouse_core::access::Authorizer` | `run_authorizer_kit(&authorizer)` | fail closed: a request with no operation, a credential with no permission, another tenant, a subject outside the principal's, and a write with a denied label are all refused; a read-only credential cannot write; a decision always runs in the principal's own tenant; denied labels reach the decision; a request cannot widen the caller's scope; the same request gets the same decision; a denial says why |

```rust
use std::sync::Arc;

#[tokio::test]
async fn my_store_conforms() {
    let store = Arc::new(MyStore::connect_to_an_empty_test_database().await.unwrap());
    memhouse_conformance::run_store_kit(store).await.assert_passed();
}
```

`assert_passed` panics with one line per failed check:

```text
store kit, store under test: delete_cascades_to_derived_facts: expected: deleting a conversation
round also deletes the facts extracted from it; found: after the round was deleted, 1 fact(s)
extracted from it are still stored (["We adopted a kitten called Marzipan last weekend."]) and a
recall returns 1 hit(s)
```

Notes for adapter authors:

- **Give the store kit a fresh, empty store** (a test database). It migrates the store for a
  64-dimension stand-in embedder and writes into tenants of its own; the intake-queue kit
  prunes finished proposals of every tenant. Neither is for a production database.
- Most of the store kit drives the real engine over your store, with a deterministic embedder
  and fact extractor (`memhouse_conformance::fakes`), so it tests the store the way it is
  used. A store without an intake queue, or without a claim of one subject's extraction jobs
  (`Store::enrich_claim_for`), fails the checks that need them.
- The model kits call the model: the embedder and reranker kits a handful of times, the chat
  kit once. With a paid model that is a paid call.
- The authorizer kit builds its own principals in the tenant `kit-tenant`, allowed the subjects
  `kit:*`. An authorizer that decides from stored relationships must allow those for the agent
  `agent:kit` and the user `user:kit-ana` before the kit runs.

## The profile suite

A **scenario** is a YAML file of steps. Each step is one of five operations that every way in
offers (`remember`, `recall`, `revise`, `forget`, `ingest`), with the outcome it must have:

```yaml
name: basic
steps:
  - remember: {content: "The warehouse in Tallinn has four loading docks."}
    save: docks
    expect: {status: committed, deduplicated: false}
  - remember: {content: "We plan to open a second warehouse in Riga next year."}
    save: plan
    expect: {status: candidate}
  - recall: {query: "How many loading docks does the Tallinn warehouse have?"}
    expect: {first: docks, excludes: [plan]}
  - revise: {id: docks, content: "The warehouse in Tallinn has six loading docks."}
    save: docks2
    expect: {status: committed, superseded: docks}
```

`save` names the record a step stores; later steps refer to it by that name. `expect` may give
`status`, `deduplicated`, `superseded`, a recall's `first` hit, hits it `contains` or
`excludes`, a `contains_text`, the rounds an ingest `stored`, and how many records a forget
`deleted`. The built-in scenario is
[`crates/memhouse-conformance/scenarios/basic.yaml`](../crates/memhouse-conformance/scenarios/basic.yaml):
a write, its exact duplicate, a preference, a held plan, a revision, an injection attempt that
must be quarantined and never recalled, an ingested conversation, and a deletion.

`run_profile_suite(&scenario, &ways)` runs the scenario through each **way**, each on a subject
of its own, and requires two things: every way meets every expectation, and all ways give the
same outcome at every step (ids replaced by their saved names). Four ways are built in:

| Way | How it calls |
|---|---|
| `Rest` | `POST {base}/v1/{operation}` with a bearer key |
| `Mcp` | `tools/call` at `{base}/mcp` with a bearer key, reading the tool's structured result |
| `Cli` | the `memhouse` binary with a configuration file (`remember`, `recall --json`, `revise --json`, `forget --json`, `ingest --json`) |
| `Process` | a program that stays running and answers one JSON line per request on its standard input and output: how an SDK in another language is run |

Anything else adds its own way by implementing the `Way` trait (one method: carry out an
operation with a JSON request and return the JSON response). The Lite profile (G16) and the
SDKs (G18) are run through the same scenario.

### The `Process` way

`Process::new(name, program)` (with `.arg(...)`, `.env(key, value)` and `.timeout(...)`) starts
the program at the first call and keeps it running. For each call it writes one line on the
program's standard input and reads one line from its standard output:

```text
→ {"op": "remember", "body": {"subject": "profile:basic:…", "content": "…", "wait": true}}
← {"ok": true, "result": {"id": "01a2…", "status": "committed", "deduplicated": false}}

→ {"op": "forget", "body": {"id": "…"}}
← {"ok": false, "error": "MemHouseError: 404 not_found: no such memory"}
```

`op` is `remember`, `recall`, `revise`, `forget` or `ingest`; `body` has the fields of the REST
request; `result` is the operation's response. An answer with `"ok": false`, a program that
ends, and one that does not answer within the timeout (60 s unless set) are each a failed step
with a message that says which. Lines on standard output that are not such an answer are
skipped; standard error is shown as it is.

### The SDKs

Each [SDK](sdk.md) has a driver that serves this protocol with the SDK's public client:
[`sdk/python/conformance/driver.py`](../sdk/python/conformance/driver.py) and
[`sdk/typescript/conformance/driver.mjs`](../sdk/typescript/conformance/driver.mjs). A driver
talks to the deployment at `MEMHOUSE_URL` with `MEMHOUSE_API_KEY`, or, with
`MEMHOUSE_EMBEDDED=<database file>`, to the embedded Lite engine through the SDK's embedded
transport.

The four [framework adapters](sdk.md#framework-adapters) of the Python SDK are ways of their
own: `openai-agents-adapter`, `langgraph-adapter`, `pydantic-ai-adapter` and
`llamaindex-adapter`. Their drivers carry out each operation through the adapter, the way the
framework invokes it, with no model in the loop:

| Driver | `remember`, `recall`, `revise`, `forget` | `ingest` |
|---|---|---|
| [`driver_openai_agents.py`](../sdk/python/conformance/driver_openai_agents.py) | the function tool's `on_invoke_tool`, with a tool context and the arguments as JSON text, as the runner calls it for a model's tool call | the run hook `on_agent_end`, with the user message as the run's input and the reply as the final output |
| [`driver_langgraph.py`](../sdk/python/conformance/driver_langgraph.py) | a compiled graph of one `ToolNode` with the adapter's tools, given an assistant message that carries the tool call | a compiled graph of the adapter's propose node, given the user message and the reply, with the session as the run's thread |
| [`driver_pydantic_ai.py`](../sdk/python/conformance/driver_pydantic_ai.py) | the toolset's `call_tool`, with a run context and the arguments validated by the tool's own validator, as the agent calls it for a model's tool call | the capability's `after_run` hook, with the user message as the run's prompt and the reply as the run's output |
| [`driver_llamaindex.py`](../sdk/python/conformance/driver_llamaindex.py) | the function tool's `acall` with the arguments, as an agent calls it for a model's tool call | the adapter's memory is put the user message and then the reply, as an agent does at the start and at the end of a run |

The request's `subject`, `session_id` and `wait` are what the adapter's memory object is built
with; the rest are the tool call's arguments. The result is the API's answer as the adapter
hands it back: the tool's output, or what the after-turn path recorded. A request field the
adapter has no place for, and an `ingest` of anything but one user/assistant round, fail the
step instead of going around the adapter. The one request a driver sends with the bare client
is the suite's cleanup after a run (`forget` of the whole subject), which is not a step of the
scenario: the adapters give an agent no tool that erases a subject.

The test `sdk_profile` of `memhouse-conformance` runs the basic scenario through `Rest`, the
Python driver, the TypeScript driver and the four adapter drivers, prints each way's outcomes
step by step, and fails on any unmet expectation or any difference between the ways. It is
ignored by default, since it needs a running deployment, Python, `uv` and Node:

```bash
scripts/sdk-conformance.sh              # starts a throwaway Lite deployment, runs it, and the SDKs' and adapters' own tests
scripts/sdk-conformance.sh --embedded   # also through both SDKs over the embedded bindings

# or against a deployment of your own
MEMHOUSE_URL=http://127.0.0.1:7077 MEMHOUSE_API_KEY=$(memhouse key) \
  cargo test -p memhouse-conformance --test sdk_profile -- --ignored --nocapture
```

| Variable | Meaning |
|---|---|
| `MEMHOUSE_SDK_PYTHON`, `MEMHOUSE_SDK_NODE` | the interpreters to run the drivers with (default `python3`, `node`) |
| `MEMHOUSE_SDK_ADAPTER_PYTHON` | the Python the adapter drivers run on, a version or an interpreter (default `3.12`; the frameworks need 3.10 or newer, Pydantic AI and LlamaIndex 3.11) |
| `MEMHOUSE_SDK_EMBEDDED` | a directory: run both SDKs over their embedded transport, each on a database file of its own there. No server is used, so the two SDKs are compared with each other; the interpreters must be able to import the bindings. The adapters are not part of this run |

The Python driver runs from the source tree (the SDK has no dependencies); the TypeScript one
needs the SDK built (`pnpm install && pnpm build` in `sdk/typescript`, which the script does).
The adapter drivers are started with `uv run --project sdk/python --extra openai-agents --extra
langgraph --extra pydantic-ai --extra llamaindex --locked`, in an environment of their own
(`target/sdk-adapters-venv`) that `uv` builds from the SDK's lock file; the first run downloads
the four frameworks.

## The provider kit

A [context provider](providers.md#writing-a-provider) reads an outside system, so its kit
needs that system to act on. You give it a `ProviderFixture`: an account of the system that
your tests control (a local mock server, or recorded answers), in which the kit creates,
changes and deletes objects and which it can make answer with a rate limit or a server
error. The kit calls only the provider and the fixture: no store, no network of its own.

```rust
#[async_trait]
impl ProviderFixture for MyAccount {
    fn provider(&self) -> Arc<dyn ContextProvider> { /* a connector with the valid credential */ }
    fn provider_with(&self, credential: &str) -> Arc<dyn ContextProvider> { /* one the account refuses */ }
    fn credential(&self) -> String { /* the valid one, to look for it in what the provider returns */ }
    fn object(&self) -> &'static str { "contact" }   // a type with a subject of its own
    async fn create(&self, n: usize) -> Vec<String> { /* n objects; their ids */ }
    async fn change(&self, id: &str) { /* at least one fact reads differently */ }
    async fn delete(&self, id: &str) { /* the way the system deletes */ }
    async fn throttle(&self, requests: usize, retry_after_secs: u64) { /* 429 */ }
    async fn fail(&self, requests: usize) { /* a server error */ }
    // Only for a provider that declares object types that settle commitments:
    fn settling(&self) -> Option<&dyn SettlingFixture> { Some(self) }
}

#[async_trait]
impl SettlingFixture for MyAccount {
    fn object(&self) -> &'static str { "ticket" }
    async fn create(&self) -> String { /* one open ticket; its id */ }
    async fn touch(&self, id: &str) { /* change it without solving it */ }
    async fn fulfil(&self, id: &str) { /* the system's state for "done" */ }
    async fn reopen(&self, id: &str) { /* open again */ }
}

#[tokio::test]
async fn my_provider_conforms() {
    memhouse_conformance::run_provider_kit(&MyAccount::start().await).await.assert_passed();
}
```

| Check | What it asks |
|---|---|
| `descriptor_is_consistent` | a lower-case kind, object types named once, the fixture's type among them with a subject of its own |
| `first_pull_hands_over_every_object` | from the beginning, in pages of 3, each of 7 objects is handed over, and no deletion; no page holds more than the limit; every item has an id and facts with a facet and text each |
| `a_page_can_be_replayed` | pulling twice from the same cursor gives the same changes and the same next cursor |
| `nothing_new_after_the_cursor` | with nothing changed, the last cursor hands over no deletion and no object in another state |
| `a_rate_limit_names_the_wait_and_loses_nothing` | a 429 with `Retry-After: 7` is `RateLimited` with 7 seconds, retryable, and pulling again from the same cursor hands over the change that was waiting when the limit came, and no deletion (nothing was deleted) |
| `a_server_error_is_retryable` | a server error is `Unavailable` |
| `a_change_is_handed_over_after_its_cursor` | the changed object comes with other facts, no other object does, and no deletion comes with it |
| `a_deletion_is_learned` | the deletion is reported with the object's type and id, and no other; for a provider that compares ids, the snapshot lists every other object and not the deleted one |
| `a_foreign_cursor_is_refused` | a cursor the provider did not give is `Invalid`, not a pull from somewhere |
| `a_refused_credential_is_final_and_not_shown` | a refused credential is `Unauthorized`, not retryable, and neither the error's text nor its debug form shows it, even when the system echoes it |
| `no_settlement_before_anything_settled` | while no object of the account is in a settling state, no pulled object carries a settlement ([TR-TPL-05](providers.md#settling-commitments)), whatever its type; and a provider that declares settling object types brings a `SettlingFixture` for one of them |
| `a_settlement_is_what_the_outside_system_returned` | only for a provider that declares a settling type: an object of it carries no settlement while it is open or changed, carries `fulfilled` once the outside system has it as done (the same when the page is pulled again), no other object is settled with it, and it carries none again once it is reopened |
| `the_credential_is_in_no_cursor_and_no_error` | no cursor, no error and no page (the changes of a pull, the ids of a snapshot) the provider returned to any pull or snapshot of the kit holds the valid credential (also not the error for a refused credential, and also when an earlier check could not go on), and neither does its kind |

A failed check quotes what the provider returned. The report holds neither the fixture's
credential nor the one the kit makes up: both are replaced by `[credential]`, in what was
found and in the adapter's name, before it is returned, so a provider that shows its credential fails the kit without the credential
reaching a test log.

The four shipped providers run it against `memhouse_providers::testing::MockAccount`
(`crates/memhouse-providers/tests/kit.rs`). What the kit does not cover is the sync engine's
side (principal, gate, id map, erasure): that is the same for every provider and is tested
once, in `crates/memhouse-providers/tests/sync.rs` and in the governance suite.

## Where they run

`memhouse bench run --suite governance` runs two checks with the kits:

- `adapter_conformance`: the Postgres store and its intake queue on an empty database, the
  configured embedder (and reranker, when one is enabled), the default authorizer, and the
  chat kit with a stand-in model (no external chat model is called; the embedder kit does call the
  configured embedder, which is a paid call when that is a paid API). Then the same store on a
  database where deleting an extracted fact silently does nothing: the store kit must fail and
  name the dropped cascade.
- `profile_conformance`: the basic scenario through REST, MCP and the command line against one
  Postgres deployment.

Hosted CI runs the governance suite on every pull request, so both run there.

The run through the SDKs is not part of the governance suite, which must not need Python or
Node: it is `scripts/sdk-conformance.sh`, for a machine or a CI job that has `uv` and `pnpm`.
Hosted CI runs it, with `--embedded`, in a job of its own (`SDKs, embedded bindings and
adapters`). What the suite does check of the embedded transport is that it runs the server's
controls (`embedded_same_controls`, on a throwaway store of the profile under test).

The suite itself is store-neutral: `memhouse bench run --suite governance --database-url
sqlite:/path/to/a/new/file.db` runs it on the [Lite profile](lite.md). A check that cannot
apply to a profile says so, with its reason, and is counted apart from the passed and failed
ones. On Lite five do not apply: the Postgres query-plan check, the in-place upgrade of a
version-1 Postgres database, the per-language text-search check, and the two checks of what
only a Postgres database has: row-level security and monthly partitions (G22).
