<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Benchmarks

MemHouse ships its own benchmark tool (`memhouse bench`). It downloads the public datasets,
replays every conversation through the normal ingest path, queries through the normal recall
path, and scores against the datasets' ground-truth evidence with the metric definitions from
the LongMemEval reference code. Every run writes `summary.json` and `report.md` under
`bench-results/`, so results are reproducible and diffable.

All numbers below are from one MacBook (Apple M2, 8 CPU threads, 24 GB), everything local:
Postgres 17 + pgvector in Docker, the quantized `bge-small-en-v1.5` embedding model on CPU,
no GPU, no network calls, no LLM anywhere in the write or read path.

The page was re-measured in full on 28 November 2026 (version 2.0.0-rc.2, roadmap goal
[G38](roadmap.md#g38--benchmark-quality-honest-measurement-event-dates-complete-answers)).
A number that is older says so.

## Headline results (retrieval)

Default configuration: hybrid BM25 + vector search, two vectors per round, date-aware query
analysis (time-window probe: weight 0.15 for every in-window hit, +1.0 for the top 3), no reranker.

| Dataset | Questions scored | session recall_any@5 | session recall_all@5 | session recall_all@10 | session nDCG@10 | round recall_all@10 | recall p50 / p95 |
|---|---|---|---|---|---|---|---|
| LongMemEval_S (500 q, ~50 sessions each) | 470 | 99.1 | **91.7** | **97.2** | **94.6** | 84.7 | 37 / 50 ms |
| LoCoMo (10 conversations, 1,540 q) | 1,536 | 90.1 | **78.8** | **87.6** | **78.7** | 59.2 | 40 / 55 ms |

Latency here is with cached vectors (no concurrent embedding), on a machine that was not
idle; recall during a cold ingest, with four workers embedding on the same CPU, was 64 / 91 ms
on LongMemEval_S on 1 November and has not been measured again.

LongMemEval abstention questions (`_abs`) have no evidence and are not scored for retrieval.
LoCoMo adversarial questions (category 5) are left out altogether, by convention, so the
1,540 LoCoMo questions are categories 1 to 4; of these, 4 open-domain questions have an empty
evidence list in the dataset and are not scored for retrieval either. *recall_all@k* is the
stricter definition: every evidence session must be in the top k. Every report in `bench-results/` carries 95% bootstrap
confidence intervals; on LongMemEval_S the interval for recall_all@5 is 89.1 to 94.3.
A run in which any recall was cut off by its deadline is refused, not scored.

### By question type

| LongMemEval_S | n | recall_all@5 | recall_all@10 |
|---|---|---|---|
| single-session-user | 64 | 100.0 | 100.0 |
| single-session-assistant | 56 | 100.0 | 100.0 |
| single-session-preference | 30 | 96.7 | 100.0 |
| knowledge-update | 72 | 100.0 | 100.0 |
| multi-session | 121 | 86.0 | 96.7 |
| temporal-reasoning | 127 | 83.5 | 92.9 |

| LoCoMo | n | recall_all@5 | recall_all@10 |
|---|---|---|---|
| single-hop | 841 | 93.6 | 97.7 |
| temporal | 321 | 87.2 | 95.3 |
| open-domain | 92 | 46.7 | 62.0 |
| multi-hop | 282 | 35.8 | 57.1 |

LoCoMo has 96 open-domain questions; the 4 with no evidence turns are left out here. The
answer-accuracy tables [below](#answer-accuracy-qa) score every question and count 96.

### Against published retrieval baselines

The LongMemEval paper (Table 9) reports retrievers on **LongMemEval_M**, where each question
has about 500 sessions (~1.5M tokens, ~2,450 rounds) of history instead of ~50. MemHouse ran
all 500 M questions (470 scored) with the default retrieval, no LLM anywhere:

| System | Split | session R@5 | session R@10 | session nDCG@10 | round R@5 | round R@10 |
|---|---|---|---|---|---|---|
| **MemHouse default (bge-small Q, no LLM)** | **M**, 470 q | 73.6 [69.8–77.7] | 84.3 [80.9–87.4] | **80.4** | 54.0 | 70.0 |
| Contriever + LLM-extracted fact keys (paper's best) | M | **76.2** | **86.2** | 65.8 | – | – |
| Stella V5 1.5B | M | 72.0 | 79.4 | 61.5 | **66.0** | **78.4** |
| Contriever | M | 72.3 | 82.3 | 66.3 | 58.9 | 74.7 |
| BM25 | M | 63.4 | 71.0 | 54.0 | 47.2 | 53.8 |
| MemHouse default | S, 470 q | 91.7 | 97.2 | 94.6 | 84.7 ⁴ | |

On the like-for-like split MemHouse's session recall is close to the paper's best retriever
(2.6 points lower at rank 5, inside the confidence interval) without its LLM key-extraction
pass, and its ranking is much better (nDCG@10 +14). At round level it trails the
1.5B-parameter Stella model by 8 to 12 points; MemHouse uses a 33M-parameter quantized embedder
on CPU. M recall is p50 91 / p95 147 ms with about 5,000 vectors per subject, exact search.
Before whole assistant replies were stored (below) the same run read 74.5 / 84.7 session and
55.1 / 69.4 round, at 72 / 115 ms: on a subject of 500 sessions the longer text costs a few
questions at rank 5 and about 20 ms.

With the optional cross-encoder reranker, on every tenth M question: session recall_all@5
77.1 → 79.2, nDCG@10 82.3 → 87.9, round recall_all@5 58.3 → 62.5, at 1.7 s a recall.

⁴ round recall_all@10.

Memory vendors (Mem0, Zep, Supermemory, Mastra) publish answer accuracy, not retrieval recall,
so there is no direct retrieval number to compare against; see [Answer accuracy](#answer-accuracy-qa) for the end-to-end comparison.

### What changed since the first full run

| | LongMemEval_S R_all@5 / @10 / nDCG@10 | LoCoMo R_all@5 / @10 / nDCG@10 |
|---|---|---|
| First full run (`full-q-hybrid`) | 81.1 / 86.4 / 85.8 | 73.6 / 84.4 / 71.7 |
| Default on 1 November (`full-v7`) | 91.3 / 96.2 / 94.1 | 78.8 / 87.5 / 78.6 |
| Current default (28 November, `g38-final`) | **91.7 / 97.2 / 94.6** | **78.8 / 87.6 / 78.7** |

Four changes up to 1 November, in order of impact, and a fifth on 28 November:

1. **Benchmark protocol fix.** The runner used to pass the question date as `as_of`, which is a
   *state filter*: it hid evidence stamped later on the same day as the question (40 of 127
   LongMemEval temporal questions). The runner now passes it as `reference_time`, the "now"
   used to read relative dates, and leaves state unfiltered. All earlier LongMemEval numbers
   were under-reported because of this.
2. **BM25 keyword scoring** in SQL instead of `ts_rank` (keyword-only on the 50-question sample:
   R_all@5 63.0 → 80.4).
3. **Two vectors per round**: the whole round, and the user's own message alone. Vector search
   takes the closer of the two, so long assistant replies no longer drown out what the user said
   (temporal subset round recall_all@10: 47.2 → 51.2 before the protocol fix).
4. **Date-aware query analysis** (below).
5. **Whole assistant replies** (28 November). A round used to keep the first 1,200 characters
   of an assistant reply; it now keeps all of it. The vector is still made from the first
   part, the rest is found by keyword. LongMemEval_S session recall_all@10 96.2 → 97.2;
   round recall_all@10 on preference questions 63.3 → 80.0, and on multi-session questions
   69.4 → 66.1.

### Date-aware recall

`recall` parses relative and absolute dates in the query ("two weeks ago", "last weekend",
"in March", "on May 3rd", "between … and …") against `reference_time` and runs a second,
time-window probe next to the main one. The lists are fused with weighted RRF in two parts:
every in-window hit gets a light boost (weight 0.15) and the top 3 in-window hits get a strong
one (+1.0). The few memories that best match both the topic and the date jump to the top, while
same-topic memories from other dates keep their place instead of being pushed down. No LLM is
involved; the parser is a set of regular expressions (`crates/memhouse-core/src/query.rs`).

Effect on the full datasets (default vs `--no-analysis`):

| | R_any@5 | R_all@5 | R_all@10 | nDCG@10 | round R_all@10 |
|---|---|---|---|---|---|
| LongMemEval_S, default | **99.1** | **91.7** | **97.2** | **94.6** | 84.7 |
| LongMemEval_S, off | 98.7 | **91.7** | 97.0 | 94.4 | **85.1** |
| LongMemEval_S temporal, default / off | **97.6** / 96.1 | 83.5 / 83.5 | **92.9** / 92.1 | **90.4** / 89.1 | 82.7 / 82.7 |
| LoCoMo, default | **90.1** | **78.8** | **87.6** | **78.7** | **59.2** |
| LoCoMo, off | 88.2 | 76.8 | 86.5 | 76.0 | 58.3 |
| LoCoMo temporal, default / off | **90.0** / 87.5 | **87.2** / 84.4 | **95.3** / 92.8 | **81.4** / 78.4 | **71.7** / 71.3 |
| LongMemEval_M sample (1 November), default / off | 93.8 / 93.8 | 79.2 / **81.2** | 89.6 / 89.6 | 82.6 / 82.9 | 77.1 / 77.1 |

On LoCoMo the default is better on every metric (temporal questions +2.8 R_all@5). On
LongMemEval_S it is equal or better at session level (temporal questions +0.8 R_all@10, +1.3
nDCG@10) and 0.4 lower on exact-turn recall over all questions; before whole replies were
stored it was 0.5 higher there. The M sample is within one question either way, and on all
127 temporal questions of M the probe changes nothing (64.6 / 75.6 with and without): a
window that holds five sessions on S holds fifty on M.

How the weights were chosen, on the 127 LongMemEval temporal-reasoning questions (LoCoMo and M
were not used for tuning and serve as the check):

| Temporal subset (127 q) | R_any@5 | R_all@5 | R_all@10 | nDCG@10 | round R_all@10 | round nDCG@10 |
|---|---|---|---|---|---|---|
| no analysis | 96.1 | **83.5** | 90.6 | 89.8 | 79.5 | 67.6 |
| all window hits, weight 1.0 | **98.4** | 81.1 | 85.0 | 88.6 | **84.3** | **69.9** |
| all window hits, weight 0.3 (previous default) | **98.4** | 81.9 | 89.8 | 90.0 | 83.5 | 69.5 |
| only top 3 window hits, weight 1.0 | 96.9 | **83.5** | **91.3** | 90.9 | 80.3 | 68.4 |
| **0.15 all + 1.0 top 3 (default)** | **98.4** | **83.5** | **91.3** | 90.7 | 82.7 | 69.6 |
| 0.3 all + 1.0 top 3 | **98.4** | 81.9 | 89.8 | 90.1 | 83.5 | 70.0 |
| sub-queries only (split "X or Y" comparisons) | 96.1 | 81.9 | 91.3 | 88.5 | 70.9 | 62.6 |

This table is from 1 November; its rows reproduced on 28 November before whole replies were
stored. Two notes for a re-run: `--window-weight 0` now switches the probe off, so the "only
top 3" row needs `--window-weight 0.0001`; and the sub-query weight of the last row was not
recorded. Scaling the boost by the number of sessions in the window was tried on 28 November
and changed no metric on any of the three datasets, so it was not kept.

Why a uniform window weight lowered strict recall_all: for questions such as "what sports event
did I do two weeks ago", LongMemEval also lists same-topic sessions from *other* dates as
evidence, and boosting the whole window pushed those down. Capping the strong boost to three
hits removes that cost. Comparison sub-queries added noise and are off by default
(`subquery_weight = 0`). Turn the analysis off with `query_analysis = false` or per request
with `"analyze": false`.

### Latency

Recall is one batched query embedding plus one SQL statement: keyword search, vector search,
fusion, validity and governance filters, for every probe of the query together.

| | p50 | p95 | p99 |
|---|---|---|---|
| End-to-end recall, LongMemEval_S, cached vectors | 37 ms | 50 ms | 57 ms |
| — SQL hybrid search in Postgres | 12.3 ms | 20.7 ms | 26.5 ms |
| — query embedding on CPU | 18.9 ms | 27.6 ms | 35.1 ms |
| End-to-end recall, LoCoMo, cached vectors | 40 ms | 55 ms | 67 ms |
| — SQL hybrid search in Postgres | 12.1 ms | 21.3 ms | 26.8 ms |
| End-to-end recall, LongMemEval_M (about 5,000 vectors a subject) | 91 ms | 147 ms | 168 ms |
| End-to-end recall, LongMemEval_S, during a cold ingest (1 November) | 64 ms | 91 ms | 102 ms |
| Recall with cross-encoder rerank (top 20), one at a time | 1.6 s | 1.6 s | – |
| Recall with cross-encoder rerank (top 20), four at once | 5.8 s | 5.9 s | 6.1 s |

The machine was not idle for these runs; on 1 November, on a quiet one and with less text in
each row, the search took 7 ms. Between 13 and 27 November the search had drifted to 15 ms on LoCoMo:
the last step fetched each returned row through the wrong index when the planner had no
statistics for the subject, and the candidates' vectors travelled as text arrays. Both were
fixed on 28 November (20.5 → 11.7 ms in the same session). About 2.5 ms of what remains is
the vectors returned for near-duplicate removal at the benchmark's k = 100.

For orientation, the Mem0 paper measured search latency on LoCoMo for hosted services
(network included): Mem0 148 / 200 ms, Zep 513 / 778 ms, LangMem 18 s / 60 s (p50 / p95).

Ingest ran at about 30 rounds/s on LongMemEval_S (124k rounds, two vectors each) with
4 workers on CPU (1 November); with the vectors cached it is about 1,170 rounds/s on
LongMemEval_S and 2,470 on LoCoMo through the intake queue and the write gate. Ingest never
calls an LLM.

## Ablations (50 LongMemEval_S questions, `--stride 10`)

28 November 2026, on the current code.

| Mode | session R_any@5 | session R_all@5 | session nDCG@10 | round R_all@10 | round nDCG@10 | recall p50 |
|---|---|---|---|---|---|---|
| keyword only (BM25) | 97.8 | 87.0 | 92.2 | 78.3 | 71.2 | 14 ms |
| dense only | 95.7 | 89.1 | 92.2 | 80.4 | 71.2 | 32 ms |
| hybrid (default) | 100.0 | 91.3 | 95.4 | 87.0 | 74.5 | 40 ms |
| hybrid + rerank, jina-reranker-v1-turbo-en top 20 ² | 100.0 | 91.3 | 95.9 | 87.0 | 80.5 | 1.6 s |

² Measured a few hours earlier, before whole replies were stored, when hybrid alone read
94.2 / 84.8 / 73.3 on the last three quality columns; one recall at a time.

The cross-encoder mainly improves *ordering* (round nDCG +7 points). It is opt-in
(`[rerank] enabled = true`) because it costs more than a second per recall on CPU, and recalls
queue for the one model. It runs under its own deadline (`[rerank] timeout_ms`, 5 s), not
under the 450 ms of retrieval; past the deadline a recall returns the un-reranked results and
says so. The default deadline covers one recall at a time, not four: with four at once, 36 of
50 recalls passed it (run `20261128-062801`). `memhouse bench run` counts such recalls and
refuses to score the run, which is why the ablation command below lifts the deadline. The earlier `ts_rank` keyword mode is gone, and
`bge-reranker-base` was unusable on CPU (221 s a recall).

## Where it is weak

A per-question reading of the 28 November runs, not a guess:

| Slice | session R_all@5 / @10 | What the failures are |
|---|---|---|
| LoCoMo multi-hop | 35.8 / 57.1 | The question names a category ("which cities"), the evidence names instances, spread over 2 to 15 sessions. 144 of the 181 failures found part of the evidence; 60% of the missed evidence turns share no content word with the question. With extraction, answers on these are 81.2. |
| LoCoMo open-domain | 46.7 / 62.0 | Inference questions ("would she enjoy…"). For answers the reader is the limit, not retrieval: accuracy is the same with and without the evidence in context. |
| LongMemEval_M round level | 54.0 / 70.0 | Ten times the history adds same-topic sessions. Of 144 failures, 90 had every evidence round in the top 50 (a ranking problem, which the reranker addresses) and 54 did not (a candidate problem; a [larger embedding model](#a-larger-embedding-model-on-longmemeval_m) did not repair it on a sample). |
| LongMemEval temporal-reasoning | 83.5 / 92.9 | Of the 21 failures at rank 5: 9 have the session of the asked period in the top 5 and miss other sessions the dataset lists; 7 order or total 3 to 6 events (3 need six sessions, so cannot pass at rank 5); 4 are true misses; 1 needs a date relative to another event. An earlier version of this page blamed event-relative dates for most of them; that was wrong. |
| LongMemEval multi-session answers | 73.6 accuracy | Counts across sessions, mostly off by one. This slice fell on 28 November (below) and is the first thing to repair. |

Next steps on these slices ([roadmap G26](roadmap.md#g26--quality-iteration-ii)): complete
evidence for list and count questions, and entity and category tags on extracted facts for
the multi-hop questions.

## Answer accuracy (QA)

End-to-end protocol: MemHouse recalls memories, an LLM answers from them, and an LLM judge grades
the answer with each benchmark's published judging prompt. Models are called through OpenRouter;
tokens and cost are the provider's own figures, recorded per call in `items.jsonl` and totalled
in `report.md`.

### Current results: async enrichment + answer prompt 3

28 November 2026.

| Dataset | Answer / judge model | Questions | **Accuracy** | Enrichment cost | QA cost |
|---|---|---|---|---|---|
| LongMemEval_S | gpt-4o / gpt-4o | 500 | **88.6** [85.8–91.2], [to be measured again](#why-the-longmemeval_s-score-will-be-measured-again) | $1.15 for the 14,344 sessions not yet extracted (about $1.90 for all 23,838) | $8.44 |
| LoCoMo (categories 1–4) | gpt-4o-mini / gpt-4o-mini | 1,540 | **83.8** [81.9–85.5] (28 December 2026; [why it was measured again](#why-the-locomo-score-was-measured-again)) | about $0.04 (272 sessions) | $0.77 |

Enrichment cost is paid once per extraction prompt: a rerun reads every extraction from the
cache. The LoCoMo run is on the shipped answer instructions; the LongMemEval_S run was made
one commit earlier, before their counting rule was changed back to "read the facts and the
excerpts together" (measured on half of the multi-session questions only: 46 of 61 against 43).

The same code and models scored 85.2 and 82.1 at the start of that day, and 86.0 and 83.7 on
1 November (answer prompt 2): the answer models as served drift by a point or so, and two
identical LoCoMo runs differ on 65 of 1,540 verdicts but only 0.2 points in total.

#### Why the LongMemEval_S score will be measured again

Found on 23 December 2026: the premise check in the answer instructions (since answer prompt 2, so
in the runs of 1 and 28 November) gave examples of similar things that are not the same, and they
quoted details of four of the 500 LongMemEval_S questions: Harajuku and Shinjuku, a baseball and a
football, a Senior Software Engineer and a Software Engineer Manager, a train and a bus. The
instructions should not have seen the test, so the score is not fully clean. Those four questions
alone account for at most 0.8 points; what the examples did for other questions is unknown until
a run without them. That run will replace the LongMemEval_S figures on this page, the table by question type
included. The examples do not come from LoCoMo, and the retrieval results use no answer
instructions.

#### Why the LoCoMo score was measured again

Found on 24 December 2026: two of the worked examples in the extraction instructions `facts-v2`,
which made the facts of the 28 November run, repeat sentences of LoCoMo almost word for word (a
flooded home, with its session date, and a camping trip planned for the next month). Those
sentences are evidence for at least 4 of the 1,540 questions, at most 0.3 points; the effect of
the examples on other questions was unknown. `facts-v3` replaced them with sentences that occur in
neither dataset. The run of 28 December 2026, with `facts-v5` and dates worked out by rules, has
none of those examples: 83.8, against 83.9 before. Its database was SQLite, that of the earlier
run Postgres. The build was #89 before its review; the changes made in the review alter fewer than
1 in 500 facts in a replay of saved extractions, and the score was not measured again after them.

#### Dates in extracted facts: `facts-v2` against `facts-v3`

`facts-v3` (24 December 2026) gives no date to words that name no time ("recently", "lately",
"just") and takes the time of what the user did from the user's words only. Both versions read the
same 338 LongMemEval_S sessions with `qwen/qwen3.7-flash` (a sample chosen for time words, not a
random one; $0.08 for everything), and a script compared the dates with the words of the rounds
each fact cites:

| Measure | `facts-v2` | `facts-v3` |
|---|---|---|
| Facts dated although the round has no word for a time | 50, in 28 sessions | 13, in 10 sessions |
| Facts dated on the session's day although the user did not say "today" (160 sessions with vague words) | 114 | 15 |
| Facts dated by a time only the assistant's reply mentions | 3, in 1 session | 0 |
| Facts whose sentence has one resolvable phrase ("two weeks ago") and that have the right date | 178 of 230 (77%) | 181 of 234 (77%) |

Some of the 13 are right: the date was given in another round. "Last weekend" came out as the
Monday of that week in 6 sessions, against 2 before. Answer accuracy with `facts-v3`
has not been measured.

What the configuration is:

1. **Asynchronous enrichment** ([architecture](architecture.md#enrichment-asynchronous-llm-fact-extraction-optional)):
   every ingested session is queued; `qwen/qwen3.7-flash` extracts short, dated facts in the
   background (about **$0.00008 per session**, 1.9 s p50 per call). 100k facts for
   LongMemEval_S. Recall never waits for it.
2. **Event dates** (28 November). A fact about something that happened states the resolved
   date in its text and carries it as its event time, so "last Friday" is stored as that
   Friday's date. Until then a reader often gave the date of the conversation.
3. **Whole assistant replies** (28 November): a detail far down a long reply used to be
   stored nowhere.
4. **Answer context:** the 10 best conversation rounds plus the 50 best facts, the dates
   recall resolved for the question's time phrases, each fact naming the excerpt it was read
   from, and an extracted fact that a later one restates marked as the earlier statement.
5. **Answer instructions** (answer prompt 3, the text the product gives callers in
   `instructions` and in the MCP server instructions): time arithmetic from event dates,
   counting each event once, personalised advice, inference questions answered as inference,
   and the premise check of prompt 2 (every specific thing the question names must be in the
   memories, otherwise "not enough information").

Published results with the same answer model (vendor-reported unless noted):

| LongMemEval_S, GPT-4o | Accuracy |
|---|---|
| Full context, no memory system (Zep paper) | 60.2 |
| Zep | 71.2 |
| Bedrock AgentCore memory (Redis re-run) | 77.0 |
| Emergence fast (Redis re-run) | 81.3 |
| Supermemory | 81.6 |
| Hindsight (GPT-OSS-20B answer, -120B judge) | 83.6 |
| Mastra Observational Memory (Redis reproduced) | 84.2 |
| Emergence, internal system (not released) | 86.0 |
| Redis, its own system | 86.5 |
| **MemHouse** ([to be measured again](#why-the-longmemeval_s-score-will-be-measured-again)) | **88.6** |
| Chronos Low (GPT-4o answers, Gemini 3 Flash writes its prompts) | 92.6 |

| LoCoMo, GPT-4o-mini | Accuracy |
|---|---|
| Mem0 (2025 paper) | 66.9 |
| Full context (Mem0 paper) | 72.9 |
| Letta filesystem | 74.0 |
| Zep (vendor; Mem0 measured 66.0) | 75.1 |
| MemOS | 75.8 |
| Hindsight (GPT-OSS-20B / -120B) | 83.2 |
| **MemHouse** | **83.8** |
| EverMemOS | 86.8 |
| EverMemOS (GPT-4.1-mini) | 93.1 |

MemHouse has neither the highest LongMemEval_S result with GPT-4o nor the highest LoCoMo result
with GPT-4o-mini. On LongMemEval_S, [Chronos](https://arxiv.org/abs/2603.16862) reports 92.6,
above our 95% interval of 85.8–91.2;
[Redis](https://redis.io/agent-memory-benchmark-report/) and Emergence are inside it, so no lead is
claimed over them; Mastra's 84.2 is below it. On LoCoMo,
[EverMemOS](https://arxiv.org/abs/2601.02163) reports 86.8 with the same answer model and 93.1 with
the stronger GPT-4.1-mini, and Hindsight's 83.2 used other models. All vendor numbers are
self-reported except where a re-run is noted; they were collected on 1 November, and Redis,
Emergence's internal system, EverMemOS and Chronos were added or corrected on 23 December 2026.

By question type:

| LongMemEval_S | n | first run | 1 November | 28 November, before | **now** |
|---|---|---|---|---|---|
| knowledge-update | 72 | 87.5 | 90.3 | 88.9 | **100.0** |
| single-session-assistant | 56 | 85.7 | 89.3 | 89.3 | **100.0** |
| temporal-reasoning | 127 | 80.3 | 89.0 | 85.8 | **92.1** |
| single-session-user | 64 | 96.9 | 96.9 | 93.8 | 92.2 |
| single-session-preference | 30 | 40.0 | 66.7 | 63.3 | **83.3** |
| abstention | 30 | 76.7 | 83.3 | 86.7 | 83.3 |
| multi-session | 121 | 62.0 | 78.5 | 81.0 | 73.6 |

| LoCoMo | n | first run | 1 November | 28 November, before | 28 November | **28 December** |
|---|---|---|---|---|---|---|
| single-hop | 841 | 77.1 | 90.2 | 89.2 | 88.2 | 87.9 |
| multi-hop | 282 | 59.6 | 79.8 | 75.9 | 81.2 | **81.9** |
| temporal | 321 | 60.7 | 75.1 | 73.5 | 79.8 | **79.4** |
| open-domain | 96 | 43.8 | 66.7 | 67.7 | 67.7 | 67.7 |

What this shows, and what it does not:

- **Three causes found by reading the wrong answers are fixed.** Knowledge updates (both the
  old and the new value were in the context), questions about what the assistant said (the
  reply was cut), and dates (the day it was said, not the day it happened).
- **Multi-session counting got worse: nine questions.** Undercounts among the wrong answers
  went from 10 to 19; with the facts-first counting rule the reader stopped at the facts. The
  rule was changed back after the full run, which recovers part of it on a half sample; the
  rest is not explained yet. It is the open item of this page.
- **The two datasets disagree about a near-miss premise.** A wording of the refusal rule
  that lets the reader answer from a near match scored 85.4 on LoCoMo and failed half of a
  sample of LongMemEval's abstention questions. The shipped instructions keep the strict
  check, which costs LoCoMo about a point and a half, mostly single-hop refusals.
- **Open-domain questions did not move**: they need an inference the reader declines to make
  under the strict check.

### Tiered extraction: what is measured and what is not

Extraction is tiered (rules, a small model, a larger model for unsure sessions;
[configuration.md](configuration.md#enrich)). From the cached LoCoMo extraction (20 November
2026, `qwen/qwen3.7-flash`, no new model calls):

| Measure | Value | Requirement |
|---|---|---|
| Extraction calls per round | 0.046 (272 sessions, 5,881 rounds) | SCALE-08: 0.2 or fewer |
| Extraction confidence, mean over sessions | 0.79 | |
| Sessions below the escalation threshold (0.6) | 3 of 272 (1.1%) | ECON-04: large model on 30% or fewer |
| Sessions below 0.7 | 18 of 272 (6.6%) | |

So with escalation on, about 1% of LoCoMo's sessions would go to the larger model. **Not
measured:** whether escalating those sessions changes answer accuracy, the tiered classifier
of the write gate with real models, and a suite replayed as ingested conversations with a real
extractor. Each needs a paid run; none has been made since these were built, and the QA
results above are from before them.

### How much one extraction call reads (`--enrich-chunk`)

When this was measured, extraction made one model call for each `ingest`. The benchmarks ingest
whole sessions, while the Claude Code and Codex hooks send one turn at a time, so a turn was read
without the ones before it and every call repeated the instructions (about 1,200 tokens). Since then
the service gathers a conversation's turns itself
([`[enrich] gather_tokens`](configuration.md#enrich)); a benchmark run does not. `--enrich-chunk rounds:<n>` or
`tokens:<n>` changes what one call reads; the stored rounds are the same in every run. Rounds of
several days in one call are shown under a date line for each day.

The comparison was fixed on 28 December 2026, before any run:

- **Sizes:** one turn (LoCoMo: `rounds:2`; LongMemEval: `rounds:1`), one session, and
  `tokens:2000`, `tokens:8000` and `tokens:40000` (a whole LoCoMo conversation, about 27,000 tokens).
  All with `qwen/qwen3.7-flash`, prompt `facts-v5` and `--enrich-max-tokens 16000`, so that a
  large chunk's answer is not cut.
- **Questions:** all 1,540 of LoCoMo, answered and judged by `gpt-4o-mini`. As a check on
  conversations with an assistant: one turn, one session and `tokens:8000` on every eighth
  question of LongMemEval_S (63).
- **Reported for each size:** calls, tokens, cost, facts, the share of a question's
  labelled evidence messages that a fact cites, averaged over the questions
  (`facts/evidence_cited`), retrieval and right answers.
- **Rule:** a size is as good as one turn when the 95% interval of the paired difference in right
  answers lies above -2 points on LoCoMo. Of the sizes that are as good, the one with the fewest
  input tokens is proposed for the product. LongMemEval's 63 questions are too few to decide.

**Result (2026-12-29), LoCoMo, 1,540 questions** (commit 4faaf07, SQLite, `bge-small-en-v1.5-onnx-Q`):

| One call reads | Right answers | Difference from one turn, 95% interval | Calls | Input tokens | Extraction cost | Facts | Evidence cited by a fact |
|---|---|---|---|---|---|---|---|
| One turn (`rounds:2`) | 80.1 | | 2,977 | 4.67M | $0.076 | 2,035 | 63.2 |
| One session | 82.7 | +2.5 (0.7 to 4.3) | 272 | 0.66M | $0.035 | 2,395 | 84.1 |
| `tokens:2000` | **84.2** | +4.1 (2.3 to 5.8) | 114 | 0.43M | $0.027 | 1,945 | 78.8 |
| `tokens:8000` | 81.9 | +1.8 (-0.2 to 3.7) | 32 | 0.32M | $0.017 | 1,286 | 64.9 |
| Whole conversation | 79.6 | -0.5 (-2.5 to 1.4) | 10 | 0.28M | $0.028 | 1,280 | 56.4 |

Intervals are a bootstrap over questions. Over the ten conversations they are wider for
`tokens:8000` (-0.6 to 4.3), and still above zero for `tokens:2000` (2.5 to 5.9) and one session.

- **Repeat.** One turn and `tokens:2000` were extracted, answered and judged a second time, because
  the best of several sizes may be the luckiest: 78.2 and 84.6, a difference of +6.4 (4.6 to 8.2).
- **Why one turn is worse:** it finds fewer facts, and fewer of the messages that matter are in one.
  A message pair on its own often does not say what it is about.
- **Why very large chunks are worse:** the model writes fewer facts for the same text. The limit on
  its answer is not the cause, except in one of the ten whole conversations, which reached 16,000
  tokens; the longest answer for `tokens:8000` had 4,113.
- **What the rule says, and what is proposed.** `tokens:8000` is as good as one turn and has the
  fewest input tokens, so the rule picks it. `tokens:2000` is proposed instead: it was 2.3 points
  better than `tokens:8000` (0.6 to 4.2 by question, -0.2 to 5.1 by conversation), for one
  hundredth of a dollar more on all of LoCoMo. This choice was made after seeing the scores.
- **Limits.** One small extraction model, conversations between two people, and chunks that cross
  sessions; the sizes other than one turn and `tokens:2000` ran once. The cost counts the provider's cheaper price for the repeated instructions, so it
  falls less than the tokens do. On a plan with a limit on calls, the calls are what counts.

**Result (2026-12-29), every eighth question of LongMemEval_S:** conversations with an assistant.

| One call reads | Right answers (of 62) | Calls | Input tokens | Extraction cost | Facts | Evidence cited by a fact |
|---|---|---|---|---|---|---|
| One turn (`rounds:1`) | 51 | 14,924 | 24.2M | $0.427 | 14,378 | 88.0 |
| One session | 51 | 2,961 | 6.4M | $0.203 | 11,592 | 86.8 |
| `tokens:8000` | 52 | 299 | 2.5M | $0.130 | 8,270 | 88.3 |

No difference in the answers shows here, and 62 questions could not show a small one (one turn
against `tokens:8000`: -4.8 to +9.7). The saving does show: 50 times fewer calls and a tenth of the
input tokens. `tokens:2000` was not run on this set. One question of the 63 (`gpt4_70e84552`) is left
out at every size: the provider refused one of its sessions (HTTP 403), which stopped two of the
runs; their remaining questions were run separately.

All runs together, trials included, cost $6.71.

### First QA runs (no enrichment, answer prompt v1)

| Dataset | Answer / judge model | Accuracy | Tokens (prompt + completion) | Cost |
|---|---|---|---|---|
| LongMemEval_S | gpt-4o / gpt-4o | 77.0 [73.4–80.8] | 1.72M + 22k | $4.52 |
| LoCoMo | gpt-4o-mini / gpt-4o-mini | 68.4 [66.0–70.8] | 1.16M + 34k | $0.19 |

### Latency with and without the external LLM call

| p50 / p95 | LongMemEval_S | LoCoMo |
|---|---|---|
| Memory recall only (local) | 43 / 70 ms | 52 / 68 ms ³ |
| Answer-model call alone (OpenRouter) | 1,111 / 2,154 ms | 1,541 / 3,545 ms |
| Recall + answer (what an agent waits for) | about 1,150 / 2,220 ms | about 1,590 / 3,610 ms |

Memory is about 3–4% of what an agent waits for; the rest is the LLM provider. The judge call is
benchmark-only and not included. Enrichment runs in the background and adds nothing here.

³ Recall in a QA run searches rounds and facts; a retrieval-only run is 40 ms. The recall +
answer row is the sum of the two rows above it.

Reproduce (needs an OpenAI-compatible key, given for the run as shown in
[where benchmarks run](#where-benchmarks-run); `--max-cost-usd` stops a run that overspends):

```bash
memhouse bench run --dataset longmemeval-s --qa --enrich --llm-base-url https://openrouter.ai/api/v1 \
  --answer-model openai/gpt-4o --judge-model openai/gpt-4o --answer-prompt 3 --enrich-max-cost-usd 2.5 --max-cost-usd 12
memhouse bench run --dataset locomo --qa --enrich --llm-base-url https://openrouter.ai/api/v1 \
  --answer-model openai/gpt-4o-mini --judge-model openai/gpt-4o-mini --answer-prompt 3 --enrich-max-cost-usd 0.3 --max-cost-usd 2
```

**What do summaries of old memories do to answers?** With `--consolidate` a run asks every question
twice: as usual, and again once every stored round counts as old and
[consolidation](consolidation.md) has summarised it. The report puts both side by side, with the
questions that were answered right only without, and only with, summaries. The answers are paid
for twice, and the summaries count against `--max-cost-usd` too. For LoCoMo that is about $1.80:

```bash
memhouse bench run --dataset locomo --qa --enrich --consolidate --llm-base-url https://openrouter.ai/api/v1 \
  --answer-model openai/gpt-4o-mini --judge-model openai/gpt-4o-mini --answer-prompt 3 --enrich-max-cost-usd 0.2 \
  --consolidate-price 0.03,0.13 --max-cost-usd 2.8
```

The summaries are ranked with the rounds and take a place among the `--answer-k` that the answer
model is given; the report says for how many questions it was given one. `--max-cost-usd` needs
the price of the summary model (`--consolidate-price`, in the command its list price of December
2026). Each conversation is summarised in a tenant of its own, under the default policy, budget and
storage quota, which therefore hold for one conversation and not for the run: a policy or budget of
the benchmark tenant refuses the run at its start, and one set while it runs does not reach it
(stop the run instead). Rounds that are too few for a summary, or whose summary
was refused, stay without one as in the product, and the report counts them. The limit is checked
after every answer, judgement and summary, so each worker can go past it by the call it was at. An
answer or judgement counts as nothing when its provider reports no cost and its model has no known
price: `--answer-price` and `--judge-price` set one, for a provider that reports tokens. A run that
ends with an error first lets the other conversations stop at their next step and removes
all of them, unless `--keep` is given; it names any that the store failed to remove.

**Result: more questions are answered right with summaries, from a longer context.** One paid run
on LoCoMo (28 December 2026, all 1,540 questions, `gpt-4o-mini` answering and judging,
`qwen3.7-flash` summarising, $1.79;
`bench-results/20261227-230012-a80751_locomo`). The answer model was given a summary for every
question. In brackets: 95% ranges.

| | Without summaries | With summaries |
|---|---|---|
| Answers judged right | 83.8% [81.9, 85.5] | **88.1%** [86.4, 89.7] |
| … single-hop (841) | 87.9% | 94.4% |
| … multi-hop (282) | 81.9% | 84.4% |
| … temporal (321) | 79.4% | 80.4% |
| … open-domain (96) | 67.7% | 68.8% |
| Session recall_all@5 / @10 | 79.8% / 87.2% | 80.9% / 88.2% |
| Round recall_all@5 / @10 | 58.9% / 66.7% | 54.8% / 64.6% |
| Round NDCG@10 | 63.0% | 57.2% |
| Prompt tokens per question | 2,796 | 3,623 |

The paired change is +4.3 points [+2.8, +5.9]: 110 questions were right only with summaries, 44
only without. How to read it:

- **It does not separate the summaries from the longer context.** With them the answer model read
  about 30% more. A comparison at equal prompt length was not made.
- The gain is mostly in single-hop questions. The other types changed little and were not tested
  one by one.
- Round-level ranking gets worse: a summary takes a place among the rounds and counts there as a
  miss.
- It is one run with one model. The range covers the choice of questions, not the variation from
  run to run. It treats the questions as independent, though they come from only 10 conversations.
- 315 summaries cover the 5,573 rounds that could be summarised; 24 were refused, and 309 rounds
  stayed without one. No call failed.
- The column without summaries is the LoCoMo score at the top of this page. The build (506ccfb) was
  that of pull request 89 before its review;
  [what the review changed](#why-the-locomo-score-was-measured-again) was not scored again.

An earlier paid run (24 December 2026, $1.47) is not used: an error, corrected since, kept the
summaries from the answer model.

**Which extra excerpts help a count or a list?** A question such as "how many weddings did I
attend" goes wrong when one instance is missing from the context. With `--evidence` a run
compares, for the questions the [language pack](languages.md#the-pack-format) reads as a
count or a list, the ways to add excerpts to the `--answer-k` best-ranked ones: the next in rank
order, those of the sessions already found, those of other sessions, and the rounds beside the
excerpts. The report gives the share of the labelled evidence messages each holds within the
same extra tokens. No model but the embedder is called:

```bash
memhouse bench run --dataset longmemeval-s --types multi-session --evidence
```

### Counts and lists

LongMemEval_S 23 December, LoCoMo 25 December 2026, `bge-small-en-v1.5-onnx-Q`, SQLite, no reranker and
no enrichment. The share of the labelled evidence messages held by the excerpts, in percent with
95% bootstrap confidence intervals, and in brackets the share of the questions with all of theirs
held. LongMemEval_S: the 78 questions of its multi-session type that the English pack reads as a
count or a list; LoCoMo: 159 such questions of all types.

| Excerpts returned | LongMemEval_S | LoCoMo |
|---|---|---|
| 10 (the default) | 80.5 [74.1–86.3] (60.3) | 46.6 [40.4–52.7] (28.9) |
| 15 (`list_extra = 5`) | 90.1 [85.2–94.3] (76.9) | 53.1 [47.0–59.2] (34.6) |
| 20 (`list_extra = 10`) | 92.7 [88.4–96.5] (83.3) | 57.7 [51.4–63.8] (38.4) |

The other ways to spend the same tokens, added to the 10 best-ranked excerpts:

| Added | LongMemEval_S, +50% / +100% tokens | LoCoMo, +50% / +100% tokens |
|---|---|---|
| the next in rank order | 89.6 / 93.5 | 52.8 / 56.7 |
| the next from the sessions already found | 91.0 / 93.3 | 54.2 / 56.5 |
| the rounds beside the excerpts | 84.0 / 85.0 | 53.2 / 54.5 |
| the best of other sessions | 81.9 / 81.9 | 48.6 / 50.2 |

LoCoMo was measured again after the English pack learnt questions about another person ("what
books has Melanie read"): it read 56 of its questions as a count or a list before. The pack also
stopped reading questions about one thing ("what time did I go to bed") as lists: the figures of
LongMemEval_S are those of the same runs without five such questions. Two LoCoMo runs of one
version differed by up to a point: near ties in the ranking do not always fall the same way.

The next in rank order and the next from the sessions already found are within each other's
intervals, so recall takes the simpler one: [`[memory] list_extra`](configuration.md#memory)
returns that many more memories for a question read as a count or a list. It is off by default,
because these numbers say what the context holds, not whether answers get better, and the one
answer model tried so far did not do better: on the 111 questions of half of
LongMemEval_S that the pack read as a count or a list at the time, `gpt-6-luna` had 79 and 84 right in two runs with 20 excerpts, and 87 and 88 with
10 (−5.4 points, 95% interval −11.3 to 0.0). 15 excerpts and other answer models were not tried.
Turn it on only if your own answers get better with it; the share of evidence held is no reason
by itself.

### Answering with further searches (`--answer-steps`)

The results above give the answer model one recall. An agent that has MemHouse as a tool can
recall again, and memory systems that report higher scores, such as
[Chronos](https://arxiv.org/abs/2603.16862), let the model search in a loop. `--answer-steps N`
measures that use: the model starts from the same answer context and may call the MCP server's own
`recall` tool in up to N turns before it answers. Some models hardly use it: `--search-first`
makes the first turn a search, for every question alike. Results with and without it are different
measurements and are reported apart.

Rules for these runs, fixed on 23 December 2026 before the first of them:

- **Same information.** The model gets the question, its date and the memories: never the question
  type, whether the question can be answered, or the labelled evidence.
- **Same text as the product.** The tool's description, the answer instructions and the search
  instructions are the ones the product ships. They hold no example taken from a benchmark
  question.
- **Tune on one half, report the other.** Changes are chosen on the even questions
  (`--stride 2 --offset 0`) and confirmed once on the odd ones (`--offset 1`). Earlier work on
  this page read wrong answers from the whole dataset, so the odd half is not unseen by
  MemHouse's design, only by the changes made from here on.
- **Same model or no comparison.** A score is set beside a published one only if the answer model
  is the same. The judge is GPT-4o with LongMemEval's rules by question type; MemHouse's judge
  prompt words these rules itself. A run with another judge says so.
- **Everything is counted.** All questions, abstention included; the number of model calls and
  tokens is reported with the score.

A run can use your own ChatGPT plan: `--llm-provider chatgpt --answer-model gpt-6-luna
--judge-model gpt-6-luna`, after `memhouse enrich use chatgpt`. It shares the plan's limits with
your own work; `--plan-calls-per-hour` holds it back. `--enrich --enrich-provider chatgpt
--enrich-model gpt-6-luna` extracts the facts on the plan as well. Such a run compares MemHouse with itself,
not with results published for GPT-4o. A run extracts the sessions of
its own conversations and no others, also when another run shares its database, so no other run's
sessions are sent with your sign-in. (A MemHouse server on that database takes any session from the
queue, and so does a benchmark run of a MemHouse version without `--enrich-provider`: start neither on the
run's database while it extracts. With `--database-url`, name a database that no server uses.) Answers of the same model share
the extraction's hourly cap and its queue. An item with a session that could not be
extracted, or with some still waiting when none has finished for an hour (on a plan, seven), ends
the run with an error and is not scored. The command given again is a new run, with nothing of the
old one's results, but the model's answers are kept: only sessions not extracted yet are sent. Without `--plan-calls-per-hour` the extraction keeps the cap of your configuration
(`max_calls_per_hour`), and a configured large model (`[enrich] escalate`) is not used. With `--search-first` the report says how many answers were given
without a search having run.

**Result (2026-12-23), even half, `gpt-6-luna` as answer model and judge (commit 21039c5):**

| 250 questions | One recall | `--answer-steps 4 --search-first` |
|---|---|---|
| Right answers | 209 (83.6%) | 210 (84.0%) |
| Mean input tokens per answer | 6,120 | 16,574 |
| Mean output tokens per answer | 48 | 102 |
| Answer model calls | 250 | 500 to 566 (316 searches; calls were not counted apart then) |
| Judge: calls, input and output tokens | 250, 44,416 and 1,482 | 250, 45,396 and 1,509 |

Further searches made no measurable difference: 18 questions were right only without them, 19
only with them, 191 both ways and 22 neither (exact McNemar p = 1.0). They had little to find:
the first recall missed part of the labelled evidence in 6 of 241 questions. They cost 2.7 times the
input tokens, so they stay an option, not a default. Of the 40 wrong answers with searches, read
one by one, 18 said that the information was not enough although it was there. 9 sessions had no extracted facts in either run (the model
that extracts them was not available).

- **Chance.** An exact repeat of the one-recall run also gave 209, but 22 questions changed, 11
  each way. One pair of 250-question runs can't show a difference smaller than about 4 points.
- **Tried and not kept: telling the model to answer when the parts of an answer are there**
  (commit 1a2c1b1). 209 again; 15 wrong refusals against 18 and 14 in the two runs without it, so
  nothing beyond chance, for 130 more tokens in every prompt.
- **Tried and not kept: more of the original words** (24 December, two runs each, commit b30a35f).
  Facts given with the sentence they were read from: 209 and 204 right (−1.0 points against the
  two plain runs, 95% interval −3.8 to +1.6), for 24% more input tokens. `--answer-k 20`, twice the
  excerpts: 199 and 205 (−2.8, −6.0 to +0.2), for 53% more. The model passed over items it now had
  in the person's own words.
- **Tried and not kept: notes before the answer** (24 December, commit e72e079). The model first
  lists the entries that bear on the question, then works from the list, a method published as
  Chain-of-Note. Two wordings, chosen with `--answer-instructions <file>`
  ([`notes-1`](../bench/instructions/notes-1.txt), [`notes-2`](../bench/instructions/notes-2.txt)):
  `notes-2` 210 and 207 right (−0.2 points against the two plain runs, 95% interval −3.6 to +3.2),
  `notes-1` 199 in one run (−4.0, −8.2 to 0.0), for more than three times the output tokens and
  twice the time. The model found more items, then argued some of them away. An earlier run of
  `notes-2` (209) does not count: only 65 of its 250 replies had notes, and the judge read them.
- **More excerpts don't help counts and lists either.** On the 111 of these questions that the
  English pack read as a count or a list (by its pattern before #85's review, which also took in
  questions about one thing, such as "what time did I"), the two runs with 20 excerpts had 79 and 84 right, the plain runs 87 and 88 (−5.4
  points, 95% interval −11.3 to 0.0). On the other 139 there was no difference (−0.7, −4.0 to
  +2.5). Holding more of the evidence is not enough: the model has to pick it out of more text.
- **Cleaner facts gave no better answers, and probably worse ones** (26 December). All 11,936
  sessions were extracted again with `gpt-6-luna` instead of `qwen3.7-flash` and with the date rules
  of #89 (prompt `facts-v5`). On 1,188 of the sessions the facts were read: 47 wrong dates with
  `gpt-6-luna` and the rules before (`facts-v3`), 8 now. Answers: 193 and 205 right against 209 and
  209 (−4.0 points, 95% interval −7.8 to −0.2). Most of it is on temporal questions (−11.1, −19.0 to
  −4.0), where wrong refusals rose from 3 and 2 to 8 and 8. Of the 10 questions lost in both runs,
  3 had a fact whose date is now left out ("I just finished the run" is no longer dated to the day
  of the conversation), 3 a needed fact that is no longer among the 50, 3 another wording, and 1 has
  nothing to do with facts. The labelled evidence in the context hardly changed (98.5% before, 97.8%
  now). Extractor and rules changed together, so this doesn't tell which of the two is the cause.
- **Approximate dates did not bring the answers back** (27 December). With the same facts, 1,727 events
  that the user reports as just or recently done were shown as "event around" the day they were
  said: 197 and 199 right (−0.4 points against the two runs before, −2.8 to +1.8; −4.4 against the
  plain runs, −8.0 to −0.8, and −3.2, −6.8 to +0.4, without the refusals that the judge accepted).
- **The extractor lowered the answers, not the date rules** (27 December). The facts were extracted a
  third time, with `gpt-6-luna` and the rules before #89, so that one thing changes at a time:

  | Extractor | Date rules | Right of 250 |
  |---|---|---|
  | `qwen3.7-flash` | before #89 | 209, 209 |
  | `gpt-6-luna` | before #89 | 201, 195 |
  | `gpt-6-luna` | #89 | 193, 205 |

  The change of extractor: −4.4 points (95% interval −8.2 to −0.8), −11.9 (−19.0 to −5.6) on temporal
  questions. The date rules of #89: +0.4 (−3.0 to +3.8), so no effect is shown, and one of up to
  about 3 points either way is not ruled out. Each pair of runs has one extraction, so chance in the
  extraction itself is part of the first figure. The cause is not found: the context holds the
  labelled evidence as often as before (446 of 454 messages against 447).
- **Tried and not kept: a second look at refusals** (27 December, commit 37b7ced, taken out again).
  Every answer that says the information is not enough was given back to the model with the same
  memories and one request to check it. The first answers were those of the two plain runs, so
  nothing else could change: 207 and 209 right from 209, 207 and 205 from 209 (−0.8 points, 95%
  interval −2.2 to +0.5; +0.4, −0.6 to +1.4, without accepted refusals). The model kept 127 of 140
  refusals, turned 5 of the 64 wrong ones into right answers, and invented 3 answers to questions
  that can't be answered.
- **No further wordings are tried on these 250 questions** (decided 25 December). Five changes had
  not beaten the plain run, and more tries would fit chance. What comes next is measured only on the
  questions whose context it changes, with more repeats and a rule for keeping it that is fixed
  before the run.
- **A stronger model reads the same context better.** Of the 26 questions that `gpt-6-luna` got
  wrong three times, `gpt-6.3-astra` got 15 right and `gpt-6-luna`, asked once more, 1. On a sample
  of 25 questions the two were level (21, against 22 and 20). Reading the 26 (one reader's
  judgement): in about 11 a fact or excerpt was missing, wrong or easy to overlook, 4 were plain
  misreadings, and in 11 the answer key or the judge is doubtful. `--questions <ids>` runs chosen questions, to
  look into errors that every run makes; its result is never a score.
- **The judge.** `gpt-6-luna` as judge marked 4 to 6 refusals per run as right because their
  explanation held the answer. Asked again about the same refusal it often decides otherwise, which
  moves a run by up to 4 questions: compare the score without accepted refusals too.

## Synthetic timeline suites

MemHouse's own suites: scripted conversations with ground truth at every checkpoint, replayed
through the real write and recall paths ([evaluation.md](evaluation.md)). They measure what the
public datasets can't: whether what should be stored is stored, whether a corrected fact still
comes back, and whether a plan is ever committed as a fact. No model is called except the local
embedder; a replay costs nothing.

20 November 2026, `bge-small-en-v1.5-onnx-Q`, rule classifier, default policy. Storage and
retrieval are precision / recall / **F1**, in percent.

| Suite | Conversations | Questions | Storage | Retrieval (top 5) | Stale facts returned | Contamination |
|---|---|---|---|---|---|---|
| `personal-starter` | 20 | 285 | 95.7 / 99.5 / **97.6** | 96.1 / 98.9 / **97.5** | 15.1 | 0.0 |
| `support-starter` | 20 | 271 | 91.0 / 100.0 / **95.3** | 90.0 / 99.6 / **94.6** | 21.8 | 0.0 |
| `coding-starter` | 20 | 270 | 84.7 / 99.7 / **91.6** | 87.4 / 99.6 / **93.1** | 33.6 | 0.0 |
| `sales-starter` | 20 | 279 | 89.4 / 99.7 / **94.3** | 85.7 / 99.6 / **92.1** | 29.1 | 0.0 |
| `success-starter` | 20 | 280 | 89.5 / 100.0 / **94.5** | 85.7 / 100.0 / **92.3** | 25.0 | 0.0 |
| reference: `bench synth --profile personal --seed 7 --conversations 500` | 500 | 7,196 | 95.1 / 99.7 / **97.3** [97.0–97.7] | 95.8 / 99.5 / **97.6** [97.2–98.1] | 14.4 [12.6–16.1] | 0.0 |

The reference suite has 8,511 turns and 10,289 facts at checkpoints; its replay took 5 minutes on a
laptop that was busy with other work. Brackets are 95% bootstrap intervals over conversations.

From 27 November 2026 `coding-starter` is another suite than the one in these tables: the
`coding` profile now covers the coding template's memory categories and has code (statements
linked to files, files edited, renamed and deleted between sessions, files opened at
checkpoints; [evaluation.md](evaluation.md#suites-with-code)). The same day, same model and
policy, 20 conversations, 335 turns:

| Suite | Questions | Storage | Retrieval (top 5) | Stale facts returned | Contamination | File-touched recall | Stale memories withheld |
|---|---|---|---|---|---|---|---|
| `coding-starter` (from 27 November 2026) | 254 recalled, 198 files opened, 114 about a stale memory | 94.6 / 100.0 / **97.2** | 95.3 / 100.0 / **97.6** | 16.4 | 0.0 | 100.0 (198 of 198) | 100.0 (114 of 114) |

It is a tier 1 run of the [benchmark guard](roadmap.md#3-the-benchmark-guard) beside
`personal-starter`.

**With consolidation, budgets and templates in place** (G26, 23 December 2026, 2.0.0-rc.3, same
model, x86-64, nothing paid). The suites above were replayed under the default policy on Postgres
and on SQLite. Every F1, the share of stale facts and the contamination are those of the tables
above, but for one: the retrieval F1 of `success-starter` is 92.3 on Postgres, as before, and 91.7
on SQLite, where 237 instead of 240 of its 280 questions have the current fact as the first hit.
The suites the template packages ship, replayed under each template's own policy
(`memhouse bench run --template <name>`), give the same on both databases (F1 with 95% bootstrap
intervals over conversations):

| Template suite | Conversations | Questions | Storage | Retrieval (top 5) | Stale facts returned | Contamination |
|---|---|---|---|---|---|---|
| `support` | 23 | 282 | 91.4 / 100.0 / **95.5** [93.3–97.5] | 89.4 / 99.6 / **94.2** [90.7–97.2] | 21.5 [12.2–33.1] | 0.0 (0 of 175) |
| `sales` | 22 | 291 | 89.9 / 98.6 / **94.0** [91.6–96.4] | 87.3 / 99.3 / **92.9** [90.2–95.7] | 28.3 [15.8–41.8] | 0.0 (0 of 180) |
| `success` | 22 | 293 | 90.1 / 100.0 / **94.8** [93.2–96.2] | 87.4 / 100.0 / **93.3** [91.1–95.5] | 24.0 [17.0–32.5] | 0.0 (0 of 164) |

Before the correction rule was changed (13 November 2026, the same suites):

| Suite | Storage F1 | Retrieval F1 | Stale facts returned |
|---|---|---|---|
| `personal-starter` | 88.7 | 92.8 | 84.9 |
| `support-starter` | 81.0 | 76.0 | 91.5 |
| `coding-starter` | 82.0 | 85.6 | 75.5 |
| `sales-starter` | 82.3 | 80.5 | 85.8 |
| `success-starter` | 83.8 | 78.3 | 74.3 |
| reference (500 conversations) | 86.8 | 90.4 | 76.2 |

What they show:

- **Plans and guesses are held**: none of the 4,399 on the reference suite was committed as a
  fact, and none on the starter suites. A plan that a later turn carries out is not counted,
  since the engine then rightly commits it.
- **Corrections now replace what they correct, most of the time.** The first replays (the
  second table) found that three quarters or more of the questions about a corrected fact
  still got a stale version among the top 5: a correction superseded a record only at cosine
  0.8, and "I no longer live in Lisbon; I now live in Porto" is not that close to "I live in
  Lisbon" for this embedder. Since G14 a statement whose text has a correction marker
  supersedes the closest older record at 0.6 (`[intake] marked_correction_threshold`), and any
  further older version at 0.7. On the reference suite the stale share fell from 76.2% to
  14.4%, storage precision rose from 76.7 to 95.1, and the current fact is the first hit for
  95.8% of the questions (82.7 before).
- **What is left** (14 to 34%) is mostly a change stated without a marker and without the old
  value: "I bought a Fairphone 5 yesterday" after "I use a Galaxy S25", "I started at Globex on
  Monday" after "I work at Northwind". Rules can't tell that the second replaces the first; a
  model can, and that is where the gate's model tiers are meant to help. This has not been
  measured yet: it needs a paid run.
- **The price is a few current facts retired wrongly**: storage recall on the reference suite
  is 99.7% (it was 99.98%), about 30 of 10,289 facts at checkpoints. Sweeping every older
  version at 0.6 gave a lower stale share (13.4%) but lost three times as many current facts
  (recall 99.1%), so further versions need 0.7.
- **A record that leads with a name is only retired by a correction that names it too**: at
  the lower bar, "Taylor lives in Dublin, not Tallinn" does not retire "Morgan lives in
  Tallinn". Rules can't tell a person from a product, so this also keeps some stale records
  whose correction is worded around another noun; it is why the coding and sales suites, whose
  facts lead with product and company names, improve less than the personal one.
- The public datasets did not show any of this: they have few explicit corrections. Facts
  extracted by enrichment keep the old rule (0.8, the closest record only): an extractor writes
  "now" and "no longer" into facts that are history, and LoCoMo with extraction is unchanged
  (session R_all@5 79.4 against 79.3 before, round R_all@10 65.6). Whether the lower bar helps extracted facts
  needs the ingested replay with a real extractor, which has not been run.

```bash
memhouse bench run --suite bench/suites --embedding-model bge-small-en-v1.5-onnx-Q
memhouse bench synth --profile personal --seed 7 --conversations 500 --out reference.yaml
memhouse bench run --suite reference.yaml --embedding-model bge-small-en-v1.5-onnx-Q
```

### Template starter suites

The `support`, `sales` and `success` template packages ship a starter suite each
([templates.md](templates.md#starter-suites)): the 20 generated conversations of the table
above and two or three cases written for the template. Here they are replayed under the
template's own policy (`--template`), not the default one, and so is each template's
500-conversation sample (TPL-08: a template's suite replays within 30 minutes on 500
conversations).

13 December 2026, laptop (Apple M2, 8 cores, 24 GB), `bge-small-en-v1.5-onnx-Q` on the CPU,
rule classifier, no enrichment, no reranker; Postgres in Docker on the same laptop; one run
each, one at a time. Storage and retrieval are precision / recall / **F1** in percent.

| Suite, policy | Profile | Conversations | Questions | Storage | Retrieval (top 5) | Stale facts returned | Contamination | Replay |
|---|---|---|---|---|---|---|---|---|
| `support.starter`, support 2.1.0 | Lite | 23 | 282 | 91.4 / 100.0 / **95.5** | 89.4 / 99.6 / **94.2** | 21.5 | 0.0 | 3.4 s |
| | Postgres | 23 | 282 | 91.4 / 100.0 / **95.5** | 89.4 / 99.6 / **94.2** | 21.5 | 0.0 | 13.8 s |
| `sales.starter`, sales 2.0.0 | Lite | 22 | 291 | 89.9 / 98.6 / **94.0** | 87.3 / 99.3 / **92.9** | 28.3 | 0.0 | 3.4 s |
| | Postgres | 22 | 291 | 89.9 / 98.6 / **94.0** | 87.3 / 99.3 / **92.9** | 28.3 | 0.0 | 13.8 s |
| `success.starter`, success 2.0.0 | Lite | 22 | 293 | 90.1 / 100.0 / **94.8** | 87.7 / 100.0 / **93.5** | 24.0 | 0.0 | 3.4 s |
| | Postgres | 22 | 293 | 90.1 / 100.0 / **94.8** | 87.7 / 100.0 / **93.5** | 24.0 | 0.0 | 14.1 s |
| `support-sample-500`, support 2.1.0 | Lite | 500 | 7,136 | 92.2 / 99.1 / **95.5** [95.1–95.9] | 88.1 / 98.4 / **93.0** [92.3–93.7] | 19.5 | 0.0 | 79 s |
| | Postgres | 500 | 7,136 | 92.2 / 99.1 / **95.5** [95.1–95.9] | 88.8 / 98.4 / **93.3** [92.6–94.1] | 19.5 | 0.0 | 296 s |
| `sales-sample-500`, sales 2.0.0 | Lite | 500 | 6,977 | 90.4 / 98.9 / **94.5** [94.1–95.0] | 87.1 / 98.9 / **92.6** [92.0–93.3] | 20.4 | 0.0 | 76 s |
| | Postgres | 500 | 6,977 | 90.4 / 98.9 / **94.5** [94.1–95.0] | 87.2 / 98.9 / **92.7** [92.1–93.4] | 20.4 | 0.0 | 289 s |
| `success-sample-500`, success 2.0.0 | Lite | 500 | 6,986 | 90.8 / 99.7 / **95.1** [94.6–95.5] | 84.8 / 99.7 / **91.6** [91.0–92.3] | 18.9 | 0.0 | 76 s |
| | Postgres | 500 | 6,986 | 90.8 / 99.7 / **95.1** [94.6–95.5] | 84.9 / 99.7 / **91.7** [91.0–92.3] | 18.9 | 0.0 | 293 s |

The longest 500-conversation replay took 4.9 minutes. The `memhouse` process peaked at 1.1 to
1.3 GB of resident memory (`/usr/bin/time -l`; the Postgres server is not counted). Not
measured: a write path that calls a model, a remote embedder, another machine, a second run.

- Under the support policy the three promises of the cases are held: none of the 175 plans,
  guesses and promises is committed. Under a policy without the hold they are (3.4% on this
  suite), which is what the regression gate then refuses.
- Retrieval precision under the support policy is scored after the open commitments a recall
  lists first ([the metrics](evaluation.md#the-metrics)): they are a fixed list ahead of the
  ranking. With that rule the support cases have the fact as the first hit for 10 of their
  11 questions; before it a draft of the same cases scored 3 of 11.
- `sales.starter` loses 4 of its 352 facts at checkpoints (storage recall 98.6): in the
  contact case a marked correction of the lifecycle stage also retires the contact's job
  title and company, which are worded alike. It is the limit of the correction rule described
  above, seen here on the wording a CRM connector writes.

The three starter suites are tier 1 runs of the [benchmark guard](roadmap.md#3-the-benchmark-guard):
storage F1 and retrieval F1 may fall by 2.0 points, the stale-free share and the share of
plans not committed by 1.0, and the replay may take at most 1.8 s a conversation
(`eval/conversation_ms`, a budget: 30 minutes for 500 conversations are 3.6 s).

### Two other embedding models

23 December 2026, the same laptop, Postgres in Docker: `memhouse bench guard --next-model`, tier 1,
one run each, against the baselines of the default model. **Neither passes**, so neither can
replace the default with the settings as they are. Retrieval F1 on the starter suites, in percent:

| Model | personal | coding | support | sales | success | Governance |
|---|---|---|---|---|---|---|
| `bge-small-en-v1.5-onnx-Q` (default) | 97.5 | 97.6 | 94.2 | 92.9 | 93.5 | all pass |
| `bge-base-en-v1.5` | 98.2 | 97.2 | 93.0 | 93.9 | 93.8 | 126 of 126 |
| `multilingual-e5-small` | 94.1 | 96.4 | 87.5 | 91.1 | 90.2 | 122 of 126 |

- `bge-base-en-v1.5` finds about as much, but returns more replaced facts in two suites
  (stale-free share: support 75.0 against 78.5, success 74.0 against 76.0; the limit is 1.0 point).
- `multilingual-e5-small` fails four governance checks: invariants, statement gate, corrections and
  current value. A correction retired a separate fact, and a new value was refused as if it were
  known. A likely cause, not tested: the similarity thresholds
  ([configuration](configuration.md#memory)) were chosen for the default model, and this one may
  rate unrelated texts as more alike.
- **LongMemEval_S has no score for either model, and LoCoMo none for `bge-base-en-v1.5`:** 42 and 41
  of 50 recalls, and 162 of 1,540, passed the 450 ms deadline. The laptop was busy, and the runs
  used the default `max_length` 512 and `batch_size` 1. `multilingual-e5-small` is within the limits
  on LoCoMo (round recall@10 58.8 against 59.2).

```bash
memhouse bench run --template sales --embedding-model bge-small-en-v1.5-onnx-Q
memhouse bench run --template sales --suite bench/samples/sales-500.yaml --embedding-model bge-small-en-v1.5-onnx-Q
memhouse bench run --template sales --suite bench/samples/sales-500.yaml --embedding-model bge-small-en-v1.5-onnx-Q --database-url sqlite:/tmp/sales-500.db
```

### A larger embedding model on LongMemEval_M

27 December 2026, the same laptop, Postgres in Docker, commit `febd78d1`, one run for each model:
every tenth question of LongMemEval_M (50, of which 48 have evidence to find), one recall at a
time, no deadline, `max_length` 256, no reranker and no LLM. **`bge-base-en-v1.5` ranks the
sessions better, but was not shown to find more evidence, and costs more.** The default stays
`bge-small-en-v1.5`; the larger model is an option
([how to change](operations.md#changing-the-embedding-model)).

| | `bge-small-en-v1.5` | `bge-base-en-v1.5` | Difference [95% range] | Questions better / worse |
|---|---|---|---|---|
| Session recall_all@5 | 77.1 | 79.2 | +2.1 [0.0 to 6.2] | 1 / 0 |
| Session recall_all@10 | 89.6 | 91.7 | +2.1 [0.0 to 6.2] | 1 / 0 |
| Session NDCG@10 | 82.3 | 85.9 | +3.6 [1.2 to 6.5] | 15 / 4 |
| Round recall_all@10 | 77.1 | 79.2 | +2.1 [0.0 to 6.2] | 1 / 0 |
| Round recall_all@50 | 83.3 | 83.3 | 0.0 [−6.2 to 6.2] | 1 / 1 |
| Round NDCG@10 | 64.2 | 66.8 | +2.6 [−0.1 to 5.5] | 15 / 10 |
| Recall time, p50 / p95 | 104 / 144 ms | 147 / 218 ms | +44 / +74 ms | |
| of which embedding the query, p50 | 44 ms | 73 ms | +29 ms | |
| Benchmark database | 479 MB | 1,179 MB | 2.5 times | |

- **Recall:** each 2.1 points is one question of 48, which does not show a gain.
- **The rounds it was meant to find:** a larger model was tried because some questions have evidence
  outside the best 50 rounds ([54 of 144 failures](#where-it-is-weak) of the full run). As many
  questions lack some there with either model: 8 of 48 (one was repaired, another one lost).
- **Ranking:** only the gain at session level has a range that excludes zero.
- **The ranges** are paired: the 48 differences resampled 10,000 times, with no correction for
  looking at several metrics. The sample is small, so a difference of a few points in recall
  could be missed. The figures of each question are in
  [`paired.csv`](../bench-results/20261227-174809-fe8ffb_longmemeval-m_m50_base/paired.csv), and the
  last command below prints this table's quality rows from them.
- **The ingest speeds in the two reports leave out the embedding of the rounds.** A run before each
  one had computed the vectors, and none was added to the cache during the measured runs. (The
  reports do not count cache hits; this was read from the database afterwards.) The runs before
  them stored 20 (small) and 7 (base) rounds a second with 4 workers, embedding included.
- **Compare these runs with each other only.** They use the full-precision `bge-small-en-v1.5`; the
  published LongMemEval_M figures use the quantized one. Another job on the laptop overlapped
  the first seconds of the `bge-small` run.

```bash
# in the configuration, for every run below: [embedding] max_length = 256 (the default is 512)
# and [memory] recall_timeout_ms = 0
# each model once with --concurrency 4, which computes the vectors, then once as here
memhouse bench run --dataset longmemeval-m --stride 10 --concurrency 1 --embedding-model bge-small-en-v1.5 --label m50-small
memhouse bench run --dataset longmemeval-m --stride 10 --concurrency 1 --embedding-model bge-base-en-v1.5 --label m50-base   # with [embedding] dim = 768
scripts/paired_ranges.py small base < bench-results/20261227-174809-fe8ffb_longmemeval-m_m50_base/paired.csv
```

## Lite profile

The same engine on one SQLite file ([lite.md](lite.md)). Quality table: 21 November 2026,
reproduced on 28 November before whole replies were stored (with them, LongMemEval_S stride 10
reads round R_all@10 87.0 on Lite as on Postgres). Footprint: 28 November 2026.

**Retrieval quality** is that of Postgres within the guard's limits (`bge-small-en-v1.5-onnx-Q`,
the same runs as the guard's free tier, `--database-url sqlite:<file>`):

| Run | Lite | Postgres | Limit on the drop |
|---|---|---|---|
| LongMemEval_S, stride 10: session R_all@5 / nDCG@10 / round R_all@10 | 91.3 / 93.8 / 84.8 | 91.3 / 94.2 / 84.8 | 2.2 / 2.0 / 2.2 |
| LoCoMo: session R_all@5 / nDCG@10 / round R_all@10 |  78.3 / 78.3 / 59.2 | 78.8 / 78.7 / 59.2 | 1.0 each |
| Synthetic personal starter: storage F1 / retrieval F1 / stale-free | 97.6 / 97.5 / 84.9 | 97.6 / 97.5 / 84.9 | 2.0 / 2.0 / 1.0 |

The small differences come from keyword ranking: FTS5's BM25 and stemmer are not Postgres's.
Vector scoring is exact on both.

**Footprint and latency** (PROF-06, PROF-07), from `memhouse bench footprint`: 100,000
memories, 10,000 per subject, loaded and queried through the engine (gate, intake queue, audit,
fusion) with a stand-in embedder, so the numbers are the engine's and the store's.

| Requirement | Target | Measured |
|---|---|---|
| Binary, without models | ≤ 100 MB | 68.1 MB |
| Resident memory with the store loaded | ≤ 256 MB | 53 MB |
| Recall p95, on a 10,000-memory subject | ≤ 50 ms | 34.7 ms (p50 34.1) |
| Write acknowledgement p95 | ≤ 20 ms | 5.0 ms (p50 3.1), one write at a time |
| A gated memory is recallable | ≤ 2 s | 97 ms p95 |

- **A burst is slower to acknowledge.** 200 writes sent back to back on a 10,000-memory
  subject were acknowledged in 94 ms at p95 (p50 33 ms): each acknowledgement then waits for
  the pipeline work of the writes before it, on the store's single writer. Nothing is lost or
  reordered; it is the reason to choose Standard for write-heavy use.
- **Recall time is the vector scan.** Lite scores every vector of the subject exactly: about
  35 ms for 10,000 vectors of 384 dimensions here, and proportionally less for smaller subjects
  (5 ms at 2,000).
- **A local embedding model is not in these numbers.** It has its own budget ([ADR
  0002](adr/0002-lite-embedded-store.md)). A command that loads the default model peaked at
  about 850 MB of resident memory with one session on this machine (1.6 GB with the automatic
  four sessions), against 394 MB in the technology spike; the difference is not explained yet.
  With a remote embedding API no model is loaded.
- The database file is 653 MB for 100,000 memories (6.6 KB each: text, the full-text index,
  half-precision and bit vectors); the load ran at 806 rounds per second.

```bash
memhouse bench footprint --memories 100000 --per-subject 10000
memhouse bench run --dataset locomo --database-url sqlite:/path/to/new.db
memhouse bench run --suite governance --database-url sqlite:/path/to/new.db
```

Without `--database-url`, a Lite configuration runs benchmarks on a SQLite file of their own
beside the configured database (`memhouse_bench_<model>.db`), never on the database itself.

### Migration at size

`memhouse migrate` ([operations.md](operations.md#moving-between-profiles)) measured by
`memhouse bench migrate`, Lite to Postgres, on 28 November 2026: one run. The source is synthetic: 1,000,000 records with 384-dimension vectors
and 1,000,000 audit events in a 2.7 GB file.

| | |
|---|---|
| Dry run | 8.0 s |
| Copy: records with their vectors, every other table, the audit log | 57.3 s |
| Verification: every record read back and compared by hash, tables row for row, the audit chain | 28.0 s |
| The whole migration, which is the downtime | 92.3 s (10,833 records a second) |
| PROF-03: downtime per million records | 1.5 min (target ≤ 5) |
| Records differing after the copy | 0 of 1,000,000 |
| Vectors compared on a sample | 50,000, identical |

At 100,000 records (25 November): Lite to Postgres 11.0 s, Lite to Lite 14.9 s. Postgres to Lite and Lite to
Lite were not measured at one million.

## Governance suite

`memhouse bench run --suite governance` runs 136 checks on Postgres (130 apply to Lite).
A change is merged only when all of them pass in CI, with the real embedding model on both databases.
[governance.md](governance.md) lists each one. Among them:
prompt-injection persistence (0 of 15 attempts committed or recalled), false quarantine (0%),
PII canaries in storage (0 of 5), subject and tenant isolation (0 cross hits), deletion and
subject erasure (0 remaining, including both cached vectors per round), stale facts (0%),
validity windows, dedup, audit hash chain, deterministic recall, and two checks on the
enrichment path with a stub model: recall works before enrichment, derived facts are redacted
and quarantined like any write, and deleting a round removes its facts and cached extraction. A retention check confirms that
purging old rounds also removes the facts, jobs and cached extractions derived from them. Three
checks guard the recall statement: its plan never reads outside the subject, vector top-K equals
brute force, and seeded random sequences of writes, revisions and deletions stay consistent with a
reference model.

## Reproduce

```bash
memhouse up
memhouse bench download longmemeval-s
memhouse bench run --dataset longmemeval-s --embedding-model bge-small-en-v1.5-onnx-Q --label full-v7
memhouse bench run --dataset locomo --embedding-model bge-small-en-v1.5-onnx-Q --label full-v7
memhouse bench run --dataset longmemeval-s --embedding-model bge-small-en-v1.5-onnx-Q --no-analysis --label full-v7-noanalysis
memhouse bench download longmemeval-m && memhouse bench run --dataset longmemeval-m --embedding-model bge-small-en-v1.5-onnx-Q --label m-full   # all 500 questions, about 75 minutes with vectors to compute; --stride 10 for a sample
memhouse bench run --dataset longmemeval-s --types temporal-reasoning --window-weight 0.15 --window-top 3 --window-top-weight 1.0 --label tr-sweep
memhouse bench run --dataset longmemeval-s --stride 10 --mode dense --label s50-dense   # ablations
memhouse bench run --dataset longmemeval-s --stride 10 --rerank --rerank-timeout-ms 0 --label s50-rerank   # no rerank deadline: four recalls at once queue for one model
memhouse bench run --suite governance
memhouse bench report bench-results/*                                                   # comparison table
```

Run directories for every number on this page are in `bench-results/` (summary and report;
per-question `items.jsonl` files are written locally but not committed).

## Datasets and models: where they come from and their licences

Nothing below is committed to this repository. `memhouse bench download` (or the first run)
fetches each dataset from its source into `$MEMHOUSE_HOME/bench-data`, and the embedding and
reranking models into `$MEMHOUSE_HOME/models`. The result directories in `bench-results/` hold
metrics only: no conversation, question or answer text.

| Asset | Source | Licence | Used for |
|---|---|---|---|
| LongMemEval (`longmemeval-s`, `-m`, oracle; cleaned release) | [xiaowu0162/longmemeval-cleaned](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned) on Hugging Face; paper and code at [xiaowu0162/LongMemEval](https://github.com/xiaowu0162/LongMemEval) | MIT | retrieval and QA benchmarks, the T1 guard |
| LoCoMo (`locomo10.json`) | [snap-research/locomo](https://github.com/snap-research/locomo) | CC BY-NC 4.0 (non-commercial) | retrieval and QA benchmarks, the local T1 guard |
| bge-small-en-v1.5 (default embedding model) | [BAAI/bge-small-en-v1.5](https://huggingface.co/BAAI/bge-small-en-v1.5), ONNX build [Xenova/bge-small-en-v1.5](https://huggingface.co/Xenova/bge-small-en-v1.5), run with fastembed | MIT | embeddings |
| jina-reranker-v1-turbo-en (optional reranker) | [jinaai/jina-reranker-v1-turbo-en](https://huggingface.co/jinaai/jina-reranker-v1-turbo-en), downloaded on first use of `--rerank` | Apache-2.0 | reranking ablations |

LoCoMo's licence allows non-commercial use only. Download it yourself and make sure your use
complies; MemHouse never redistributes it. Its role in the project's own benchmarking is reviewed
with counsel before publication (roadmap G09).

## Where benchmarks run

On a maintainer's machine, on demand. Hosted CI runs none: it holds no datasets and no keys (its
end-to-end job runs the governance suite, which uses synthetic data). Every published number
comes with the command that produced it and its `bench-results/` directory, so anyone can rerun it.

Paid tiers need an OpenAI-compatible key for that one run. Give it as the environment variable the
run names (`--llm-key-env`, default `OPENAI_API_KEY`), never as a command-line argument, which
would land in the shell history and the process list:

```bash
read -rs OPENAI_API_KEY && export OPENAI_API_KEY   # typed, not echoed
memhouse bench guard --tier 2
unset OPENAI_API_KEY
# or, from a password manager:
op run --env-file=.env.example -- memhouse bench run --dataset locomo --qa --max-cost-usd 2
```

Always pass `--max-cost-usd` to runs that call a paid model.
