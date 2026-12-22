<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# ADR 0001 — Licences of the product repository

| Field | Value |
|---|---|
| Status | **Accepted** (confirmed by the founder for publication, 2 November 2026); [ADR 0009](0009-commercial-directory.md) adds `ee/` |
| Date | 1 November 2026 |
| Goal | G02 |

## Decision

| Path | Licence | SPDX identifier |
|---|---|---|
| everything except `docs/` and `ee/` | Apache License 2.0 | `Apache-2.0` |
| `docs/` | Creative Commons Attribution 4.0 International | `CC-BY-4.0` |
| `ee/` (since 21 December 2026) | commercial, [ADR 0009](0009-commercial-directory.md) | `LicenseRef-MemHouse-Commercial` |

Every source and documentation file carries its identifier; `cargo xtask spdx` enforces the
path rule. Third-party dependencies must be permissively licensed (`deny.toml`); copyleft needs a
recorded exception.

## Why

- **Apache-2.0 for the code**: the widest adoption among companies that embed or self-host
  infrastructure, an explicit patent grant, and compatibility with the permissive ecosystem the
  code depends on. It is what `Cargo.toml` has declared since the first commit.
- **CC BY 4.0 for documentation**: lets others reuse and translate the docs with attribution.

## Alternative considered

AGPLv3 for the core. It would deter hosted forks but also many companies that embed or self-host
infrastructure. Not chosen.
