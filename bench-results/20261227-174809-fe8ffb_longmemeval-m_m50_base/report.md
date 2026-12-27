# MemHouse benchmark: longmemeval-m — m50-base

Run `20261227-174809-fe8ffb` · 2026-12-27 17:48 UTC · 337 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.3 |
| Embedder | `local:Xenova/bge-base-en-v1.5` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=10 offset=0 types=all |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

50 questions, 48 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 79.2 [66.7–89.6] | 22.9 [12.5–35.4] | 79.2 [66.7–89.6] |
| 3 | 93.8 [85.4–100.0] | 70.8 [58.3–83.3] | 82.1 [73.8–89.5] |
| 5 | 95.8 [89.6–100.0] | 79.2 [66.7–89.6] | 83.2 [75.6–90.1] |
| 10 | 97.9 [93.8–100.0] | 91.7 [83.3–97.9] | 85.9 [78.7–91.9] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 52.1 [37.5–66.7] | 16.7 [6.2–29.2] | 52.1 [37.5–66.7] |
| 3 | 77.1 [64.6–89.6] | 45.8 [31.2–60.4] | 57.3 [46.1–68.1] |
| 5 | 91.7 [83.3–97.9] | 60.4 [45.8–75.0] | 63.0 [53.7–71.8] |
| 10 | 91.7 [83.3–97.9] | 79.2 [66.7–89.6] | 66.8 [57.9–75.2] |
| 30 | 93.8 [85.4–100.0] | 83.3 [72.9–91.7] | 68.1 [59.4–76.4] |
| 50 | 93.8 [85.4–100.0] | 83.3 [72.9–91.7] | 68.5 [60.1–76.4] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 7 | 85.7 [57.1–100.0] | 100.0 [100.0–100.0] | – |
| multi-session | 13 | 61.5 [30.8–84.6] | 92.3 [76.9–100.0] | – |
| single-session-assistant | 6 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| single-session-preference | 3 | 66.7 [0.0–100.0] | 66.7 [0.0–100.0] | – |
| single-session-user | 6 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| temporal-reasoning | 13 | 76.9 [53.8–100.0] | 84.6 [61.5–100.0] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 147.4 ms · p95 218.4 ms · p99 247.5 ms · n=50 |
| — of which SQL hybrid search (Postgres) | p50 69.1 ms · p95 103.0 ms · p99 107.8 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 73.2 ms · p95 132.9 ms |
| Ingest | 122503 rounds, 375 rounds/s with 1 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-m)** | session | **79.2** | **83.2** | **91.7** | **85.9** |
| **MemHouse (this run, longmemeval-m)** | round | **60.4** | **63.0** | **79.2** | **66.8** |
| BM25 | session | 63.4 | 51.6 | 71.0 | 54.0 |
| Contriever | session | 72.3 | 63.4 | 82.3 | 66.3 |
| Stella V5 1.5B | session | 72.0 | 59.4 | 79.4 | 61.5 |
| Contriever + fact keys (LLM-extracted) | session | 76.2 | 63.2 | 86.2 | 65.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | session | 73.2 | 52.0 | 86.2 | 55.2 |
| BM25 | round | 47.2 | 35.2 | 53.8 | 37.2 |
| Contriever | round | 58.9 | 45.4 | 74.7 | 49.5 |
| Stella V5 1.5B | round | 66.0 | 49.8 | 78.4 | 52.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | round | 64.4 | 49.8 | 78.4 | 53.6 |

Published search latencies (Mem0 paper, LoCoMo, hosted services incl. network): Mem0 p50 148 / p95 200 ms; Mem0 graph p50 476 / p95 657 ms; Zep (measured by Mem0) p50 513 / p95 778 ms; A-Mem p50 668 / p95 1485 ms; LangMem p50 17990 / p95 59820 ms.

