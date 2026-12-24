<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# ADR 0009 — Commercial features live in `ee/`; all other code stays Apache-2.0

| Field | Value |
|---|---|
| Status | **Accepted** by the author, 21 December 2026. Adds to [ADR 0001](0001-licence.md), which stands |
| Date | 21 December 2026 |

## Decision

- The engine, the SDKs and all other code outside `ee/` stay under Apache-2.0, as ADR 0001 says.
- Features of the planned Enterprise edition go in `ee/`, in this repository. Their source can be
  read and tested by anyone. Production use needs an agreement with the copyright holder
  ([`ee/LICENSE`](../../ee/LICENSE)).
- Code outside `ee/` never depends on code in it. `ee/` is a Cargo workspace of its own, so the
  open source part builds from a checkout that has no `ee/` at all.

| Path | Licence | SPDX identifier |
|---|---|---|
| `ee/` | commercial, source available | `LicenseRef-MemHouse-Commercial` |
| `docs/` | Creative Commons Attribution 4.0 International | `CC-BY-4.0` |
| everything else | Apache License 2.0 | `Apache-2.0` |

`cargo xtask spdx` enforces the path rule. `cargo xtask boundary` enforces the direction of
dependencies and keeps the crates in `ee/` from being published. Both run in `cargo xtask ci`.
The boundary check reads manifests and symbolic links. Source could also include a file of `ee/`
directly, so hosted CI deletes `ee/` before it builds the workspace on Linux with default
features, unit tests included. What that leaves out isn't checked for direct includes: code for
other platforms and features, such as the `spike_storage` and `spike_lite_profile` examples, which
need the `spike` feature. On a developer's machine `ee/` stays, and only
the boundary check runs.

`ee/` holds code since policy layers moved in (24 December 2026):

- A separate job of hosted CI, `commercial features (ee/)`, runs the directory's formatting,
  dependency policy, clippy and tests: `cargo xtask ci --only-ee`. No release job builds it.
- The release pipeline deletes `ee/` before it compiles anything, and
  `scripts/release/open_source_only.py` reads every finished artefact, through archives and image
  layers, and stops the release if one holds a file, a crate or a dependency entry from `ee/`. That is
  why the names of its crates start with `memhouse-ee-`.
- A commercial feature reaches the engine through seams that are open source: traits of
  `memhouse-core`, `memhouse_server::Extension` and `memhouse_cli::Extra`. Where the open source build
  meets data of such a feature it can't apply, it refuses and says so
  ([policy layers](../policy.md#limits-of-v1)).

## Why

- **The open source part stays open source.** Companies can embed, change and host the engine
  without asking anyone.
- **A hosting provider can't resell everything.** Anyone may host the open source engine. The
  commercial features need an agreement, so a large provider can't offer the whole product by
  itself.
- **One repository.** A change that touches the engine and a commercial feature is one pull
  request with one test run, and customers can audit what they run.

## Alternatives considered

- **AGPL-3.0 for the engine.** Open source, but it puts off companies that embed or self-host
  infrastructure.
- **Functional Source License or Elastic License 2.0 for the engine.** Both limit hosting by
  others, and neither is an open source licence.
- **A private repository for commercial features.** Customers couldn't audit the code in the open,
  and a change across the boundary would need two pull requests and matched releases.

## Still to verify

- The full commercial licence, which replaces the interim notice in `ee/LICENSE` before anything
  in the directory is sold.
