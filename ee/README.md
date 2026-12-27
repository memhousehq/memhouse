<!-- SPDX-License-Identifier: LicenseRef-MemHouse-Commercial -->
# Commercial features

This directory is for MemHouse features that need a commercial agreement in production. You can
read and test what is here, under the terms of [LICENSE](LICENSE).

Everything outside `ee/` is open source and complete without it
([ADR 0009](../docs/adr/0009-commercial-directory.md)). No release contains anything from here.

| Crate | What it is |
|---|---|
| `memhouse-ee-policy` | [policy layers](docs/policy-layers.md): a policy per team and per agent over the tenant's, with conflict reports; and the [policy dry run](docs/policy-dry-run.md): what a policy would change, before it is approved; and [policies in plain language](docs/policy-authoring.md): a text drafted into a policy for review |
| `memhouse-ee-cli` | the program `memhouse-ee`: everything `memhouse` does, and the features above |

## Building and testing

This directory is a Cargo workspace of its own, with its own lock file:

```bash
cd ee
cargo build --release -p memhouse-ee-cli    # target/release/memhouse-ee
cargo test --workspace
```

The tests run on SQLite. Set `MEMHOUSE_TEST_POSTGRES_URL` to a Postgres server with pgvector, as a
user who may create databases, and the guarantees in `tests/governance.rs` are tested there too.
`cargo xtask ci` in the repository's root runs this directory's formatting, dependency policy, clippy
and tests with the others; `cargo xtask ci --only-ee` runs them alone.

## Rules

- Code outside `ee/` never depends on code in it. `cargo xtask boundary` checks this in CI.
- Crates go in `ee/crates/`, are named `memhouse-ee-*` and set `publish = false`. A new one also needs
  its licence exception in [`deny.toml`](../deny.toml).
- A crate in `ee/` uses the engine through its public traits, like any other adapter. What it adds to
  the server and the command line goes through `memhouse_server::Extension` and `memhouse_cli::Extra`.
- Every source file starts with `SPDX-License-Identifier: LicenseRef-MemHouse-Commercial`.
- Contributions from outside the project are not accepted here ([CONTRIBUTING.md](../CONTRIBUTING.md)).
