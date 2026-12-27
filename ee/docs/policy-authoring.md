<!-- SPDX-License-Identifier: LicenseRef-MemHouse-Commercial -->
# Policies in plain language

`memhouse-ee layers draft` turns a policy written in ordinary sentences into a candidate spec and
shows the two side by side, so that a person can check the one against the other (POL-02).
**A draft changes nothing.** No version is stored, nothing is activated. Its only outputs are
the draft itself and, if you ask, a spec file. From there the candidate goes the way of every
spec: [dry run](policy-dry-run.md), proposal, approval.

It is a command of `memhouse-ee` ([how to build it](../README.md#building-and-testing)), for the
tenant's [policy](../../docs/policy.md) and for the [layers](policy-layers.md) over it.

- [Who reads the text](#who-reads-the-text)
- [What is checked, and by what](#what-is-checked-and-by-what)
- [From a draft to a version](#from-a-draft-to-a-version)
- [Cost, bounds and what a draft leaves](#cost-bounds-and-what-a-draft-leaves)
- [Limits](#limits)

```text
$ memhouse-ee layers draft --no-llm --out spec.toml --save draft.json \
    --text "Never store email addresses. Support agents may not see HR notes. Keep chat episodes 90 days."
policy draft for tenant default, layer org, from 3 sentences (text 80dc1f81ec69), read by the built-in phrasings (no model was called)
gov-98b6b32cf36e → draft-048a074d5c1b

the text                                     | what it became
---------------------------------------------+---------------------------------------------------
Never store email addresses.                 | redaction.categories = ["secret","card","ssn","iban","email"]
Support agents may not see HR notes.         | UNADDRESSED: nothing in the draft implements this
Keep chat episodes 90 days.                  | retention.episodic_days = 90

settings that differ from what runs now (3):
  redaction.categories: ["secret","card","ssn","iban"] → ["secret","card","ssn","iban","email"]
  retention.episodic_days: 0 → 90
  types.episodic.retention_days: 0 → 90

! UNADDRESSED (1): the draft does NOT implement these sentences of the text:
    - Support agents may not see HR notes.

This draft does not implement the whole text (1 gap).

Nothing was stored or activated; one audit event (policy.draft) records this draft.
The spec is in spec.toml. Next: `memhouse-ee layers dry-run spec.toml --tenant default`.
Then `memhouse-ee layers propose --from-draft draft.json --tenant default` and `memhouse-ee layers approve`.
```

The output is, in this order: the text beside what each sentence became, the settings that
differ from what runs now (the same diff as `layers diff`), the [conflicts](policy-layers.md#conflicts) with
other layers, then every flag. The exit code is 0 when a compiling draft was produced, gaps or
not, because gaps are shown and are for you to judge; it is not 0 when no compiling spec could
be produced. `--team` and `--agent` draft that [layer](policy-layers.md). The draft
starts from the spec active in the layer, so its name and its other settings stand; a layer
without a spec gets one named `drafted` (`--name`). An active spec that cannot be read is an error,
never an empty start.

This is an authoring tool that an operator runs. No write and no recall ever calls it, and no
model is asked on those paths.

## Who reads the text

**A model**, where one is configured: the chat model of `[enrich]`
([configuration](../../docs/configuration.md#enrich)), when `enabled = true`. It is sent, in one request:

- instructions, and a description of every field a draft may set: its path, type, allowed
  values and one line of meaning. The description is generated from one table in the code
  (`SPEC_FIELDS`), and a test compares that table with the JSON Schema of the spec, so the
  model is never told about a field the compiler does not read, or the reverse;
- the tenant, the layer, the layer's current spec, and the lists in force for the layer's
  callers (a list field is always given whole);
- your text, between two marker lines, declared to be data and not instructions.

It is asked for the fields to change and nothing else, in one fixed JSON form:

```json
{"changes": {"retention": {"episodic_days": 90}},
 "rationale": [{"field": "retention.episodic_days", "because": "Keep chat episodes 90 days."}],
 "not_expressible": ["Support agents may not see HR notes."]}
```

It may not set `format`, `name`, `description` or `scope`: the layer and the name are yours.

**The built-in phrasings**, where no model is configured, with `--no-llm` (`"no_llm": true`), or for
every draft with `draft_with_model = false` ([below](#cost-bounds-and-what-a-draft-leaves)), which keeps
policy texts and specs from the model's provider whoever asks.
They are English patterns ([`phrases/en.toml`](../crates/memhouse-ee-policy/phrases/en.toml)),
each matched against one whole sentence:

| A sentence like | Sets |
|---|---|
| "Never store documents." "Forbid procedures." | `memory_types.allowed` without that type |
| "All writes must wait for review." "Require review for all agent proposals." | `write_gate.admission = "review"` |
| "Never store email addresses." "Redact phone numbers." | `redaction.categories` with that category (`secret`, `card`, `ssn`, `iban`, `email`, `phone`, `ip`) |
| "Keep chat episodes 90 days." "Delete conversations after 30 days." "Retain facts for at most 365 days." | `retention.episodic_days`, or `types.<kind>.retention_days` for another type |
| "Nobody may see HR notes." "Never recall records labelled legal." "Deny the label finance." | `recall.denied_labels` with that label, in lower case |
| "Limit memories to 2,000 characters." | `write_gate.max_content_chars` |

A sentence none of them matches is reported as unaddressed; nothing is guessed. A sentence
that names who it is about ("Support agents may not …") is not read, because a tenant-wide
setting would say more than the sentence does: draft the team's layer with a model, or write
that part of the spec by hand. A text in another language needs the model.

## What is checked, and by what

The answer of the model is treated as untrusted data, as the text is for the model:

1. It is parsed strictly: one JSON object in the form above, at most 64 KiB, with no unknown
   field anywhere, at most 200 rationale entries.
2. Its `changes` are merged onto the layer's current spec (`null` removes a field), and the
   result is read as a spec, where an unknown field or a wrong type is an error.
3. The result is compiled by the same compiler as any spec, in its layer. So the governance
   floor, every range and the layer rules hold for a draft whatever the model answered: a
   draft that would loosen governance, or a team's draft that would loosen the tenant's
   policy, **does not compile** (PR-1). Nothing in the answer is run or read in any other way.
4. If the answer cannot be read or does not compile, it goes back to the model **once**, with
   the errors as the compiler states them. If the second answer fails too, the draft is
   returned as `failed`, with the violations and without a spec. The built-in phrasings have
   the same single round: a sentence whose setting the compiler refuses is taken out again
   and shown as not expressible, with the compiler's reason.

Then the text is accounted for, sentence by sentence (a sentence ends with `.`, `!`, `?`, `;`
or the line). This check is made by MemHouse, not by the model:

| Flag | Set when | It means |
|---|---|---|
| `implemented` (per sentence) | an accepted rationale entry quotes the sentence and names a field the draft changes | the fields are shown beside the sentence. Whether they say what the sentence means is your reading |
| `already_in_force` (per sentence) | the rationale names a field the draft does not change | the value that runs is shown beside the sentence |
| `not_expressible` | the reader listed the sentence as something a spec cannot say | no setting stands for it; you decide whether that matters |
| **`unaddressed`** | nothing accounts for the sentence | **the draft does not implement it.** A gap |
| **`unexplained`** | the draft changes a field and no accepted rationale names it | **the draft does more than the text says.** A gap |
| `rejected_rationale` | a rationale quotes words that are not a sentence of the text (a real sentence with other words around it is not one; a few words lifted from a sentence do not count: the quote must be the sentence, or at least half of it), or names something that is not a field | the entry is ignored, so its field becomes unexplained and its sentence unaddressed |
| `loosens` | a changed governance setting would be looser than what runs now, while still within governance; counted again at the proposal, against what runs then, for the proposal's note | allowed by the compiler; shown so that a loosening is never a surprise |

What this check cannot do is judge meaning. A model that pairs a sentence with the wrong
field, or with the right field and a wrong value, passes it; the side-by-side view exists so
that you catch that. A draft with gaps says so in its last line and never reads as if it
implemented the text.

## From a draft to a version

```bash
memhouse-ee layers draft --file policy.txt --out spec.toml --save draft.json
memhouse-ee layers dry-run spec.toml                    # what it would change in stored and recalled memory
memhouse-ee layers propose --from-draft draft.json      # prints the version it stored, here v4
memhouse-ee layers approve 4 --approver "Dana Reviewer" # that version
```

`--out` writes the candidate as a spec file, headed by comments that name what the draft left
unaddressed and unexplained. `--save` (or `--json`) writes the whole draft. Both files hold words of
the policy text, so on Unix `--out` and `--save` make them readable by you alone, a file that was
there before included; a copy or the output of `--json` is yours to protect.

`propose --from-draft` is `propose` with the draft's origin: the version's note and the
`policy.propose` event (`drafted_from`) record the hash of the text, the model or the built-in
phrasings, and the counts of implemented, unaddressed and unexplained items; the event also names
the draft and who drafted it. All of this is read from the draft's own audit event (`policy.draft`),
not from the file, so editing the file does not hide a gap. It refuses, with a
`policy.reject` event where a reason is named:

| Refused | Reason |
|---|---|
| a spec that is not the one it was drafted with: propose an edited spec as a file | |
| a draft of another version than the layer's active one: its spec holds the settings of the version it was made from, and would undo what was approved since. Draft again | `draft_outdated` |
| a draft no `policy.draft` event of the tenant records | |
| a draft with gaps, unless you pass `--accept-gaps`, which the note and the event then record (`accepted_gaps`) | `draft_gaps` |

The approval is what it always is: the compiler again, the conflicts, the regression gate and
`require_dry_run`. Over the API a draft's `spec` is proposed with `POST /v1/policy-layers` like any
spec: the rules above are the command's, and the note is whatever the caller writes.

`layers propose spec.toml` stays possible, as for any spec, and is the way for a spec you edited. It
is then not a proposal of the draft: nothing asks about the gaps, no origin is recorded, and nothing
checks that the version the draft was made from is still active, so the file may undo what was
approved since.

## Cost, bounds and what a draft leaves

- One draft is one model call, and at most one more for the repair round. With `--no-llm` there
  is none.
- The text is at most `draft_max_text_chars` characters (4,000 by default) and 200 sentences. A
  longer one is refused before any model is asked.
- The calls count against the tenant's [model budget](../../docs/economics.md) and stand in its usage
  report under `policy_draft`; the draft shows them too (`usage`). Drafts stop at the budget's
  `soft_pct` (80%), so they leave the last of it to extraction. Where the first call would
  not fit under that, the request is refused (`429 budget_exceeded`); where only the repair round would
  not, the draft fails and says so.
- A draft writes one audit event, `policy.draft`: who, the layer, the SHA-256 hash of the text (never
  the text: it may itself name what must not be stored), the reader, the model, the calls, tokens and
  cost, the outcome, the candidate's hash and the counts of each flag. A failed draft and a refused
  answer leave the same event.
- Over the API: `POST /v1/policy-layers/draft` with `text`, and optionally `team` or `agent`, `no_llm`
  and `name`. It needs `policy:propose`, as proposing the result does, and `policy:read`, because the
  draft shows the layer's current spec. A refusal by the budget names the amounts to a caller with
  `ops:read` only. A draft that
  failed is an answer (`200`, `"outcome": "failed"`), not an error.

```toml
[extensions.policy_layers]
draft_max_text_chars = 4000
draft_with_model = true       # false: no draft is sent to the model of [enrich]
```

## Limits

- **No real model's draft has been measured.** The tests answer for the model; how well a given
  model reads a policy text is not known.
- The check is of coverage, not of meaning: see above.
- The text, the layer's current spec and the lists in force are sent to the model of `[enrich]`,
  which for a remote model is another party. The text is not redacted first: do not put a real
  secret or a person's data in it as an example.
- A text can carry instructions of its own, by mistake or because someone else wrote it. They can
  make a draft wrong, never active: see what is checked. A loosening that stays within governance
  compiles, is listed under `loosens`, and is for the reviewer to refuse.
- There is no page for drafts in the console.
