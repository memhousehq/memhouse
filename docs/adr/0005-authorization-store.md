<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# ADR 0005 — Authorization store: relationship tuples in the profile's own store, an in-process evaluator

| Field | Value |
|---|---|
| Status | **Accepted** by the user, 1 November 2026 (spike G03) ; seam in G06, ReBAC in G27 |
| Date | 1 November 2026 |
| Requirements | TD-07, ACC-01 to ACC-04, ACC-09, TR-AZ-01 to TR-AZ-05, TR-GW-04, GOV-14 |
| Evidence | [evidence/spike-acceptance.md](evidence/spike-acceptance.md) (section 6.10 coverage), [evidence/postgres-spike.md](evidence/postgres-spike.md) (`scripts/spike/authz_*.sql`) |

## Decision

- Relationship tuples (principal, relation, object, valid from/to, purpose, consent reference)
  live in a **table of the profile's own store**: Postgres for Standard and Scale, the SQLite file
  for Lite. There is no separate authorization database to run.
- Checks are made by a **Rust evaluator inside MemHouse** behind the `Authorizer` trait (G06). It
  returns the decision *and* the chain of tuples that granted or denied it (TR-AZ-04).
- An **in-process decision cache** keyed by principal, object, relation and purpose, invalidated by
  a change stream (Postgres `LISTEN/NOTIFY`, or logical replication at Scale), with a 5-second
  maximum lifetime (TR-GW-04), and a consistency token for callers that need fresher answers
  (TR-AZ-03).
- At Scale the same evaluator can run as the `authz-service` of the packaging plan, next to the
  shards, if a shared cache across gateways is needed.

## Evidence (1,111,000 tuples, uncached, mostly denials)

| Clients | p50 | p95 | p99 |
|---|---|---|---|
| 1 | 0.28 ms | 0.32 ms | 0.40 ms |
| 16 | 0.55 ms | 2.75 ms | 5.86 ms |

TR-AZ-02 (p95 ≤ 5 ms uncached) is met at 16 concurrent clients on a laptop without any cache.

## Alternatives considered

| Option | Why not (now) |
|---|---|
| SpiceDB | mature Zanzibar implementation (Apache-2.0), but a separate service and its own datastore; can't run inside the Lite file; adds an operational dependency for every Standard customer |
| OpenFGA | same trade-off as SpiceDB (Apache-2.0, CNCF); kept as the fallback if G27's register scenarios need deeper or more dynamic rewrites than SQL handles well |
| Access lists on memory records | rejected by TD-07: churn and slow revocation |

Both services remain reachable later through the `Authorizer` seam, without touching the engine.

## As built (G27, 2 January 2027)

- **The change stream is a number that is read, not `LISTEN/NOTIFY`.** Every change of a tenant's
  relationships has a number, in the order of the commits. A process reads the newest one at most a
  second after the last time it did, for each tenant in use, and what it cached under an older
  number is read again. `LISTEN` needs a connection that stays open, which a pooler in transaction
  mode doesn't give ([ADR 0006](0006-connection-pooler.md)); Lite has nothing like it; and a missed
  notification would go unnoticed. The number serves as the consistency token too.
- **The cache holds relationships, not decisions**, by tenant, principal and subject. The decision is
  taken anew for each request, so a validity ends on time. Nothing is kept longer than 5 seconds.
- Measured among 50,000 relationships with groups in groups, in a debug build: an uncached decision
  takes up to 1.0 ms at p95 on Postgres and 0.3 ms on Lite, and a relationship ended in one process
  stops counting in another within 1 second at p99 (governance check `relationship_revocation`).
- The differential test agrees on 10 million generated cases.

## Still to verify (G27, G28)

- The D-01 to D-07 register rules within p95 ≤ 5 ms uncached (G28).
- Uncached decisions of 16 clients at once through the built authorizer, which the spike measured in SQL only.
