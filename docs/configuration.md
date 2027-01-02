<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Configuration reference

MemHouse reads one TOML file. Environment variables override it, so containers and agents can
configure it without a file.

```mermaid
flowchart LR
    D[built-in defaults] --> F["config.toml<br/>(only the keys you set)"] --> E[environment variables] --> C[effective config]
    T["--template / up --template"] -. writes into .-> F
```

| What | Default | Override |
|---|---|---|
| Home directory: config, models, benchmark data | `~/.memhouse` | `MEMHOUSE_HOME` |
| Config file | `$MEMHOUSE_HOME/config.toml` | `MEMHOUSE_CONFIG` or `--config <path>` |

A missing file means all defaults apply. A key left out of the file keeps its default.
`memhouse up` and `memhouse init` write the file with mode `0600`, because it holds the database
password and API keys.

```bash
memhouse doctor          # shows which config file was loaded and checks every part
```

## Contents

- [Full example](#full-example)
- [`[database]`](#database)
- [`[embedding]`](#embedding)
- [`[rerank]`](#rerank)
- [`[memory]`](#memory): recall tuning
- [`[eval]`](#eval): the regression gate
- [`[language]`](#language): the enabled languages and your own language packs
- [`[intake]`](#intake): the write pipeline: queue workers and the statement gate
- [`[enrich]`](#enrich): asynchronous LLM fact extraction
- [`[governance]`](#governance)
- [`[server]`](#server): bind address, bootstrap keys, the console, its session and CORS
- [`[advisor]`](#advisor): the profile advisor's limits
- [`[access]`](#access): admission of agent proposals, token lifetime, labels per role
- [`[telemetry]`](#telemetry): OTLP trace export, recall explanation retention
- [`[siem]`](#siem): export of audit events to a SIEM
- [`[providers]`](#providers): scheduling and limits of context-provider syncs
- [`[templates]`](#templates-template-packages): trusted signing keys and the registry of template packages
- [`[usage]`](#usage): the usage meter
- [`[consolidation]`](#consolidation): summaries of old events
- [`[budgets]`](#budgets): the default model budget and storage quotas of a tenant
- [`[extensions]`](#extensions): settings of features another build adds
- [Environment variables](#environment-variables)
- [Templates](#templates)
- [Recipes](#recipes)

## Full example

The values below are the defaults unless a comment says otherwise.

```toml
[database]
url = "postgres://memhouse:memhouse@127.0.0.1:54329/memhouse"
max_connections = 16
container = "memhouse-pg"            # set by `memhouse up`; absent for your own Postgres

[embedding]
provider = "local"                   # local | openai (also: ollama, openai-compatible)
model = "bge-small-en-v1.5"
dim = 384
max_length = 512                     # tokens read per text by the local model
batch_size = 1
sessions = 0                         # 0 = auto: half the cores, at most 4
threads = 0                          # 0 = auto: cores / sessions
query_prefix = "Represent this sentence for searching relevant passages: "
# passage_prefix = ""
# base_url = "http://localhost:11434/v1"   # for provider = openai
# api_key_env = "OPENAI_API_KEY"           # the NAME of the variable, never the key
request_dimensions = false           # provider = openai: send dimensions = dim
timeout_secs = 60                    # provider = openai: per request
max_retries = 3                      # provider = openai: after 429, 5xx or connection errors
# cache_dir = "/var/lib/memhouse/models"
# [embedding.next]                   # the model to change to, with the same keys; none by default

[rerank]
enabled = false
model = "jina-reranker-v1-turbo-en"
candidates = 20
max_length = 256
fused_weight = 0.15
timeout_ms = 5000

[memory]
tenant = "default"
default_subject = "user:default"
template = "personal"                # personal | coding | support | sales | success
default_k = 10
candidates = 100
rrf_k = 60.0
keyword_weight = 1.0
vector_weight = 1.0
dedup_threshold = 0.97
recency_weight = 0.0
recency_half_life_days = 90.0
relevance_weight = 1.0
confidence_weight = 0.0
validity_weight = 0.0
recall_dedup = true
recall_dedup_cosine = 0.97
recall_dedup_overlap = 0.9
assistant_chars = 1200
query_analysis = true
window_weight = 0.15
window_top = 3
window_top_weight = 1.0
list_extra = 0                         # more memories for a count or list question (0 = off)
category_weight = 0.0                  # weight of the probe over facts about a category the question names (0 = off)
context_whole_rounds = 3
working_ttl_secs = 86400               # working memory lives this long after its session's last write
working_cache_secs = 5                 # a session's working memory is cached this long (0 = off)
working_cache_sessions = 1000
working_cache_items = 50
subquery_weight = 0.0

[enrich]
enabled = false
workers = 8
assistant_chars = 300
min_user_chars = 40
max_attempts = 4
gather_tokens = 2000                 # turns of a conversation read in one call; 0 = one call per ingest
gather_quiet_secs = 300
gather_max_wait_secs = 1800
max_cost_usd = 0.0                   # 0 = no limit
escalate = false                     # true: unsure sessions go to [enrich.large_llm]
escalate_below = 0.6
large_max_share = 0.3

[enrich.llm]
provider = "openai"                  # any OpenAI-compatible chat endpoint
base_url = "https://openrouter.ai/api/v1"
model = "qwen/qwen3.7-flash"
api_key_env = "OPENAI_API_KEY"
max_tokens = 3000
temperature = 0.0
extra = { reasoning = { enabled = false } }

[governance]
redact = ["secret", "card", "ssn", "iban"]
quarantine_injection = true
denied_labels = []
audit_reads = false
episodic_retention_days = 0          # 0 = keep forever
max_content_chars = 20000
actions = {}                         # per category: "redact" (default), "mask" or "reject"
untrusted_sources = []               # source patterns whose writes wait for a reviewer
audit_anchor_path = ""               # a file anchors of the audit head are appended to
audit_anchor_secs = 3600
restore_guard = true

[server]
bind = "127.0.0.1:7077"
api_keys = ["<generated by memhouse up / init>"]
mcp_legacy_tools = false             # also list the pre-v1 MCP tool names
console = true                       # serve the admin console at /
cors_origins = []                    # other origins whose pages may call the API; empty = none
# public_url = "https://memhouse.example.com"   # the server's origin behind a proxy that rewrites Host
session_ttl_secs = 28800             # a console session lasts 8 hours at most
session_idle_secs = 1800             # and ends after 30 minutes without use
session_cookie_secure = "auto"       # Secure cookie except on a loopback host

[advisor]
warn_at = 0.8                        # warn from 80% of a Lite limit
lite_max_records = 100000
lite_max_subject_records = 10000
lite_max_file_mb = 0                 # 0 = reported, not judged
lite_max_writes_per_hour = 0         # 0 = reported, not judged

[providers]
enabled = true                       # memhouse serve syncs context providers on their schedule
workers = 1
interval_secs = 900                  # 15 minutes, unless a provider sets its own
page_size = 100
max_pages_per_run = 50
http_timeout_secs = 30
max_backoff_secs = 3600
max_delete_fraction = 0.2            # a comparison of ids deletes at most 20% of what is mapped
reconcile_interval_secs = 3600

[templates]
trusted_keys = []                    # public keys whose signature a template package is installed on
registry_dir = ""                    # empty: `templates` under the MemHouse home

[usage]
enabled = true                       # count operations, recall tokens and the estimates
flush_secs = 10                      # a process writes its counts this often
max_pending = 20000
avoided_tokens_cap = 4000            # the most tokens one recall is estimated to have avoided
turn_min_age_secs = 1800

[budgets]
spend_usd = 0.0                      # model spend per tenant and period; 0 = no limit
period = "month"                     # month, week or day (UTC)
soft_pct = 80                        # warn, and defer consolidation
lower_tier_pct = 90                  # stop using the large model
max_records = 0                      # 0 = no limit
max_bytes = 0                        # 0 = no limit
unpriced_call_usd = 0.01             # reserved for a call whose price is not configured
reservation_timeout_secs = 900

[consolidation]
enabled = false
window = ""                          # UTC, such as "01:00-05:00"; empty = at any time
interval_secs = 900
min_age_days = 90                    # an event is summarised this long after it was stored
min_records = 5
batch_records = 20                   # events per summary, one model call
max_input_chars = 24000
max_summary_chars = 1200

[consolidation.llm]                  # as [enrich.llm]; base_url and api_key_env have no default
model = "qwen/qwen3.7-flash"
```

---

## `[database]`

| Key | Default | Notes |
|---|---|---|
| `url` | `postgres://memhouse:memhouse@127.0.0.1:54329/memhouse` | Postgres 16+ with the `vector` extension available (`memhouse up` generates a random password), or `sqlite:/path/to/memhouse.db` for the [Lite profile](lite.md): one SQLite file, which `memhouse up --lite` sets up. The file's directory must belong to the user and be closed to others. |
| `max_connections` | 16 | Pool size per process. Each enrichment worker uses one connection at a time. |
| `container` | none | Name of the Docker container `memhouse up` manages; `memhouse down` and `doctor` use it. |
| `row_level_security` | false | Postgres: policies on every memory table, keyed on the tenant and subject the service sets for each session, as a second line behind the service's own filters (TR-DB-03). A direct connection without those settings reads nothing. See [operations.md](operations.md#row-level-security) before turning it on: it changes what a `psql` session of the service's role sees. |
| `episodic_partitions` | false | Postgres: keep episodic memory in monthly partitions, so retention drops a partition instead of deleting its rows (TR-DB-04). Turning it on converts the memory table at the next start, in place and without moving a row; it is not converted back. See [operations.md](operations.md#monthly-partitions-for-episodic-memory). |

The schema is created and migrated on start-up (`CREATE … IF NOT EXISTS`), so there is no
separate migrate step. The database user needs `CREATE` rights on first start, or a DBA can run
`CREATE EXTENSION vector;` beforehand.

## `[embedding]`

The embedding model and dimension are **fixed per database**. MemHouse stores them in `mh_meta`
and refuses to start with a different model. To change models, name the new one in
`[embedding.next]` and run `memhouse reembed` (in place,
[operations](operations.md#changing-the-embedding-model)), or export and import into a new
database, which embeds everything with the new model.

| Key | Default | Notes |
|---|---|---|
| `provider` | `local` | `local`: bundled ONNX runtime on CPU, offline after the first download. `openai` (or `ollama`, `openai-compatible`): any `/embeddings` endpoint. |
| `model` | `bge-small-en-v1.5` | Local: a fastembed model name (e.g. `bge-small-en-v1.5`, `bge-small-en-v1.5-onnx-Q` quantised, `bge-base-en-v1.5`, `nomic-embed-text-v1.5`); an unknown name fails with the full list. Remote: the provider's model id. |
| `dim` | 384 | Must match the model. |
| `base_url` | none | Remote providers only. |
| `api_key_env` | none | The *name* of the environment variable that holds the key. Keys never go in the file. If it names a variable that isn't set, start-up fails with that name. |
| `request_dimensions` | false | Remote only: send `dimensions = dim`, for models that can shorten their vectors (OpenAI `text-embedding-3-*`). Smaller vectors, smaller index, a little less quality. |
| `timeout_secs` | 60 | Remote only: one request is abandoned after this long. |
| `max_retries` | 3 | Remote only: retries after a 429, a 5xx or a connection error, waiting `Retry-After` when the endpoint sends it, otherwise 0.5 s, 1 s, 2 s … (at most 8 s). Other errors (a bad key, an unknown model) fail at once. |
| `max_length` | 512 | Tokens per text for the local model. 256 is faster with little loss on chat data. |
| `batch_size` | 1 | Texts per local model call. 32–64 is faster for bulk ingest. |
| `sessions`, `threads` | 0 (auto) | Parallel ONNX sessions and threads per session. `memhouse up --lite` sets `sessions = 1`: each session holds its own copy of the model in memory. |
| `revision` | none | Local models: the commit of the model's repository on the hub to fetch. The built-in models are pinned in the binary and need none; set it with `sha256` to pin another model, or to move a built-in one (its built-in hashes then no longer apply). |
| `sha256` | none | Local models: a table of file name to the expected SHA-256 at that revision (`"onnx/model.onnx" = "…"`). A file with a hash is checked when it is downloaded and when a process first loads it, and refused on a mismatch; a file without one is used with a warning. |
| `cache_dir` | `$MEMHOUSE_HOME/models` | Where model files are downloaded. |
| `query_prefix`, `passage_prefix` | BGE query instruction / none | Some models need prefixes (`nomic`: `search_query: ` and `search_document: `). |
| `next` | none | A table with the same keys: the model to change to. `memhouse reembed` embeds every memory with it, and a process that has it takes over with it by itself, without a restart, when the database is switched; a recall the switch falls into is done again within its `recall_timeout_ms` ([operations](operations.md#changing-the-embedding-model)). It must be another model, not only another dimension or prefix. The process holds both models in memory until the table is moved to `[embedding]`. |

Example: Ollama embeddings.

```toml
[embedding]
provider = "openai"
base_url = "http://localhost:11434/v1"
model = "nomic-embed-text"
dim = 768
query_prefix = "search_query: "
passage_prefix = "search_document: "
```

Example: OpenAI embeddings.

```toml
[embedding]
provider = "openai"
base_url = "https://api.openai.com/v1"
model = "text-embedding-3-small"
dim = 1536
api_key_env = "OPENAI_API_KEY"
query_prefix = ""
```

Example: OpenAI embeddings shortened to 512 dimensions.

```toml
[embedding]
provider = "openai"
model = "text-embedding-3-small"
dim = 512
request_dimensions = true
api_key_env = "OPENAI_API_KEY"
query_prefix = ""
```

Or from the command line:

```bash
memhouse init --database-url postgres://… --embedding openai --model text-embedding-3-small --dim 512 --request-dimensions
```

**Local or remote?** The local model needs no network and no account, but it is the biggest
part of MemHouse's memory: a command that loads it peaked at about 850 MB with one model session
and 1.6 GB with four ([measured on Lite](lite.md#footprint-and-performance)); without a local
model the Lite process stays near 53 MB. On a small machine,
point `[embedding]` at an API (or an Ollama on another host) and MemHouse loads no model at all.
Each text is then sent to that endpoint, so choose one your data is allowed to go to.

**One embedder per database.** The database records which embedder wrote it
(`local:<model>`, or `openai:<model>`, plus `?dimensions=N` when shortened) and its dimension.
Starting with a different one, or with another `passage_prefix`, fails instead of mixing vectors
that can't be compared. Moving the same model to another URL is fine. To change the model, edit
`[embedding]` and run `memhouse reembed`, which re-embeds every stored memory in place while the
server keeps answering ([operations](operations.md#changing-the-embedding-model)).

The environment variables `MEMHOUSE_EMBEDDING_PROVIDER`, `MEMHOUSE_EMBEDDING_MODEL`,
`MEMHOUSE_EMBEDDING_DIM`, `MEMHOUSE_EMBEDDING_BASE_URL` and `MEMHOUSE_EMBEDDING_API_KEY_ENV`
override the file.

## `[rerank]`

The cross-encoder rescores the top candidates after fusion. It costs about 1.6 s per recall on a
laptop CPU, one recall at a time; with four at once they queue for the one model and take 5.8 s
at the median and 5.9 s at p95 without a deadline ([benchmarks](benchmarks.md#latency)). It
helps most when the right answer is in the top 20 but not in the top 3. A single request can
switch it with `"rerank": true` or `false`.

Reranking has its own deadline, `timeout_ms`, on top of `[memory] recall_timeout_ms`, which
covers retrieval alone. A recall that reranks therefore answers within the sum of the two, not
within 500 ms. When reranking runs out of time or fails, the recall returns what retrieval
found, in fused order, with `rerank_skipped` set (`deadline` or `failed`) in the answer and in
its explanation, and `memhouse_rerank_skipped_total` counts it: never an empty result.

| Key | Default | Notes |
|---|---|---|
| `enabled` | false | |
| `model` | `jina-reranker-v1-turbo-en` | local ONNX |
| `candidates` | 20 | how many fused hits are rescored |
| `max_length` | 256 | |
| `fused_weight` | 0.15 | how much of the fused rank is blended in with the cross-encoder score |
| `timeout_ms` | 5000 | milliseconds the reranking step may take; past it the fused results are returned, flagged `rerank_skipped`. It covers one recall at a time on a laptop CPU (1.6 s), not four at once: in that measurement 36 of 50 recalls passed the 5 s and came back with `rerank_skipped`. 0 waits as long as it takes |
| `revision`, `sha256` | none | as in `[embedding]`: pin a reranker that is not built in, or move a built-in one |

## `[memory]`

These keys tune recall. The defaults are the settings behind the published benchmark results;
change them only with a benchmark run to compare against (see [development.md](development.md#benchmark-a-change)).
With `[governance]` and `[access]` they make up the default policy: an approved
[policy](policy.md) can change the ranking, write-gate and retention keys per tenant without a
restart, and can only tighten governance.

| Key | Default | Effect |
|---|---|---|
| `tenant` | `default` | top-level partition for this process |
| `default_subject` | `user:default` | used when a call names no subject |
| `template` | none (= personal) | see [Templates](#templates) |
| `default_k` | 10 | hits returned |
| `candidates` | 100 | candidates per retriever before fusion |
| `rrf_k` | 60 | RRF constant; larger flattens rank differences |
| `keyword_weight`, `vector_weight` | 1.0, 1.0 | retriever weights in fusion |
| `dedup_threshold` | 0.97 | cosine above which a new explicit memory counts as a duplicate |
| `recency_weight` | 0.0 | bonus `w / (1 + age_days / half_life)`; templates for support, sales and success set 0.05 |
| `recency_half_life_days` | 90 | |
| `relevance_weight` | 1.0 | weight of the relevance score (the fused ranks, or the reranker's score) in the final score; 0 ranks by the other features alone |
| `confidence_weight` | 0.0 | weight of a record's confidence (0 to 1) in the final score |
| `validity_weight` | 0.0 | weight of a record's validity in the final score: 1 committed and valid now, 0.5 a candidate, 0 no longer valid (an `as_of` recall) |
| `recall_dedup` | true | leave near-duplicates out of a recall, keeping the best-ranked of each group (ECON-03) |
| `recall_dedup_cosine` | 0.97 | two returned memories whose vectors are at least this similar are near-duplicates |
| `recall_dedup_overlap` | 0.9 | two returned memories that share at least this part of their three-word shingles (Jaccard) are near-duplicates |
| `assistant_chars` | 1200 | characters of a long reply that go into its round's vector; the reply itself is stored and keyword-indexed whole |
| `query_analysis` | true | date-aware recall (time-window probe) |
| `window_weight` | 0.15 | fusion weight of every in-window hit |
| `window_top`, `window_top_weight` | 3, 1.0 | extra weight for the top N in-window hits |
| `list_extra` | 0 | memories returned beyond `default_k` when the question asks for a count or a list ("how many weddings did I attend"), as the question's [language pack](languages.md#the-pack-format) reads it. Applies only when the request names no `k` and the question is analysed (`query_analysis`, which `analyze` on the request overrides either way), and stops at 200 in all; a `token_budget` still caps the answer. 5 or 10 with `default_k = 10` bring more of the evidence, but answers did not get better with the one model tried: [the numbers](benchmarks.md#counts-and-lists) |
| `category_weight` | 0.0 | fusion weight of one more probe, over the extracted facts about a category the question names ("which cities has she visited" reads the facts tagged `about:place`), as the question's [language pack](languages.md#the-pack-format) reads it. Needs facts with categories ([`[enrich] categories`](#enrich)) and `query_analysis`; not run when the request filters by `tags`. Only the English pack names categories so far, and the gain is not measured yet: 0 leaves it off |
| `working_ttl_secs` | 86400 | lifetime of `working` memory written without `expires_at`; in a session, counted from the session's last working-memory write ([memory types](memory-types.md#working-memory-and-sessions)) |
| `working_cache_secs` | 5 | seconds a session's working memory is served from the process's cache before it is read from the database again (PERF-05). Changes made through the same process show at once, through another process within this time; 0 turns the cache off |
| `working_cache_sessions` | 1000 | sessions kept in the cache; the least recently used is evicted |
| `working_cache_items` | 50 | working-memory records kept per session, newest first; older ones are found by search |
| `subquery_weight` | 0.0 | weight of "A or B" sub-query probes (off: added noise on LongMemEval) |
| `context_whole_rounds` | 3 | in the `context` block of a recall, the best-ranked excerpts given whole; a long reply in an excerpt below them is cut where its round's vector ends and marked `[…]`. 0 gives every excerpt whole; the hits always carry the whole text |
| `recall_timeout_ms` | 450 | retrieval (policy read, query embedding, search, exact probe) that fails or takes longer answers an empty result flagged `degraded` instead of an error (PERF-07): the default leaves room to answer within 500 ms; 0 waits as long as it takes. Reranking, when on, is not part of it: it has [`[rerank] timeout_ms`](#rerank) |

How the weights combine in fusion:

```mermaid
flowchart LR
    K["BM25 rank r_k"] -->|"keyword_weight / (rrf_k + r_k)"| S((score))
    V["vector rank r_v"] -->|"vector_weight / (rrf_k + r_v)"| S
    W["window-probe rank r_w"] -->|"window_weight / (rrf_k + r_w)<br/>+ window_top_weight if r_w ≤ window_top"| S
    A["age"] -->|"recency_weight / (1 + age / half_life)"| S
    C["confidence"] -->|"confidence_weight × confidence"| S
    L["validity"] -->|"validity_weight × validity"| S
```

The fused part is multiplied by `relevance_weight`. A tenant's policy can set every one of these
(`[ranking]` in a [policy spec](policy.md)); the formula and the packing rules are in the
[API reference](api.md#ranking-four-features-weights-from-the-policy).

## `[eval]`

Evaluation suites and the regression gate (G13; [evaluation.md](evaluation.md)). A tenant's
suites are replayed before a policy version is approved; the approval is refused when a metric
passes one of these limits. Limits are in points (hundredths).

```toml
[eval]
gate = true
max_f1_drop = 2.0
max_stale_rise = 1.0
max_contamination_rise = 1.0
```

| Key | Default | Meaning |
|---|---|---|
| `gate` | true | run the regression gate before a policy is approved, for tenants that have suites (`memhouse eval add`); `false` approves without replaying them |
| `max_f1_drop` | 2.0 | points storage F1 or retrieval F1 may fall by on a suite (QUAL-05); for a suite with code, also file-touched recall and the share of stale memories withheld |
| `max_stale_rise` | 1.0 | points the stale-fact rate may rise by |
| `max_contamination_rise` | 1.0 | points the contamination rate (plans and guesses committed as facts) may rise by |

## `[language]`

The languages the server reads (G36; [languages.md](languages.md)). Every word list and phrase
pattern of the statement gate, query planning and the injection screen comes from a language
pack; packs for the 24 official EU languages are built in.

```toml
[language]
enabled = ["en"]
default = ""
packs_dir = ""
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `["en"]` | the languages the server reads, as pack codes (`["en", "de", "fr"]`). With more than one, the language of each write and question is detected among them, and each record's text is indexed with its language's text-search configuration. Every enabled pack's injection phrases apply to every write; the built-in English ones always do |
| `default` | empty: the first of `enabled` | the language of text whose language cannot be told; one of `enabled` |
| `packs_dir` | empty | a folder of your own packs (`*.toml`): each adds a language or replaces the built-in pack of the same code. Every file in it must validate (`memhouse lang check`), or the server does not start and reports the file and line |

`MEMHOUSE_LANGUAGES` (comma separated) and `MEMHOUSE_LANGUAGE_PACKS_DIR` override `enabled` and
`packs_dir`. A tenant's policy may narrow `enabled` (`[language] enabled` in a [policy spec](policy.md)).
With another language than English enabled, use a multilingual embedding model
([languages.md](languages.md#the-embedding-model)); the server warns at start when the model is
known to be English-only.

## `[intake]`

The write pipeline (G10; [architecture.md](architecture.md#write-path)). A write is authorized and
redacted in the request, queued durably in the database (`mh_intake`) and answered `candidate`;
the gate, routing, embedding and insert then run in the request's own task right after the
answer, and workers pick up whatever a crash or a failure left behind.

| Key | Default | Notes |
|---|---|---|
| `workers` | 2 | pipeline workers in `memhouse serve` (`memhouse mcp` runs one) |
| `lease_secs` | 60 | how long a claimed proposal is held before another worker may take it over (crash recovery) |
| `max_attempts` | 5 | attempts (backoff 0.5, 1, 2, 4 … s, at most 30) before a failing proposal is set aside and its records quarantined (`intake_failed`) |
| `keep_done_secs` | 3600 | finished proposals, without their content, are kept this long for `wait` answers, then pruned |
| `wait_timeout_ms` | 10000 | the longest a request with `wait: true` waits for the gate |
| `classifier` | `rules` | the statement classifier: `rules` (deterministic, free), `llm` (`[intake.llm]`, falling back to the rules when it fails) or `tiered` (the rules first, then the models below; see [Tiers](#tiers-rules-small-model-large-model)) |
| `llm` | `gpt-4o-mini`, 60 tokens | an `LlmConfig` table, as `[enrich.llm]`: the model of `llm`, and the small model of `tiered` |
| `large_llm` | `gpt-4o`, 60 tokens | an `LlmConfig` table: the large model of `tiered` |
| `small_below` | 0.7 | `tiered`: the small model reads a statement when the rules' confidence is below this (the rules give 0.8 on a marker, 0.6 without one) |
| `large_below` | 0.6 | `tiered`: the large model reads a statement when the small model's confidence is below this |
| `large_max_share` | 0.3 | `tiered`: the largest share of a tenant's classified writes that may reach the large model, a fraction from 0 to 1 (another value is refused at start); past it the small model's reading stands |
| `large_max_per_day` | 0 | `tiered`: the most large-model reads per tenant and day (UTC); 0 = no daily cap |
| `plan_ttl_days` | 90 | a held plan or speculation without `valid_to` expires after this many days unconfirmed |
| `correction_threshold` | 0.8 | cosine at or above which a statement that restates a record with a changed value ("three bikes" → "four bikes") supersedes the closest such record |
| `marked_correction_threshold` | 0.6 | cosine at or above which a statement with a correction marker ("no longer", "actually", "correction:") supersedes the closest older record it corrects, and any further older version at or above the midpoint of the two thresholds (0.7). The marker must be in the text (a model's reading is not enough); the two must share a content word; and below `correction_threshold` they must be about the same one (no relative or animal word on one side only, and a name that either statement leads with must appear in the other). A fact extracted by enrichment keeps `correction_threshold` and supersedes the closest record only |
| `confirm_threshold` | 0.9 | cosine at or above which a completed event confirms a held plan (they must also share a content word and the scope; speculation is never confirmed), and at which an inferred preference counts as the same signal again |
| `preference_signals` | 2 | times an inferred preference (a write with `metadata.signal = true`) must be seen, in the same scope, before it is committed; 1 commits it at once |
| `procedural_corrections` | 3 | times the same correction (a procedural write with `metadata.correction = true`, or one the gate reads as a correction) must be given, in the same scope, before an agent's proposal is committed without a reviewer ([procedural memory](memory-types.md#procedural-memory)). One occurrence never promotes: 1 is read as 2. 0 turns promotion by repetition off |

### Tiers: rules, small model, large model

With `classifier = "tiered"` the gate uses the cheapest reader that is sure (ECON-04):

1. **The rules** read every statement, for free. What they hold as a plan or a guess is
   decided here, and so is any statement they are at least `small_below` sure of: with the
   defaults, every statement with a marker ("prefers", "no longer"), which scores 0.8.
2. **The small model** (`[intake.llm]`) reads a statement the rules do not hold and are less
   sure of than `small_below`: with the defaults, one they found no marker in (0.6).
3. **The large model** (`[intake.large_llm]`) reads it only when the small model's own
   confidence is below `large_below`, and only while the tenant is within `large_max_share` of
   its classified writes and `large_max_per_day`.

A model can add caution, never remove it: what the rules hold as a plan or a guess stays held
and is not sent to a model, and what the small model holds stays held whatever the large model
reads. A model that fails leaves the tier below in charge, and a tenant past its cap gets the
small model's reading: no write skips the gate. A `[intake.large_llm]` table that sets only some
keys keeps this tier's defaults for the others. The counts are per server
process. `memhouse_gate_tier_total{tier}` and `memhouse_gate_tier_capped_total` show the mix.

## `[enrich]`

Background workers send each ingested session to a small LLM. The facts it extracts (dated,
self-contained) are stored as `semantic`, `preference` or `commitment` memories, after the same
gate as any write: extracted plans are held as candidates, and a fact that corrects an earlier
extracted fact supersedes it. A subject's sessions are enriched one at a time, in order. See
[architecture.md](architecture.md#enrichment-asynchronous-llm-fact-extraction-optional) for how it works
and [operations.md](operations.md#enrichment-workers) for running it.

| Key | Default | Notes |
|---|---|---|
| `enabled` | false | queue ingested sessions for extraction |
| `workers` | 8 | worker tasks in this process (`serve` and `bench`). Set 0 to queue jobs here and run workers in another process. |
| `llm` | see below | an `LlmConfig` table |
| `assistant_chars` | 300 | assistant text shown to the extractor; user text is sent in full |
| `min_user_chars` | 40 | a chunk of a session with less user text is skipped without a call, also when the session's chunks have more together |
| `max_attempts` | 4 | retries with backoff 2^attempt seconds, then `failed` |
| `gather_tokens` | 2000 | rounds of one conversation (the same `session_id`; an ingest without one is a conversation of its own) that arrive in several ingests wait for each other and are read in one call, up to about this many tokens. 0 = every ingest is a call of its own. Only rounds with the same scope, labels and user are read together |
| `gather_quiet_secs` | 300 | waiting rounds are due once their conversation has been quiet for this long, or earlier: when they fill `gather_tokens`, have waited `gather_max_wait_secs`, are followed by rounds that can't be read with them, or hold up a later chunk of the same subject. Due rounds are read when a worker is free to (with `workers = 0`, one of another process). Until then their facts are missing, while the rounds themselves are recalled at once |
| `gather_max_wait_secs` | 1800 | rounds are due after this long at the latest, even in a busy conversation |
| `max_cost_usd` | 0 | stop calling the LLM after this much spend per process (0 = no limit). A limit of the process, kept in memory; a tenant's durable budget is [`[budgets]`](#budgets) |
| `escalate` | false | extract a session again with `[enrich.large_llm]` when its extraction confidence is below `escalate_below` |
| `large_llm` | `openai/gpt-4o-mini` through OpenRouter, 3000 tokens | an `LlmConfig` table: the larger model of the last extraction tier |
| `escalate_below` | 0.6 | extraction confidence below which a session goes to the large model |
| `large_max_share` | 0.3 | the largest share of a tenant's extracted sessions (per process) that may go to the large model; past it the small model's facts stand |
| `categories` | false | ask the extractor what each fact is about, from a closed list of 20 (`place`, `book`, `pet`, …), and keep up to three as tags such as `about:place`, for `[memory] category_weight` and as filters (`tags`) of a recall. It changes the prompt, so sessions extracted before are not answered from the cache |

Extraction is tiered too (ECON-04, SCALE-08). A chunk with less user text than
`min_user_chars` is skipped by a rule, without a model, whatever the rest of its session holds. Every other session
that arrives in one ingest is one chunk, read as a whole by `[enrich.llm]`, however many turns it has; turns that arrive one by one are gathered into chunks
of `gather_tokens` ([why 2,000](benchmarks.md#how-much-one-extraction-call-reads---enrich-chunk)). That is one
provider call unless the answer is in the cache (none) or an attempt fails and is retried. Each extracted fact gets a
**confidence** from 0.3 to 0.95: the part of its content words found in the rounds it cites (a
fact that cites no round is compared with the whole session and loses a tenth). It is stored in
the record's `confidence`. A session's confidence is the mean of its facts'; an answer cut at the
token limit is capped at 0.5, and no facts from a long session scores 0.4. With `escalate`, a
session below `escalate_below` is extracted again by the large model. If that call fails, or the
tenant's share is used up, the small model's facts are stored. A session counts once towards the
share however often its job is retried. With `max_cost_usd` set, the large model is called only
while every call's cost is known: once a provider answers with tokens and no cost, escalation
stops and a warning says so, since the cap could no longer be checked. A `[enrich.large_llm]`
table that sets only some keys keeps this tier's defaults for the others. `memhouse_enrich_tier_total{tier}`
counts sessions by the tier that produced their facts (`rules`, `small`, `large`), and each
job's outcome records its tier, confidence, rounds and calls.

`[enrich.llm]` (the same shape as the optional top-level `[llm]`):

| Key | Default | Notes |
|---|---|---|
| `provider` | `openai` | OpenAI-compatible chat completions; `anthropic` is also accepted |
| `base_url` | `https://openrouter.ai/api/v1` | OpenRouter, OpenAI, vLLM, LM Studio, Ollama (`http://localhost:11434/v1`) |
| `model` | `qwen/qwen3.7-flash` | about $0.00008 per session at $0.03 / $0.13 per million tokens |
| `api_key_env` | `OPENAI_API_KEY` | the name of the variable |
| `max_tokens` | 3000 | long sessions produce many facts; truncated output is salvaged |
| `temperature` | 0 | |
| `extra` | `{reasoning = {enabled = false}}` | JSON merged into every request body |
| `input_usd_per_mtok` | none | your price for the model, in USD per million prompt tokens. With both prices set, a call's cost is known when the provider reports none (the [usage meter](economics.md#what-is-counted) then counts it as priced), and a tenant's [budget](economics.md#how-spend-is-counted-reserve-then-settle) reserves the call's largest cost before it is made. A model with both prices needs a token limit in its requests: an `extra` that removes `max_tokens` without setting `max_completion_tokens`, or that names another model (`model`, `models`), replaces the prompt or adds input of its own (`messages`, `system`, `tools`, ...), is refused |
| `output_usd_per_mtok` | none | USD per million completion tokens |

Both price keys are accepted on every model table (`[enrich.llm]`, `[enrich.large_llm]`,
`[intake.llm]`, `[intake.large_llm]`, `[llm]`). They are your own numbers: what the provider
charges you for the model. A cost the provider reports with an answer is used in preference.

With `anthropic`, `temperature` is not sent, because current Claude models refuse it; for an older
one, set it in `extra`. `memhouse enrich use claude` writes this table for Claude Haiku.

`provider` can also be your own subscription, which needs no API key: `chatgpt` (Sign in with
ChatGPT), or, as a grey area of their terms, an agent command line you are signed in to:
`claude-code`, `codex`, `gemini-cli`, `copilot`, or `command` for any other. `memhouse enrich use
<provider>` sets it up, shows the terms of use and asks for your consent; read
[subscriptions.md](subscriptions.md) first. Only `provider`, `model`, `extra` (`chatgpt` alone) and
these keys apply then, and one worker runs whatever `workers` says:

| Key of `[enrich.llm.subscription]` | Default | Notes |
|---|---|---|
| `command` | `[]` | command lines: the program and any leading arguments; empty = the provider's own program, from `PATH`. Required for `provider = "command"`, where `{model}` is replaced by `model` |
| `timeout_secs` | 120 | a call that takes longer is stopped and retried; 1 to 280 |
| `max_calls_per_hour` | 60 | the rest of the queue waits; 0 = no cap |

```toml
[enrich]
enabled = true

[enrich.llm]
provider = "chatgpt"                # model: the provider's cheap default (here: gpt-6-luna)
```

A left-out `model` is the provider's cheap default in `[enrich.llm]`. In `[enrich.large_llm]` it
must be set. `[intake.llm]` and `[intake.large_llm]` accept API endpoints only.

Example: free, fully local enrichment with Ollama.

```toml
[enrich]
enabled = true
workers = 2                         # a local model is the bottleneck; keep this small

[enrich.llm]
base_url = "http://localhost:11434/v1"
model = "qwen2.5:7b-instruct"
api_key_env = "OLLAMA_KEY"          # Ollama ignores it; set OLLAMA_KEY=x
extra = {}
```

## `[governance]`

See [governance.md](governance.md) for what each control does and how to prove it works. These
keys are the tenant governance every [policy](policy.md) is compiled against: a policy may add
redaction categories and denied labels, shorten retention and lower `max_content_chars`, never the
reverse.

| Key | Default | Notes |
|---|---|---|
| `redact` | `secret, card, ssn, iban` | also available: `email`, `phone`, `ip` |
| `quarantine_injection` | true | instruction-like content is stored as `quarantined` and never recalled |
| `denied_labels` | `[]` | records carrying these labels are never recalled. Labels are set on a write (`labels` of `remember`, `revise` and `ingest`) or later with [`POST /v1/labels`](api.md). |
| `audit_reads` | false | write a `memory.recall` audit event for every recall |
| `episodic_retention_days` | 0 | purge conversation rounds older than this many days, with the facts and caches derived from them (0 = keep). The built-in default is to keep: an upgrade never starts deleting stored conversations by itself ([the decision](governance.md#retention)). Retention per type and per scope is set in a [policy](policy.md#retention-per-type-and-scope). |
| `max_content_chars` | 20000 | longer `remember` content is rejected; longer ingest rounds are truncated |
| `actions` | `{}` | what happens to a match of a category in `redact`, by category: `redact` (the default: `[REDACTED:card]`), `mask` (`[MASKED:card:1111]`, the last four characters; for `card`, `ssn`, `iban` and `phone`) or `reject` (the write is refused with `invalid_request`). `actions = { card = "mask", ssn = "reject" }`. `secret` is never masked. A policy may make an action stricter (mask < redact < reject), never looser. |
| `untrusted_sources` | `[]` | source labels that are not trusted: a write whose `source` matches a pattern (`*` matches any run of characters, as in `"web:*"`) is held as a candidate until a reviewer decides, whatever its type's gate would do (GOV-10). `memhouse forget --untrusted '*'` purges them. A policy may add patterns, never remove one. |
| `audit_anchor_path` | `""` (off) | a file `memhouse serve` appends an anchor of the audit head to, one JSON line each (GOV-12). Put it where the database's administrators cannot rewrite it. `memhouse audit anchor` takes one on demand. |
| `audit_anchor_secs` | 3600 | seconds between two anchors written to `audit_anchor_path` (at least 60) |
| `restore_guard` | true | `memhouse serve` refuses a database that is older than the one this installation last served, until `memhouse restore` has re-applied the deletion ledger (TR-WF-03). The last state seen is kept under `MEMHOUSE_HOME/state/`. |

## `[server]`

| Key | Default | Notes |
|---|---|---|
| `bind` | `127.0.0.1:7077` | Use `0.0.0.0:7077` only behind a TLS reverse proxy (see [operations.md](operations.md#reverse-proxy-and-tls)). |
| `api_keys` | generated | **Bootstrap** keys: they act as `admin:bootstrap` with every permission. Use one to set up principals (`memhouse principal add`, `memhouse key create`), give every client its own principal's key, then remove these. |
| `mcp_legacy_tools` | false | also list the pre-v1 MCP tool names (`memory_recall`, …) in `tools/list`, for agents configured with them. They are callable either way until 2027-11-02 ([deprecations](api.md#deprecated-routes-and-tool-names)). |
| `console` | true | serve the [admin console](console.md) at `/`. `false`: the API and MCP only. |
| `cors_origins` | `[]` | origins, besides the server's own, whose pages may call the API from a browser: exact values such as `https://admin.example.com` (scheme, host and port; no path). Empty: every other origin is refused. A wildcard (`*`) is an error. A listed origin's pages send a key or token of their own; the console's session cookie is never accepted from another origin ([console.md](console.md#other-origins)). |
| `session_ttl_secs` | 28800 | how long a console session lasts from login, whatever its use; 60 to 2592000 (30 days). Never longer than the key that opened it. |
| `public_url` | none | the origin browsers reach the server at, such as `https://memhouse.example.com` (scheme, host and port; no path), for a deployment behind a reverse proxy that does not pass the public `Host` on. It is then the only origin the console's own requests are accepted from (the request's `Host` is not consulted), and with an `https` value the session cookie is the `Secure` one whatever `Host` the proxy sends (under `session_cookie_secure = "auto"`, the default, and `"always"`; `"never"` still gives the plain cookie). Unset: the origin is `https://<Host>` (either scheme on a loopback host). Forwarding headers are never trusted ([console.md](console.md#behind-a-proxy)). |
| `session_idle_secs` | 1800 | a console session ends when no request was accepted with it for this long (never earlier, at most a minute later); 0 turns the idle limit off, and a limit is at least 60. |
| `session_cookie_secure` | `auto` | whether the session cookie is `Secure` and named `__Host-memhouse_session`. `auto`: yes, except for a request to a loopback host (`localhost`, `127.0.0.1`, `[::1]`), where it is `memhouse_session` without `Secure`. `always`. `never`: for plain HTTP on a network you trust; the cookie can then be read on the wire ([console.md](console.md#the-session)). |

## `[advisor]`

The [profile advisor](console.md#the-profile-advisor) (PROF-11) compares what a Lite deployment
holds with the sizes Lite is measured at ([lite.md](lite.md#footprint-and-performance)). On
Standard it reports the same values and judges none.

| Key | Default | Notes |
|---|---|---|
| `warn_at` | 0.8 | the share of a limit from which a measure is `near_limit`; a fraction from 0 to 1 |
| `lite_max_records` | 100000 | records in the store, in every state and of every tenant |
| `lite_max_subject_records` | 10000 | records of one subject: every vector of a subject is scored on each recall |
| `lite_max_file_mb` | 0 | size of the database file with its write-ahead log, in megabytes. 0: reported, not judged (no size is stated for the profile) |
| `lite_max_writes_per_hour` | 0 | records written in an hour. 0: reported, not judged. Lite has one writer |

## `[access]`

Principals and their keys live in the database (`memhouse principal`, `memhouse key`; see
[governance.md](governance.md#access-control)). The configuration sets how they are treated.

| Key | Default | Notes |
|---|---|---|
| `admission` | `auto` | how agents' proposals are committed (GOV-08). `auto`: the engine commits each one once it has passed the write gate. `review`: they stay `candidate` until a principal with `memory:review` calls `POST /v1/review`. Conversation rounds are always admitted by the engine. |
| `token_ttl_secs` | 900 | lifetime of agent tokens from `POST /v1/tokens`; 1 to 3600 |
| `denied_labels.agent`, `.user`, `.admin` | `[]` | labels every principal of that kind may never read or write, on top of `[governance] denied_labels` and the principal's own |
| `authorizer` | `scope` | what decides about a request. `scope`: the principal's role, permissions, subject patterns, kinds and labels. `rebac`: those, and then a [relationship](governance.md#access-by-relationship) to the subject, for everybody but administrators. Preview |
| `relationships.relations` | `{}` | under `rebac`: what each relation gives, `read` or `write` (which includes reading), such as `treats = "write"`. At least one is needed; a relation that is not named gives nothing |
| `relationships.subjects` | `["*"]` | under `rebac`: the subjects that need a relationship, as exact names or prefixes ending in `*`. About the others the principal's own subject patterns decide alone |
| `relationships.exempt` | `[]` | under `rebac`: principals that need no relationship while they act for no other user, such as the principal of a [context provider](governance.md#context-providers-and-imports) |

```toml
[access]
admission = "review"
token_ttl_secs = 600

[access.denied_labels]
agent = ["hr", "health"]
```

Access by relationship for the subjects that start with `patient:`:

```toml
[access]
authorizer = "rebac"

[access.relationships]
subjects = ["patient:*"]
exempt = ["agent:ehr-sync"]

[access.relationships.relations]
treats = "write"
reviews = "read"
```

**The baseline floor.** Some settings can only be made stricter (TR-CORE-05). Start-up refuses a
configuration where `[governance] redact` lacks `secret`, where `quarantine_injection = false`, or
where `token_ttl_secs` is above 3600. An empty file is secure: authentication, `secret`, card, SSN
and IBAN redaction, the injection screen and the audit log are all on (PROF-12).

## `[telemetry]`

| Key | Default | Notes |
|---|---|---|
| `otlp_endpoint` | `""` (off) | OTLP/HTTP endpoint for traces, e.g. `http://localhost:4318` or `https://cloud.langfuse.com/api/public/otel`; `/v1/traces` is appended |
| `otlp_headers` | `{}` | non-secret exporter headers; put credentials in `OTEL_EXPORTER_OTLP_HEADERS` |
| `service_name` | `memhouse` | the `service.name` of the spans |
| `sample_ratio` | 1.0 | share of traces exported |
| `explanation_retention_days` | 30 | how long recall explanations (`mh_recall`) are kept; 0 keeps them until their subject is erased |

See [operations.md](operations.md#traces-metrics-and-recall-explanations) for the spans, the
metrics and setting up a backend.

## `[providers]`

How `memhouse serve` schedules [context providers](providers.md) and what one sync may do
(TPL-07, TR-TPL-06). A provider's own settings (its base URL, the *name* of the environment
variable that holds its credential, its interval) are stored with it by `memhouse provider add`,
not here. No key of this section, and no setting of a provider, holds a credential.

| Key | Default | Notes |
|---|---|---|
| `enabled` | `true` | whether `memhouse serve` runs scheduled syncs. `memhouse provider sync` works either way |
| `workers` | 1 | sync workers of `memhouse serve`; each runs one provider at a time. 0: no scheduled syncs |
| `interval_secs` | 900 | seconds between two syncs of a provider that sets no interval of its own (`--interval`); at least 10 |
| `page_size` | 100 | changes asked of the outside system per request, 1 to 1000; each provider caps it where its API does (HubSpot 100, Shopify 250) |
| `max_pages_per_run` | 50 | pages one scheduled run pulls before it yields; the provider is due again at once and continues from its cursor |
| `http_timeout_secs` | 30 | seconds one request to an outside system may take |
| `max_backoff_secs` | 3600 | the longest wait after failures in a row (the wait starts at a quarter of the interval and doubles), the cap on a `Retry-After` the system sends, and the wait after a refused credential, a disabled principal or a blocked comparison |
| `max_delete_fraction` | 0.2 | for providers that learn of deletions by comparing ids (Shopify): the largest share of a provider's mapped objects one comparison may delete; a larger share deletes nothing and ends the sync `blocked` ([providers.md](providers.md#deletions)). A fraction from 0 to 1, rounded down to whole objects (0.2 of six is one); one object is always allowed |
| `reconcile_interval_secs` | 3600 | seconds between two such comparisons for one provider (each lists every id in the outside system); 0 compares at the end of every sync |

## `[templates]`: template packages

Whose signatures on [template packages](templates.md) this installation trusts, and where its
registry is (TR-TPL-01, PK-06). Only public keys are configured: a signing key is read from
the file named to `memhouse template sign --key`, and from nowhere else.

| Key | Default | Notes |
|---|---|---|
| `trusted_keys` | `[]` | public keys, each written `ed25519:<64 hex characters>` as `memhouse template keygen` prints it. A package signed by one of them installs without `--allow-unsigned`. Empty: only the built-in templates are trusted. A key that cannot be read is an error when the configuration is loaded; the error names the entry by its place (`templates.trusted_keys[0]`) and never repeats its value |
| `registry_dir` | `""` | the directory of the local registry (`<registry_dir>/<name>/<version>/`). Empty: `templates` under the MemHouse home. `memhouse template publish` writes into it; `memhouse template install` and the `/v1/templates` routes of `memhouse serve` read from it |

## `[usage]`

The [usage meter](economics.md#the-usage-meter) (ECON-01): what each tenant and principal did,
what its model calls cost and what recall injected, counted in memory and written to the
database on an interval. Read with `GET /v1/usage` and `memhouse usage`.

| Key | Default | Notes |
|---|---|---|
| `enabled` | `true` | count operations, recall tokens and the estimates. Model spend is counted either way, and a tenant's budget is enforced either way |
| `flush_secs` | 10 | seconds between two writes of a process's counts; at least 1. A process that is killed loses at most what it counted since its last write. Also how long a process trusts what it last read of a tenant's storage and quotas |
| `max_pending` | 20000 | the most distinct counters a process holds between two writes; at least 100. Past it (a database that refuses the writes) new counters are dropped and counted in `memhouse_usage_dropped_total` |
| `avoided_tokens_cap` | 4000 | the most tokens one recall is [estimated](economics.md#the-estimates) to have avoided |
| `turn_min_age_secs` | 1800 | for a recall that names no session: how old a returned memory must be to count as a turn avoided |

## `[budgets]`

What applies to a tenant that has no [budget](economics.md#budgets-and-quotas) of its own
(ECON-06). `memhouse budget set` gives a tenant its own limits at run time; the thresholds and
the period are the deployment's.

| Key | Default | Notes |
|---|---|---|
| `spend_usd` | 0 | model spend a tenant may have per period, in USD; 0 = no limit |
| `period` | `month` | `month` (calendar month), `week` (Monday to Sunday) or `day`, in UTC |
| `soft_pct` | 80 | the share of the budget, in percent, at which a warning is audited once per period and deferrable work (consolidation, the calls of an extension) waits for the next period |
| `lower_tier_pct` | 90 | the share at which the large model is no longer used; read as `soft_pct` when it is lower |
| `max_records` | 0 | records a tenant may store, in every state; 0 = no limit. At it, new writes are refused with `507 quota_exceeded` |
| `max_bytes` | 0 | bytes of record content a tenant may store; 0 = no limit |
| `unpriced_call_usd` | 0.01 | what is reserved for a model call whose price is not configured, and what the budget charges for a call that reports no cost, or no usage at all; more than 0 |
| `reservation_timeout_secs` | 900 | seconds after which a reservation that was never settled (its process died) is charged in full; at least 60, and longer than a model call can take |

At a cap the service defers consolidation, then stops using the large model, then calls no
model; it never skips a governance step
([what is never affected](economics.md#what-is-never-affected)).

## `[consolidation]`

[Consolidation](consolidation.md) summarises old episodic memory in batches (MEM-06, ECON-05).
Off by default: it sends stored content to a model.

| Key | Default | Notes |
|---|---|---|
| `enabled` | `false` | run the scheduled job in `memhouse serve`, and allow `memhouse consolidate run`. Off, nothing is sent to the model |
| `window` | `""` | the hours the job may start batches in, in UTC: `01:00-05:00`, also over midnight (`22:00-04:00`). Empty: at any time |
| `interval_secs` | 900 | seconds between two passes while the window is open; at least 1. A pass that ended at its limit of 25 batches is followed by the next at once |
| `min_age_days` | 90 | how many days after it was stored an event is summarised |
| `min_records` | 5 | the fewest events one summary is written for; at least 2 |
| `batch_records` | 20 | the most events one summary is written for (one model call); not below `min_records` |
| `max_input_chars` | 24000 | the most characters of events sent in one call. When even `min_records` events are longer, each is cut to its share |
| `max_summary_chars` | 1200 | the length a summary is asked to stay under. An answer more than twice as long is not stored |
| `llm` | `qwen/qwen3.7-flash` | the model, a table with the keys of [`[enrich.llm]`](#enrich), its own defaults (`max_tokens` 1000) and prices. It is an API endpoint: the `provider` values that use a personal subscription are refused. `base_url` has no default and must be set to enable the job; `api_key_env` has none either, and without it no key is sent. With the job enabled, `memhouse serve` and `memhouse consolidate run` stop if it names a variable that isn't set |

## `[siem]`

`memhouse serve` sends every audit event to a SIEM within seconds of its being written
(GOV-15): as CEF over syslog, as OTLP logs, or both. Events hold identifiers, counts and hashes,
and any reason a person typed, such as a reviewer's for a rejection; MemHouse puts no memory content in them. See [operations.md](operations.md#siem-export) for the formats and what
happens when a receiver is down.

| Key | Default | Notes |
|---|---|---|
| `syslog` | `""` (off) | `tcp://host:port` or `udp://host:port`: one RFC 5424 message per event, carrying CEF |
| `otlp_endpoint` | `""` (off) | the base URL of an OTLP/HTTP collector, e.g. `http://collector:4318`; events are posted to its `/v1/logs` as JSON |
| `otlp_headers_env` | `{}` | headers for the OTLP endpoint, by header name, each naming the environment variable that holds its value (`authorization = "SIEM_TOKEN"`); the values are never in the file |
| `interval_secs` | 5 | seconds between two reads of the audit log (1 to 30); an event's delay is at most this plus the time to send a batch |
| `batch` | 500 | events sent per batch (1 to 5000) |

## `[extensions]`

| Key | Default | Notes |
|---|---|---|
| `extensions.<name>` | none | a table of settings for a feature that another build of the program adds, such as the [commercial features](adr/0009-commercial-directory.md). This build keeps what is there and reads none of it |

## Environment variables

| Variable | Sets |
|---|---|
| `MEMHOUSE_HOME` | home directory |
| `MEMHOUSE_CONFIG` | config file path |
| `MEMHOUSE_DATABASE_URL` (or `DATABASE_URL`) | `database.url` |
| `MEMHOUSE_MIGRATE_FROM`, `MEMHOUSE_MIGRATE_TO` | the `--from` and `--to` of `memhouse migrate`, so a database password need not be on the command line ([operations.md](operations.md#moving-between-profiles)) |
| `MEMHOUSE_TENANT` | `memory.tenant` |
| `MEMHOUSE_SUBJECT` | `memory.default_subject` |
| `MEMHOUSE_BIND` | `server.bind` |
| `MEMHOUSE_API_KEY` | adds a bootstrap key to `server.api_keys` |
| `MEMHOUSE_LANGUAGES` | `language.enabled`, comma separated (`en,de,fr`) |
| `MEMHOUSE_LANGUAGE_PACKS_DIR` | `language.packs_dir` |
| `MEMHOUSE_TEMPLATES_DIR` | `templates.registry_dir` |
| `MEMHOUSE_TEMPLATE_KEYS` | `templates.trusted_keys`, comma separated (public keys only) |
| `MEMHOUSE_OTLP_ENDPOINT` (or `OTEL_EXPORTER_OTLP_ENDPOINT`) | `telemetry.otlp_endpoint` |
| `OTEL_EXPORTER_OTLP_HEADERS` | exporter headers, `k=v,k2=v2` (credentials go here) |
| `OTEL_SERVICE_NAME` | `telemetry.service_name` |
| `MEMHOUSE_OTLP_FILTER` | which spans are exported, as an `RUST_LOG`-style directive (default: MemHouse's own) |
| `MEMHOUSE_MCP_KEY` | the agent's key or token for `memhouse mcp` (written into the agent's config by `memhouse connect`) |
| `MEMHOUSE_EMBEDDING_PROVIDER`, `_MODEL`, `_DIM`, `_BASE_URL`, `_API_KEY_ENV` | `embedding.*` |
| `MEMHOUSE_RERANK` | `rerank.enabled` (`1` or `true`) |
| `MEMHOUSE_ENRICH` | `enrich.enabled` (`1` or `true`) |
| `MEMHOUSE_ENRICH_MODEL` | `enrich.llm.model` |
| whatever `api_key_env` names | the key for remote embeddings or the LLM |
| `HF_HOME`, `HF_ENDPOINT`, `HF_TOKEN` | local models: cache directory (instead of `embedding.cache_dir`), hub mirror, hub token |
| `RUST_LOG` | log level, e.g. `info,memhouse=debug` |

Empty variables are ignored. Every other key is set in the file.

Example: a container configured only through the environment.

```bash
docker run --rm -p 7077:7077 \
  -e MEMHOUSE_DATABASE_URL=postgres://mh:secret@db:5432/memhouse \
  -e MEMHOUSE_BIND=0.0.0.0:7077 \
  -e MEMHOUSE_API_KEY=$(openssl rand -hex 24) \
  -e MEMHOUSE_ENRICH=1 -e OPENAI_API_KEY=$OPENROUTER_KEY \
  ghcr.io/memhousehq/memhouse:2.0.0 serve
```

([install.md](install.md#container-image) has the image's tags and how to verify it.)

## Templates

A template sets how subjects are named, the redaction set, recency and the guidance text an agent
receives over MCP `initialize`. Apply one with `memhouse up --template support` or
`memhouse init --template sales …`. That writes `template`, `default_subject`, `recency_weight`
and `redact` into the file, and you can edit them afterwards. Running `memhouse up --template`
again keeps and prints a `default_subject` or `recency_weight` that is not what the file's
template wrote. The `redact` list gains the template's categories and loses none, also when you
change to a template with fewer: remove the ones you don't want by hand.

A template can also be **installed for a tenant** as a versioned, signed package, with its
policy, its evaluation suites and a history that can be rolled back: `memhouse template
install support`. [templates.md](templates.md) describes packages, and
[what an install changes](templates.md#what-an-install-changes-and-what-it-does-not) compared
with `--template`. The five templates below are the built-in packages.

| Template | Subject | Default subject | Recency | Suggested tags | What the agent is told to store |
|---|---|---|---|---|---|
| `personal` | `user:<id>` | `user:default` | 0 | — | facts about the user as `semantic`, likes as `preference` |
| `coding` | `repo:<name>` | `repo:default` | 0 | convention, decision, gotcha, command, architecture | conventions, commands, decisions as `procedural`/`semantic`; correct with `revise` |
| `support` | `customer:<id>` | `customer:unknown` | 0.05 | issue, resolution, plan, sentiment, environment, escalation | environment and plan, preferences, every promise as `commitment`, issue/resolution pairs; never payment data |
| `sales` | `account:<id>` or `contact:<id>` | `account:unknown` | 0.05 | stakeholder, pain, budget, timeline, competitor, objection, next-step, stage | contacts and roles, attributed deal facts, the deal's stage as one memory; next steps as `commitment`; supersede outdated facts; no contact details |
| `success` | `account:<id>` | `account:unknown` | 0.05 | plan, usage, renewal, health, goal, adoption, risk, expansion, stakeholder | plan, usage, renewal date and health, each as one memory; goals, risks, expansion signals; follow-ups as `commitment`; no contact details |

`support`, `sales` and `success` also write `email` and `phone` into `redact`, beside the
`secret`, `card`, `ssn` and `iban` every template has.

```bash
memhouse agents          # lists agents and templates
memhouse template list --available   # the built-in packages and those of the registry
```

## Recipes

**Several isolated instances on one machine.** Each gets its own home, port and container.

```bash
MEMHOUSE_HOME=~/.memhouse-sales memhouse up --name memhouse-sales --port 54330 --template sales
MEMHOUSE_HOME=~/.memhouse-sales MEMHOUSE_BIND=127.0.0.1:7078 memhouse serve
```

**One database, several teams.** Run one process per tenant; tenants never see each other's
records.

```bash
MEMHOUSE_TENANT=emea-support memhouse serve --bind 127.0.0.1:7081
MEMHOUSE_TENANT=us-support   memhouse serve --bind 127.0.0.1:7082
```

**Strict PII profile** (healthcare, finance):

```toml
[governance]
redact = ["secret", "card", "ssn", "iban", "email", "phone", "ip"]
audit_reads = true
episodic_retention_days = 90
```

**Faster ingest on a big machine:**

```toml
[embedding]
model = "bge-small-en-v1.5-onnx-Q"   # quantised; new database only (same dim, different vectors)
max_length = 256
batch_size = 64
sessions = 4
```
