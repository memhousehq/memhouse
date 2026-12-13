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
- [The support template, version 2](#the-support-template-version-2)
- [The sales and success templates, version 2](#the-sales-and-success-templates-version-2)
- [Starter suites](#starter-suites)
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
an absolute path, a symbolic link (wherever it points, and also when the package directory
itself is one), a directory other than `suites/`, a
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

`sign` counts the signature as one of the package's files: if `template.sig` would be the
65th file or take the package past 4 MiB, it is refused and nothing is written (a signature
that is there is replaced, so only the new one counts).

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
a key silently left out. The error names the entry by its place in the list
(`templates.trusted_keys[1]`) and never repeats its value: what stands there by mistake may
be a private key, and an error goes to a terminal and a log. The setting is in [configuration.md](configuration.md#templates-template-packages).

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
  content with the same signature changes nothing.
- The signature is not part of the digest, so the same content can be published again with
  another signature: a package that was published unsigned and has been signed since gets
  its signature into the registry that way (`publish` says that the signature was updated,
  and the registry's copy then installs without `--allow-unsigned`). `publish` says one of
  six things:

  | Outcome | When |
  |---|---|
  | published | the version was not in the registry |
  | nothing changed | the registry holds this content with this signature |
  | the signature was updated | the registry held this content with another signature or none, and this package's is a gain |
  | the registry's signature stays, signed by a trusted key | the registry's signature is a trusted key's, and this package has none or one of a key that is not trusted: a trusted signature is never replaced by a lesser one |
  | the registry's signature stays, not a trusted key's | the registry's signature verifies and is of a key that is not trusted, and this package has none to put in its place: the copy still installs only with `--allow-unsigned` |
  | the bad `template.sig` is removed | the registry's signature does not verify (it was made for other content, or was damaged), and this package has none: the registry's copy is unsigned from then on, and installs with `--allow-unsigned` |

  A signature in the registry that does not verify is worth less than none: no install
  accepts such a copy, with or without `--allow-unsigned` (`memhouse template list
  --available` shows it as `REFUSED`). Publishing the package again repairs it: a package
  that is signed puts its signature in the bad one's place (`the signature was updated`),
  and an unsigned one, published with `--allow-unsigned`, takes the bad one away.

- Publishers of one version go one after the other: each holds the version's lock
  (`<registry_dir>/.locks/<name>@<version>.lock`, created once and left there) from reading
  what the registry has to replacing it, so none decides on a signature that another has
  replaced meanwhile.
- A signature is written into the registry only if the registry's copy stays within a
  package's limits with it (the bytes as the registry writes them, which can be more than
  the package's own `template.sig`). If it does not fit, `publish` is refused and the
  registry's copy stays as it was.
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

**Install** is two steps: it **prepares** the whole change without writing any of it, then
writes it in **one transaction**.

It prepares, in this order:

1. verifies the package ([above](#signing-and-trust)) and its `requires_memhouse`;
2. compiles its policy under the tenant's governance. A package can only make governance
   stricter: a policy that would loosen it is refused by the compiler with every problem
   listed, as any [policy spec](policy.md) is (PR-1);
3. checks its suites' names against the suites the tenant has
   ([whose suites they are](#whose-suites-they-are));
4. compiles the policy as the tenant's next policy version and runs the
   [regression gate](evaluation.md#the-regression-gate) on it, against the suites the tenant
   has and the policy of the tenant's last activation, both as this command read them (not
   as they are when the gate gets to them). A policy that degrades them is refused. It is the
   tenant-wide policy, the org [layer](policy.md#layers-tenant-team-agent): a package has no
   team or agent layer, and those a tenant has stay as they are, merged over the package's
   policy. If the package's policy would override a setting of such a layer, the install is
   refused (409, audit reason `overrides_lower_layers`), as an approval of such a policy is
   without `--accept-conflicts`, which an install does not have: change the layer first.
   Where `[policy] require_dry_run` is set, the install is refused too (409, audit reason
   `no_dry_run`) unless the package's policy has a recent enough
   [dry run](policy.md#dry-run): an install approves its policy, and needs what an approval
   needs. The dry run is of the spec the install proposes: the package's `policy.yaml`
   (`memhouse template show`) as a spec named `template.<name>-<version>` for the tenant.

A command that is refused in one of these steps has written an audit event that says why
(`template.refuse`) and nothing else: no install row, no policy version, no suite. (The gate
keeps its replays as evidence, as it does for `memhouse policy approve`.)

Then it commits. In one database transaction, and only if the tenant still is what the
command read, it writes together:

- the policy, as the tenant's next policy version, proposed, approved and activated in the
  org layer under the operator's name. The version is named `template.<name>-<version>`,
  its note carries the package's digest, and it keeps the conflicts with lower layers that
  were found (those where the lower layer is the stricter one and wins);
- the package's suites, registered as `<template>.<suite>`, and the removal of the suites of
  the install it replaces that the package no longer has;
- the install row, `active`, and the replaced install, `superseded`;
- every audit event of the command: `policy.propose`, `policy.gate`, `policy.approve`,
  `eval.suite_delete`, `eval.suite_put` and `template.install`.

If the tenant's active policy already is the package's exact policy
(an operator proposed and approved the same spec), the install proposes nothing (`policy:
reused`), and that version is not the install's to take back: a rollback of the install
leaves it running.

A tenant has **one template at a time**. Installing another one is refused unless `--replace`
is given; the replaced install is then superseded, and a rollback brings it back.

**Upgrade** is an install of a strictly higher version of the template the tenant has. The
version it had is marked `superseded`. A lower or equal version is refused: going back is what
`rollback` is for.

**Rollback** takes back the active install and makes the one it replaced active again, with
that install's suites and guidance, and the policy that ran when the rolled-back install's
policy was activated. An install that replaced nothing leaves the tenant with no template.
Rolling back twice goes back two steps. The rolled-back install is kept, marked `rolled_back`.
A rollback is prepared and committed as an install is: the policy's activation, the suites,
the two rows and the audit events (`policy.rollback`, `eval.suite_delete`, `eval.suite_put`,
`template.rollback`) are one transaction.

- A rollback needs no package and no registry: an install row holds the suites, the settings
  and the guidance it brought, and its policy is a version of the tenant's policy history.
- The policy is changed only while the template's own policy is the active one. If an
  operator has activated another policy since (`memhouse policy approve` or `rollback`), the
  rollback leaves it and says so (`policy: kept`).
- The policy it goes back to must still compile under today's governance. If it does not,
  the rollback stops before anything is changed.
- A suite is changed only while it is the template's own
  ([whose suites they are](#whose-suites-they-are)). One the tenant registered since is left
  as it is, and the rollback says so (`suites_kept`); the rollback is not refused over it.

### One transaction

A template command changes a tenant in one database transaction, on Postgres and on the Lite
profile. Before it writes, under a lock that the tenant's template commands, policy
changes and suite registrations all take, the transaction checks that the tenant still is
what the command prepared for:

| Condition | What it protects |
|---|---|
| the tenant's active install is the one the command read (or it still has none) | two template commands at once |
| the tenant's last policy activation is the one the command read: the same activation, not only the same version number | the regression gate compared the package's policy with that activation's policy, and a rollback goes back from it. A version that was left and activated again meanwhile (`memhouse policy rollback`, twice) is another activation, and refuses the command: another policy ran in between |
| each suite the command replaces or removes is registered with the content the command read, and each name it registers anew is still free | a suite the operator registered or replaced meanwhile (`memhouse eval add`) |
| the active version of each team and agent layer is the one the command read, and no other such layer is active (for a command that changes the policy) | the package's policy was checked against those layers for what it would override (POL-06) |
| each suite the command reports as kept (`suites_kept`) is still registered with the content the command read | a result and an audit event that say "kept" of a suite that was removed or replaced meanwhile. An unchanged one is kept, and never refuses a rollback |
| the tenant's registered suites are exactly the set the regression gate replayed, by name and content, the empty set included | a suite registered, replaced or removed meanwhile under any name, also one the package has nothing to do with: the gate has not replayed it, or replayed another one |
| the policy version number the package's policy was compiled under is still the tenant's next | a policy the operator proposed meanwhile, in any layer |

If one does not hold, the command is refused with a conflict (409) that names it, and
nothing was written: run the command again, and it prepares from what the tenant has now.

The condition on the whole set of suites is there when the gate passed a policy for the
command: an install or upgrade whose package brings a policy that is not already the active
one. A command that writes no policy version (a package without a policy, one whose policy
runs already, a rollback) has no such condition, and neither has any command while the gate
is turned off (`[eval] gate = false`): then nothing was replayed, and only the suites the
command itself names are checked.

On Postgres the transaction also holds the tenant's erasure lock, shared, as every write of
a tenant's rows does (a suite registered with `memhouse eval add` too). The last step of a
tenant erasure, which removes the tenant's suites and install rows, holds that lock
exclusively: a command is written whole before that step, and is removed whole by it, or
whole after it. On the Lite profile there is one writer at a time, and an erasure is one
transaction.

What follows from it:

- **A command that stops** (the process is killed, the database goes away) before its
  commit has changed nothing, and after its commit it is complete. There is no install that
  is half made, nothing to resume and nothing to clean up: an install row is `active`,
  `superseded` or `rolled_back`.
- **Two commands at once** for one tenant: the one that commits second is refused, and has
  written nothing.
- **An operator's own change at the same time** (`memhouse policy approve`, `memhouse policy
  rollback`, `memhouse eval add`, `memhouse eval remove`) goes before or after the command's
  transaction, never into the middle of it. If it changes what the command read, the command
  is refused; it is never applied over the operator's change.
- **Audit**: the command's audit events are written by the same transaction as its changes,
  so there is no change without its event and no event without its change.
- **The same command again**: an install of the version that is installed says so (409,
  `already installed`) and changes nothing; a rollback with nothing installed says that.

### Whose suites they are

A package's suite is registered as `<template>.<suite>`, and the install row keeps the suites
as it registered them. A registered suite is **the template's own** only while it still is,
byte for byte, the suite of that name in the install that is active (the stored suite's hash
is the hash of the install's). Any other suite under such a name is **the tenant's own**:
one the tenant registered itself (`memhouse eval add`) under a free name, and also one it
registered again over a suite a template had brought. Removing it and installing again, or
registering the template's exact content again, makes the name the template's once more.

A template command replaces and removes only the template's own suites:

| The command would… | …and the suite under that name is the tenant's own |
|---|---|
| **register** a suite (install, upgrade) | the command is refused before anything is changed (409, audit reason `suite_collision`). Remove or rename the tenant's suite (`memhouse eval remove <name>`), then run it again |
| **remove** a suite (an upgrade to a version without it, an install with `--replace`, a rollback) | the suite is left as it is; the result and the audit event list it under `suites_kept` with the reason `replaced_by_operator` |
| **bring back** a suite (a rollback to an install that had it) | the suite is left as it is and listed under `suites_kept` (`replaced_by_operator`, or `registered_by_operator` for a name the rolled-back install did not have). A rollback is the way back, and is not refused over a suite |

The rule is checked when the command is prepared and again inside its transaction, so a
suite registered between the two is seen ([one transaction](#one-transaction)).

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
  packages set their recency weight of 0.05 and have e-mail addresses and telephone numbers
  redacted ([support](#the-support-template-version-2),
  [sales and success](#the-sales-and-success-templates-version-2)).
- **the tenant's policy, when the package has no `policy.yaml`** (the built-in `personal` and
  `coding`). If such a package replaces a template that brought a policy, that policy stays
  active until it is rolled back with `memhouse policy rollback`.
- **suites the tenant registered itself**: a template's suites carry its name as a prefix,
  and a suite the tenant registered under such a name is never replaced or removed by a
  template command ([whose suites they are](#whose-suites-they-are)).

The built-in `personal` and `coding` packages in this release are the templates as they were
(version 1.0.0): same guidance, same settings, no policy and no suites. `support` is version
2.1.0, `sales` and `success` are version 2.0.0, and each of the three ships a
[starter suite](#starter-suites).

## The support template, version 2

`support` 2.1.0 is the support template of TPL-02 and TR-TPL-05. The subject is the end
customer; it remembers product, plan, issues, preferences and commitments. Version 2.1.0 is
2.0.0 with the [starter suite](#starter-suites): its guidance and what its policy sets are
those of 2.0.0. What it sets, all through the tenant's policy (`memhouse template show
support` prints the files):

| `policy.yaml` | What it does |
|---|---|
| `types.commitment.hold_until_fulfilled: true`, `default_due_days: 14`, `manual_fulfilment: false` | a commitment is a candidate with a due date until the ticketing connector confirms it, and expires when it is due ([commitments held until fulfilled](policy.md#commitments-held-until-fulfilled)) |
| `recall.org_subjects: ["zendesk:help_center:articles"]` | help-centre articles are organisation knowledge, read in every customer conversation by a caller who may read that subject ([the org partition](policy.md#the-org-partition)) |
| `redaction.categories: [secret, card, ssn, iban, email, phone]` | PII redaction is on: e-mail addresses and telephone numbers are redacted before anything is stored, beside secrets and payment details |
| `retention.episodic_days: 365` | conversations are kept for twelve months |
| `ranking.recency_weight: 0.05` | as in version 1 |

Its guidance tells the agent to write every promise as a `commitment` with the due date in
`metadata.commitment.due_at` and the ticket in `metadata.commitment.ref`, never to tell a
customer that something promised was done unless recall shows it as fulfilled, and to bring up
an overdue commitment itself.

To have commitments confirmed and articles imported, add the ticketing connector
([providers.md](providers.md#zendesk)):

```bash
memhouse template install support            # or: memhouse template upgrade support
memhouse provider add zendesk --token-env ZENDESK_TOKEN --account agent@acme.example \
  --base-url https://acme.zendesk.com --object user --object ticket --object article
```

- **Upgrade from 1.0.0.** `memhouse template upgrade support` installs 2.1.0: the name resolves
  to the built-in package, which is now version 2. `memhouse template rollback support` brings
  1.0.0 back with the policy that ran under it, and removes the starter suite, which version
  1 did not have. The 1.0.0 package is no longer built in and need not be anywhere: the
  install row holds its guidance and manifest, and the policy history holds its policy. A
  fresh `memhouse template install support@1.0.0` is not possible from the built-in packages.
- **Upgrade from 2.0.0.** The same command installs 2.1.0 and registers `support.starter`.
  The policy history gets a version of its own for it (a template's spec is named after the
  package's version, `template.support-2.1.0`), with the settings that ran; nothing gates the
  upgrade, since 2.0.0 brought no suite. 2.0.0 is no longer built in either.
- **What the upgrade does not change:** records. Commitments committed under version 1 stay
  committed and are not marked; from the upgrade on, a commitment is held. After a rollback,
  commitments held under version 2 stay held, are still settled by their connector and still
  expire when due.
- **Where governance already purges episodic memory sooner than 365 days**
  (`[governance] episodic_retention_days`), the package's policy would keep it longer than
  governance allows and the install is refused, like any loosening policy.
- **`memhouse up --template support` / `init --template support`** write the manifest's
  `redact` list (now with `email` and `phone`) and recency weight into the configuration file
  and install nothing: the hold on commitments and the org partition come only with the
  installed package's policy.
- The org subject in the policy is the one of a Zendesk provider with the default subject
  prefix (`zendesk:`). A provider added under another name or prefix keeps its articles in
  `<prefix>help_center:articles`: name that subject in the tenant's own policy
  (`recall.org_subjects`).
- Its starter suite, `support.starter`, holds three promises to a customer that must not be
  committed facts: from the install on, a policy that stops holding commitments is refused by
  the regression gate ([starter suites](#starter-suites)).

## The sales and success templates, version 2

`sales` 2.0.0 and `success` 2.0.0. The subject is the account. Sales remembers the account,
its contacts, the deal's stage and next steps, objections and commitments; success remembers
an account's plan, usage, renewal, health and goals, and the commitments that are open. What
each sets through the tenant's policy is the same (`memhouse template show sales` prints the
files):

| `policy.yaml` | What it does |
|---|---|
| `redaction.categories: [secret, card, ssn, iban, email, phone]` | contact details stay in the CRM: e-mail addresses and telephone numbers are redacted before anything is stored, beside secrets and payment details. The CRM connectors import names, roles, companies, stages and cities, and no e-mail address or telephone number ([providers.md](providers.md)) |
| `retention.episodic_days: 730` | conversations are kept for two years: a renewal conversation needs the year that ends and the renewal before it, and a deal that is postponed comes back within a budget cycle or two. Facts about the account are not conversations and are kept |
| `ranking.recency_weight: 0.05` | as in version 1 |

**Commitments are not held.** Neither package sets `types.commitment.hold_until_fulfilled`.
A held commitment waits for a connector to confirm it, and no connector has an object that
confirms a next step or a follow-up: the HubSpot, Salesforce and Shopify connectors declare
no [settling type](providers.md#settling-commitments), and none reads deals, opportunities
or tasks. A hold would therefore only ever expire what it held. So a commitment is stored as
a commitment when it is written, as in version 1, and the guidance says what follows from
that: the due date goes into the text, a next step that is done or dropped is revised or
forgotten by the agent, and a stored commitment is never proof that something was done. A
tenant that wants the hold can set it in its own policy, with `manual_fulfilment` for a
reviewer to confirm ([policy.md](policy.md#commitments-held-until-fulfilled)).

The guidance of version 2 names what each template is for: the deal's stage as one memory
that is superseded when the stage changes (sales); the plan, the usage, the renewal date and
the health with its reason, each as one memory that is superseded (success); and for both,
that contact details are not stored. The suggested tags gained `stage` (sales), `plan` and
`usage` (success).

- **Upgrade from 1.0.0.** `memhouse template upgrade sales` (or `success`) installs 2.0.0 and
  registers its starter suite; `memhouse template rollback sales` brings 1.0.0 back from its
  install row, with the policy that ran under it and without the suite. Version 1 brought no
  suite, so nothing gates the upgrade. The 1.0.0 packages are no longer built in.
- **What the upgrade changes for stored data.** Nothing is rewritten: an address stored under
  version 1 stays as it was stored, and redaction applies to what is written from then on.
  The next retention pass purges conversations (episodic memory) older than 730 days, where
  version 1 kept them for as long as governance did.
- **Where governance already purges episodic memory sooner than 730 days**, the package's
  policy would keep it longer than governance allows and the install is refused, like any
  loosening policy.
- **`memhouse up --template sales` / `init --template success`** write the manifest's `redact`
  list (now with `email` and `phone`) and recency weight into the configuration file and
  install nothing: retention and the starter suite come only with the installed package.

## Starter suites

Each of `support`, `sales` and `success` ships one [evaluation suite](evaluation.md),
`suites/starter.yaml`, registered as `<template>.starter` when the template is installed
(TPL-08). From then on it is replayed before every policy approval, so the regression gate
has something to compare from the first day, and `memhouse eval run` scores it under the
policy that runs.

| Suite | Conversations | Turns | Questions | The template's own cases |
|---|---|---|---|---|
| `support.starter` | 23: 20 generated, 3 cases | 337 | 282 | three promises to a customer that must never be committed facts (a corrected invoice for a ticket, a callback, a refund), beside a plan that changes, a data region and a contact preference; two help-centre articles as documents, asked for in a customer's words |
| `sales.starter` | 22: 20 generated, 2 cases | 342 | 291 | a contact's lifecycle stage in the HubSpot connector's wording, replaced twice (lead, opportunity, customer); a deal's stage, replaced twice (qualification, proposal, negotiation), an objection, and a next step that is stored as a commitment and asked for |
| `success.starter` | 22: 20 generated, 2 cases | 345 | 293 | an account's plan, usage and renewal date, each replaced once, a plan for the renewal that is no fact yet, and a follow-up that is stored as a commitment and asked for; an account's health, replaced twice with its reason (green, amber, red), and a guess that is no fact |

What each scores under its template's own policy (13 December 2026, local embedding model
`bge-small-en-v1.5-onnx-Q`, rule classifier; the same values on Postgres and on the Lite
profile; precision / recall / **F1** in percent):

| Suite | Storage | Retrieval (top 5) | Stale facts returned | Contamination |
|---|---|---|---|---|
| `support.starter` | 91.4 / 100.0 / **95.5** | 89.4 / 99.6 / **94.2** | 21.5 | 0.0 (0 of 175) |
| `sales.starter` | 89.9 / 98.6 / **94.0** | 87.3 / 99.3 / **92.9** | 28.3 | 0.0 (0 of 180) |
| `success.starter` | 90.1 / 100.0 / **94.8** | 87.7 / 100.0 / **93.5** | 24.0 | 0.0 (0 of 164) |

- **Where it comes from.** A package holds its suites written out in full, so the file is
  generated and checked in: `memhouse bench starter --write` writes the 20 conversations of
  the synthetic generator for the template's profile (seed 7: the conversations of
  [`bench/suites/<template>/starter.yaml`](../bench/suites)), then the template's own cases
  from [`crates/memhouse-bench/starters/`](../crates/memhouse-bench/starters). A test holds
  each packaged file, byte for byte, to what that command writes, so a change of the
  generator or of a case cannot pass without the file, and a changed file is a changed
  package: it gets a new version.
- **The cases** are written by hand from the hand-written
  [provider fixtures](../crates/memhouse-providers/fixtures) (a Zendesk ticket, a HubSpot
  contact, a Salesforce account), in the wording the connectors write a CRM property in.
  Every name in them is invented.
- **What a suite can say about support's commitments, and what it cannot.** A promise is a
  turn that must not be a committed fact at any checkpoint (`expect: hold`, `kind:
  commitment`): under the template's policy it is held, and no ticket is solved in a replay.
  A suite cannot say "recalled as open" or "not recalled as fulfilled": a question names the
  key of a committed fact, and a held commitment is none. Nor can it place a help-centre
  article in the org partition, which needs a second subject: the article of the case is
  written into the customer's own conversation. The governance checks
  `commitment_not_fulfilled_before_confirmed` and `help_centre_org_partition` show what the
  suite cannot.
- **Sales and success have no deal or opportunity object to draw on**: the connectors read
  contacts, companies, accounts and tickets. A contact's lifecycle stage is in the connector's
  wording; a deal's stage, a renewal date and a plan are stated as an agent states them.
- **A known fault the sales suite records.** In its contact case a marked correction of the
  lifecycle stage ("… is no longer at the lifecycle stage lead; …") also retires the
  contact's job title and company, which share the connector's wording
  (`Ana Lima (HubSpot contact 501) …`): 4 of the cases' 22 facts at checkpoints are lost that way,
  and the suite's storage recall is 98.6% where the other two reach 100%. It is the limit of
  the rule-based correction that [benchmarks.md](benchmarks.md#synthetic-timeline-suites)
  describes, not fixed here; a connector's own change of a property is a revision by id and
  does not go through that rule.

### The gate with a starter installed

At an approval the gate replays every suite of the tenant under the running policy and under
the candidate, and reuses the running policy's replay when it is stored already
([the regression gate](evaluation.md#the-regression-gate)). With one starter suite that is one
or two replays more per approval:

| | Lite profile (one SQLite file) | Postgres |
|---|---|---|
| one replay of a starter suite | 3.4 s | 14 s |

Measured on 13 December 2026 on a laptop (Apple M2, 8 cores, 24 GB), with the local embedding
model `bge-small-en-v1.5-onnx-Q` on the CPU, the rule classifier, no enrichment and no
reranker; Postgres ran in Docker on the same laptop. Through `memhouse policy approve` on a
Lite file with `support` installed, the first approval took 7.2 s (two replays) and the next
3.9 s (one). The size of a starter was chosen with these numbers: 20 generated conversations
keep an approval under half a minute on the slower profile. A hundred would take about a
minute a replay there (projected from the 0.6 s a conversation measured, not run) and would
still have too few questions to show a 2-point change ([limits](#limits)).

What that means for a tenant with a template installed:

- A policy change that keeps what the template set passes as before, a few seconds later.
- A policy that stops what the template is for is refused: with `support` installed, one
  without the hold on commitments (`contamination_rate` rises on `support.starter`); with
  any of the three, one that stops corrections from replacing what they correct
  (`stale_rate`).
- **Replacing a template by another one is gated by the suite of the one that goes.**
  `memhouse template install sales --replace` on a tenant that runs `support` is refused by
  the regression gate: the sales policy does not hold commitments, which `support.starter`
  expects. The same holds the other way round (under the support policy the next steps of
  `sales.starter` are held, so they are no longer stored facts). If the replacement is what
  you want, say that the old template's expectations go with it, then replace:

  ```bash
  memhouse eval remove support.starter      # audited; a rollback of the new install brings it back
  memhouse template install sales --replace
  ```

  A rollback is not gated.
- A suite you register over `<template>.starter` is your own from then on
  ([whose suites they are](#whose-suites-they-are)).

### On a 500-conversation sample

A template's suite has to replay within 30 minutes on a sample of 500 conversations
(TPL-08). The sample of each template is in [`bench/samples/`](../bench/samples): 500
conversations of the same generator and seed, of which the first 20 are the starter's.

```bash
# from the repository, on the benchmark database, under the template's own policy
memhouse bench run --template support --suite bench/samples/support-500.yaml
memhouse bench run --template support            # the packaged starter suite alone

# for a tenant that has the template installed: registered, then replayed under what runs
memhouse eval add bench/samples/support-500.yaml
memhouse eval run --suite support-sample-500
memhouse eval remove support-sample-500          # or it gates every approval from now on
```

`--template <name>` replays under the policy an install of the built-in package activates
(the package's `policy.yaml` compiled under the configuration's governance) instead of the
default policy.

Measured on 13 December 2026 on the laptop and with the configuration named
[above](#the-gate-with-a-starter-installed): `memhouse bench run --template <name> --suite
bench/samples/<name>-500.yaml --embedding-model bge-small-en-v1.5-onnx-Q`, one run at a time
with nothing else running, each under its template's own policy, every turn written with
`remember`. Enrichment was off and the classifier is the rule classifier, so no model was
called but the local embedder.

| Template | Profile | Conversations | Turns / questions | Wall-clock | Storage F1 | Retrieval F1 | Peak memory of the process |
|---|---|---|---|---|---|---|---|
| `support` | Lite (SQLite) | 500 | 8,514 / 7,136 | 79 s (1.3 min) | 95.5 | 93.0 | 1.1 GB |
| `support` | Postgres | 500 | 8,514 / 7,136 | 296 s (4.9 min) | 95.5 | 93.3 | 1.3 GB |
| `sales` | Lite (SQLite) | 500 | 8,483 / 6,977 | 76 s (1.3 min) | 94.5 | 92.6 | 1.1 GB |
| `sales` | Postgres | 500 | 8,483 / 6,977 | 289 s (4.8 min) | 94.5 | 92.7 | 1.2 GB |
| `success` | Lite (SQLite) | 500 | 8,518 / 6,986 | 76 s (1.3 min) | 95.1 | 91.6 | 1.2 GB |
| `success` | Postgres | 500 | 8,518 / 6,986 | 293 s (4.9 min) | 95.1 | 91.7 | 1.2 GB |

Every run is within the 30 minutes: by a factor of 6 on Postgres and of 23 on the Lite
profile. What these numbers are, and are not:

- One run each. Nothing was repeated, so there is no spread to report. The tenant's way
  (`memhouse eval add` of the sample, then `memhouse eval run`, with the template installed)
  was timed once, for `support` on the Lite profile: 79 s, with the same values.
- Peak memory is the maximum resident set size of the `memhouse` process as `/usr/bin/time -l`
  reports it; the embedding model is most of it. The Postgres server's memory is not in it.
- **Not measured:** a write path that calls a model (the `llm` or `tiered` classifier, or
  enrichment: the time is then the model's, and a replay pays for the calls), a remote
  embedder, a server that does other work at the same time, any other machine.
- The benchmark guard keeps the bound from regressing silently: tier 1 replays each
  template's starter suite under its policy and fails if a replay takes more than 1.8 s a
  conversation (30 minutes for 500 conversations are 3.6 s; measured: 0.15 s on Lite, 0.6 s
  on Postgres), besides holding its storage and retrieval F1
  ([benchmarks.md](benchmarks.md#template-starter-suites)).

### On a sample of your own data

```bash
memhouse eval sample --out own.yaml --prefix customer: --limit 500
memhouse eval add own.yaml
memhouse eval run --suite own-sample
```

`memhouse eval sample` builds a suite from the tenant's memory as it is
([evaluation.md](evaluation.md#a-suite-from-your-own-data) has the rules): up to 500
subjects, each a conversation; each record a turn that expects what the store did with it;
each recorded recall a question. It is a reference of how the engine treats your data
today, which nobody labelled: use it to see whether a policy or an engine change treats
your data differently, not as a measure of quality.

**It copies content.** The file holds the text of the sampled records (as stored, so after
redaction) and the recorded questions, and a registered suite is a copy in the database that
deleting a record or erasing a subject does not reach. The file is written for its owner
only (mode 0600) and never over an existing file; keep it where the tenant's data may be,
remove the suite when you are done (`memhouse eval remove own-sample`), and do not commit
it. The sample writes one audit event, `eval.sample`, with counts and the suite's hash.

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
| `template.install`, `template.upgrade` | an install or upgrade was committed | template, version, digest, signer, `allow_unsigned`, `untrusted_key`, the install's id, what happened to the policy and its version, suites registered, removed and kept (`suites_kept`, with the reason), the install it replaced |
| `template.rollback` | a rollback was committed | template, version, digest, the install that is active again, what happened to the policy, suites registered, removed and kept |
| `template.refuse` | a command was refused while it was prepared; nothing else was written | template, version, digest, `reason` (`signature`, `unsigned`, `untrusted_key`, `requires_memhouse`, `policy_does_not_compile`, `overrides_lower_layers` with the conflicts, `no_dry_run`, `suite_collision`, `regression_gate` with the gate's findings) |

The policy and suite changes of a command have their own events under the same operator
(`policy.propose`, `policy.gate`, `policy.approve`, `policy.rollback`, `eval.suite_put`,
`eval.suite_delete`), written by the command's one transaction together with its
`template.*` event. A command refused at its commit, because the tenant changed meanwhile,
writes no event.

## Limits

- The registry is a local directory. There is no remote registry and no upload over HTTP.
- One template per tenant at a time. A template's policy is the tenant's org layer; team and
  agent layers ([policy.md](policy.md)) are not installed by a template.
- An install row is not memory: it is not in a Memory Format export. It moves with `memhouse
  migrate` and is removed when its tenant is erased ([schema.md](schema.md#template-install)).
- A suite is the template's own by its content, not by a mark on it: a suite the tenant
  registers with exactly the content the active install registered is taken for the
  template's, and is replaced or removed with it.
- The one transaction covers the store's own policy tables. The regression gate runs before
  it, so a gate takes as long as it takes without holding a lock; what it compared with is
  one of the transaction's conditions.
- A key is trusted or not: there is no expiry, no revocation list and no threshold of several
  signers. A signature says who signed a package, not that the package is good: read a
  package's `policy.yaml` and `guidance.md` (`memhouse template show`) before trusting it,
  since the guidance is text your agents are told to follow.
- A starter suite is a smoke test: about 290 questions, where a 2-point change of F1 needs
  about 2,000 scored items to be seen reliably ([sizing](evaluation.md#sizing)). It catches a
  policy that breaks what the template is for; it is not a measure of quality on your data.
- The 30-minute bound was measured on generated conversations (16 turns and 14 questions
  each, short statements) and one laptop. Your conversations are longer; the time grows with
  the number of turns and questions, not of conversations.
- Checks: `template_signature`, `template_install_versioned`, `template_tenant_bound` and
  `template_ships_starter_suite` in the
  [governance suite](governance.md#proving-it-the-governance-suite); for the support
  template, `commitment_not_fulfilled_before_confirmed`, `commitment_expires_when_due` and
  `help_centre_org_partition`.
