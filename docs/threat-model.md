<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Threat model

STRIDE analysis of MemHouse as built (Standard shape, one binary on Postgres), written in goal G03
and reviewed in G20, which added the console's session as a second way to authenticate.
Each threat lists today's control, the gap if any, and the goal that closes it. Review it in every
goal that adds an interface, a store or an outbound call.

## What we protect

| Asset | Why it matters |
|---|---|
| Memory content (conversation rounds, facts, preferences, commitments) | personal and business data, often regulated |
| Embeddings | derived from content; text can be partly reconstructed from them, so they are as sensitive as the text |
| Audit log and deletion ledger | evidence for compliance; tampering hides misuse |
| API keys, database credentials, LLM keys | full access to the above |
| Policy and configuration | loosening it silently removes protections |
| Exports, backups, LLM cache, embedding cache | copies of all of the above outside the main table |

## Who we defend against

| Actor | Capability |
|---|---|
| Network attacker | reaches the HTTP port; no key |
| Compromised or prompt-injected agent | holds a valid key; sends whatever an attacker put in its context |
| Malicious content author | gets text into conversations that are stored (memory poisoning) |
| Another tenant or subject | holds a valid key for its own data |
| Operator or insider with database access | reads or edits tables directly, bypassing the service |
| LLM provider used for enrichment | receives session text |
| Supply chain | a compromised crate, model file or build step |

## Trust boundaries

```mermaid
flowchart LR
    subgraph U[Untrusted]
        N[network clients]
        C[conversation content]
        B[console page in a browser]
    end
    subgraph S[memhouse process]
        A[auth: bearer key] --> G[write gate] --> E[engine]
        A --> R[recall]
    end
    N -- REST / HTTP MCP --> A
    L[local agent] -- stdio MCP, OS user --> E
    B -- session cookie, CSRF token --> A
    C --> G
    E --> P[(Postgres)]
    R --> P
    E -. redacted session text .-> X[(LLM endpoint)]
    M[(model hub, first run)] -. model files .-> S
    P --> K[(backups, exports)]
```

## Threats and controls

| # | STRIDE | Threat | Control today | Gap → goal |
|---|---|---|---|---|
| T1 | Spoofing | Unauthenticated calls to REST or HTTP MCP | every `/v1/*` route and `/mcp` require a bearer key, compared in constant time; no unauthenticated mode; server binds `127.0.0.1` by default | closed in G06: principals with their own keys and permissions, agent tokens of at most an hour, failed attempts audited (`authentication` check) |
| T2 | Spoofing | Key stolen from the config file or environment | config written with mode 0600; keys never logged | principals' keys are stored as hashes and rotate with a grace period (G06); bootstrap keys in the config are still plain text, so remove them after set-up; secrets policy in `docs/security/secrets.md` |
| T3 | Spoofing / Info disclosure | Console credential theft through script injection, or a forged request from another site | closed in G20 ([console.md](console.md#security)): the key is presented once and the browser keeps only a session cookie script cannot read (`HttpOnly`, `SameSite=Strict`, `Secure` under the `__Host-` name except on a loopback host), of which the store keeps a hash; a request made with it must come from the server's own origin and carry the session's CSRF token to change anything; the session ends on logout, expiry, idleness, key revocation and a disabled principal; the pages are served with a Content-Security-Policy without inline script or style and build the page from data as text; other origins are refused unless on `[server] cors_origins`, never with a wildcard or credentials (`console_session`, `console_csp_cors` checks). **G03 fixed a stored XSS** in the page this replaces | the pages are checked by their text and headers and by the requests they make, not by running them in a browser; no limit on login attempts → **G25** (quotas); TLS is the proxy's: over plain HTTP on a host that is not loopback the session cookie is not set |
| T4 | Tampering | Memory poisoning: instructions stored as memories and later recalled into an agent's context | deterministic injection screen on every write path, including LLM-extracted facts; quarantined records never recalled (governance checks `injection_persistence`, `enrich_async_gate`) | pattern-based, so novel phrasings get through; a reviewer decides candidates and quarantined records in the console (G20: reject, or rephrase and approve through the gate; never committed as held; `quarantine_review` check); sources an operator lists as untrusted are held as candidates for a reviewer, and a source is purged with everything derived and promoted from it, except what an active legal hold keeps, which goes when the hold is released, or with the next retention pass if that deletion fails at release (G22, `source_purge`); no source is untrusted by default, and trust is by the `source` label a writer gives |
| T5 | Tampering | Silent overwrite or rewrite of history | supersession keeps prior versions; hash-chained audit with an independent verifier | a database superuser can rewrite the whole chain: the head is anchored outside the database (`memhouse audit anchor`, scheduled with `audit_anchor_path`, and carried by the SIEM export; G22, `audit_anchor`), which exposes a rewrite of the chain up to the anchored head, and only if the anchors are kept where that superuser cannot reach: an anchor says nothing of events appended or rewritten after its head (a later anchor does), and nothing shows a rewrite made before the first one |
| T6 | Tampering | Direct database edits bypass the gate | the service is the only writer by convention | row-level security keyed on tenant and subject is a second line on Postgres (G22, `rls_bypass`), opt-in (`[database] row_level_security`); it does not bind a superuser or a role with `BYPASSRLS`, and it is not an authorization of the database user: a role that can connect and read the tables sets the session settings itself, so it can name the tenant it asks for, and by leaving `memhouse.subject` empty read every subject of that tenant (the policies narrow a statement to what the service asked for; who may ask is decided by the service and by the database's own grants); the Lite profile has none |
| T7 | Repudiation | An agent denies a write or a deletion | audit event per write, revision, deletion, erasure, import and retention purge, with actor | actor is the verified principal (G06); every recall keeps an explanation of what was returned and excluded (G07, 30 days by default); reads are in the audit log only with `audit_reads` |
| T8 | Info disclosure | One subject or tenant reads another's memories | every statement filters on tenant and subject; recall's plan reads only the subject's rows, checked by `recall_plan_scoped` (G01, tightened in G01 after the check found a whole-table read) | subject patterns, tenant and scope enforced by the authorizer (G06); relationships → **G27** |
| T9 | Info disclosure | PII and secrets stored, embedded or sent to an LLM | redaction before embedding, storage and enrichment (secrets, cards, SSNs, IBANs; optional email, phone, IP); `pii_redaction` check | pattern-based, misses names and free-text health data; `secret` redaction can't be configured off (G06 floor). Each category is redacted, masked or rejected as configured, within the floor: a `secret` is never masked (a masked credential still shows part of it) and its redaction cannot be turned off (G22, `pii_actions`: 2,000 labelled items detected, a sample of 200 checked in storage) |
| T10 | Info disclosure | Enrichment sends conversation text to a third party | off by default; only redacted text, assistant replies truncated; any OpenAI-compatible endpoint, including local | no egress policy per tenant → **G29** (egress control, sovereign tenants) |
| T11 | Info disclosure | Deleted data survives in caches, derived facts or backups | deletion and retention cascade to cached vectors, derived facts, jobs and the LLM cache (`deletion`, `subject_erasure`, `enrich_deletion`, `retention_cascade`); deletion ledger | `memhouse restore` re-applies the ledger on both profiles, and `memhouse serve` refuses a database older than the one it last served until it has (G22, `restore_replay`); the guard needs a `MEMHOUSE_HOME` that outlives the restore. A deletion request that is completed ends in a certificate with canary verification (`deletion_certificate`); one whose sample is still found stays open and uncertified until a probe is clean, and a retention purge has an audit event and ledger rows, not a certificate. Backups and pre-upgrade copies keep data erased after they were made until they are deleted |
| T12 | Info disclosure | Exports and backups leak | exports only through the CLI with database access | no encryption of exports or at the application layer → **G29** (envelope encryption, customer-managed keys) |
| T13 | Info disclosure | Logs or traces contain content | logs and spans carry identifiers and timings; provider errors keep only status, `type` and `code`, never the provider's message (which can quote the input); checked over every span and log event, provider failures included (`telemetry_no_content`) | the check covers MemHouse's own instrumentation; what a collector or another process adds to exported traces is outside it |
| T14 | Denial of service | Oversized or expensive requests | `max_content_chars`; request bodies limited by the framework; one SQL statement per recall probe | no rate limits, admission control or per-tenant quotas → **G25** (quotas), **G30** (admission control, surge mode) |
| T15 | Denial of service | Enrichment cost runaway | `max_cost_usd` per process; LLM cache; skip of short sessions | no per-tenant budget → **G25** |
| T16 | Elevation of privilege | Agent commits directly or widens its own access | agents only propose; commits by the engine or a reviewer; a direct-commit grant is explicit and audited (G06, `propose_only` check) | **G08** (policy precedence: behaviour can't loosen governance) |
| T17 | Elevation of privilege | Configuration turns a baseline control off (redaction, quarantine) | defaults are safe | closed in G06: start-up refuses a config without `secret` redaction or with the injection screen off |
| T18 | Supply chain | Malicious dependency or licence violation | `cargo-deny` (advisories, licences, crates.io only); lock file committed | no SBOM or signed builds → **G21**; reproducible builds → **G33** |
| T19 | Supply chain | Tampered embedding model files | downloaded over HTTPS from the model hub at a revision pinned in the binary; every file's SHA-256 is checked on download and when a process first loads it, and a mismatch is refused by name (G16) | a model that is not built in is unpinned unless the configuration pins it; a local attacker swapping a cached file between the check and the load is not covered → **G35** (offline bundles) |
| T20 | Supply chain | Secrets committed to a repository | secret scanner in pre-commit and CI over tree and history (G02) | forge push protection arrives with publication → **G09** |
| T21 | Spoofing | Local stdio MCP used by another local user | runs as the invoking OS user with that user's config | shared machines rely on file permissions only; documented |
| T22 | Info disclosure | A remote embedding API receives every memory and query | off by default (local model); opt-in with `[embedding] provider = "openai"`; text is redacted by the gate before embedding; the key is read from a named variable and never logged; errors keep only the endpoint's HTTP status and its error `type` and `code`, never its message (T13) | no egress policy per tenant, and query text is sent unredacted to the same endpoint → **G29** (egress control, sovereign mode refuses a non-local embedder) |
| T23 | Tampering / Info disclosure | An outside system a context provider reads is compromised, or one of its users plants text in it: instructions to the agent in a ticket, secrets in a CRM field, or changes and deletions meant to rewrite or erase memory here | closed for the write path in G23 ([providers.md](providers.md)): a provider only reads, and what it pulls is written as its own principal through the authorizer, the write gate (redaction, injection quarantine) and the policy; the principal may use only the subjects under the provider's prefix, so a provider cannot write or erase anywhere else; a deletion is a deletion request with a certificate, and a legal hold outlasts it; a comparison of ids that would delete more than `[providers] max_delete_fraction` is refused (`provider_principal_gate`, `provider_deletion_erasure`, `provider_deletion_hold`) | within its own subjects a compromised system can supersede facts with false ones and erase its subjects: the old versions stay in the history, an erasure does not come back. No anomaly detection on a provider's rate of change (no goal covers it yet); providers were tested against mock accounts only |
| T24 | Info disclosure / Spoofing | A context provider's credential leaks (from the database, a log, the audit log, the console, an error the outside system echoes), or is sent to another host | closed in G23: a provider's settings hold the name of an environment variable, and a value that is not a variable name is refused without being repeated; the value is read when a sync starts, held in a type that does not print, sent only to the provider's base URL, which is `https://` unless it is this machine itself, judged as the HTTP client parses it and not as it is written (no redirect is followed, a next-page URL only on the same host), and cut from every error text, also in its Base64 form (`provider_secret_hygiene`, the provider kit) | the variable is as safe as the environment of `memhouse serve` (a secret manager can fill it; MemHouse does not read one itself). A base URL an operator mistypes receives the credential |
| T25 | Tampering / Elevation | A template package is altered on its way or in the registry, or is written by someone hostile: a policy that loosens governance, guidance that tells agents to store or reveal what they should not, a file name that reaches outside the package, a huge file | closed for the package itself in G24 ([templates.md](templates.md)): a package is installed only when it is built in, signed (Ed25519 over a SHA-256 digest of every file's name, length and hash) by a key the operator put in `[templates] trusted_keys`, or allowed for that one command with `--allow-unsigned`, which the audit event records; a signature that does not verify is refused whatever the operator allows; the registry is trusted for nothing (every install verifies what it reads) and never replaces a published version with other content; a package's policy is compiled under the tenant's governance, so it can only tighten it (PR-1), and passes the regression gate; only a fixed set of file names is read, never through a symbolic link, never outside the directory, within size limits, and nothing in a package is executed; a refusal writes nothing but its audit event; servers hold public keys only (governance checks `template_signature`, `template_install_versioned`, `template_tenant_bound`) | a signature says who signed, not that the content is good: the guidance of a package from a trusted signer is followed by agents as written, so a stolen signing key or a careless signer is not covered, and there is no key expiry, revocation list or second signer; a caller with `policy:propose` and `policy:approve` can install any package of the server's registry that is trusted; the registry is a local directory, protected by its file permissions only → **G29** (key management), and review a package (`memhouse template show`) before trusting its signer |
| T26 | Elevation | Someone who administers one team's agents, or one agent, uses a policy layer to loosen the tenant's policy for them: a longer write limit, a dropped denied label, review turned off, a weaker redaction action, a looser gate for a memory type. Or the tenant's policy is tightened and a looser layer under it keeps running | closed for the layers in G24 ([policy.md](policy.md#layers-tenant-team-agent), POL-06): a team's or agent's spec is compiled against the layers above it when it is validated, proposed, approved and rolled back to, and one that loosens any governance setting is refused with nothing stored and the refusal audited; the merge takes the strictest value of every governance setting whatever the layers say, so a layer that became looser than a layer above it (the upper one changed) has no effect, is shown as overridden, and the upper change is approved only with an acknowledgement that the audit log keeps; a layer cannot set retention; a caller's layers follow its authenticated principal, not anything the request says; governance checks `policy_layers_tighten_only`, `policy_conflicts_reported`, `policy_override_acknowledged` | the policy permissions are per tenant: whoever may approve a team's layer may approve the tenant's policy too, so separating those duties needs separate reviewers by process → **G27** (relationship-based access); a principal's `team` is set by whoever holds `principal:manage`, and moving a principal out of a team takes it out of the team's layer |

## Review triggers

Update this model when a goal adds: a network interface or transport (G05, G18, G30), a store or
profile (G16, G32, G33), an outbound call or connector (G23), a package format or a signing key (G24), identity or access logic (G06, G27,
G28, G29).
