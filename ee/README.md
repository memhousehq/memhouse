<!-- SPDX-License-Identifier: LicenseRef-MemHouse-Commercial -->
# Commercial features

This directory is for MemHouse features that need a commercial agreement in production. You can
read and test what is here, under the terms of [LICENSE](LICENSE). It holds no code yet.

Everything outside `ee/` is open source and complete without it
([ADR 0009](../docs/adr/0009-commercial-directory.md)).

## Rules

- Code outside `ee/` never depends on code in it. `cargo xtask boundary` checks this in CI.
- Crates go in `ee/crates/`, are named `memhouse-ee-*` and set `publish = false`.
- A crate in `ee/` uses the engine through its public traits, like any other adapter.
- Every source file starts with `SPDX-License-Identifier: LicenseRef-MemHouse-Commercial`.
- Contributions from outside the project are not accepted here ([CONTRIBUTING.md](../CONTRIBUTING.md)).

The first crate also adds `ee/Cargo.toml`: this directory is a Cargo workspace of its own, with its
own lock file, and is never part of the root workspace, which has to build without `ee/`. That
workspace then needs its own formatting, clippy, test and `cargo deny` steps in CI.
