<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Context providers

A context provider keeps memory in step with a system outside MemHouse: a CRM, a help desk, a
shop. It pulls what changed there and writes it as memory: a contact's lifecycle stage as a
fact, a ticket's messages as what was said. When the value changes outside, the new fact
supersedes the old one. When the object is deleted outside, its memory is erased here.

Four providers ship: **HubSpot** and **Zendesk**, and thinner ones for **Salesforce** and
**Shopify** ([what each covers](#the-providers)). Requirements TPL-07 and TR-TPL-06.

For one-off imports of a Mem0 export, a Zep export or a chat log, see
[importers.md](importers.md).

## Contents

- [Quick start](#quick-start)
- [How a sync works](#how-a-sync-works)
- [The provider's principal](#the-providers-principal)
- [Credentials](#credentials)
- [Commands](#commands)
- [Scheduling, rate limits and failures](#scheduling-rate-limits-and-failures)
- [Changes: supersede, not overwrite](#changes-supersede-not-overwrite)
- [Deletions](#deletions)
- [Settling commitments](#settling-commitments)
- [The external-id map](#the-external-id-map)
- [The providers](#the-providers)
- [In the console and the API](#in-the-console-and-the-api)
- [Writing a provider](#writing-a-provider)
- [Trying it without an account](#trying-it-without-an-account)
- [What is checked](#what-is-checked)
- [Limits](#limits)

## Quick start

```bash
# The credential stays in the environment. MemHouse is given the variable's NAME.
export HUBSPOT_TOKEN=...          # a private-app access token; set it where `memhouse serve` runs too

memhouse provider add hubspot --token-env HUBSPOT_TOKEN
memhouse provider sync hubspot    # the first sync, by hand
memhouse provider status hubspot
```

From then on `memhouse serve` syncs it every 15 minutes (`[providers] interval_secs`, or
`--interval 5m` for this provider). A contact with the id 501 is the subject
`hubspot:contact:501`:

```bash
memhouse recall "lifecycle stage" --subject hubspot:contact:501
```

Zendesk, Salesforce and Shopify need the account's own URL:

```bash
memhouse provider add zendesk    --token-env ZENDESK_TOKEN --base-url https://acme.zendesk.com --account ops@acme.example
memhouse provider add salesforce --token-env SF_TOKEN      --base-url https://acme.my.salesforce.com
memhouse provider add shopify    --token-env SHOPIFY_TOKEN --base-url https://acme.myshopify.com
```

## How a sync works

```mermaid
flowchart LR
    ext[(outside system)] -- "pull(cursor)" --> p[provider]
    p -- "changes: upsert, delete" --> s[sync engine]
    s -- "remember / revise / forget<br/>as agent:provider-NAME" --> c[Caller]
    c --> auth[authorizer] --> gate[write gate<br/>redaction, injection screen, policy] --> store[(store)]
    s <--> map[(external-id map)]
    c --> audit[(audit log)]
```

1. The **provider** only reads. It asks the outside system for what changed after its cursor
   and hands the sync engine a page of changes: an object as it is now (its facts), or a
   deletion. It never touches the store.
2. The **sync engine** compares each fact with the [external-id map](#the-external-id-map):
   new, changed, unchanged or gone. For what must be written it calls the same
   `remember`, `revise` and `forget` an agent calls, as the
   [provider's own principal](#the-providers-principal).
3. Every one of those calls is authorized, passes the
   [write gate](governance.md#redaction) (a card number in a CRM field is redacted, an
   instruction to the agent in a ticket is quarantined), follows the tenant's policy and is
   audited under the principal's name. A provider has no way around any of it.
4. The cursor is saved after every page. A sync that is interrupted continues from the last
   saved page, and a page that is applied twice changes nothing: each row of the id map is
   written right after the record it stands for, and a record carries the hash of the fact
   it was written from, so a write whose map row was lost is found again, not made again.
5. A sync holds its provider's lease. Before each record it writes, revises or deletes, it
   reads the provider's row and its principal again: the provider must still exist, the
   lease still be its own and the principal still be enabled, and the write is made as the
   principal that is stored at that moment (subjects an administrator narrowed meanwhile
   apply at once). A lease with less than half its five minutes left is renewed first, and a
   renewal that is refused stops the sync. The store refuses a write to the id map once the
   lease is not held. What this leaves is the one write that is under way at that instant:
   a record's write is the pipeline's own transaction and is not undone. A provider that is
   removed keeps what it wrote in any case (`remove` deletes its row and its id map, not
   its records).

A property of an object (a stage, a status, a name) becomes a `semantic` record that is also a
[structured record](api.md#exact-structured-recall) `<kind>_<object>` with the object's id and the
property's name, so the gate tells "ticket 41 has the status open" from the same sentence about
ticket 42 by those attributes and not by its wording. Something that was said (a ticket's
description, a comment) becomes an `episodic` record at the time it was said.

Every record a provider writes has the source `provider:<name>` and, in its metadata,
`provider: {name, kind, object, id, facet, hash}`: which fact of which outside object it is,
and `hash`, the hash of that fact as it was written (identifiers and a hash, not content).

## The provider's principal

`memhouse provider add` creates the principal `agent:provider-<name>`:

- an **agent** that may use only the subjects under the provider's prefix (`hubspot:*`);
- with the grant to **commit** its writes (`can_commit`, [GOV-08](governance.md#access-control)):
  what a system of record says is a fact, not a proposal. The gate still applies: a write it
  holds or quarantines is not committed;
- no API key is made for it. The sync engine acts as it in-process.

It is an ordinary principal: it is listed in the console, an administrator can narrow its
subjects, kinds or labels, and disabling it stops the provider at its next sync, before
anything is pulled (`memhouse principal disable agent:provider-hubspot`).

`add` stores the provider first and touches the principal only once the store has accepted
it: an `add` that is refused (another kind or subject prefix than the provider has) changes
nothing of the principal, and a disabled principal is enabled only by the `add` that creates
the provider (removing a provider disables its principal; adding it anew enables it again).
Changing the settings of a provider that exists never enables its principal. A new provider
becomes due for the scheduler when its principal is ready; a sync started by hand in the
instant between ends `disabled` and writes nothing. When the due time could not be written
(a sync of the provider held its lease at that moment), `add` answers with an error that says
to run the same command again, which then makes the provider due; a due time that exists is
left as it is. A principal's id is unique across tenants: when another tenant has a provider
of the same name, `add` is refused before anything is stored (choose another `--name`).

One thing sets the sync engine's identity apart from an agent's key. To erase the subject of an
object that was deleted outside it carries `memory:erase`, which no agent key can carry. The
authorizer still confines it to the provider's own subjects, and `--keep-deleted` leaves the
permission out altogether.

## Credentials

A provider's settings hold the **name of an environment variable**, never a credential:

- `--token-env HUBSPOT_TOKEN` is stored. The variable's value is read when a sync starts, kept
  in memory for that sync, sent to the provider's base URL only, and never written to the
  database, the audit log, the sync status, a log line or the console.
- A value that is not a variable name (capital letters, digits and `_`) is refused, without
  being repeated: it is most likely the credential itself, pasted in the wrong place. There is
  no option that takes a credential.
- A variable that is not set ends the sync with `the environment variable HUBSPOT_TOKEN is not
  set`.
- Whatever the outside system sends back in an error is cut to 200 characters, and the
  credential (also its Base64 form, and for HTTP Basic the Base64 of `user:credential` that is
  sent) is replaced by `[secret]` before the text is kept.
- A variable that holds fewer than 4 characters ends the sync with an error: so short a value
  could not be cut from an error without garbling it, and is no credential of these systems.
- A provider follows no redirect, and follows a "next page" URL only on its own base URL's
  host.
- The base URL is `https://`. Plain `http://` is accepted only for this machine itself
  (`localhost`, a name under `.localhost`, a loopback address such as `127.0.0.1`), which is
  where a mock account listens: anywhere else the credential would cross a network
  unencrypted. The rule is applied when a provider is added and again each time its connector
  is built, so a row that holds another URL sends nothing. The URL is judged as the HTTP
  client reads it, not as it is written: one that the client would read differently (a
  backslash, a tab, a dot segment, a default port, an address in another notation) is
  refused, and requests are built from the URL as the client parsed it.

To rotate a credential, change the variable where `memhouse serve` runs and restart it. Nothing
in MemHouse changes. See [security/secrets.md](security/secrets.md).

## Commands

| Command | What it does |
|---|---|
| `memhouse provider kinds` | the kinds this build knows, with their object types |
| `memhouse provider add <kind> --token-env <VAR> [--name N] [--base-url U] [--account A] [--subject-prefix P] [--object O]… [--interval 15m] [--keep-deleted] [--label L]…` | add a provider, or change the settings of one (its cursor, schedule and id map are kept, also while a sync of it is under way) |
| `memhouse provider list [--json]` | every provider with its last sync |
| `memhouse provider status <name> [--ids N] [--json]` | settings, cursor, last sync, totals, and N rows of the id map |
| `memhouse provider sync <name> [--full] [--reconcile] [--allow-deletions] [--max-pages N] [--json]` | sync now, until nothing is waiting, and answer with the provider's row as it is stored afterwards. `--full` starts from the beginning again; the id map is kept, so nothing is written twice. `--max-pages N` stops after N pages (at least 1; 0 is refused before anything is read), and the run then ends `partial`. With `--json` standard output is one JSON document, `{"provider": …, "counts": …}`, and nothing else: whether more is waiting is `provider.state.status` (`partial`) |
| `memhouse provider disable <name>` / `enable <name>` | turn scheduled syncs off or on (`sync` by hand still works) |
| `memhouse provider remove <name> [--purge] [--yes]` | remove the provider and its id map and disable its principal. The memories it wrote stay unless `--purge` (a `forget` by the source label `provider:<name>`). See [Removing a provider](#removing-a-provider) |

Options of `add`:

| Option | Default | Notes |
|---|---|---|
| `--token-env` | required | the name of the variable that holds the credential |
| `--name` | the kind | lower-case letters, digits and `-`. Two HubSpot accounts are two providers with two names |
| `--base-url` | the kind's public URL, where it has one (HubSpot) | `https://`, a host and an optional path; no credentials, query or fragment. `http://` only for `localhost` and loopback addresses ([Credentials](#credentials)) |
| `--account` | none | Zendesk: the e-mail address an API token belongs to. Without it the credential is sent as an OAuth bearer token |
| `--subject-prefix` | `<name>:` | subjects are `<prefix><object>:<id>`. It cannot be changed while the provider's id map exists |
| `--object` | every type of the kind | repeatable: `--object contact --object ticket`. An object that lives in another's subject keeps that owner: with tickets alone, the owner's type is not pulled, but its deletions are still learned ([the providers](#the-providers)). Changing the selection keeps the cursor; the provider starts its round again from its per-type marks |
| `--interval` | `[providers] interval_secs` (15 minutes) | at least 10 seconds |
| `--keep-deleted` | off | do not erase here what is deleted outside |
| `--label` | none | a [sensitivity label](governance.md#access-control) on every record it writes; repeatable |

Deployment-wide settings are in [`[providers]`](configuration.md#providers).

### Removing a provider

`memhouse provider remove <name>` deletes the provider's row and its id map and disables its
principal; it does not wait for a sync of the provider that is under way, and is the way to
stop one: that sync ends before its next record. The memories stay.

`memhouse provider remove <name> --purge` also deletes what the provider wrote, stored or
still in the intake queue, by its source label (records under a legal hold stay until the
hold is released, and the command says how many). Two things differ from the plain removal:

- **It is refused while a sync of the provider is under way**, and then removes and deletes
  nothing. It takes the provider's lease before it removes the row, as a sync does, so no
  sync is between its check and its write at that moment, and none can start: a record a sync
  had begun to write could otherwise be stored after the deletion and be left behind,
  uncounted. Run it again when the sync has ended; a sync that crashed holds the lease for up
  to five minutes. To stop a long sync first, run `remove` without `--purge`, then the same
  command with `--purge`.
- **It can be run again.** When the provider is already gone (an earlier run removed it and
  the deletion then failed, or it was removed without `--purge`), `remove <name> --purge`
  still deletes what is stored under `provider:<name>`. It answers `provider <name> not
  found` only when nothing with that source is stored either.

What stays open is in [Limits](#limits): a purge that follows a plain removal made during a
sync does not wait for that sync's last write.

## Scheduling, rate limits and failures

`memhouse serve` runs scheduled syncs as a job of the same runner as the write pipeline
(`[providers] workers`, one by default). A worker takes the provider that is due first, under a
lease of five minutes that every saved page renews, so two servers on one database never sync
the same provider at once, and a sync started by hand is refused while one is under way.

One scheduled run pulls at most `max_pages_per_run` pages and then yields; the provider is due
again at once, after the others.

| A sync ends | What happened | Next sync |
|---|---|---|
| `ok` | nothing more is waiting | after the interval |
| `partial` | the page limit of one run was reached | at once |
| `rate_limited` | the system answered HTTP 429 | after its `Retry-After`, and at least the back-off |
| `error` | no answer, a server error, an answer that cannot be read, the variable not set | after the back-off: a quarter of the interval, doubling with each failure in a row, up to `max_backoff_secs` |
| `unauthorized` | the credential was refused (401, 403) | after `max_backoff_secs`: it does not get better by itself |
| `disabled` | the provider's principal is disabled or gone | after `max_backoff_secs` |
| `blocked` | a [comparison of ids](#deletions) would have deleted too much | after `max_backoff_secs`, or `memhouse provider sync <name> --allow-deletions` |

The cursor only moves past a page once the page is applied and saved. A failure in the middle
of a page leaves the cursor before it.

A sync whose outcome cannot be saved **fails**: when the last write of its state is refused or
does not reach the database (the provider was removed meanwhile, another sync took the lease
over after it ran out, the store is down), `memhouse provider sync` ends with an error that
says how the run ended, and the scheduler logs it. The stored state and lease are then the
ones from before; a lease that was not released runs out by itself after five minutes.

Every run that did or failed anything writes one `provider.sync` audit event with its status
and counts, besides the events of the records it wrote. The metric
`memhouse_provider_syncs_total{kind,status}` counts runs.

## Changes: supersede, not overwrite

When a fact reads differently than last time, the engine revises the record the id map points
to. The new record supersedes the old one, which stays in the history with the end of its
validity and can be read with `as_of` ([governance.md](governance.md#corrections-and-history)).
Recall returns the new one.

- A fact that reads the same is not written again (the map keeps a hash of it).
- If someone corrected the record here in the meantime (the console's edit), the engine
  revises the current version of that chain.
- If the gate does not commit the new version (quarantined, or held for a reviewer), the old
  fact stays current and the map row shows `pending`.
- A property that is cleared outside takes its fact with it: the record is deleted.
- An object that is given to **another owner** (a ticket associated with another contact)
  moves: its facts are written in the new owner's subject and forgotten in the old one, also
  when none of them reads differently. Erasing the new owner then takes them, and erasing the
  old one does not. A fact is forgotten in the old subject only once its copy in the new one
  is committed: while the gate holds that copy (quarantined, or waiting for a reviewer) the
  old record stays the current fact, and the move is finished when the copy is committed and
  the object comes by again. A fact whose record was forgotten here before the move, or
  while its copy still waited, is not written into the new subject: its map row becomes
  `erased`, and a waiting copy is deleted. While a move lasts the id map has a second row for
  the fact, with the facet `<facet>~moving`, the new subject and the copy's record (`pending`,
  then `active`, and a `deleted` tombstone when the move is done): by it a move that was
  interrupted after the old record was forgotten is finished instead of being taken for an
  erasure, and an object that is deleted outside takes a waiting copy with it.

## Deletions

An object deleted in the outside system is deleted here, unless the provider was added with
`--keep-deleted`. An object that is imported only because everyone may read it (a help-centre
article) and that the API reports as unpublished or restricted is deleted here **also with
`--keep-deleted`**: that is a change of who may read it, not a clean-up. Only such an object
that is deleted outright is then kept.

- An object that has **a subject of its own** (a contact, a company, a user, an account, a
  customer) has that subject **erased**: everything held about it, whoever wrote it. It is the
  same `forget` by subject an administrator calls, so it is a
  [deletion request](governance.md#deletion-and-the-right-to-erasure) with canaries, a
  completion certificate and ledger rows, by the provider's principal.
- An object that lives **in another's subject** (a ticket, a case) has its own records
  deleted, one by one: the current version of each fact and every version it superseded, so
  what a fact said before does not stay in the history. The subject stays.
- What a **[legal hold](governance.md#legal-hold)** keeps is not deleted. The sync reports
  `held`, the map rows show `held`, the deletion request waits, and the deletion is carried out
  when the hold is released. The rows of the object and of its facts become `deleted` at
  the end of the next sync that finds nothing of the subject left (for an object in
  another's subject, a ticket, the row stays `held`).
- A **tombstone** stays in the id map: the object's key with the status `deleted`, without a
  record id or a hash. A replayed page, a full resync or a restored cursor cannot bring the
  object back, and neither can a later change to something that lived in its subject.
- A record that was deleted **here** (a `forget`, retention) while its object still exists
  outside is not written again either: its map row becomes `erased` the next time the object
  comes by.

HubSpot, Zendesk (users and tickets) and Salesforce report deletions. Shopify does not, and
neither does Zendesk's export of help-centre articles, so the engine **compares**:
it lists every customer (or article) id that exists and deletes the mapped ones that are gone
(`reconcile_interval_secs`, hourly by default). An incomplete listing must not erase a shop, so
a comparison that would delete more than `max_delete_fraction` of the mapped customers (20%;
at least one is always allowed) deletes nothing, ends the sync `blocked`, and writes a
`provider.reconcile_refused` audit event. If the deletions are real, run
`memhouse provider sync <name> --allow-deletions`. That run compares the ids again whether or
not a comparison is due: a blocked comparison is not counted as done.

## Settling commitments

Where the tenant's policy [holds commitments until they are fulfilled](policy.md#commitments-held-until-fulfilled)
(the [support template](templates.md#the-support-template-version-2) does), a commitment
stays a candidate until the outside object it names is done. A connector says when that is
(TR-TPL-05):

- A provider **declares** which of its object types settle commitments (`settles` in its
  descriptor; `memhouse provider kinds` shows it). Of the shipped connectors only Zendesk
  declares one: `ticket`. HubSpot, Salesforce and Shopify declare none in this release.
- With each pulled object of such a type the connector reports whether the object is, right
  now, in a state that settles: `fulfilled` (a Zendesk ticket with the status `solved` or
  `closed`), or nothing (any other status). It reports the state the outside system returned,
  never one it concluded from comments or tags; the provider kit checks that
  ([no fabricated settlements](#what-is-checked)). A settlement that comes with a type that
  does not declare it is left out and counted as `skipped`.
- A **deleted** object of a settling type cancels: what was promised about it will not be
  done through it. Zendesk has no state for "closed without a solution" (a ticket is closed
  only after it was solved), so nothing else cancels.

After the object's facts are written, the sync settles the open commitments **linked** to it:

| Link | How |
|---|---|
| by reference | the commitment's `metadata.commitment.ref` is `{ provider: <this provider's name>, object, id }`, set by whoever wrote the commitment, in whatever subject it is kept |
| by subject | the object's type has a subject of its own, and the commitment was written in that subject without a `ref`. No shipped connector has such a settling type: a Zendesk ticket lives in its requester's subject, and a commitment there without a `ref` is linked to no ticket, since a requester can have several |

| Reported | The commitment becomes | Counted as |
|---|---|---|
| `fulfilled` | `committed`, with `fulfilled_at` (the object's last change, never later than now) and `fulfilled_by: { provider, object, id }`; event `commitment.fulfil` | `settled` |
| `fulfilled`, for a commitment that still waits for a [reviewer](policy.md#commitments-held-until-fulfilled) | unchanged, with `confirmed_at` and `confirmed_by`: the reviewer's approval then fulfils it; event `commitment.confirm`. Taken back (`commitment.unconfirm`) when the object is opened again first | not counted |
| the object deleted | `expired`, `expired_reason: "object_deleted"`, `cancelled_by`; event `commitment.expire` | `settled` |
| nothing, for an object that fulfilled a commitment earlier (a solved ticket opened again) | unchanged, still fulfilled, with `reopened_at`; event `commitment.reopen`. Only commitments kept in the object's own (its owner's) subject are noted | `settled` |

- The change is **the provider's own**, like its writes: made as its principal as it is
  stored at that moment, so the authorizer decides it. A commitment in a subject the
  principal may not use is left as it is, the refusal is audited (`access.denied`) and
  counted as `denied`. So it is for a principal whose writes are only proposals: a
  settlement takes effect at once.
- It is written in **store transactions of at most 200 commitments**: the status, the metadata
  and the audit event of each of them together, or none. The page the event came in counts as
  done only after the last one, so an event cut off between two is applied again and settles
  the rest. Each record is read again inside it: one that was
  settled, expired or rejected since the sync looked is not changed, and one that was
  accepted, reworded or relabelled in between is read and authorized again, and settled as it
  is then. The transaction also
  looks at the provider's lease: a sync that lost its provider or its lease settles nothing.
- The provider's principal is read again before each of those transactions: disabled or
  narrowed while a long list is being settled, it changes nothing after the one under way.
- A reviewer's new wording is settled only once it is in use
  (`metadata.commitment.adopted_at`): when it has taken the place of the record under review,
  or a reviewer accepted it by itself. Until then the record under review is the promise, and
  the one that is settled. A wording whose review was refused or cut off is not settled because
  that record is rejected.
- A commitment that was accepted and is **still in the intake queue** is stored first, and then
  settled; one the principal may not settle is not waited for. When that takes longer than
  `intake.wait_timeout_ms`, the sync ends with an error and applies its page again at the
  next try. Usually nothing of the event is settled then. If records changed while a long list
  was being settled, so that the sync read the list again, what it had settled stays settled.
- A ticket whose requester was erased is not written again, but it still settles what was
  promised about it in other subjects, unless a newer state of it was applied before.
- It is **idempotent**: the same state pulled again finds nothing open that names the object.
- A commitment that already **expired** is not revived by a later confirmation, and one
  **promised after the object's last change** (compared in whole seconds) is not fulfilled by
  it, also when a page is applied late or twice: it is settled when the object next changes. A
  deletion ends every open commitment about the object.
- Only commitments promised **since the provider was added** are settled: a provider's name can
  be given to another account after it was removed. For the same reason a provider with a
  settling type is not pointed at another account (`base_url`) in place: that is refused with
  `409` until it is removed. Its credential can be changed at any time.
- When a promise was made is the creation of its record; a reviewer's
  [rewording](policy.md#commitments-held-until-fulfilled) keeps the time of the first wording
  (`metadata.commitment.promised_at`, the server's own).
- The engine's settle operation (`Caller::commitments_linked`, `Caller::commitments_settle`)
  is not Zendesk's: any provider that declares a settling type, with any kind of object,
  uses it.

A commitment that nothing confirms by its due date expires in the
[retention pass](policy.md#commitments-held-until-fulfilled), not in a sync.

## The external-id map

One row per fact of an outside object (`mh_external_id`, [schema.md](schema.md#provider-and-external-id-map)):
the object's type and id, the fact's name (`facet`), the subject, the record that holds it now,
a hash of the fact, a status and two times. Identifiers and a hash only, never content.

| Status | Meaning |
|---|---|
| `active` | its record is the committed, current fact |
| `pending` | written, but the gate did not commit it (quarantined, or waiting for a reviewer) |
| `deleted` | the object or the fact was deleted outside, and its record here with it |
| `held` | deleted outside, but a legal hold keeps the record here until it is released |
| `erased` | the record was deleted here while the object still exists outside; it is not written again |

A row whose facet ends in `~moving` is the copy of a fact that is being moved to another
subject ([Changes](#changes-supersede-not-overwrite)); it stays as a `deleted` tombstone
afterwards, so a map can hold one more `deleted` row for each fact that ever moved.

`memhouse provider status <name> --ids 20` prints rows; the console shows the whole map.
Removing a provider removes its map and disables its principal. Adding it again enables the
principal and takes the provider's own records back by their content and provenance, so
nothing is written twice; the tombstones, however, are gone with the map.

## The providers

`memhouse provider kinds` prints this list from the build.

### HubSpot

CRM API v3, with a private-app access token as a bearer token. Default base URL
`https://api.hubapi.com`.

| Object | Subject | Facts | Deletions |
|---|---|---|---|
| `contact` | its own | name, job title, company, lifecycle stage, lead status, city and country | reported: the recycle bin (`GET /crm/v3/objects/contacts?archived=true`) |
| `company` | its own | name, website, industry, lifecycle stage, number of employees, city and country | reported, the same way |
| `ticket` | the contact it is associated with (`POST /crm/v4/associations/tickets/contacts/batch/read`; the one with the lowest id of several), else its own | the opening message (episodic), pipeline stage, priority | reported, the same way |

Changes come from `POST /crm/v3/objects/<type>/search`, filtered and sorted by the
last-modified property.

- **The 10,000-result window.** The search API serves at most 10,000 results per query;
  before that the query starts again from the newest change seen. When more than a window of
  objects carry the same last-modified time (a bulk change), starting again would return the
  same window for ever: that one timestamp is then read by object id (`hs_object_id`), and
  the query by time goes on after it. A saved position is continued with any page size: a
  request is cut to what the window still holds.
- **The search index trails the CRM** by a few moments. The watermark never passes a point
  one minute before what the index may still be filling: it stays a minute behind the newest
  change seen, and a minute behind the newest change of the first page the query read that
  held a change of the last minute. That holds where a query ends, where it would start again at
  the 10,000-result window and where one timestamp is read by id: when more than a window of
  changes is less than a minute old, the query ends for that sync and is asked again in the
  next, and gets past them once they are older than a minute. Each sync therefore reads the
  last minute of changes again; they are left as they are (`unchanged`). The rule compares
  HubSpot's timestamps with this machine's clock: the two have to agree to well within the
  minute.
- **Tickets without contacts** (`--object ticket`): contacts are not pulled, but `contact`
  stays a type of the provider and the contacts' recycle bin is still read, so a ticket is
  written into its contact's subject and a contact deleted in HubSpot still erases it.

Not covered: deals, the timeline (notes,
e-mails, calls), custom objects and custom properties, e-mail addresses and phone numbers
(not made facts), and objects purged from the recycle bin (after 90 days) before a sync saw
them deleted.

### Zendesk

Support API v2, cursor-based incremental exports. An API token with the account's e-mail
address (`--account`, HTTP Basic), or an OAuth access token.

| Object | Subject | Facts | Deletions |
|---|---|---|---|
| `user` (end users only) | its own | name, organization id, time zone, locale, tags, suspended | reported: a user that is no longer active |
| `ticket` | its requester | the description and every public comment (episodic, each at its time), status, priority, type. **Settles commitments**: `solved` and `closed` fulfil, a deleted ticket cancels ([settling commitments](#settling-commitments)) | reported: the status `deleted` |
| `article` (opt-in: `--object article`) | `<prefix>help_center:articles`, the [org partition](policy.md#the-org-partition): no customer's | the article's text as `document` memory, in parts of at most 2,000 characters (the first 24,000 of an article), each with the title; the article's labels as tags, with `help-centre` | reported: an article that became a draft or was limited to a user segment; compared: an article that is deleted or archived ([deletions](#deletions)) |

`GET /api/v2/incremental/users/cursor.json`, `GET /api/v2/incremental/tickets/cursor.json`, and
`GET /api/v2/tickets/<id>/comments.json` for each changed ticket (one more request per
ticket). Agents and administrators are staff, not subjects, and are left out. With tickets
alone (`--object ticket`), users are not pulled but the users' export is still read for
deletions, so a ticket lives in its requester's subject and a deleted user still erases it.
Not covered:
organizations as subjects, internal notes (private comments are not imported, and neither is
the description of a ticket that was opened with one, which is that note), attachments,
satisfaction ratings, and threads over 1,000 comments (the first 1,000 are
imported and nothing of the thread is taken for removed).

**Help-centre articles** (TPL-02) are pulled only when the provider is added with
`--object article` (with `--object user --object ticket` to keep those): a provider that
exists, or one added without naming its object types, does not start importing a help centre.

- `GET /api/v2/help_center/incremental/articles?start_time=…` for changes, and
  `GET /api/v2/help_center/articles` (cursor paging) for the ids that exist, since the export
  does not list deleted articles. An article that changes again within the second in which it
  was read is read again: it is known by its text and audience, not only by its id and time. The comparison of ids is subject to
  `[providers] max_delete_fraction` like every other.
- Only a **published article that everyone may read** is imported: `draft` is `false` and
  `user_segment_id` is null. A draft, an article limited to a user segment (signed-in users,
  staff), and an article that does not say it is published, are not imported; one that
  becomes any of these is erased here, every version of it. It is not written again if it is
  published again later (a deletion is not undone by a sync; remove and add the provider, or
  write it by hand).
- The body is HTML and is **read as text**: `script`, `style`, `template`, `noscript`,
  `iframe`, `object`, `svg`, `head` and `title` elements and comments are dropped with their
  content (to the end of the document when one is never closed), every other tag is dropped
  and its text kept, block tags end a line, character references are decoded once after the
  tags are gone (so `&lt;script&gt;` is the text `<script>`, never a tag), control characters
  are dropped. What is stored is text, never markup.
- That text **passes the write gate like every write**, as the provider's principal: it is
  redacted, and an article that reads as an instruction to the agent is quarantined (its map
  row is `pending`) and never recalled until a reviewer approves another wording.
- Articles are **organisation knowledge**: all of them are kept in one subject,
  `<prefix>help_center:articles`, attributed to no customer. A recall for a customer reads
  them when the tenant's policy names that subject as its
  [org partition](policy.md#the-org-partition) and the caller may read it. `help_center` is
  listed as an object type because it owns that subject; it is never pulled or deleted, and
  cannot be asked for with `--object`.
- A provider pulls its object types **in one order, articles after customers and tickets**, and
  a pull that fails ends the sync, which goes on from there the next time: a help centre that
  keeps answering with an error holds up users and tickets too, and the provider's status says
  so. To keep the two apart, add the first provider again without `article` (`--object user
  --object ticket`), so that it stops asking the help centre, then add a second one, under
  another `--name`, with `--object article` alone, and name its
  `<prefix>help_center:articles` in the policy in the place of the first one's. The articles
  the first one imported are not kept up to date any more: forget that subject.
- **Going back to an older version.** A release from before articles existed refuses a
  provider whose selection has `article`, and cannot read a cursor saved in the middle of an
  article pull. Before a downgrade, or while old and new versions run side by side, add the
  provider again without `article` and let the new version finish one sync (status `ok`): the
  cursor is then one the old version reads. Rolling back the policy template changes neither.
  The articles that were imported stay, and from then on nothing withdraws one that is
  unpublished or restricted in Zendesk: forget their subject
  (`<prefix>help_center:articles`) as part of the downgrade, or whenever `article` is taken out
  of a provider. The provider does not import what was forgotten again; to have the articles
  back after an upgrade, remove the provider and add it anew.
- **Built against the public documentation of these two routes and a mock account, not
  against a real help centre.** Not covered: translations (each article is read in the locale
  the API returns it in), comments and attachments of articles, sections and categories, more
  than 100 articles changed in one second (the export cannot be paged past them: the sync
  ends with an error that says so, and nothing is skipped).

### Salesforce (thinner)

REST API `queryAll` (v61.0), one SOQL query per pull ordered by `SystemModstamp, Id`. An
access token as a bearer token, sent to the instance URL.

| Object | Subject | Facts | Deletions |
|---|---|---|---|
| `account` | its own | name, industry, type, number of employees, billing city and country | reported: `IsDeleted` rows of the recycle bin |
| `contact` | its own | name, title, department, account id, mailing city and country | reported |
| `case` | its contact, else its account, else its own | the description (episodic), status, priority | reported |

With cases alone (`--object case`), contacts and accounts are not pulled but their rows are
still read for deletions, so a case lives in its owner's subject and a deleted owner still
erases it. When the reading of a type has caught up, its mark is put one minute back, behind
the newest row seen and behind the time the reading first got a row of the last minute: a row
whose transaction commits after later-stamped rows were read is still handed over, and each
sync reads that last minute again. The margin is defensive, not a guarantee for every long
transaction.

What is thinner: the token is used as given. There is no OAuth flow and no refresh: when the
token expires the sync ends `unauthorized` until the variable holds a new one. Case comments,
e-mails and feed items are not read. Leads, opportunities, custom objects and custom fields
are not covered. A row purged from the recycle bin (after 15 days) before a sync saw it
deleted is not noticed.

### Shopify (thinner)

REST Admin API (`/admin/api/2025-01/customers.json`), an Admin API access token in
`X-Shopify-Access-Token`, sent to the shop's URL.

| Object | Subject | Facts | Deletions |
|---|---|---|---|
| `customer` | its own | name, account state, number and total of orders, tags, e-mail marketing consent, city and country | by [comparison of ids](#deletions) |

What is thinner: customers only (orders, products and conversations are not objects; the
number and total of a customer's orders are facts of the customer). Deletions are found by
comparison, not reported, so they are noticed within `reconcile_interval_secs`, and each
comparison lists every customer id. Webhooks (`customers/delete`, `customers/redact`) are not
received. The REST Admin API is the one Shopify calls legacy; the GraphQL Admin API is not
used. When a listing of changes is through, `updated_at_min` for the next one is put one
minute behind the newest change seen and behind the time the listing first got a change of
the last minute (a defensive margin for a customer the listing returns late), so each sync
reads that last minute again.

## In the console and the API

The console's **Providers** page lists each provider with the principal it writes as, its
subjects, the name of its credential's variable, the status and time of its last sync, when it
is due, the counts of its last run, its cursor, and the size of its id map by status; **Id
map** opens the map page by page. The page changes nothing: providers are added, removed and
synced on the command line.

| Route | Permission | Answer |
|---|---|---|
| `GET /v1/providers` | `ops:read` | the providers with their settings, state and id-map counts |
| `GET /v1/providers/{name}/ids?limit=&cursor=` | `ops:read` | one page of the id map |

`ops:read` does not lift a principal's subject restriction. A principal limited to some
subjects gets only the rows of the id map whose subject it may use (a principal of
`customer:*` gets none of a provider that writes `hubspot:*`), and of a provider whose
subjects it may not all use it gets neither the cursor nor the text of the last error, since
both can hold the id of an object. The counts of the map are of the whole map.

Both are preview routes of API 1.14 ([api.md](api.md#context-providers)).

## Writing a provider

A provider is an implementation of `memhouse_core::provider::ContextProvider`:

```rust
#[async_trait]
pub trait ContextProvider: Send + Sync {
    fn descriptor(&self) -> Descriptor;   // the kind, its object types, how deletions are learned, which types settle commitments
    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError>;
    async fn snapshot(&self, object: &str, cursor: Option<&str>) -> Result<IdPage, ProviderError>;  // only for Deletions::Snapshot
}
```

- `pull(None)` starts from the beginning; `pull(Some(c))` continues after a cursor an earlier
  pull returned. The cursor is the provider's own (the shipped ones use a small JSON object);
  the engine stores it and hands it back.
- Pulling again from the same cursor returns the same changes.
- A page holds at most `limit` changes and says where the next pull continues and whether
  anything more is waiting.
- Errors are `RateLimited` (with the wait), `Unauthorized`, `Unavailable`, `Invalid` or
  `Unsupported`. None of their texts may hold the credential.
- An object type that [settles commitments](#settling-commitments) says so in the descriptor
  (`ObjectType::settles`), and each pulled item of it carries `settles: Some(Settlement)`
  exactly while the outside system has the object in its state for "done", and `None`
  otherwise. Every other type always carries `None`.
- An object type that is imported only while everyone may read it says so
  (`ObjectType::public_only`): a deletion that `pull` reports of it means that it is no longer
  public, and is carried out also with `--keep-deleted`.

All network access goes through `memhouse_core::provider::HttpClient`, a seam with one method.
The shipped implementation is `reqwest`; a test gives recorded answers or a local mock server.
`memhouse_providers::http::Api` adds what every provider needs on top: the authentication
header, JSON, and the mapping of HTTP statuses to the errors above with the credential
scrubbed.

Three things the kit cannot see are the provider's own to get right
([development.md](development.md#add-a-context-provider)): the type of an object's owner
stays in `descriptor()` and its deletions are still handed over when the configuration
leaves that type out; a cursor that counts through the selected object types says which
selection it was made for; and a watermark stays behind the newest change seen where the
API's listing of changes trails the system.

Prove it with the **provider conformance kit**
([conformance.md](conformance.md#the-provider-kit)): implement `ProviderFixture` over an
account of the system your tests control (a mock server, as `memhouse_providers::testing`
does), and call `run_provider_kit`. Then add the kind to `memhouse_providers::build` and
`descriptor`.

## Trying it without an account

`memhouse_providers::testing::MockAccount` is an in-memory account served on a loopback port
in the shape of each of the four APIs. An example binary runs one:

```bash
MOCK_TOKEN=local-demo-token cargo run -p memhouse-providers --example mock_account
# it prints its URL; in another shell:
export HUBSPOT_TOKEN=local-demo-token
memhouse provider add hubspot --token-env HUBSPOT_TOKEN --base-url http://127.0.0.1:<port>
memhouse provider sync hubspot
# type `change` or `delete` in the first shell, then sync again
```

The mock answers as the vendors' public API documentation describes, for the calls the
providers make. It is not a recording of a real account, and it is the only thing any provider
test talks to.

## What is checked

| What | Where |
|---|---|
| a HubSpot change supersedes the old fact; a replay and a full resync write nothing twice | `a_hubspot_change_supersedes_the_old_fact` (`crates/memhouse-providers/tests/sync.rs`), `provider_supersede` (governance suite) |
| a deleted contact erases the subject through the deletion workflow, and nothing of it comes back | `a_deleted_hubspot_contact_erases_the_subject`, `provider_deletion_erasure` |
| a legal hold outlasts a deletion outside | `a_held_subject_survives_a_provider_deletion_until_the_hold_is_released`, `provider_deletion_hold` |
| writes pass the gate as the provider's principal and stay in its subjects | `provider_writes_pass_the_gate_and_stay_in_the_principals_scope`, `provider_principal_gate` |
| a credential is in no row, state, audit event or error | `a_credential_never_reaches_the_state_the_audit_log_or_the_stored_row`, `provider_secret_hygiene`, the kit's two credential checks |
| rate limits, back-off, resumption, leases, scheduling | `a_rate_limit_backs_off_keeps_the_cursor_and_resumes`, `the_job_runs_what_is_due_and_two_syncs_of_one_provider_exclude_each_other` |
| Zendesk tickets as episodic memory of their requester | `zendesk_tickets_become_episodic_memory_of_their_requester` |
| Shopify deletions by comparison, and the refusal of an incomplete listing | `shopify_deletions_are_found_by_comparison_and_an_incomplete_listing_erases_nothing` |
| a provider removed, a principal disabled or a lease lost while a request is on its way writes nothing more; a sync whose outcome cannot be saved fails | `a_provider_removed_while_it_pulls_writes_nothing_and_the_sync_fails`, `a_principal_disabled_while_the_provider_pulls_stops_the_sync_before_it_writes`, `a_sync_that_lost_its_lease_writes_nothing_to_the_map`, `a_principal_disabled_while_the_ids_are_compared_deletes_nothing` |
| an interrupted move is finished and not taken for an erasure; an object deleted while its moved copy waits takes that copy with it | `a_move_whose_last_map_write_was_lost_is_finished_not_taken_for_an_erasure`, `a_ticket_deleted_while_its_moved_copy_waits_takes_that_copy_with_it` |
| a refused `add`, and a change of an existing provider, leave a disabled principal disabled; a full sync keeps the stored cursor until its first page | `an_add_that_is_refused_or_changes_an_existing_provider_leaves_a_disabled_principal_disabled` (`crates/memhouse-providers/src/sync.rs`), `a_full_sync_keeps_the_stored_cursor_until_its_first_page_is_applied` |
| an object given to another owner moves to that owner's subject; a fact forgotten here does not come back with the move; the old copy stays until the new one is committed | `a_ticket_given_to_another_contact_moves_to_that_contacts_subject`, `a_moved_ticket_does_not_bring_back_a_fact_that_was_forgotten_here`, `a_moved_fact_keeps_its_committed_copy_until_the_new_one_is_committed` |
| a principal disabled while a record is written stops the sync before the next record; a write begins with at least half a lease | `a_principal_disabled_while_a_record_is_written_stops_the_sync_before_the_next_record`, `a_write_begins_with_at_least_half_a_lease_and_not_at_all_once_the_lease_is_lost` (`crates/memhouse-providers/src/sync.rs`) |
| the id map, a sync's cursor and the text of its error are shown by the subjects a principal may use | `the_console_reads_providers_their_state_and_their_id_map` (`crates/memhouse-server/tests/providers.rs`), `provider_ids_subject_bound` |
| a purge is refused while a sync holds the lease, and can be run again after a removal | `a_removal_that_waits_for_syncs_is_refused_while_one_holds_the_lease` (`crates/memhouse-providers/src/sync.rs`), `a_purge_waits_for_a_sync_under_way_and_a_plain_removal_does_not`, `a_purge_whose_deletion_failed_can_be_run_again` (`crates/memhouse-cli/src/provider.rs`) |
| held rows follow the release of a hold without the deletion being reported again | `held_rows_follow_the_release_also_when_the_deletion_is_not_reported_again` |
| a base URL is judged as the HTTP client reads it | `a_credential_is_not_sent_over_plain_http_except_to_this_machine` (`crates/memhouse-core/src/provider.rs`) |
| a revision whose map row was lost is not made again | `a_revision_whose_map_row_was_lost_is_not_made_again` |
| a selection without the owner's type keeps the owner and its deletions | `tickets_pulled_without_contacts_still_live_and_die_with_their_contact`, `zendesk_tickets_pulled_without_users_still_live_and_die_with_their_requester`, `salesforce_cases_pulled_without_their_owners_still_live_and_die_with_them` |
| a cursor survives a change of the object types | `a_cursor_survives_a_change_of_the_object_types`, `crates/memhouse-providers/tests/hubspot.rs`, `tests/salesforce.rs` |
| HubSpot's search window with one timestamp, and objects a listing shows late | `crates/memhouse-providers/tests/hubspot.rs`, `tests/salesforce.rs`, `tests/shopify.rs` |
| a credential is not sent over plain HTTP to another machine | `a_credential_is_not_sent_to_a_remote_host_over_plain_http` |
| each of the four providers keeps the provider contract | `crates/memhouse-providers/tests/kit.rs`: 12 checks each, 13 for Zendesk, which declares a settling type |
| no fabricated settlements: no object carries a settlement before anything was settled or for a type that does not declare it; a settling object carries one only while the outside system has it as done, the same on a replayed page, and none once it is reopened | `no_settlement_before_anything_settled` and `a_settlement_is_what_the_outside_system_returned` in the provider kit; `a_settlement_that_the_outside_system_did_not_return_is_caught` (`crates/memhouse-conformance/src/provider.rs`) |
| a commitment stays open through every sync until its ticket is solved; a reopened ticket leaves a note, a deleted one cancels; a commitment outside the provider's subjects is refused and audited; a sync that lost its lease fulfils nothing | `a_commitment_stays_open_until_its_ticket_is_solved`, `a_sync_that_lost_its_lease_fulfils_nothing` (`crates/memhouse-providers/tests/support.rs`), `commitment_not_fulfilled_before_confirmed` (governance suite) |
| help-centre articles: published ones only, in the org subject, superseded on change, erased when unpublished or deleted, read as text, hostile text quarantined, pulled only when asked for | `help_centre_articles_are_organisation_knowledge`, `articles_are_pulled_only_when_asked_for` (`tests/support.rs`), `an_article_body_is_read_as_text`, `only_a_published_article_for_everyone_is_imported` (`crates/memhouse-providers/src/zendesk.rs`), `help_centre_org_partition` |
| the store's provider rows and id map, on both stores | `providers_and_the_external_id_map` in the store kit |
| held commitments are read and changed with their audit event, only while unchanged and only under a held lease, on both stores | `held_commitments_are_read_and_changed_with_their_audit_event` in the store kit |

The governance checks run on Postgres and on the Lite profile
([governance.md](governance.md#proving-it-the-governance-suite)).

## Limits

- **Settling commitments.** Only Zendesk tickets settle. A commitment is linked to a ticket by
  the `ref` its writer gave; one without a `ref` in a requester's subject is confirmed by no
  ticket and expires when due. Looking for the commitments a settling ticket names reads the
  tenant's open commitments (there is no index on the reference). A reopened ticket is noted
  only on commitments kept in its requester's subject. A ticket's `updated_at` stands for the
  time it was solved.
- **Tested against mock accounts only.** No provider has been run against a real HubSpot,
  Zendesk, Salesforce or Shopify account. That includes the Zendesk Help Center routes and
  the statuses of tickets. The mocks follow the public API documentation as it
  was understood when they were written; a real account may answer differently (other field
  names in an edition, limits, API versions that have moved on).
- **A margin, not a guarantee, for late changes.** The one-minute margins above cover a
  change that a listing shows up to a minute late, however long the listing takes. A change
  that is shown later than a minute after it was made (a transaction that stays open
  longer, an index that is further behind), or clocks that disagree by more than the margin,
  can still be missed, until the object changes again or
  `memhouse provider sync <name> --full` is run. Zendesk's exports are read with the
  account's own cursor and have no margin of ours.
- **Many changes within a minute.** While more than 10,000 HubSpot objects of one type were
  changed within the last minute, that type's query ends early in each sync and what lies
  beyond the window is written only once those changes are older than a minute.
- **Paging by offset is not stable under changes.** The margin takes a page of a HubSpot
  search to hold everything that sorts into it. A search is paged by offset: an object that
  changes between two pages moves to the end of the order, and another object can fall
  between the pages however old its own change is, and be passed. The mock account shows
  this; how HubSpot's search behaves under concurrent changes is not established. Such an
  object is handed over when it changes again or by `--full`.
- **A page pulled twice.** Pulling a page again gives the same changes and the same cursor,
  with one exception: at the moment the newest change of a page passes out of the one-minute
  margin, two pulls of that page can give cursors that differ (the changes are the same).
- **One write can outlast a revocation.** Removing a provider, disabling its principal or
  losing its lease stops a sync before its next record; the record being written at that
  instant is still written. Likewise a lease is renewed before a write when less than half
  of it is left, so only a single write that takes longer than the lease itself can be
  overtaken by another sync.
- **A purge and that one write.** `remove --purge` is refused while a sync holds the
  provider's lease, so it does not meet that write. Two cases are left, because a record's
  write does not look at the provider's lease when it is queued or stored. A `--purge` (or a
  `memhouse forget --source provider:<name>`) run after a plain `remove` that was made while
  a sync was under way finds no provider and no lease to wait for: the record that sync was
  writing can be queued after the deletion and stored. And a sync that lost its lease while
  one write of it was stalled for longer than the whole lease is not seen by the purge
  either. In both cases the record carries the source label, and running the same
  `remove <name> --purge` again deletes it.
- **`held` can outlast the hold.** After a legal hold is released, the rows of an object with
  a subject of its own become `deleted` at the end of the next sync that finds nothing left
  in that subject. They stay `held` when the subject holds any record again (one written
  there after the deletion, by anyone), and the held rows of an object that lives in
  another's subject (a ticket, a case) stay `held` for good: no reference to the deletion
  request is kept with them. The counts by status can therefore overstate what is held.
  Removing the provider and adding it again starts a new map.
- **A `held` row makes each sync read the whole map.** For as long as a provider's map has
  any `held` row, the end of each finished sync reads the map page by page to find them (the
  stores page it by key, not by status). That is not only while a hold lasts: the rows of the
  limit above stay `held` after the release, and the reading goes on with them. Without a
  held row nothing is read. The one way to be rid of such rows is to remove the provider and
  add it again (`memhouse provider remove <name>`, then `add`), which starts a new map and
  forgets its tombstones.
- **A principal disabled while its grant is written.** `add` changes the principal's grant
  with the engine's ordinary update of a principal, which reads the principal, changes it and
  writes it back whole, for every caller. A disable that lands between that read and that
  write is written over, and has to be made again. This is not specific to providers. What
  narrows it here: `add` touches the principal only after the store accepted the provider,
  and a sync reads the principal again before each record it writes.
- **A move that is interrupted, and then a second event.** A fact that is being moved to
  another owner's subject is recovered when its sync is interrupted
  ([Changes](#changes-supersede-not-overwrite)). Three cases with a second fault are not:
  - The last write to the map failed after the old record was forgotten, and the fact reads
    differently when the object comes by again. The committed copy is given up as one for
    another state of the fact and forgotten, the old record is found gone, and the fact's row
    becomes `erased`: the fact is in no subject and is not written again, although nobody
    deleted it here. A full sync does not bring it back (the row is a tombstone); removing
    the provider and adding it again does.
  - The gate held the copy back (quarantined, or waiting for a reviewer), the write of its
    map row failed, and the object is deleted outside before it comes by again. The deletion
    forgets the records the map names; the waiting copy stays in the new owner's subject,
    not committed. Neither a full sync nor a comparison of ids finds it (the object is a
    tombstone). It waits in the review queue until a reviewer decides on it, or that
    subject is erased. If the object comes by again before it is deleted, the copy is found
    by the fact's hash and its row is written then.
  - The fact reads differently, or the object changes owner again, while a legal hold keeps
    the copy. The copy's row is closed as `deleted` and no longer names the record. The
    record stays until the hold is released and is deleted then (the deletion was asked for
    when the row was closed); until then the map does not count it as held.
- **Polling.** Providers pull on a schedule. Nothing is received by webhook, so a change is
  seen within the interval, not at once.
- **Fixed properties.** Each provider maps the properties listed above. Custom properties and
  objects are not read, and the mapping is not configurable.
- **No e-mail addresses or phone numbers** are made facts. The subject of a person is the
  outside id (`hubspot:contact:501`), so memory about the same person from two systems is in
  two subjects; they are not linked.
- **The map lags behind an erasure.** When a subject is erased, the rows of other objects
  that lived in it (a deleted contact's tickets) still read `active` until those objects come
  by again; then they become `erased`. Nothing is written for them in between.
- **An object restored outside** (taken back out of the recycle bin) is not written again
  while its tombstone is in the map. Remove the provider and add it again to start a new map.
- **Removing a provider forgets its tombstones.** Added again, it would import an object that
  was deleted outside before, if the outside system still lists it.
- **Near-identical messages.** What was said is plain episodic text, and the write gate does
  not store a near-duplicate twice within a subject: the same sentence on two tickets of one
  requester is stored once, and the second ticket's row points at no record of its own.
- **One page at a time per provider**, and one extra request per Zendesk ticket for its
  comments; a first sync of a large account takes as long as the system's rate limit allows.
- **Sync is not available over the API**: adding, removing and syncing are command-line
  operations by whoever holds the database credentials.
