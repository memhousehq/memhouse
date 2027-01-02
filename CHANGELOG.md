<!-- SPDX-License-Identifier: Apache-2.0 -->
# Changelog

All notable changes to MemHouse. Versions follow [Semantic Versioning](https://semver.org/); the
REST and MCP API has its own version and stability policy ([docs/api-stability.md](docs/api-stability.md)).

## Unreleased

- **Relationships between principals and subjects.** `/v1/relationships` records who stands in which
  relation to which subject, directly or through groups, with a validity, a purpose and the consent it
  rests on ([docs/api.md](docs/api.md#relationships)). With `[access] authorizer = "rebac"` an agent
  or a user gets to a subject only through such a relationship, an agent never further than the user
  it acts for, and an ended one stops counting in every process within about a second
  ([docs/governance.md](docs/governance.md#access-by-relationship)). Off by default, and a preview.
  The database schema is version 20; it upgrades in place.
- **Links between subjects**, such as a mother and her newborn, can be made, listed and removed
  through the API ([docs/api.md](docs/api.md#links-between-subjects)). A link gives no access, and
  only those who may read both subjects see it. A preview.
- Background extraction reads the turns of a conversation together instead of making one model call
  for every turn: up to about 2,000 tokens, or once the conversation has been quiet for five
  minutes. In a benchmark on LoCoMo, chunks of this size gave 4 to 6 points more right answers than
  single turns, with 114 calls instead of 2,977; its chunks were cut from stored conversations,
  also across sessions, without the waiting times.
  New settings: `[enrich] gather_tokens` (0 turns it off), `gather_quiet_secs`,
  `gather_max_wait_secs`.
- **What a fact is about.** With `[enrich] categories` the extractor names it from a closed list of
  20 categories, kept as tags such as `about:place`. With `[memory] category_weight` a question that
  names a category ("which cities has she visited") gets one more search over the facts with its tag.
  Both are off by default, the gain is not measured yet, and only the English language pack names
  categories so far ([docs/configuration.md](docs/configuration.md#memory)).

## 2.0.0

A new implementation in Rust on Postgres + pgvector. It replaces the Elixir implementation
(0.x), which is archived, with its history, releases and issues, at
[memhousehq/archive-memhouse](https://github.com/memhousehq/archive-memhouse); there is no upgrade
path from 0.x data other than export and import.

### In short

- **Memory with rules.** Every write passes a gate (redaction, injection quarantine, duplicates,
  corrections) and can be explained, audited, held for legal reasons and erased with a certificate.
- **Two profiles, one engine.** `memhouse up --lite` runs on one SQLite file; Standard runs on
  your own Postgres with pgvector. `memhouse migrate` moves between them.
- **Reach it your way.** REST, MCP, a command line, an admin console, Python and TypeScript SDKs,
  Lite embedded in a Python or Node.js process, and adapters for the OpenAI Agents SDK, LangGraph,
  Pydantic AI and LlamaIndex.
- **Templates** for support, sales, success, coding and personal use, as versioned, signed packages.
- **Connectors** for HubSpot, Zendesk, Salesforce and Shopify, tested against mock accounts so
  far, and importers from Mem0, Zep and chat logs.
- **Install** with a script, Homebrew, a container image, a Helm chart, Cargo, PyPI or npm. The
  release's files are listed in signed checksums, and the image and the chart are signed by digest
  ([docs/install.md](docs/install.md),
  [docs/security/supply-chain.md](docs/security/supply-chain.md#the-container-image)).

**From a release candidate:** 2.0.0-rc.3 has schema version 12 and 2.0.0 has 19. The upgrade is
automatic and only adds; Lite writes a copy of the file first. Take a backup before you upgrade
Postgres. While a legal hold is active or a deletion request is open, stop every old process before
the first new one starts ([docs/operations.md](docs/operations.md#upgrades)).

### In detail

- `occurred_from` and `occurred_to` on a recall look inside a period; the MCP `recall` tool takes
  them and `mode`, and tells an agent when to recall again (API 1.18.0).
- Write gate with redaction and injection quarantine, deduplication, supersession, validity
  windows and `as_of` recall.
- Hybrid recall (BM25 and vectors, weighted RRF, optional cross-encoder, token budget) with a
  stored explanation for every recall.
- Public API v1 over REST and MCP: remember, recall, revise, forget, ingest; idempotency keys,
  scopes, structured and rendered output; OpenAPI 3.1 document (API version 1.2.0).
- Principals, per-principal API keys, short-lived agent tokens, propose-only agents, labels and an
  authorizer checked on every operation.
- Hash-chained audit log, deletion ledger, retention; Memory Format v2 export and import.
- OpenTelemetry traces and a Prometheus metrics endpoint. Logs and traces carry identifiers and
  timings, never memory content or query text; errors from embedding and LLM providers keep only
  the status and the provider's error type and code.
- Policy engine v1: behaviour policy as a structured spec (memory types, write gate, retention,
  redaction, denied labels, ranking weights), compiled under governance so it can only tighten it;
  only approved, versioned specs run; diff, approve with a named approver, roll back, without a
  restart; every record and trace carries the policy version (`memhouse policy`, `/v1/policies`,
  API 1.3.0, schema version 5).
- Write pipeline v2: every write is authorized, redacted and durably queued, then answered
  `candidate` at once (`wait: true` to answer after the gate); a statement gate commits facts,
  holds plans and speculation as candidates (recalled only with `include_candidates`), and
  supersedes what a correction or a changed value updates; structured records are answered by
  exact query; workers resume proposals after a crash and set poison ones aside; failed
  retrieval answers empty and flagged, a write that can't be queued is refused as retryable
  (`503 unavailable`). API 1.4.0, schema version 6 (`mh_intake`), `[intake]` settings.
- Memory types: each type has its own write gate, retention, retrieval method and access rules,
  set per type in the compiled policy (`[types.<kind>]` sections tighten them). Working memory is
  a session's scratchpad, served first from a per-session cache; scopes inherit from tenant to
  session and a keyed preference resolves user over team over org
  (`GET /v1/subjects/{subject}/preferences`); `POST /v1/promote` writes an audited, linked record
  of another type; agents read each other's agent-scoped memory only with a grant
  (`/v1/grants`, `memhouse grant`); procedural memory waits for confirmation and the new
  `taxonomic` kind for an administrator's approval. API 1.5.0, schema version 7 (`mh_grant`),
  `[memory] working_cache_*` and `[intake] preference_signals` settings. Behaviour changes for
  1.4 clients are listed in [docs/api-stability.md](docs/api-stability.md).
- Ranking and packing v2: the final score combines relevance, recency, confidence and validity
  with weights from the compiled policy (`[ranking] relevance_weight`, `confidence_weight`,
  `validity_weight`); recall leaves out near-duplicates by vector cosine and text shingles and
  fills the freed places (`dedup`, `dedup_cosine`, `dedup_overlap`); `token_budget` is a hard cap
  on the hits and on the rendered block; `render_format` picks the block's form (`plain`,
  `markdown`, `xml`). API 1.6.0; `[memory] relevance_weight`, `confidence_weight`,
  `validity_weight` and `recall_dedup*` settings. The budget change for 1.5 clients is recorded in
  [docs/api-stability.md](docs/api-stability.md).
- Evaluation platform: suites of scripted conversations with ground truth at checkpoints (YAML),
  replayed through the real write and recall paths in a scratch tenant and scored for storage
  and retrieval precision, recall and F1, the stale-fact rate and the contamination rate;
  `memhouse bench synth` generates them from a seed for five profiles; `memhouse eval` stores a
  tenant's suites and replays; the regression gate replays them before a policy is approved and
  refuses one that degrades them (`[eval]` settings, `policy.gate` and `policy.refuse` audit
  events); `[write_gate] corrections` in a policy spec. API 1.7.0, schema version 8
  (`mh_eval_suite`, `mh_eval_run`). See [docs/evaluation.md](docs/evaluation.md).
- Fixed: a correction containing a word with letters outside ASCII ("Kraków") made its intake
  job panic and the write was set aside; the shared-word check now cuts between letters.
- Language packs: every word list and phrase pattern of the statement gate, query planning and
  the injection screen is data, one TOML file per language, validated and compiled at start.
  Packs for the 24 official EU languages are built in (English stable, the others drafts until
  a speaker reviews them), each with a labelled test set; `[language] enabled` turns on several
  at once, `packs_dir` loads your own, and a tenant's policy may narrow the set. The language of
  each write and question is detected without a model and recorded on the record; each record
  is indexed with its language's Postgres text-search configuration. The injection screen is
  never narrowed: every enabled pack's phrases and the built-in English ones apply to every
  write. With English alone, behaviour is unchanged. `memhouse lang list|check|detect|schema`;
  API 1.8.0 (`language` on a record, `language.enabled` in a policy spec), schema version 9.
  See [docs/languages.md](docs/languages.md).
- Coding template: memories linked to files, git-aware staleness and file-touched recall. A
  memory names the files it is about with their content hash (`code_refs`); when a file is
  reported changed, deleted or renamed with other content, the memory is stale and left out of
  default recall, in both profiles, until it is revalidated (`POST /v1/code/revalidate`),
  revised or forgotten. `POST /v1/code/touched` returns the memories linked to files an agent
  opened or edited, under the access decision of a recall, with those needing revalidation
  listed apart; `POST /v1/code/changed` reports a commit's files. `memhouse hook file-opened |
  file-edited | post-commit` are the adapters harnesses and git run: they take the file's git
  blob hash (they prefer git's own, and fall back to hashing the file as read when git is not
  installed or cannot hash it), only call the API and never block a read, an edit
  or a commit;
  `memhouse connect claude-code --hooks` and `gemini --hooks` install them without touching
  other hooks, `memhouse hook install-git` the post-commit hook, and `memhouse remember
  --file` links a memory from the command line. MCP: `file_memories` and `revalidate`, and
  `code_refs` on `remember` and `revise`. API 1.9.0, schema version 10 (`stale_since` and
  `seen_hash` on a code reference, exported in Memory Format from schema 10). See
  [docs/coding.md](docs/coding.md).
- Procedural memory is promoted on repeated correction: an agent's procedural proposal marked
  as a correction is committed without a reviewer once the same correction has been given
  `[intake] procedural_corrections` times (3; one occurrence never promotes, 0 turns it off),
  audited with the reason and the count. A reviewer's confirmation works as before.
- Changed: a `procedural` memory is returned by a recall only for a task it matches (two
  content words in common with the query, a requested tag, or a file named in the new `paths`
  field); one that does not is listed in the explanation with the reason `task`.
- Changed: the `coding` profile of `memhouse bench synth` covers the template's memory
  categories and writes suite format 2 (file links, file changes, file-touched questions), so
  `bench/suites/coding` is a new suite; it is now a tier 1 run of the benchmark guard. Format
  1 suites and the other profiles are unchanged.
- Fixed: a write identical to a stored one is matched with the live record of that content (committed, else candidate), not with whichever row the store returned first; a rejected repeat could be picked on Postgres, and a repeated correction was then not counted.
- Changed: on Postgres the recall statement is planned for the values of each call instead of
  being kept as a prepared statement. A kept statement could be given a generic plan that
  knows no subject and joins by nested loops, several times slower on a large subject.
- Corrections replace what they correct: a statement with a correction marker ("no longer",
  "actually", "correction:") supersedes every older version of the fact, at a lower similarity
  than an unmarked value update (`[intake] marked_correction_threshold`, 0.6). On the synthetic
  starter suite the share of questions about a corrected fact that still get a stale version
  fell from 84.9% to 15.1%.
- Tiered write gate (`[intake] classifier = "tiered"`): the rules first, a small model when
  they find no marker, a large model only when the small one is unsure and the tenant is within
  its cap. A model can add caution, never release what the rules hold.
- Tiered extraction: every extracted fact carries a confidence (how much of it is found in the
  rounds it cites); with `[enrich] escalate`, an unsure session is extracted again by a larger
  model, for at most 30% of a tenant's sessions. Tier metrics for both.
- Suites can be replayed as ingested conversations (`memhouse bench run --suite ... --enrich`),
  which scores the extracted facts.
- The Lite profile: `memhouse up --lite` runs the same engine on one SQLite file, with no
  Docker and no database server (`sqlite:` database URL; FTS5 keyword search, exact vector
  scoring over half-precision vectors). `memhouse backup` and `memhouse restore` for Lite,
  the restore re-applying every deletion made since the backup; an automatic upgrade first
  writes a copy of the database. See [docs/lite.md](docs/lite.md).
- `memhouse migrate --from <url> --to <url> [--dry-run]` moves a whole installation between
  profiles (Lite to Standard and back): records, vectors as stored, policies, principals and
  keys, the deletion ledger and the audit chain. Every record is verified by hash before the
  configuration is switched; the source is only read. See
  [docs/operations.md](docs/operations.md#moving-between-profiles).
- The built-in local models are pinned to a revision, and every model file's SHA-256 is checked
  on download and when first loaded (`[embedding] revision` and `sha256` pin other models).
- The governance suite runs on both profiles; a check that cannot apply to a profile is
  reported as not applicable, apart from passed and failed.
- Conformance kits (`memhouse-conformance`): one reusable test suite per adapter type (store,
  intake queue, embedder, reranker, chat model, authorizer) and a profile suite that runs one
  scenario through REST, MCP and the command line and requires the same outcomes. `revise`,
  `forget` and `ingest` take `--json` on the command line. See
  [docs/conformance.md](docs/conformance.md).
- Python and TypeScript SDKs (`sdk/python`, `sdk/typescript`), generated from the OpenAPI
  document, with lifecycle hooks that only call the API; MemHouse embedded in a Python or Node
  process (`bindings/python`, `bindings/node`): the whole REST API in process, with the same
  authentication, write gate and audit; adapters for the OpenAI Agents SDK and LangGraph. The
  profile scenario gives the same outcomes through each. See
  [docs/sdk.md](docs/sdk.md).
- Admin console at `/` in both profiles, replacing the Memory Browser page: view, search, edit,
  supersede and delete memories; the explanation of a recall; the review queue with candidates
  and quarantined records (approve, reject, or rephrase and approve: the new wording passes
  the write gate, and a quarantined record is never committed as it stands); principals and
  keys; policy versions; evaluation suites, replays and each quality metric by policy
  version; and a profile advisor that warns from 80% of the sizes Lite is measured at and
  names the `memhouse migrate` command (also `GET /v1/advisor` and a line of `memhouse
  doctor`). The console holds no rule of its own: every action is an API call as the
  logged-in principal. **Session login** replaces the key in the browser's storage: a key is
  presented once (`POST /v1/session`), the browser keeps a cookie script cannot read
  (`HttpOnly`, `SameSite=Strict`, `Secure` except on a loopback host), requests made with it
  need the session's CSRF token and the server's own origin, and the session ends on logout,
  expiry, idleness, key revocation or a disabled principal. The pages are served with a
  Content-Security-Policy without inline script or style. **CORS is closed by default**:
  browser pages of other origins are refused unless listed in `[server] cors_origins`
  (before, every origin was allowed). API 1.10.0: `/v1/session`, `GET /v1/review/queue`,
  `/v1/principals`, `/v1/keys`, `/v1/eval/*`, `/v1/advisor`, `content` on a review, and the
  `principal:manage` permission (an admin key created before does not carry it: create a new
  one). Schema version 11 (`mh_session`; a Lite file is copied before the upgrade, as for
  every schema version). `memhouse restore` ends every console session. New settings:
  `[server] console`, `cors_origins`, `public_url` (the server's origin behind a proxy that
  rewrites `Host`), `session_ttl_secs`, `session_idle_secs`, `session_cookie_secure`, and
  `[advisor]`. See [docs/console.md](docs/console.md).
- A proposal that fails and will be retried always keeps its content in the intake queue (found
  by the queue's kit).
- Identifiers and words are matched with Unicode letter classes ("Č-1001" is an identifier).
- `memhouse bench`: LongMemEval, LoCoMo, LLM-judged QA with cost caps, and the governance suite.
- The CLI stops quietly, with status 141, when the program reading its output exits early
  (`memhouse recall ... | head`).
- Packaging and release:
  a container image that runs as an unprivileged user on a distroless base with no shell, a
  read-only root filesystem and its own health check; a Helm chart (`deploy/helm/memhouse`) for
  your own Postgres, which takes the database URL only from an existing Secret; `install.sh`,
  which installs a release binary only after its checksum, and with cosign its signature, has
  been verified; a Homebrew formula generated from the release's checksums; crates.io metadata
  for the nine crates; one product version in lockstep across crates, SDKs, bindings and
  chart (`cargo xtask version`); a release workflow that starts from a signed tag, signs
  keylessly with Sigstore, attests build provenance and a CycloneDX SBOM, and publishes
  through OIDC trusted publishing with no stored token; a documentation site built from
  `docs/` (`cargo xtask site`). See [docs/install.md](docs/install.md),
  [docs/release.md](docs/release.md) and
  [docs/security/supply-chain.md](docs/security/supply-chain.md).
- Release binaries for Linux need glibc 2.39 and the C++ runtime of GCC 13 (Ubuntu 24.04,
  Debian 13): the prebuilt ONNX Runtime sets that floor. Older systems use the container image.
- `memhouse serve` shuts down gracefully on SIGTERM as well as on Ctrl-C: as the first process
  of a container it used to ignore SIGTERM and was killed at the end of the grace period.
- `memhouse health` asks a running server's `/health` and exits non-zero when there is no
  answer (the container image's health check).
- Two servers that share one model cache no longer discard each other's model download: the
  file a download is written to was named after the process id, which is 1 in every container.
- The minimum Rust version is 1.94 (the workspace said 1.85, which its own dependencies do not
  accept). A checkout needs symbolic links to build.
- Governance II (API 1.11.0, schema version 12; `docs/governance.md`):
  - **Legal hold** on a subject, user, agent, source, scope level or tenant
    (`memhouse hold add / list / release`): held records are exempt from retention and from
    every `forget`, which answers with `held`; the deletion is carried out when the hold is
    released.
  - **Deletion workflow**: every `forget` is a request with canaries sampled before the
    deletion and looked for afterwards in every representation, and ends in a completion
    certificate whose hash the audit chain carries (`deletion_id` in the answer;
    `memhouse deletion certificate <id> [--verify]`, `memhouse deletion list`).
  - **Retention per type and scope** from the policy (`[[retention.scopes]]`), as a durable run
    that resumes after a restart without removing or counting anything twice; expired working
    memory is now purged, not only hidden. The built-in default still keeps episodic memory:
    an upgrade deletes nothing.
  - **`memhouse restore` on Postgres** re-applies a deletion ledger
    (`memhouse backup <dir> --ledger-only`) to a restored database, and `memhouse serve`
    refuses a database older than the one it last served until that is done
    (`[governance] restore_guard`).
  - **Bulk purge**: `forget` by source removes what was derived and promoted from the source's
    records; `[governance] untrusted_sources` holds writes from listed sources as candidates,
    and `memhouse forget --untrusted` purges them.
  - **Redact, mask or reject** per category (`[governance] actions`, `redaction.actions` in a
    policy).
  - **`memhouse audit anchor`** records the audit head outside the database and verifies
    recorded anchors against the chain; `[governance] audit_anchor_path` schedules it.
  - **SIEM export** of audit events as CEF over syslog and as OTLP logs, within seconds
    (`[siem]`).
  - **`memhouse evidence export`**: a bundle of evidence read from the installation, mapped to
    SOC 2 criteria and ISO/IEC 27001:2022 Annex A controls.
  - Postgres, both off by default: **row-level security** on every memory table as a second
    line, with session settings set by the service (`[database] row_level_security`), and
    **monthly partitions** for episodic memory that retention drops whole
    (`[database] episodic_partitions`, converted in place).
  - The governance suite has 97 checks (92 apply on Lite).
- Event dates (API 1.13.0, extraction prompt `facts-v2`): a fact extracted from "we went hiking
  last Friday" says "on 14 July 2023" in its text and carries that day as its event time and as
  `metadata.event_date`, with the time it was said (its round's) in `observed_at`. An event is
  never dated after the day it was said: such a date is left out. A
  time that cannot be worked out leaves `metadata.event_date` absent; `occurred_at` is then
  the time the fact was said, as before, so it is `metadata.event_date`, not `occurred_at`,
  that says a date was resolved. The rules resolve the same phrases without a model, for
  statements written directly and for the excerpts of a `context` block. A revision that names
  no metadata is dated by its own text, not by the text it replaces. A fact from a session
  that carries no time at all gets no event date. Relative times are resolved from the user's
  words only: a reply that says "three weeks ago" does not date what the user did.
  Extraction prompt `facts-v5` tells the model the same, and gives no date to "recently",
  "lately" or "just", which it often made the week before. The model copies the user's words
  behind every date, and rules work the date out from those words again: a date that differs is
  corrected or left out, and one nobody stated is cut out of the fact's text. "A few weeks ago"
  is no longer counted as three weeks, in any language: such words stay in the fact as they were
  said (language packs have a new list, `[time] vague`). Sessions extracted before keep their
  facts; a session extracted again is not served from the cache.
- Long replies are stored whole: an ingested round keeps every reply in full (before, the text
  past `[memory] assistant_chars` was stored nowhere), up to the policy's limit for one record
  (`write_gate.max_content_chars`: a round longer than that is still cut there, and what is
  cut is neither stored nor searched). The keyword search reads all that is stored, and
  the round's vector is made from the text up to that many characters into its first long
  reply (`metadata.vector_chars`). A conversation stored before is not stored again, and the
  cached vector of such a round is erased with it.
- `render_format = "context"` on a recall: the answer context (facts with the day they were
  said and the day of their event, a mark on a fact that a later one restates, the excerpt a
  fact was read from, excerpts with their relative dates resolved), returned with
  `instructions`, the recommended answer instructions. MCP clients get the instructions with
  the server's own. `[memory] context_whole_rounds` (3) sets how many excerpts are whole.
- `memhouse bench run --qa --answer-prompt 3` answers with that block and those instructions;
  `--qa-dry-run` writes the prompts without calling a model. The governance suite has 100
  checks (95 apply on Lite): `event_dates`, `current_value` and `long_reply` are new.
- Reranking has its own deadline, `[rerank] timeout_ms` (5 s), instead of what was left of
  `[memory] recall_timeout_ms`: with `[rerank] enabled = true` every recall used to pass the
  450 ms of retrieval and answer empty. Out of time or failed, reranking is left out and the
  recall returns the fused results with `rerank_skipped` set (API 1.12.0).
- Recall on Postgres fetches the returned rows by primary key whatever the planner's statistics
  say about the subject, and the vectors for near-duplicate removal in pgvector's binary form.
- `memhouse bench run` counts recalls that were degraded, reports them, and refuses to score a
  run that has any (`--allow-degraded` scores them as they came back); the benchmark guard
  fails on such a run.
- Fixed: several processes that start together on an empty Postgres, as the Helm chart's two replicas
  do, wait for each other's schema migration. One of them could stop with a duplicate key error and
  had to be started again.
- The Helm chart writes whole numbers of a values file as integers, and documents
  `sslmode=verify-full`: without an `sslmode` the connection to Postgres is not verified.
- Context providers (API 1.14.0, schema version 13; `docs/providers.md`): connectors that keep
  memory in step with an outside system. `memhouse provider add | list | status | sync |
  enable | disable | remove | kinds`, and `memhouse serve` syncs them on a schedule. What a
  provider pulls is written through the normal pipeline as its own principal
  (`agent:provider-<name>`, confined to the subjects under its prefix): a changed value
  supersedes the stored fact, and an object deleted outside has its subject erased through
  the deletion workflow, with a certificate; a legal hold outlasts it. Providers for HubSpot
  (contacts, companies, tickets) and Zendesk (end users, tickets with their public
  comments), and thinner ones for Salesforce (accounts, contacts, cases) and Shopify
  (customers). A credential is given as the name of an environment variable
  (`--token-env`) and is never stored or logged. The external-id map, with each provider's
  cursor and last sync, is on the console's new Providers page and at `GET /v1/providers`
  and `GET /v1/providers/{name}/ids` (preview); a principal limited to some subjects reads
  only the rows of those subjects there. `[providers]` sets the schedule and limits.
  The providers are tested against mock accounts only, not against real ones.
- Importers (`docs/importers.md`): `memhouse import --format mem0 | zep | chatlog` writes a
  Mem0 export, a Zep export or a chat log (JSON Lines, a list of conversations, a ChatGPT
  data export, or plain `speaker: text` lines) through the write gate into the configured
  tenant, and reports every record it could not map with the reason (`--dry-run`,
  `--report`). On the constructed reference exports 99.27% (Mem0), 99.35% (Zep) and 99.50%
  (chat log) of the records map.
- A provider conformance kit (`memhouse_conformance::run_provider_kit`), which the four
  providers pass, and a new crate, `memhouse-providers`. Seven governance checks are new:
  `provider_principal_gate`, `provider_supersede`,
  `provider_deletion_erasure`, `provider_deletion_hold`, `provider_secret_hygiene`,
  `provider_ids_subject_bound` and `import_tenant_bound`.
- Adapters for two more agent frameworks in the Python SDK, Pydantic AI
  (`memhouse[pydantic-ai]`) and LlamaIndex (`memhouse[llamaindex]`), beside the OpenAI
  Agents SDK and LangGraph ones (`docs/sdk.md`).
- Background processing on your own subscription (`docs/subscriptions.md`): `memhouse enrich use
  chatgpt` runs enrichment on your ChatGPT plan through Sign in with ChatGPT, after asking for
  your consent to background use; `memhouse enrich use claude` sets up a Claude API key, which the
  monthly API credits of a Max, Ultra or Team plan can pay for. Both pick a cheap model and write the
  terms of use above the setting. `memhouse enrich test | terms | off | sign-out`. Agent command
  lines (`claude-code`, `codex`, `gemini-cli`, `copilot`, or `command` for any other) work too, as a
  grey area of their terms and after a warning. On a subscription one call runs at a time (at most 60
  an hour by default), a usage limit pauses the queue without using up attempts, and the server
  must be bound to loopback. New settings: `[enrich.llm.subscription]`.
- `provider = "anthropic"` no longer sends `temperature`, which current Claude models refuse (set it
  in `extra` for an older one), and pauses the queue when the account has no credit left.
- Template packages (API 1.15.0, schema version 14; `docs/templates.md`): a template is a
  versioned package (a manifest, the agent's guidance, an optional policy and evaluation
  suites) with a SHA-256 digest and an optional Ed25519 signature. `memhouse template install
  | upgrade | rollback` apply one to a tenant in one command on Postgres and on Lite: the
  package's policy is compiled under the tenant's governance, proposed and approved as a
  version of the tenant's policy (the regression gate runs), its suites are registered, and
  the install is recorded and audited; a rollback brings the previous install back with its
  policy, suites and guidance. A command prepares its whole change without writing it and
  then writes it in one transaction (the policy version with its approval and activation,
  the suites, the install rows and every audit event), which is refused, with nothing
  written, if the tenant's template, active policy or one of those suites changed meanwhile:
  of two commands at once one is refused having changed nothing, and a command that stops
  has changed nothing or is complete. A suite the tenant registered itself, or registered
  again over a template's, is never replaced or removed by a template command (the result
  lists it under `suites_kept`). A package is installed only if it is built in, signed by a key
  of `[templates] trusted_keys`, or allowed for that command with `--allow-unsigned` (which
  the audit event records); one whose signature does not verify is always refused.
  `memhouse template keygen | pack | sign | verify | publish | list | show` make, check and
  publish packages to a local registry directory. The five built-in templates are packages
  compiled into the binary, with the guidance and settings they had; `--template` on `up` and
  `init` works as before. An agent's MCP instructions come from the template installed for
  its tenant, when one is. New routes, as preview: `GET /v1/templates` and
  `POST /v1/templates/{name}/install`, `/upgrade` and `/rollback`. Not in this change: a
  remote registry, new template content, and layered policies. The governance suite has 110
  checks (105 apply on Lite): `template_signature`, `template_install_versioned` and
  `template_tenant_bound` are new.
- Support template 2.0.0 (API 1.16.0, no schema change; `docs/templates.md`, `docs/policy.md`,
  `docs/providers.md`; TPL-02, TR-TPL-05). The built-in `support` package is now version 2:
  `memhouse template upgrade support` moves a tenant from 1.0.0, `rollback` brings it back.
  - **Commitments held until fulfilled.** New policy options:
    `types.commitment.hold_until_fulfilled`, `default_due_days` (14) and `manual_fulfilment`
    (false). Under the hold every `commitment` is stored as a `candidate` with a due date
    (`metadata.commitment.due_at`), whoever writes it, and may name the outside object that
    settles it (`metadata.commitment.ref`). It becomes `committed` only when a context
    provider reports that object as done (`commitment.fulfil`), and `expired` when the object
    is deleted or the due date passes (`commitment.expire`, the latter by the retention pass).
    A reviewer can reject it; an approval is refused (`409`, `commitment.refuse`) unless the
    policy allows manual fulfilment. One that waits for a reviewer is not fulfilled by a
    connector before the reviewer accepts it (`commitment.confirm`). Every key of `metadata.commitment` other than `due_at`
    and `ref` is the server's and is dropped from a write, with or without the hold.
  - **Recall** lists a subject's open and recently overdue commitments first and marks every
    held commitment on its hit: `commitment: open | expired | fulfilled`; rendered blocks say
    it in words. Clients that read hits as committed facts must read `memory.status` or
    `commitment` once a tenant turns the hold on.
  - **Settling objects in the provider seam.** An object type declares `settles`, a pulled
    item carries `settles: Option<Settlement>`, and the sync settles the commitments linked
    to the object as the provider's principal, each together with its audit event,
    under its lease (`settled` in the sync counters). Zendesk tickets settle (`solved` and
    `closed` fulfil, a deleted ticket cancels, a reopened one leaves a note); HubSpot,
    Salesforce and Shopify declare no settling type. The provider kit has two new checks
    against fabricated settlements (12 checks for every provider, 13 for one that declares a
    settling type) and a `SettlingFixture`.
  - **Help-centre articles as organisation knowledge.** The Zendesk connector has an opt-in
    object type `article` (`--object article`; not pulled by default): published articles
    that everyone may read are written as `document` memory into `<prefix>help_center:articles`,
    their HTML reduced to text, through the write gate; drafts and restricted articles are not
    imported, and an unpublished, restricted or deleted article is erased (the first two also
    for a provider that keeps what is deleted). New policy option
    `recall.org_subjects` (the org partition): a recall of any other subject also searches
    those subjects for a caller who may recall them, and marks what it found (`org` on the
    hit). Built against the documented Help Center API and a mock account, not a real one.
  - The package also turns on PII redaction (`email`, `phone`) and keeps conversations for
    365 days. `memhouse up --template support` writes the wider `redact` list.
  - A provider with a settling type is not pointed at another account (`base_url`) in place:
    remove it first. A commitment is fulfilled only by a change of its object that is not older
    than the promise (compared in whole seconds; a deleted object cancels it whenever it was
    promised), and keeps that time when a reviewer rewords it
    (`metadata.commitment.promised_at`). The same words with another `ref` or due date are
    another commitment, not a duplicate.
  - Store interface: `commitments` and `commitments_apply` on both stores, with a store-kit
    check. The governance suite has 113 checks (108 apply on Lite):
    `commitment_not_fulfilled_before_confirmed`, `commitment_expires_when_due` and
    `help_centre_org_partition` are new.
- Starter evaluation suites in the template packages; sales and success templates 2.0.0,
  support 2.1.0 (no API or schema change; `docs/templates.md`, `docs/evaluation.md`; TPL-08).
  - **A starter suite ships with `support`, `sales` and `success`** and is registered as
    `<template>.starter` when the template is installed: 20 conversations of the synthetic
    generator and a few cases written for the template from the provider fixtures (promises
    that must not be committed, for support; a lifecycle stage, a deal's stage, a renewal
    date, a plan and usage that are replaced when they change, for sales and success). From
    the install on the regression gate replays it before every policy approval. **This can
    refuse what was approved before:** with `support` installed, a policy without the hold
    on commitments; with any of the three, replacing the template by another one
    (`memhouse template install <other> --replace`) until the starter suite of the one that
    goes is removed (`memhouse eval remove <template>.starter`).
  - **Sales 2.0.0 and success 2.0.0.** Guidance for the deal's stage, for plan, usage,
    renewal and health, and for commitments; their policy now redacts e-mail addresses and
    telephone numbers and keeps conversations for 730 days (version 1 set neither: after an
    upgrade the next retention pass purges older episodic memory). Commitments are not held
    in these two templates: no connector confirms a next step. `memhouse template upgrade
    sales` moves a tenant from 1.0.0 and `rollback` brings it back; `memhouse up --template
    sales | success` now writes `email` and `phone` into `[governance] redact`. The 1.0.0
    packages are no longer built in.
  - **Support 2.1.0** is 2.0.0 with its starter suite. An upgrade from 2.0.0 records a new
    policy version with the same settings.
  - **`memhouse eval sample`** builds a suite from a sample of the tenant's own memory (a
    subject a conversation, a record a turn that expects what the store did with it, a
    recorded recall a question), for `memhouse eval add` and the gate. The file holds the
    records' text; the command writes one audit event, `eval.sample`, without content.
  - **`memhouse bench run --template <name>`** replays under a built-in template's policy:
    its packaged suites, or a `--suite` file such as the new 500-conversation samples in
    `bench/samples/`. **`memhouse bench starter`** prints, writes or checks the packaged
    starter suites. The benchmark guard has three more tier 1 runs (each template's starter
    under its policy), with a time budget per conversation: a baseline check may now carry
    `max`, an absolute limit.
  - **Scoring.** Under a policy that holds commitments, the open and overdue commitments a
    recall lists first are no longer taken for the ranking's first hit when a replay scores
    retrieval precision. Replays under other policies score as before. Stored replays name
    the scoring's version, and one that was scored another way is not a gate's reference.
  - **The gate and the approval are one decision.** A policy approval is refused (`409`) if a
    suite was registered, changed or removed, or another policy activated, after its gate
    read them; before, a suite registered in that moment was not replayed.
  - **A killed replay leaves nothing behind.** Its scratch tenant is noted before the first
    write and erased by a later replay or retention pass.
  - The governance suite has 114 checks (109 apply on Lite): `template_ships_starter_suite`
    is new.
- Usage meter and tenant budgets (API 1.17.0, schema version 15; `docs/economics.md`).
  - **Usage meter.** Per tenant, principal and hour: memory operations by kind and outcome,
    model calls with their tokens and cost by purpose and tier, the tokens recall injected,
    what the tenant stores, and two estimates (tokens and turns avoided) reported with their
    inputs. Counted in memory and added to the database every `[usage] flush_secs`; a
    process that dies loses at most that interval. It holds no content and no query text.
    Read with `GET /v1/usage` (preview, `ops:read`) and `memhouse usage`. A model call that
    reports tokens and no cost is counted as unpriced, never as free.
  - **Budgets and quotas.** A tenant can have a model budget per period and quotas on the
    records and content bytes it stores: `[budgets]` for the defaults, `memhouse budget set`
    for a tenant's own, audited with who and why. As spend nears the cap, consolidation is
    deferred, then the large model is not used, then no model is called: extraction jobs wait
    for the next period with the reason on their row, the write gate's model classifier is
    replaced by its rules.
    No governance step is skipped at any budget state. At a storage quota new writes answer
    `507 quota_exceeded`; reads and deletions work.
  - **Every chat-model call is now made within its tenant's budget**: its largest cost is
    reserved in the database before the call and settled after it, so spend stops at the cap
    with several workers and processes. This also holds with no budget set (the spend is
    counted), and adds two small database writes to each model call. A database error on
    the way means no model call. Give each chat model its price with the new
    `input_usd_per_mtok` and `output_usd_per_mtok` keys of a model table.
  - **Changed.** The enrichment status has `deferred`: jobs a budget or quota put back, which
    are no longer in `pending`. Facts extracted from now on carry
    `metadata.source_tokens`, the size of the rounds they cite.
  - The governance suite has 118 checks (113 apply on Lite): `usage_meter_accurate`,
    `budget_spend_stops_at_cap`, `budget_never_skips_governance` and
    `quota_refuses_writes_only` are new.
- Consolidation of old events (schema version 16; `docs/consolidation.md`). Off by default.
  - A scheduled job (`[consolidation]`, with an optional nightly window) writes one summary per
    batch of a subject's events older than 90 days. The events stay as they are; a summary names
    them, has exactly their labels, scope, session, source and user, and passes redaction and the
    injection screen. A recall that returns both
    places it ahead of the events it covers.
  - A summary goes with the first of its sources that is deleted or purged, and is withdrawn at
    once when one is revised, quarantined or relabelled. `memhouse consolidate rollback` takes one
    back; `run`, `status` and `allow` are the other commands. A rollback is in the deletion ledger
    with the events it keeps out, so a restore keeps them out as well (new row scopes that begin
    with `consolidation-`).
  - Its model calls are metered as `consolidation` and are the first to stop as a tenant's
    budget runs out.
  - **Changed.** `metadata.consolidation` with the server's own `record` value is dropped from a caller's write.
  - The governance suite has 122 checks (117 apply on Lite): `consolidation_keeps_access`,
    `consolidation_rollback_exact`, `consolidation_follows_deletion` and `consolidation_once` are
    new.
- The organisation's terms are used (`docs/memory-types.md`, "Taxonomic memory").
  - A recall whose question names an approved `taxonomic` record returns its definition ahead of
    the ranked memories, marked `"exact": true`: matched by name as whole words, without a model,
    in the recalled subject and in the policy's org partition. At most 3 terms, and none when `k`
    is 1.
  - Fact extraction is told the names of the approved terms a conversation names, never their
    definitions, and no term with a label or a scope. A conversation that names none is extracted
    as before.
  - A term's names are worked out when it is written, from `term` and `aliases` of a structured
    record or from a definition ("ARR means ..."), in every built-in language, and kept in
    `metadata.memhouse_term_names_v16`. **Terms written before this version have none: revise them once.**
  - Language packs have a new optional list, `relations.defines`, and an article in `query.article`
    may be one that is joined to its noun (`l'`, `il-`).
  - The governance suite has 124 checks (119 apply on Lite): `terms_only_when_approved` and
    `terms_keep_access` are new. A store needs the `terms` probe of `search_many`
    (`terms_a_text_names` in the conformance kit).
- `memhouse bench run --consolidate` asks a dataset's questions a second time once its rounds
  have summaries, and reports both side by side ([docs/benchmarks.md](docs/benchmarks.md)).
- The embedding model can be changed without a restart and without refusing recalls
  ([docs/operations.md](docs/operations.md#changing-the-embedding-model)):
  - Name the new model in `[embedding.next]`. A process that has it takes over with it by itself
    when `memhouse reembed` has switched the database. A recall that is running at that moment is
    done again with the new model in the time its `recall_timeout_ms` has left; without enough of
    it the recall answers empty, flagged `degraded`.
  - `memhouse reembed` first replays the tenants' evaluation suites with both models and refuses
    a model that does worse than `[eval]` allows (`--force` to go on), audited as `embedding.gate`.
    With a remote model it names the address the suites are sent to and asks first; `--dry-run`
    embeds and sends nothing.
  - On Postgres a re-embedding no longer holds back recalls behind a long reader.
  - **Fixed: `[embedding] passage_prefix` was not put before the text of new memories**, only
    before that of re-embedded ones, so the two did not compare as they should. The default
    model has no passage prefix and is not affected. A database that uses one should be
    re-embedded once: without the prefix, then with it.
  - `memhouse bench guard --next-model` judges the model in `[embedding.next]` by the default
    model's baselines. A plain guard always runs the default model.
  - A queued write, a session or old events that are erased while they are being processed are in
    no later request to a remote embedder, or to the model of the write gate, of extraction or of
    consolidation. A call given up before its first request is counted as refused, not as failed.
  - An explanation of a recall that another process has erased is no longer given out from this
    process's memory.
  - Clients of remote models follow no redirect: the text goes to the configured address or
    nowhere. Set `base_url` to the final address if yours redirects.
  - The governance suite has 126 checks (121 apply on Lite): `reembed_under_load` and
    `reembed_gate` are new.
- Language packs have a new optional list, `query.list`: what makes a question ask for a count or
  a list. `memhouse bench run --evidence` compares, without a model, the ways to give such a
  question more excerpts. With `[memory] list_extra` (`ranking.list_extra` in a policy, 0 to 100,
  off by default) a recall that names no `k` returns that many more memories for such a
  question. `memhouse recall` without `-k` now takes the policy's `default_k` too, where it
  always asked for 10.
- A language pack whose patterns are valid one by one but not joined (two groups of one name) is
  refused with the name of the list; the rule was silently off before. The service does not start
  with a refused pack, so run `memhouse lang check` of this version on packs of your own before
  you upgrade.
- An active policy of a tenant that no longer compiles, because governance got stricter or a newer version
  added a setting this one does not know, runs without the settings concerned; `memhouse policy
  status` and the log name them. The whole policy was set aside before, and its other limits, such
  as the labels it denies, with it. How long memory is kept is still governance's meanwhile, as a
  deletion can't be undone. (This is the tenant's policy. A team's or an agent's
  [layer](ee/docs/policy-layers.md) with a field this version does not have can't be read, and the
  tenant's requests are refused until every process knows it.)
- `memhouse up --template <name>` run again on an existing configuration keeps an edited
  `default_subject` and `recency_weight` and prints them, where it put the template's back: calls
  without a subject then went to `repo:default`. The `redact` list gains the template's
  categories and loses none, also when the template changes.
- Policy layers (schema version 17): a policy per team and per agent over the tenant's (POL-06) is the
  first commercial feature, in [`ee/`](ee/docs/policy-layers.md). It is in no release; what the open
  source build has of it:
  - An activation of a policy names its layer. A tenant with a team or agent layer active is refused
    (`403 forbidden`) by a build that can't apply it, never served without it;
    `memhouse policy drop-layers` turns the layers off. Until then that build does not change the tenant's
    policy either. Stop processes of older versions before the first layer is approved
    ([upgrades](docs/operations.md#upgrades)).
  - An approval, a rollback and a proposal of a policy are one transaction with their audit events.
  - A queued write that is longer than a limit lowered since it was queued is rejected by the worker.
    The metadata key `rejected_for` is the engine's own: one a caller sends is dropped.
  - `memhouse_server::Extension`, `memhouse_cli::Extra` and `memhouse_core::policy::PolicyLayers`
    let a program built on these crates add routes, a command and the merging of layers.
  - The governance suite has 127 checks (122 apply on Lite): `policy_layers_fail_closed` is new.
- A deletion that a legal hold delays now reaches everything below what it erased (G39, schema
  version 18): a derived or promoted record that a hold keeps is noted under the request, whether the
  forget was by record, source, user or agent, counted under `held`, and erased once no hold keeps it.
  Before, only a forget by record came back for it. `memhouse deletion pending <id>` lists such
  records with their holds.
  - A certificate's `records_deleted` is counted in the transaction of each erasure: a process that
    dies before the certificate no longer leaves it too low. A forget by record counts one, the record
    it names, also when a hold delays what lies below it to a later pass (it counted one per pass).
  - For stores of other vendors: `Store::erase_for`, `deletion_held` and `deletion_pending`, and
    `IntakeQueue::discard_for`, each with a default that keeps the earlier behaviour.
  - A restore keeps such deletions too (schema version 19): the deletion ledger carries a delayed request
    with the holds it may wait for, and what they keep; and a record that was forgotten while it was only
    queued no longer comes back with a backup taken before that. An older build refuses a ledger with the
    new rows.
  - Row-level security and monthly partitions work together, in either order: a process with the
    option off no longer converts the memory table, or makes a month's partition, without the policies
    the database has.
  - A deletion worker that was stopped for a long time and goes on after another has completed the
    request erases nothing more: records written since stay.
  - The governance suite has 131 checks (125 apply on Lite): `held_descendant`, `deletion_count`,
    `restore_keeps_erasures` and `rls_partitions` are new.
- Policy dry run (POL-05), a commercial feature in [`ee/`](ee/docs/policy-dry-run.md): what a policy would
  have done with the tenant's recent writes and recalls, before it is approved. The open source build
  has the seams for it: `memhouse_core::preview` (the write gate and a recall under a policy that is not
  active, leaving no trace), `Engine::eval_gate_preview`, `Store::audit_of_action`,
  `PolicyLayers::unmet`, and the configuration table `[extensions]`, which it keeps and does not read.
- Policies in plain language (POL-02), a commercial feature in [`ee/`](ee/docs/policy-authoring.md): a text
  drafted into a policy spec, with each sentence beside what it became, for a person to review. The open
  source build has the seams for it: model calls of an extension within the tenant's budget
  (`Work::Extension`), and the error code `budget_exceeded` (`429`, API 1.18.0), which none of its own
  routes answers.
- A team's or an agent's policy layer (`ee/`) may no longer set `recall.org_subjects` or hold
  commitments: both are the tenant's policy's, as the policy guide says.
- `memhouse connect <agent> --local` connects one git repository, for its user alone (Claude Code,
  Codex, Cursor, VS Code, Gemini CLI): the files it writes are left out of commits through
  `.git/info/exclude`, a file the repository already tracks is refused, and the connection has a key
  of its own, so connecting a second repository does not end the first one's. An earlier key ends only once
  a new configuration took its place: `--print` and a failed `connect` end none. A `--project`
  connection has a key of its own too; the one an earlier version made for it stays valid until
  `memhouse key revoke`. Files that get a key are made readable by the user alone. `codex --project`
  writes the project's `.codex/config.toml`; it wrote the user's before.
- `memhouse connect claude-code|codex --local --conversations` installs two hooks that send what
  the user writes and what the agent answers to `ingest` after every turn, so that enrichment has
  conversations to work on. Off unless asked for.
- `memhouse up` and `init` print the address the configuration binds instead of always port 7077,
  and `connect http` prints one a client can reach when the server binds a wildcard address.
  `connect codex --print` and `connect goose` include the environment (configuration and key)
  without which the printed server could not start. Every connection names `MEMHOUSE_HOME` when
  it is set, so that an agent started elsewhere reaches the same installation.
