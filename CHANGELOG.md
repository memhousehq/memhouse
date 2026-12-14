<!-- SPDX-License-Identifier: Apache-2.0 -->
# Changelog

All notable changes to MemHouse. Versions follow [Semantic Versioning](https://semver.org/); the
REST and MCP API has its own version and stability policy ([docs/api-stability.md](docs/api-stability.md)).

## 2.0.0 (unreleased)

A new implementation in Rust on Postgres + pgvector. It replaces the Elixir implementation
(0.x), which is archived, with its history, releases and issues, at
[memhousehq/archive-memhouse](https://github.com/memhousehq/archive-memhouse); there is no upgrade
path from 0.x data other than export and import.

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
  profile scenario gives the same outcomes through each. Packages are not published yet. See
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
- Packaging and release (not yet published; the first release will be made by this pipeline):
  a container image that runs as an unprivileged user on a distroless base with no shell, a
  read-only root filesystem and its own health check; a Helm chart (`deploy/helm/memhouse`) for
  your own Postgres, which takes the database URL only from an existing Secret; `install.sh`,
  which installs a release binary only after its checksum, and with cosign its signature, has
  been verified; a Homebrew formula generated from the release's checksums; crates.io metadata
  for the eight crates; one product version in lockstep across crates, SDKs, bindings and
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
  never dated after the day it was said: a fact the extractor dates later is not stored. A
  time that cannot be worked out leaves `metadata.event_date` absent; `occurred_at` is then
  the time the fact was said, as before, so it is `metadata.event_date`, not `occurred_at`,
  that says a date was resolved. The rules resolve the same phrases without a model, for
  statements written directly and for the excerpts of a `context` block. A revision that names
  no metadata is dated by its own text, not by the text it replaces. A fact from a session
  that carries no time at all gets no event date.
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
  remote registry and new template content. Three governance checks are new:
  `template_signature`, `template_install_versioned` and `template_tenant_bound`.
- Policy layers (API 1.16.0, schema version 15; `docs/policy.md`): under the tenant's policy
  (the org layer) a team and an agent can each have a layer of their own, a spec whose `scope`
  names a `team` (the `team` attribute of principals) or an `agent` (a principal id). A layer
  is proposed, approved, activated and rolled back like the tenant's policy
  (`memhouse policy … --team <id> | --agent <id>`), and may only tighten what is above it:
  for a caller the engine merges the layers field by field, the strictest value for
  governance settings and the most specific layer's for tuning settings (ranking, the
  duplicate threshold); retention stays the tenant's. Conflicts are found when a layer is
  compiled: every field two layers set differently is reported with both values, the rule
  that decides and the layer that wins. A layer that would loosen a layer above it is refused;
  a change of an upper layer that overrides a setting of a lower one is reported with its
  proposal and approved only with `--accept-conflicts`, which the audit event records.
  `memhouse policy conflicts` lists the conflicts between the active layers, and
  `memhouse policy effective --principal <id>` the merged policy with the layer each setting
  comes from. Records written under layers name the merged policy (`layers-<hash>`). New
  routes, as preview: `GET /v1/policies/conflicts` and `GET /v1/policies/effective`; the
  existing policy routes take `team` and `agent`, and an approval `accept_conflicts`. A tenant
  without layers runs exactly the policy it ran before. The schema change is expand-only
  (`mh_policy_activation.layer`, `mh_policy_spec.conflicts`). The governance suite has 113
  checks (108 apply on Lite): `policy_layers_tighten_only`, `policy_conflicts_reported` and
  `policy_override_acknowledged` are new. A layer cannot loosen a value the layer above set
  by implication either (a redaction category listed without an action is redacted: `mask`
  under it is refused). A caller whose team cannot be read is refused with the store's error
  instead of running without its team's layer, and a `team` or `agent` selector that is given
  and empty is a `400`, not the tenant's policy. A proposal, an approval and a rollback are
  each one transaction with their audit events; an approval is refused with `409` when a
  layer changed since its check, and a rollback when the layer's activation did. A layer's
  proposal is gated against the layer it replaces, and replays stored for a layer are not
  the reference of `memhouse eval gate`, nor is the replay of a candidate whose approval or
  template commit was refused after its gate passed (a candidate's replay is a reference only
  once its policy is activated). The worker rejects a queued record of `remember`, `revise`
  or a promotion over a limit that was lowered since, by the length admission measured
  (before redaction); a queued round of a conversation is not checked again; and a record
  rejected this way does not block a later write of the same content. `policy diff` within a
  layer resolves `default` as the layer removed and refuses a version or a spec of another
  layer. The conflict report has every pair of layers that declare a field differently
  (validation and proposals too), each with what runs for the caller it is for. An approval
  is held to every layer's last activation (not only its version) and, in an agent's layer,
  to the agent's team, read again inside the commit; a layer's reset to `default` is held to
  the layers its inherited policy was read from. An upper layer's override check no longer
  depends on who is in which team: the tenant's policy is compared with every agent's layer
  directly, and a team's proposal reports what it would override for agents outside the team
  as `potential` (new optional field of a conflict). A principal's team is stored trimmed and
  compared trimmed everywhere; a blank team is refused.
- Policy dry run (API 1.17.0, no schema change; `docs/policy.md`): `memhouse policy dry-run
  FILE` evaluates a spec against the tenant's recent traffic and its evaluation suites before
  anyone approves it, and changes nothing but the audit log, which gets one `policy.dry_run`
  event. For the records written in the window (seven days and 2,000 records by default) it
  takes each policy-dependent decision of the write path under the running policy and under
  the candidate, with the functions the write path uses, and counts what differs by class: a
  kind or a label refused, a text over the limit, a category redacted, a write held for
  review, another expiry or retention. Records it cannot re-evaluate are counted apart with
  the reason (stored text is the text after redaction; no model is called). For recalls it
  asks the recalls recorded in the window, the suites' questions and the queries passed with
  `--query` under both policies and names the records a recall would drop or add. It runs the
  regression gate an approval would run and reports its result without recording a run. A
  team's or an agent's candidate (`--team`, `--agent`) is evaluated on that layer's traffic.
  Content is shown only with `--show-content`. A version shows the newest dry run of its spec
  (`memhouse policy status`, `show`, and before every `approve`; `dry_run` on a spec record),
  and `[policy] require_dry_run` (default false) refuses an approval without a dry run
  younger than `[policy] dry_run_max_age_secs`. `memhouse policy propose --dry-run` does both.
  New route, as preview: `POST /v1/policies/dry-run` (`policy:propose`; `memory:read` for
  content). The governance suite has 115 checks (110 apply on Lite):
  `policy_dry_run_changes_nothing` and `policy_dry_run_reports_changes` are new.
- Plain-language policy authoring (API 1.18.0, no schema change; `docs/policy.md`): `memhouse
  policy draft --text "…" | --file policy.txt [--team | --agent] [--out spec.toml] [--save
  draft.json] [--no-llm] [--json]` drafts a policy spec from a policy written in ordinary
  sentences and shows the two side by side: each sentence beside the fields it produced, the
  settings that differ from what runs now, the conflicts with other layers, and what the draft
  leaves open. A draft stores and activates nothing; it writes one audit event, `policy.draft`,
  with the hash of the text and not the text. The text is read by the chat model of `[enrich]`
  where one is configured (one call, and at most one more to repair an answer that did not
  parse or compile), else, or with `--no-llm`, by built-in phrasings for the common
  unambiguous sentences (forbid a memory type, send writes to review, redact a category, keep
  a type for a number of days, deny a label, limit the length of a write). The model's answer
  is read as untrusted data: one strict JSON envelope, merged onto the layer's current spec
  and compiled like any spec, so a draft cannot loosen governance or a layer above it. The
  draft is then checked against its text without the model: a sentence nothing accounts for is
  `unaddressed`, a changed field no sentence explains is `unexplained`, an explanation that
  quotes words the text does not hold is rejected, and a setting looser than what runs is
  listed. `memhouse policy propose --from-draft draft.json` proposes a saved draft and records
  its origin in the version's note; a draft with gaps needs `--accept-gaps`, which is audited.
  Approval is unchanged. New route, as preview: `POST /v1/policies/draft` (`policy:propose`).
  New configuration key: `[policy] draft_max_text_chars` (4000). The language pack format has
  an optional `[policy]` section for the phrasings; the English pack has one. LLM usage metrics
  carry `purpose="policy_draft"` for these calls. The author was exercised with scripted
  stand-in models and the built-in phrasings only: drafts by a real model are not measured.
  The governance suite has 117 checks (112 apply on Lite): `policy_draft_never_applies` and
  `policy_draft_accounts_for_text` are new.
- Support template 2.0.0 (API 1.19.0, no schema change; `docs/templates.md`, `docs/policy.md`,
  `docs/providers.md`; TPL-02, TR-TPL-05). The built-in `support` package is now version 2:
  `memhouse template upgrade support` moves a tenant from 1.0.0, `rollback` brings it back.
  - **Commitments held until fulfilled.** New policy options, in the tenant's policy only:
    `types.commitment.hold_until_fulfilled`, `default_due_days` (14) and `manual_fulfilment`
    (false). Under the hold every `commitment` is stored as a `candidate` with a due date
    (`metadata.commitment.due_at`), whoever writes it, and may name the outside object that
    settles it (`metadata.commitment.ref`). It becomes `committed` only when a context
    provider reports that object as done (`commitment.fulfil`), and `expired` when the object
    is deleted or the due date passes (`commitment.expire`, the latter by the retention pass).
    A reviewer can reject it; an approval is refused (`409`, `commitment.refuse`) unless the
    policy allows manual fulfilment. Every key of `metadata.commitment` other than `due_at`
    and `ref` is the server's and is dropped from a write, with or without the hold.
  - **Recall** lists a subject's open and recently overdue commitments first and marks every
    held commitment on its hit: `commitment: open | expired | fulfilled`; rendered blocks say
    it in words. Clients that read hits as committed facts must read `memory.status` or
    `commitment` once a tenant turns the hold on.
  - **Settling objects in the provider seam.** An object type declares `settles`, a pulled
    item carries `settles: Option<Settlement>`, and the sync settles the commitments linked
    to the object as the provider's principal, in one transaction with their audit events,
    under its lease (`settled` in the sync counters). Zendesk tickets settle (`solved` and
    `closed` fulfil, a deleted ticket cancels, a reopened one leaves a note); HubSpot,
    Salesforce and Shopify declare no settling type. The provider kit has two new checks
    against fabricated settlements (12 checks for every provider, 13 for one that declares a
    settling type) and a `SettlingFixture`.
  - **Help-centre articles as organisation knowledge.** The Zendesk connector has an opt-in
    object type `article` (`--object article`; not pulled by default): published articles
    that everyone may read are written as `document` memory into `<prefix>help_center:articles`,
    their HTML reduced to text, through the write gate; drafts and restricted articles are not
    imported, and an unpublished or deleted article is erased. New policy option
    `recall.org_subjects` (the org partition): a recall of any other subject also searches
    those subjects for a caller who may recall them, and marks what it found (`org` on the
    hit). Built against the documented Help Center API and a mock account, not a real one.
  - The package also turns on PII redaction (`email`, `phone`) and keeps conversations for
    365 days. `memhouse up --template support` writes the wider `redact` list.
  - Store interface: `commitments` and `commitments_apply` on both stores, with a store-kit
    check. The governance suite has 120 checks (115 apply on Lite):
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
    retrieval precision. Replays under other policies score as before.
  - The governance suite has 121 checks (116 apply on Lite): `template_ships_starter_suite`
    is new.
