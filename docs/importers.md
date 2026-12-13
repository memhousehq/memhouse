<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Importers: Mem0, Zep and chat logs

`memhouse import --format` reads a memory export from Mem0 or Zep, or a chat log, and writes it
as MemHouse memory. Every record it cannot map is reported with the reason; nothing is dropped
silently. Requirements PROF-10 and TR-MIG-05.

```bash
memhouse import export.json --format mem0 --dry-run     # map and report, write nothing
memhouse import export.json --format mem0
memhouse import zep.json    --format zep  --report zep-report.json
memhouse import chat.jsonl  --format chatlog --subject customer:42
```

`memhouse import <file>` without `--format` still reads MemHouse's own
[Memory Format](memory-format.md), which is a different operation: that one restores records
as they were (ids, states, timestamps), this one writes new records through the write gate.

To keep memory in step with a system that keeps changing, use a
[context provider](providers.md) instead.

## Contents

- [What an import does](#what-an-import-does)
- [The report](#the-report)
- [Mem0](#mem0)
- [Zep](#zep)
- [Chat logs](#chat-logs)
- [The reference exports](#the-reference-exports)
- [Taking an import back](#taking-an-import-back)
- [Limits](#limits)

## What an import does

1. **Map.** Each record of the file becomes a fact (for `remember`) or part of a conversation
   (for `ingest`). A record that cannot be mapped is listed with its kind, its position, its
   id and the reason.
2. **Write**, unless `--dry-run`. Every item goes through the same call an agent makes, as the
   operator of the configured tenant. So:
   - the [write gate](governance.md#redaction) redacts secrets, card numbers and other personal
     data in imported text, and quarantines text that reads as an instruction to the agent;
   - the tenant's policy applies (a category set to `reject` refuses the record; it is counted
     under `refused`);
   - every record is audited, and one `import.complete` event carries the totals. It is
     written also when the import stops at an error, with the counts up to there and the
     error in `error`; the error message says the same counts;
   - **the tenant is the configured one.** Nothing in a file is read as a tenant, an
     organisation or a project to write into.
3. **Report.** What mapped, what did not and why, and what the write gate did with what mapped.

Records carry the source label `import:<format>` and the source's own id in
`metadata.import.id`. Running the same import again writes nothing new: an identical record is
already stored.

| Option | Notes |
|---|---|
| `--format` | `mem0`, `zep` or `chatlog` (`memhouse`, the default, is the Memory Format) |
| `--subject` | the subject of records that name no owner. A chat log names none unless its messages carry `user_id` |
| `--dry-run` | map and report only. The engine is not started: no database is opened or migrated and no model is loaded, so an export can be looked at before MemHouse is set up |
| `--json` | print the report as JSON |
| `--report <file>` | also write the report as JSON, with every unmapped record. A path that is the imported file itself (also by another spelling or through a link) is refused before anything is read: the report would overwrite the export |

## The report

```text
$ memhouse import zep_export.json --format zep --dry-run
zep import (dry run, nothing written): 616 of 620 records mapped (99.35%)
  not mapped (1): a system message is not something the user or the assistant said
  not mapped (1): a tool message is not something the user or the assistant said
  not mapped (1): an entity without a name and a summary states nothing
  not mapped (1): it names no user_id or group_id, and no --subject was given
    message 53 (id m-tool-1)
    message 204 (id m-sys-1)
    fact 77 (id f-0077)
    node 9 (id n-009)
  note: 15 user profiles were read for their ids only; names and e-mail addresses are not imported
```

Without `--dry-run` one more line says what the write gate did with what mapped: how many
records were committed, held as candidates, quarantined, already present or refused, and how
many conversations were ingested. A further line appears when some were accepted and are still
in the intake queue.

| Field (JSON) | Meaning |
|---|---|
| `total`, `mapped`, `mapped_ratio` | records in the file, how many mapped, and the share |
| `unmapped[]` | `{kind, index, id, reason}` for every record that did not map: `index` is its position among the records of its kind, from 0 |
| `unmapped_by_reason` | the same, counted by reason |
| `fields` | fields of the source that have no place in a record and were not carried over, with how many records had them |
| `notes` | what the importer did that a reader should know (relations written as sentences, user profiles read for their ids only) |
| `written` | `committed`, `candidates` (held by the gate), `quarantined`, `deduplicated`, `refused`, `queued`, `sessions`. A conversation is counted in rounds: a user message and the reply to it are one stored record. The counts are of the records as they are stored when the import ends: a record that was left in the queue and stored later in the same run (the importer runs a subject's queue to its end before its next write to that subject) is counted as what it was stored as. `queued` are those accepted and not yet stored when the import ends (the gate took longer than `intake.wait_timeout_ms`): the workers store them, and they are in none of the other counts. In the `import.complete` event of an import that stopped, `queued` also holds records that were accepted and whose state could not be read when it stopped: they may be stored already, and the error says so. `refused` includes every round of a conversation the policy refuses whole (a tenant that does not take `episodic` memory): the import goes on with the other records, and such a conversation is not counted in `sessions` |
| `tenant`, `source`, `dry_run` | where it was written and under which source label |

"Mapped" counts records of the source; "written" counts records of the store. They differ for
conversations (two messages make one round) and whenever the gate holds or refuses something.

## Mem0

The file is what Mem0's "get all memories" returns, saved as JSON:

- a list of memory objects (output format v1.0), or
- `{"results": [...]}` with an optional `"relations"` list of the graph memory (output format
  v1.1, and what the open-source `Memory.get_all()` returns).

| Mem0 | MemHouse |
|---|---|
| `memory` | the content of a `semantic` record |
| `user_id`, else `agent_id`, else `app_id`, else `run_id` | the subject: `user:<id>`, `agent:<id>`, `app:<id>`, `run:<id>` |
| `categories` | tags |
| `created_at` | `occurred_at` |
| `expiration_date` | `valid_to` |
| `id`, `hash`, `updated_at`, `metadata`, and the ids not used for the subject | `metadata.mem0` |
| a relation `source –relationship→ target` | a `semantic` record "source relationship target.", tagged `relation`, in the relation's `user_id` subject, else the one subject the memories have, else `--subject` |

Not mapped, and reported: a memory without text; a memory that names no owner when no
`--subject` is given; a relation without all three parts, or without a subject to go to.

Not carried over, and counted under `fields`: `immutable` (a MemHouse record is revised by
superseding, whatever the flag says) and `score` (a search result's rank).

Not read: an export made by Mem0's export jobs with a schema of your own. It has whatever
shape that schema gave it.

## Zep

Zep has no export file of its own; its data is read through its API. The file this importer
reads is those API objects saved together as one JSON object, each list optional:

```json
{
  "users":    [{ "user_id": "u1", "first_name": "Uma" }],
  "sessions": [{ "session_id": "s1", "user_id": "u1", "created_at": "…",
                 "messages": [{ "uuid": "m1", "role_type": "user", "content": "…", "created_at": "…" }] }],
  "facts":    [{ "uuid": "f1", "user_id": "u1", "fact": "…", "valid_at": "…", "invalid_at": "…" }],
  "edges":    [{ "uuid": "e1", "user_id": "u1", "name": "LIVES_IN", "fact": "…", "valid_at": "…" }],
  "nodes":    [{ "uuid": "n1", "user_id": "u1", "name": "Porto", "summary": "…" }]
}
```

`threads` and `thread_id` are read as `sessions` and `session_id` (the names of the newer
API). The records of the file are its messages, facts, edges and nodes; users only say which
subjects there are, and are not counted.

| Zep | MemHouse |
|---|---|
| a session's messages with `role_type` `user` or `assistant` | one ingested conversation in `user:<user_id>`: episodic rounds, each message at its `created_at`, session id `zep:<session_id>` |
| a fact or an edge: `fact` | the content of a `semantic` record |
| its `valid_at` (else `created_at`) | `occurred_at` |
| its `invalid_at` (else `expired_at`) | `valid_to`: a fact Zep has invalidated is stored as no longer valid, so recall does not return it as current and `as_of` still finds it |
| an edge's `name` | a tag, in lower case |
| a node with a `summary` | a `semantic` record "name: summary", tagged `entity` |
| `uuid`, `rating`, node names and ids, a node's labels | `metadata.zep` |
| `group_id` (or `graph_id`) instead of `user_id` | the subject `group:<id>` |

Not mapped, and reported: a message of any other role type (`system`, `tool`, `function`,
`norole`), which is not something the user or the assistant said; a message without content; a
node without a name and a summary; anything that names no user or group when no `--subject` is
given.

Not read: `episodes` (they repeat the sessions' messages), and a user's name and e-mail
address.

## Chat logs

Four shapes are recognised from the file itself:

1. **JSON Lines**, one message per line:
   `{"session_id": "a", "role": "user", "content": "…", "timestamp": "…"}`.
   Also read: `conversation_id` or `thread_id`; `speaker` or `author`; `text` or `message`;
   `created_at` or `time`; and `user_id`, which gives the conversation its subject
   (`user:<id>`). Messages of one session id that name different `user_id`s are one
   conversation for each user, each in its own subject (both keep the session id). A line
   without a `user_id`, as the assistant's usually are, goes with the message before it in
   its session.
2. **A JSON list of conversations**:
   `[{"id": "c1", "user_id": "u1", "messages": [{"role": "…", "content": "…", "timestamp": "…"}]}]`,
   or `{"conversations": [...]}`, or a bare list of messages: one conversation, whose
   subject is the `user_id` its messages carry (one conversation for each user if they name
   several).
3. **A ChatGPT data export** (`conversations.json`): the branch of each conversation that ends
   in its `current_node` is read, and a message's text parts are joined.
4. **Plain text**: lines that begin `<speaker>:`. A line without a speaker continues the
   message above it. One file is one conversation.

Each conversation is ingested as one session of episodic rounds (session id
`chatlog:<id>`).

| Speaker | Read as |
|---|---|
| `user`, `human`, `customer` | the user |
| `assistant`, `ai`, `bot`, `chatgpt`, `agent` | the assistant |
| `system`, `tool`, `function`, `developer` | not mapped: not something a person or the assistant said |
| any other name | kept as the speaker's name; the conversation is then stored message by message |

Not mapped, and reported: a message without text; in a ChatGPT export, content that is not
text (an image, a file, code output); in plain text, a line before the first `<speaker>:`; and
every message of a conversation that has no `user_id` when no `--subject` is given. The empty
system message that opens every conversation of a ChatGPT export is the export's own
scaffolding and is not counted as a record; an empty message of any other author is counted
and reported as a message without text.

## The reference exports

PROF-10 asks that at least 99% of the records of a reference export map and that every other
one is reported with a reason. The references are in
[`crates/memhouse-providers/fixtures/`](../crates/memhouse-providers/fixtures/README.md):

| Reference | Records | Mapped | Not mapped |
|---|---|---|---|
| `mem0_export.json`: Mem0 output format v1.1, 400 memories and 12 relations of 20 users | 412 | 409 (99.27%) | 2 memories without text, 1 without an owner |
| `zep_export.json`: 30 sessions of 12 messages, 200 facts, 60 nodes of 15 users | 620 | 616 (99.35%) | 1 tool message, 1 system message, 1 fact without a user, 1 node without a summary |
| `chatlog.jsonl`: 20 conversations as JSON Lines | 201 | 200 (99.50%) | 1 system message |
| `chatlog_conversations.json`: 4 conversations as a list | 24 | 24 (100%) | none |

**These files were constructed for the tests**, from the public documentation of Mem0's API
(output formats v1.0 and v1.1) and of Zep's API objects (sessions, messages, facts, graph
edges and nodes). None is an export of a real account, every name in them is invented, and
they were written to hold a small number of the records an importer cannot map. They show
that the mapping covers the documented shapes and that what does not map is reported; they do
not show what share of *your* export maps. A chat log with a system prompt in every
conversation, or a Zep export of an agent that calls tools often, has more unmapped records
than these, each reported.

The tests are `the_reference_mem0_export_maps_99_percent`,
`the_reference_zep_export_maps_99_percent` and `the_reference_chat_logs_map`
(`crates/memhouse-providers/tests/import.rs`), and the governance check `import_tenant_bound`,
which also imports a file that names another tenant at every level and finds nothing written
there.

## Taking an import back

```bash
memhouse forget --source import:mem0 --dry-run
memhouse forget --source import:mem0
```

deletes every record the importer wrote under that label, with the facts derived from them, as
one [deletion request](governance.md#deletion-and-the-right-to-erasure).

## Limits

- **No real export was imported.** The formats are implemented from their public
  documentation and tested on constructed files. Mem0 and Zep change their APIs; a field named
  otherwise in your export is not read, and shows up as an unmapped record or is ignored.
- **Zep has no official export file.** The file layout above is this importer's own: you
  produce it by saving the answers of Zep's API.
- **Everything becomes `semantic` or `episodic` memory.** A Mem0 category or a Zep edge name
  becomes a tag; the importers do not guess preferences, procedures or commitments.
- **Graphs are flattened.** Mem0 relations and Zep edges become one sentence each. MemHouse
  stores no graph.
- **Original ids and timestamps of storage are not kept.** A record gets a new id and is
  created now; when the thing happened (`occurred_at`) and until when it holds (`valid_to`)
  are kept. The source's id is in `metadata.import.id`.
- **The write gate decides.** A near-duplicate of something already stored is not stored
  again, a plan or a guess may be held as a candidate, and an instruction is quarantined: the
  number of records written can be lower than the number mapped. The report says how many of
  each.
- **One file, read whole.** The importer reads the file into memory; there is no streaming and
  no resumption. Run it again after a failure: what is already stored is not written twice.
- **A record is known as already stored only once it is stored.** One that an earlier run left
  in the [intake queue](operations.md#write-pipeline) is not seen as a duplicate. So before
  its first write to a subject, the importer runs that subject's queued writes to their end
  (for `intake.wait_timeout_ms`, and for as long as a write that is already running takes to
  finish: it is not cut off); if they do not end in that time, for instance because
  a worker of a running server holds one, the import stops with an error naming the subject
  rather than risk a second copy. The error says what the run had written by then, and the
  `import.complete` audit event records it; no report is printed or written to `--report`
  for a run that stopped. Run it again once the queue has drained. Two imports of
  the same file running at the same moment are not protected from each other: run one at a
  time.
- **Enrichment** runs on imported conversations as on any ingested one when it is enabled,
  which is a paid model call per session.
