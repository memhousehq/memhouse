<!-- SPDX-License-Identifier: Apache-2.0 -->
# MemHouse

Open-source, governed memory for AI agents. Rust + Postgres.

MemHouse gives agents persistent memory with an owner, a source and an expiry for every item.
It runs on your laptop in one command, connects to the agents you already use over MCP, and
ships with its own benchmark and validation tool so you can check its quality, safety and speed yourself.

```bash
memhouse up                      # Postgres + pgvector in Docker, config, local embedding model
memhouse up --lite               # or: no Docker, everything in one SQLite file (docs/lite.md)
memhouse connect claude-code     # or cursor, claude-desktop, vscode, windsurf, codex, gemini, all
```

That's the whole setup. There are no API keys to obtain and no cloud account. Embeddings run locally on CPU.

---

## Why MemHouse

| | |
|---|---|
| **Easy** | One binary. `memhouse up` starts a managed Postgres in Docker, writes `~/.memhouse/config.toml`, downloads a small local embedding model and migrates the schema (about 15 seconds on a laptop). `memhouse connect <agent>` writes the agent's MCP config and verifies a real recall through it. |
| **Governed** | Every write passes a deterministic write gate: secrets, card numbers, SSNs and IBANs are redacted before storage. Prompt-injection attempts are quarantined, never recalled. Writes, updates and deletions go into a hash-chained, tamper-evident audit log. Deletion removes the record, its cached embedding and every recall path, and is recorded in a deletion ledger. |
| **Measurable** | `memhouse bench` runs LongMemEval and LoCoMo through the same engine your agents use, plus 126 governance checks. It reports confidence intervals, latency percentiles and published reference results side by side. |
| **Connected** | [Context providers](docs/providers.md) keep memory in step with HubSpot, Zendesk, Salesforce and Shopify: a change there supersedes the old fact, a deletion there erases the subject here, and everything they pull is written as the provider's own principal through the same write gate. [Importers](docs/importers.md) bring memory over from Mem0 and Zep exports and chat logs and report what could not be mapped. The connectors are tested against mock accounts, not yet against real ones. |
| **Multilingual** | The rules that read statements, questions and injection attempts are data: one [language pack](docs/languages.md) per language. Packs for the 24 official EU languages are built in (English is reviewed; the others are drafts with test sets), several can be enabled at once, and you can add your own. |
| **Yours** | Plain Postgres (16+) with pgvector. Point it at your own database with `memhouse init --database-url ...`. Export everything as JSONL at any time. |
| **Made for customer-facing teams** | Templates for `support`, `sales` and `success` (plus `coding` and `personal`) set how subjects are named, what gets remembered and how the agent is instructed. A template is a [versioned, signed package](docs/templates.md) with its policy and evaluation suites: `memhouse template install`, `upgrade` and `rollback` apply one to a tenant in one command, and you can write and sign your own. The three customer-facing templates each ship a [starter evaluation suite](docs/templates.md#starter-suites) that gates the tenant's policy changes from the install on, and `memhouse eval sample` builds one from your own data. |

## Quickstart

From nothing to a first recall, on Linux (x86_64 or arm64, glibc 2.39 or newer: Ubuntu 24.04,
Debian 13) or macOS on Apple silicon. Needs `curl`; no database, no Docker, no account.

> **Until 2.0.0 is released,** the first two commands below have nothing to download. Install the
> published pre-release with these two instead, then go on from `export PATH`:
>
> ```bash
> curl -fsSLO https://github.com/memhousehq/memhouse/releases/download/v2.0.0-rc.3/install.sh &&
>   sh install.sh --version 2.0.0-rc.3
> ```

<!-- quickstart:begin -->
```bash
curl -fsSLO https://github.com/memhousehq/memhouse/releases/latest/download/install.sh
sh install.sh
export PATH="$HOME/.local/bin:$PATH"
memhouse up --lite
memhouse remember "Alice prefers email over phone" --subject user:alice
memhouse recall "how should I contact Alice?" --subject user:alice
```
<!-- quickstart:end -->

`install.sh` downloads the release archive for your machine, checks it against the release's
signed checksums and puts the one binary in `~/.local/bin`
([what it verifies and how to check a download yourself](docs/security/supply-chain.md)).
`memhouse up --lite` keeps everything in one SQLite file under `~/.memhouse` and downloads a
small embedding model; `memhouse up` (with Docker) starts Postgres + pgvector instead. These
exact commands run in a clean container on every change, with a ten-minute limit
(`scripts/quickstart-test.sh`).

## Install

| How | Command | |
|---|---|---|
| Install script | `sh install.sh` (above), `--version 2.0.0`, `--dir`, `--dry-run` | Linux x86_64 and arm64, macOS arm64 |
| Homebrew | `brew install memhousehq/tap/memhouse` | the same platforms |
| Container | `docker run -p 127.0.0.1:7077:7077 -v memhouse:/data ghcr.io/memhousehq/memhouse` | non-root, multi-architecture |
| Kubernetes | `helm install memhouse oci://ghcr.io/memhousehq/charts/memhouse --set database.existingSecret=…` | on your own Postgres |
| Cargo | `cargo install memhouse-cli --locked` | any platform ONNX Runtime has a build for |
| From source | `cargo install --path crates/memhouse-cli --locked` | Rust 1.94+ |

Each of these, with its options and how to verify what you downloaded, is in the
[install guide](docs/install.md). Version 2.0.0 is not released yet: only its release
candidate 2.0.0-rc.3 is published, as a pre-release ([status](docs/install.md)). Until 2.0.0 is
out, the `releases/latest` link, Homebrew and the image's `latest` tag have nothing to install.
Install the pre-release by name, as the [quickstart](#quickstart) shows, or build from source.

Docker is needed only for `memhouse up`. With your own Postgres, use `memhouse init --database-url postgres://...` instead; with no database at all, `memhouse up --lite` runs the same engine on one SQLite file ([the Lite profile](docs/lite.md)).

## Use it from an agent (MCP)

`memhouse connect` supports:

| Agent | Command | What it writes |
|---|---|---|
| Claude Code | `memhouse connect claude-code` | `claude mcp add --scope user memhouse ...` (`--project` writes `.mcp.json` scope, `--local` this repository for you alone) |
| Claude Desktop | `memhouse connect claude-desktop` | `claude_desktop_config.json` |
| Cursor | `memhouse connect cursor` | `~/.cursor/mcp.json` (`--project`: `.cursor/mcp.json`) |
| VS Code (Copilot agent mode) | `memhouse connect vscode` | `.vscode/mcp.json` |
| Windsurf | `memhouse connect windsurf` | `~/.codeium/windsurf/mcp_config.json` |
| OpenAI Codex CLI | `memhouse connect codex` | `~/.codex/config.toml` (`--project` and `--local`: `.codex/config.toml`) |
| Gemini CLI | `memhouse connect gemini` | `~/.gemini/settings.json` |
| Zed, Goose | `memhouse connect zed` / `goose` | prints the snippet |
| Any HTTP MCP client (OpenAI Agents SDK, LangGraph, n8n…) | `memhouse connect http` | prints URL + bearer key for `memhouse serve` |

Each connected agent gets its own principal (`agent:cursor`, …) and key, written into its MCP config as `MEMHOUSE_MCP_KEY`. Its writes are proposals that the engine admits after the write gate, and every change it makes is audited under its name. Running `connect` again replaces the key. Existing config files are backed up (`*.memhouse.bak`) before they are changed. Files that aren't plain JSON are never modified; the snippet is printed instead. Add `--print` to see what would be written, and `--subject repo:myapp` to give an agent its own default subject.

Tools exposed to the agent:

| Tool | Purpose |
|---|---|
| `recall` | Hybrid search over a subject's memory (filters: kinds, tags, scope, `as_of`, token budget); returns a text block plus structured hits |
| `remember` | Store one durable fact, preference, procedure, decision or commitment; returns its id and state |
| `revise` | Supersede a memory that changed; the old version is kept for audit and as-of recall, not recalled |
| `forget` | Delete permanently: one memory, or everything about a subject, user, agent or source |
| `ingest` | Save conversation turns as episodic memory |
| `file_memories` | The memories linked to files the agent opens or edits, and those written about an earlier version of a file ([coding template](docs/coding.md)) |
| `revalidate` | Confirm that a memory written about an earlier version of a file still holds |
| `list_memories` | Most recent memories of a subject |

For a coding agent, `memhouse connect claude-code --hooks` (or `gemini --hooks`) also installs
file hooks: when the agent reads or edits a file, the memories linked to it are put in front of
it, and a memory whose file changed is held back until it is checked
([docs/coding.md](docs/coding.md)).

To use MemHouse in one repository only, for you alone, run `memhouse connect claude-code --local`
(or `codex`) in it. With `--conversations` what you write and what the agent answers there is
stored after every turn ([docs/coding.md](docs/coding.md#one-repository-for-you-alone)).

The pre-v1 names (`memory_recall`, …) still work until 2027-11-02 ([deprecations](docs/api.md#deprecated-routes-and-tool-names)).

The MCP `instructions` field tells the agent how to use memory for the active template: the one
[installed for the caller's tenant](docs/templates.md), or the configured one.

## Use it from code (REST)

```bash
memhouse serve                                   # http://127.0.0.1:7077, admin console at /
KEY=$(memhouse key)
curl -s localhost:7077/v1/remember -H "authorization: Bearer $KEY" -H "content-type: application/json" \
  -d '{"subject":"customer:acme","content":"Acme is on the Enterprise plan; renewal due 2027-03-01","kind":"semantic","tags":["plan"]}'
curl -s localhost:7077/v1/recall -H "authorization: Bearer $KEY" -H "content-type: application/json" \
  -d '{"subject":"customer:acme","query":"when does Acme renew?"}'
```

API v1 ([reference](docs/api.md), OpenAPI 3.1 at `/v1/openapi.json`, [stability policy](docs/api-stability.md)), with a typed method for each operation in the [Python and TypeScript SDKs](docs/sdk.md):

| Method | Path | |
|---|---|---|
| POST | `/v1/remember` | propose a memory; returns its id and state |
| POST | `/v1/recall` | hybrid recall (`query, k, kinds, tags, scope, as_of, token_budget, render, …`) |
| POST | `/v1/revise` | supersede a memory with a new version |
| POST | `/v1/forget` | delete by `id`, `subject`, `user`, `agent`, `source` or the whole tenant |
| POST | `/v1/ingest` | store a conversation (`messages: [{role, content, timestamp?}]`) |
| GET | `/v1/memories/{id}` | one memory and its state |
| GET | `/v1/subjects/{subject}/memories` | list, keyset-paged |
| GET | `/v1/subjects`, `/v1/stats`, `/v1/audit` | browse and operate (preview) |
| GET | `/v1/usage` | what the tenant and its agents used, what their model calls cost, and where its budget and storage quota stand (preview; [usage and budgets](docs/economics.md)) |
| POST | `/v1/promote` | promote memories to another type (a working note to a fact), linked to its sources and audited |
| POST | `/v1/code/touched`, `/v1/code/changed`, `/v1/code/revalidate` | memories linked to files: file-touched recall, staleness when a file changes, revalidation ([coding template](docs/coding.md)) |
| GET | `/v1/subjects/{subject}/preferences` | the preferences that apply to the caller: user over team over org |
| GET, POST, DELETE | `/v1/grants`, `/v1/grants/{id}` | let one agent read another agent's own memory ([memory types](docs/memory-types.md)) |
| GET, POST | `/v1/policies`, `…/validate`, `…/diff`, `…/{version}/approve`, `…/rollback` | behaviour policy: propose, approve, roll back ([policies](docs/policy.md)) |
| GET, POST | `/v1/templates`, `…/{name}/install`, `…/{name}/upgrade`, `…/{name}/rollback` | template packages for the tenant: what is installed and available; install, upgrade, roll back ([templates](docs/templates.md)) |
| POST | `/mcp` | MCP over streamable HTTP |

Every write takes an `Idempotency-Key` header: a retry returns the first result and stores nothing more.

`memhouse key` prints the bootstrap admin key. For your services, create principals with their own keys and permissions, and let agents use short-lived tokens:

```bash
memhouse principal add agent:support-bot --subject 'customer:*' --deny-label hr
memhouse key create agent:support-bot            # printed once; only its hash is stored
curl -s localhost:7077/v1/tokens -H "authorization: Bearer <a user's key>" -H "content-type: application/json" \
  -d '{"agent":"agent:support-bot","ttl_secs":900}'   # a token that acts for that user
```

Every call is authenticated and authorized: tenant, subject, memory kind, labels, user and scope are checked by the server, never trusted from the request ([access control](docs/governance.md#access-control)).

## How it works

```
agent ──MCP/REST──▶ memhouse (Rust)
                      │ write gate: redact PII & secrets → injection screen → dedup
                      │ local embedding (ONNX, CPU) with content-addressed cache
                      ▼
                   Postgres + pgvector
                      one SQL statement per recall:
                      BM25 full-text       ┐
                                           ├─ reciprocal rank fusion → (optional cross-encoder rerank)
                      exact vector scan    ┘   → validity / as-of filter → policy-weighted score
                                               → near-duplicates out → hard token budget
                      (per subject, no ANN index: exact top-k)
```

- **Date-aware recall (no LLM):** recall reads time expressions ("two weeks ago", "last
  Saturday", "in February", "the past three months", "June 3rd") relative to `reference_time`,
  `as_of` or now, and runs the query a second time restricted to that window. The two ranked
  lists are fused, so in-window memories rise without hiding the rest (people often mention an
  event days after it happened). The result's `plan` field shows the windows it read; turn it
  off with `analyze: false` or `[memory] query_analysis = false`.
- **Two vectors per conversation round:** the whole round, and the user's own words alone, so a
  fact mentioned in passing is not drowned out by a long assistant reply. Keyword search is BM25.

- **Memory kinds:** `working` (a session's scratchpad), `episodic` (conversation rounds), `semantic`, `preference`, `procedural`, `taxonomic`, `commitment`, `document`. Each type has its own write gate, retention, retrieval method and access rules ([memory types](docs/memory-types.md)).
- **Scopes** narrow a memory inside its subject (org, team, agent, user, session) and inherit from broad to narrow: a session sees its user's, team's and organisation's memories, never the other way round.
- **Subjects** partition memory (a user, customer, account or repository). Recall never crosses subjects or tenants. The governance suite checks this on every run.
- **Time:** every record has an event time (`occurred_at`) and a validity window. `as_of` recall answers "what did we know then"; expired memories drop out of recall automatically.
- **Supersession:** `revise` replaces a fact without losing history; as-of recall still finds the old version for the time it was true.

## Benchmark and validate (`memhouse bench`)

The validation tool is part of the binary. It drives the real engine through its public API and writes `bench-results/<run>/{summary.json,report.md,items.jsonl}`.

```bash
memhouse bench list
memhouse bench run --suite governance                       # deterministic safety checks
memhouse bench download longmemeval-s                       # also: longmemeval-m, longmemeval-oracle, locomo
memhouse bench run --dataset longmemeval-s                  # retrieval quality + latency, all 500 questions
memhouse bench run --dataset longmemeval-s --stride 10      # 50-question stratified sample
memhouse bench run --dataset locomo --mode keyword          # ablations: hybrid | dense | keyword, --rerank
memhouse bench run --dataset longmemeval-s --qa \
  --answer-model gpt-4o-mini --judge-model gpt-4o \
  --max-cost-usd 5                                         # end-to-end QA accuracy with an LLM judge; records tokens and cost
memhouse bench report bench-results/*                       # compare runs side by side
```

- **Retrieval metrics** follow the LongMemEval reference code exactly: `recall_any@k`, `recall_all@k` and `nDCG@k`, at session level and at round level. Abstention and adversarial questions aren't scored for retrieval.
- **Every metric has a 95% bootstrap confidence interval** with a fixed seed.
- **QA mode** works with any OpenAI-compatible endpoint (OpenAI, Ollama, vLLM, LM Studio, OpenRouter) or Anthropic. The judge prompts follow each benchmark's published protocol, per question type. Each QA report records tokens and cost per role (the provider's reported cost on OpenRouter, else list price × tokens), LLM call latency, and latency with and without the external call; `--max-cost-usd` stops a run that overspends.
- **Isolation:** benchmark data goes to its own database per embedding model (`memhouse_bench_*`) and never mixes with your memories.
- **Governance gates:** injection persistence, false quarantine rate, PII and secret redaction (random canaries), subject and tenant isolation, deletion (record + cached vector + recall + audit), subject erasure, stale-fact rate after updates, validity windows, dedup, audit-chain integrity and embedding determinism.

Current results on a laptop CPU, no LLM in the loop (details and baselines in [docs/benchmarks.md](docs/benchmarks.md)):

| Dataset | session recall_all@5 | session recall_all@10 | session nDCG@10 | recall p50 / p95 |
|---|---|---|---|---|
| LongMemEval_S (470 scored) | 91.7 | 97.2 | 94.6 | 37 / 50 ms |
| LoCoMo (1,536 scored) | 78.8 | 87.6 | 78.7 | 40 / 55 ms |

On the harder 500-session LongMemEval_M split (470 of its 500 questions scored) MemHouse scores 73.6 / 84.3 / 80.4, against 76.2 / 86.2 / 65.8 for the best retriever in the LongMemEval paper (Contriever + LLM-extracted keys): close on recall (inside the confidence interval), well ahead on ranking.

End-to-end answer accuracy with an LLM judge, with asynchronous enrichment on:

| Benchmark | Answer model | MemHouse | Published (same answer model unless noted) | Enrichment cost |
|---|---|---|---|---|
| LongMemEval_S, 500 q | GPT-4o | **88.6** (to be measured again, see below) | Chronos 92.6, Redis 86.5, Emergence 86.0 (internal system), Mastra 84.2, Supermemory 81.6, Emergence 81.3 (public code), Zep 71.2 | about $1.90 for 23,838 sessions |
| LoCoMo, 1,540 q | GPT-4o-mini | **83.9** (to be measured again, see below) | EverMemOS 86.8, Hindsight 83.2 (other models), MemOS 75.8, Zep 75.1, Letta 74.0, Mem0 66.9 | $0.03 |

The LoCoMo score will be measured again: two examples in the extraction instructions of that run repeated sentences of the benchmark ([details](docs/benchmarks.md#why-the-locomo-score-will-be-measured-again)). So will the LongMemEval_S score: the answer instructions of that run quoted details of four of its 500 questions as examples ([details](docs/benchmarks.md#why-the-longmemeval_s-score-will-be-measured-again)). Retrieval results use no answer instructions and are unaffected.

Enrichment is optional and asynchronous: ingest stores rounds and queues a job; background workers ask a small model (`qwen/qwen3.7-flash`, ~$0.00008 per session) for dated facts, which pass the same write gate. Recall never waits for it. Every QA report records tokens, cost and latency with and without the LLM call.

Already paying for a plan? A local MemHouse can run enrichment on your ChatGPT plan (`memhouse enrich use chatgpt`, Sign in with ChatGPT) or on the API credits of a Claude Max, Ultra or Team plan (`memhouse enrich use claude`). Both pick a cheap model and show the terms of use ([docs/subscriptions.md](docs/subscriptions.md)).

## Configuration

`~/.memhouse/config.toml` (override the path with `MEMHOUSE_CONFIG`, the directory with `MEMHOUSE_HOME`). Every key can also be set through the environment (`MEMHOUSE_DATABASE_URL`, `MEMHOUSE_SUBJECT`, `MEMHOUSE_EMBEDDING_MODEL`, `MEMHOUSE_RERANK=1`, …).

```toml
[embedding]
provider = "local"               # or "openai" for any OpenAI-compatible /embeddings endpoint (OpenAI, Ollama, vLLM)
model = "bge-small-en-v1.5"      # dimension is fixed per database
[rerank]
enabled = false                  # cross-encoder reranking (jina-reranker-v1-turbo-en, top 20): better ordering, ~1.6 s per recall on CPU, one at a time (~6 s with four at once)
[memory]
template = "support"             # personal | coding | support | sales | success
default_subject = "customer:unknown"
query_analysis = true            # date-aware recall: time-window probe (window_weight = 0.15, window_top = 3, window_top_weight = 1.0)
[enrich]
enabled = false                  # async LLM fact extraction: ingest queues a job, workers add dated facts (~$0.00008 per session)
workers = 8
llm = { base_url = "https://openrouter.ai/api/v1", model = "qwen/qwen3.7-flash", api_key_env = "OPENAI_API_KEY" }
# no API key: `memhouse enrich use chatgpt` runs it on your own ChatGPT plan
max_cost_usd = 0.0               # stop calling the LLM after this much spend per process (0 = no limit)
[governance]
redact = ["secret", "card", "ssn", "iban"]   # also: email, phone, ip
quarantine_injection = true
episodic_retention_days = 0      # 0 = keep
audit_reads = false              # audit every recall too
```

## Operating it

```bash
memhouse doctor                  # config, container, database, model, audit chain, MCP round-trip
memhouse audit --verify          # verify the hash chain
memhouse export -o backup.jsonl  # canonical JSONL (MemHouse Memory Format v2, docs/memory-format.md)
memhouse import backup.jsonl
memhouse forget --subject customer:acme   # right to be forgotten
memhouse down                    # stop the container; data stays in the Docker volume
```

## Repository layout

| Crate | Role |
|---|---|
| `memhouse-core` | Engine: types, config, write gate, ranking, templates and template packages, adapter traits |
| `memhouse-store-postgres` | Postgres adapter: schema, single-statement hybrid recall, audit chain, deletion ledger |
| `memhouse-store-sqlite` | The Lite profile's store: one SQLite file, FTS5 and an exact vector scan, backup and restore ([Lite](docs/lite.md)) |
| `memhouse-models` | Local ONNX embedder and reranker, OpenAI-compatible embeddings, chat models for enrichment and the benchmark (OpenAI-compatible, Anthropic, [your own subscription](docs/subscriptions.md)) |
| `memhouse-providers` | [Context providers](docs/providers.md): the sync engine and connectors for HubSpot, Zendesk, Salesforce and Shopify; [importers](docs/importers.md) for Mem0 and Zep exports and chat logs |
| `memhouse-server` | REST API, MCP (stdio + HTTP), the [admin console](docs/console.md) |
| `memhouse-conformance` | [Conformance kits](docs/conformance.md) for every adapter type, and the profile suite |
| `memhouse-bench` | Datasets, runner, metrics, governance suite, reports |
| `memhouse-cli` | The `memhouse` binary |

## Documentation

- **Start:** [Install](docs/install.md) · [The Lite profile](docs/lite.md) · [The coding template](docs/coding.md) · [Admin console](docs/console.md)
- **Use:** [API](docs/api.md) · [SDKs and framework adapters](docs/sdk.md) · [Memory types and scopes](docs/memory-types.md) · [Languages](docs/languages.md) · [Context providers](docs/providers.md) · [Importers](docs/importers.md) · [Template packages](docs/templates.md) · [Evaluation](docs/evaluation.md)
- **Run:** [Configuration](docs/configuration.md) · [Operations](docs/operations.md) · [Enrichment on your own subscription](docs/subscriptions.md) · [Usage and budgets](docs/economics.md) · [Policies](docs/policy.md) · [Governance and compliance](docs/governance.md) · [Threat model](docs/threat-model.md) · [Verify a release](docs/security/supply-chain.md)
- **Understand and extend:** [Architecture](docs/architecture.md) · [Benchmarks](docs/benchmarks.md) · [Memory Format](docs/memory-format.md) · [Development](docs/development.md) · [Conformance kits](docs/conformance.md)

The plan of record is [`docs/roadmap.md`](docs/roadmap.md).

## Licence

Code: Apache-2.0 ([LICENSE](LICENSE)), except `ee/`, which is set aside for commercial features and
holds no code yet ([ee/README.md](ee/README.md)). Documentation in `docs/`: CC BY 4.0 ([docs/LICENSE](docs/LICENSE)).
Every file names its licence in an `SPDX-License-Identifier` line. Contributions are signed off
under the DCO; see [CONTRIBUTING.md](CONTRIBUTING.md). Security reports: [SECURITY.md](SECURITY.md).
