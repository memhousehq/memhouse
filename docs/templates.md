<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Template packages

A template tells MemHouse and its agents how one use case works: how subjects are named, what
the agent is told to store, which policy runs and which evaluation suites guard it. Since
schema version 14 (API 1.15) a template is a **package**: a small directory that is versioned,
can be signed, lives in a registry, and is installed, upgraded or rolled back for a tenant in
one command, on either profile (TPL-01, TR-TPL-01, PK-06).

```bash
memhouse template list                      # what is built in, in the registry, and installed
memhouse template install support           # install for the configured tenant
memhouse template upgrade support           # move to the highest version available
memhouse template rollback support          # take the last step back
```

The five built-in templates (`personal`, `coding`, `support`, `sales`, `success`) are packages
compiled into the binary. `memhouse up --template <name>` and `memhouse init --template <name>`
still write a built-in template's settings into the configuration file, as before
([configuration.md](configuration.md#templates)); `memhouse template install` is the other way
to use one, per tenant and with a history.

- [What a package is](#what-a-package-is)
- [The digest](#the-digest)
- [Signing and trust](#signing-and-trust)
- [The registry](#the-registry)
- [Install, upgrade, rollback](#install-upgrade-rollback)
- [What an install changes, and what it does not](#what-an-install-changes-and-what-it-does-not)
- [Over HTTP](#over-http)
- [Audit events](#audit-events)
- [Limits](#limits)

## What a package is

A directory with these files and no others:

| File | Required | What it holds |
|---|---|---|
| `template.yaml` | yes | the manifest: name, version and settings |
| `guidance.md` | yes | what the agent is told over MCP (1 to 8000 characters). Leading one-line HTML comments, such as a licence header, are not part of the guidance |
| `policy.yaml` | no | the sections of a [policy spec](policy.md), in YAML, without `name` and `scope` (both are set at install) |
| `suites/<name>.yaml` | no | [evaluation suites](evaluation.md), one per file, written out in full (`conversations`); a suite is registered as `<template>.<suite name>` |
| `template.sig` | no | the signature ([below](#signing-and-trust)) |

```yaml
# template.yaml
format: 1
name: helpdesk                 # a lower-case letter, then lower-case letters, digits or '-'; at most 32
version: 1.2.0                 # major.minor.patch, optionally -pre.release
title: Help desk
description: "Tickets, fixes and promises for an internal help desk."
requires_memhouse: 2.0.0       # optional: the lowest MemHouse version it installs on
subject_hint: "ticket:<id>"
default_subject: "ticket:none"
redact: [secret, card]         # must include secret
recency_weight: 0.05
tags: [issue, fix]
```

```yaml
# policy.yaml: only what the template changes
ranking:
  recency_weight: 0.05
retention:
  episodic_days: 180
```

A field the manifest does not know is an error, not something skipped; so is a file the
package does not know. Versions are compared as numbers, the way semantic versions are:
`1.10.0` is higher than `1.9.0`, and `2.0.0` is higher than `2.0.0-rc.3`. A version is at
most 20 characters, and build metadata (`+build`) is not accepted.

What reads a package refuses, with the name of the file: a path that leaves the package (`..`),
an absolute path, a symbolic link (wherever it points), a directory other than `suites/`, a
hidden or unknown file, text that is not UTF-8, and anything over the size limits (64 files,
1 MiB a file, 4 MiB in all). Nothing in a package is executed: it holds settings, text and
test conversations only.

`memhouse template show support` prints a built-in package, and the files of the built-in
ones are in [`crates/memhouse-core/templates/`](../crates/memhouse-core/templates).

## The digest

A package's identity is its **digest**: SHA-256 over a line of text for each file, in the
order of the files' paths, each line holding the file's SHA-256, its length in bytes and its
path. The digest is what a signature signs, what an install records, and what the registry
holds a version to.

```text
memhouse-template-package-v1
<sha256 of the file, hex> <length> guidance.md
<sha256 of the file, hex> <length> policy.yaml
<sha256 of the file, hex> <length> suites/basics.yaml
<sha256 of the file, hex> <length> template.yaml
```

Any changed byte, and any added, removed or renamed file, gives another digest. `template.sig`
is not part of it. The digest is over the bytes of the files as they are: a checkout that
changes line endings changes it.

```bash
memhouse template pack ./helpdesk       # checks the directory, prints the digest and the files
```

## Signing and trust

Packages are signed with Ed25519. A signature is a file, `template.sig`, in the package:

```json
{
  "format": 1,
  "algorithm": "ed25519",
  "key_id": "<the first 16 hex characters of the SHA-256 of the public key>",
  "public_key": "ed25519:<64 hex characters>",
  "digest": "<the package's digest>",
  "signature": "<128 hex characters>"
}
```

The signature is over the text `memhouse-template-signature-v1`, a line break and the digest.

```bash
memhouse template keygen --out ~/keys/templates.key   # the private key goes to the file (mode 0600); only the public key is printed
memhouse template sign ./helpdesk --key ~/keys/templates.key
memhouse template verify ./helpdesk                    # against [templates] trusted_keys
```

A server trusts the public keys in its configuration, and nothing else:

```toml
[templates]
trusted_keys = ["ed25519:<64 hex characters>"]
```

At install (and at `verify` and `publish`) a package is one of:

| The package is | Install |
|---|---|
| built in | installed: it is trusted because the binary is ([how a release is verified](security/supply-chain.md)) |
| signed by a key in `trusted_keys` | installed; the install records the key's id |
| signed correctly by a key that is not in `trusted_keys` | refused, unless the operator passes `--allow-unsigned` |
| not signed | refused, unless the operator passes `--allow-unsigned` |
| carrying a signature that does not verify (a file changed after signing, a signature made by another key than it names, a damaged signature file) | **always refused**, with or without the flag |

`--allow-unsigned` is the operator's word for one command. The install is recorded with signer
`unsigned`, and its audit event carries `allow_unsigned: true` and, for a package signed by a
key the server does not know, that key's id. A refusal writes nothing but an audit event
(`template.refuse`, with the reason).

About the private key:

- it is read only from the file named to `memhouse template sign --key`, never from the
  configuration, an environment variable or the database, and there is no option that takes
  its value;
- `keygen` never overwrites a file, and `sign` refuses a key file that other users can read
  (on Unix);
- a MemHouse server never needs it: servers hold public keys only. Keep it where your other
  signing keys are ([secrets.md](security/secrets.md#inventory)); to rotate it, generate a new
  key, add its public key to `trusted_keys`, sign new versions with it, then remove the old
  public key. Removing a key does not uninstall what it signed: an install that was made
  stays, and is in the audit log with the key's id.

A key in `trusted_keys` that cannot be read is an error when the configuration is loaded, not
a key silently left out. The setting is in [configuration.md](configuration.md#templates-template-packages).

## The registry

The registry is a directory on the machine that installs: `<registry_dir>/<name>/<version>/`
holds one package. It is `templates` under the MemHouse home unless `[templates] registry_dir`
(or `MEMHOUSE_TEMPLATES_DIR`) names another directory.

```bash
memhouse template publish ./helpdesk        # verifies, then copies it into the registry
memhouse template list --available          # built-in and registry packages; needs no database
memhouse template show helpdesk@1.2.0
```

- `publish` verifies the package as an install does: an unsigned or untrusted one needs
  `--allow-unsigned` (and will need it again to install), one whose signature does not verify
  is refused.
- A version in the registry is never replaced by other content: publishing another digest
  under a version that is there is refused, and the change has to be a new version. The same
  content again changes nothing.
- A package is written beside its place and moved into it, so a reader never sees half of one.
- The registry is trusted for nothing: every install verifies the package it reads from it.
  A directory that does not read, or holds another package than its name says, is listed with
  the reason and cannot be installed.
- Of a built-in package and a registry package with the same name and version, the built-in
  one is taken. A higher version in the registry is what `install` and `upgrade` take by
  default, so a registry can carry a newer `support` than the binary.

It is a local directory in this release. To share one between machines, copy or mount the
directory; the signatures are what make that safe, not the transport.

## Install, upgrade, rollback

Each is one command, runs on Postgres and on the Lite profile alike, and names who ran it
(`--by`, default `cli:$USER`) in the install, the policy history and the audit log.

```bash
memhouse template install helpdesk            # the highest version, built in or in the registry
memhouse template install helpdesk@1.2.0
memhouse template install ./helpdesk          # a directory (written as a path)
memhouse template install sales --replace     # in place of another template
memhouse template upgrade helpdesk            # or: --to 1.3.0, or --from ./helpdesk
memhouse template rollback helpdesk
memhouse template list                        # the tenant's installs, newest first
```

`--tenant <name>` chooses the tenant (default: the configured one).

**Install** does, in this order:

1. verifies the package ([above](#signing-and-trust)) and its `requires_memhouse`;
2. compiles its policy under the tenant's governance. A package can only make governance
   stricter: a policy that would loosen it is refused by the compiler with every problem
   listed, as any [policy spec](policy.md) is (PR-1). Up to here nothing is written;
3. proposes the policy as the tenant's next policy version and approves it, both under the
   operator's name. It is the tenant-wide policy, the org [layer](policy.md#layers-tenant-team-agent):
   a package has no team or agent layer, and those a tenant has stay as they are, merged over
   the package's policy. If the package's policy would override a setting of such a layer, the
   approval is refused as any such approval is without `--accept-conflicts`, which an install
   does not have: change the layer first. The version is named `template.<name>-<version>` and its note carries the
   package's digest. The [regression gate](evaluation.md#the-regression-gate) runs against the
   suites the tenant has, and a policy that degrades them is refused: the install stops, and
   the version stays in the policy history as `proposed`, as after any refused approval;
4. registers the package's suites as `<template>.<suite>`, and removes the suites of the
   install it replaces that the package no longer has;
5. writes the install row and the audit event `template.install`, in one transaction.

A tenant has **one template at a time**. Installing another one is refused unless `--replace`
is given; the replaced install is then superseded, and a rollback brings it back.

**Upgrade** is an install of a strictly higher version of the template the tenant has. The
version it had is marked `superseded`. A lower or equal version is refused: going back is what
`rollback` is for.

**Rollback** takes back the active install and makes the one it replaced active again, with
that install's suites and guidance, and the policy that ran when the rolled-back install's
policy was activated. An install that replaced nothing leaves the tenant with no template.
Rolling back twice goes back two steps. The rolled-back install is kept, marked `rolled_back`.

- A rollback needs no package and no registry: an install row holds the suites, the settings
  and the guidance it brought, and its policy is a version of the tenant's policy history.
- The policy is changed only while the template's own policy is the active one. If an
  operator has activated another policy since (`memhouse policy approve` or `rollback`), the
  rollback leaves it and says so (`policy: kept`).
- The policy it goes back to must still compile under today's governance. If it does not,
  the rollback stops before anything is changed.

**If a command stops half-way** (the process is killed, the database goes away), the row was
not written, so no template counts as installed or rolled back. Run the same command again:
an install recognises its policy as already active by its hash and does not propose it twice,
registering a suite again replaces it with itself, and the row and its audit event are then
written. Until then the tenant may run the package's policy without the install row; `memhouse
policy status` shows it, with the template's name in the version's name.

Two commands at once for one tenant: one of them finds the row changed and is refused with a
conflict, having written no row. Its policy step may already have run, which leaves the same
state as a command that stopped half-way: look at `memhouse template list` and `memhouse policy
status`, then run the command again or roll the policy back.

## What an install changes, and what it does not

| | Installed template | `--template` on `up` / `init` |
|---|---|---|
| applies to | one tenant | the whole configuration file |
| guidance over MCP `initialize` | the installed package's, for that tenant's callers | the configured template's, when the tenant has none installed |
| ranking, retention, redaction and the other policy settings | what the package's `policy.yaml` sets, as a policy version | `recency_weight` and `redact` written into the file |
| evaluation suites | registered for the tenant | none |
| history, rollback, audit | yes | no |

The settings in the manifest (`subject_hint`, `tags`, `title`) shape the guidance text.
Stated exactly, an install does **not** change:

- **the default subject.** A call that names no subject gets `[memory] default_subject` from
  the configuration, whatever template is installed; the guidance states that same subject.
  The manifest's `default_subject` is used only by `--template`.
- **recency and redaction, unless the package's policy sets them.** The manifest's
  `recency_weight` and `redact` are what `--template` writes into the configuration. For a
  tenant they take effect through `policy.yaml` (`ranking.recency_weight`,
  `redaction.categories`), which is how the built-in `support`, `sales` and `success`
  packages set their recency weight of 0.05. The built-in packages set no redaction
  categories: the configuration's apply.
- **the tenant's policy, when the package has no `policy.yaml`** (the built-in `personal` and
  `coding`). If such a package replaces a template that brought a policy, that policy stays
  active until it is rolled back with `memhouse policy rollback`.
- **suites the tenant registered itself**: a template's suites carry its name as a prefix.

The built-in packages in this release are the templates as they were (version 1.0.0): same
guidance, same settings, no suites.

## Over HTTP

Preview routes of API 1.15 ([api.md](api.md#templates)). The server installs from its built-in
packages and its own registry directory; a package is not uploaded.

| Method | Path | Needs |
|---|---|---|
| GET | `/v1/templates` | `policy:read` |
| POST | `/v1/templates/{name}/install` | `policy:propose` and `policy:approve` |
| POST | `/v1/templates/{name}/upgrade` | `policy:propose` and `policy:approve` |
| POST | `/v1/templates/{name}/rollback` | `policy:approve` |

The caller's principal is recorded as who ran the command.

## Audit events

| Action | When | Detail |
|---|---|---|
| `template.install`, `template.upgrade` | with the install row, in one transaction | template, version, digest, signer, `allow_unsigned`, `untrusted_key`, the install's id, what happened to the policy and its version, suites registered and removed, the install it replaced |
| `template.rollback` | with the row changes, in one transaction | template, version, digest, the install that is active again, what happened to the policy, suites |
| `template.refuse` | a command was refused before anything was written | template, version, digest, `reason` (`signature`, `unsigned`, `untrusted_key`, `requires_memhouse`, `policy_does_not_compile`) |

The policy and suite steps write their own events under the same operator (`policy.propose`,
`policy.gate`, `policy.approve`, `policy.rollback`, `eval.suite_put`, `eval.suite_delete`).

## Limits

- The registry is a local directory. There is no remote registry and no upload over HTTP.
- One template per tenant at a time; a tenant's policy is one layer (layers by org, team and
  agent are later work of the same roadmap goal).
- An install row is not memory: it is not in a Memory Format export. It moves with `memhouse
  migrate` and is removed when its tenant is erased ([schema.md](schema.md#template-install)).
- A key is trusted or not: there is no expiry, no revocation list and no threshold of several
  signers. A signature says who signed a package, not that the package is good: read a
  package's `policy.yaml` and `guidance.md` (`memhouse template show`) before trusting it,
  since the guidance is text your agents are told to follow.
- Checks: `template_signature`, `template_install_versioned` and `template_tenant_bound` in the
  [governance suite](governance.md#proving-it-the-governance-suite).
