# MemHouse benchmark: longmemeval-m — refresh-full-m

Run `20261128-041141-7e5030` · 2026-11-28 04:11 UTC · 1011 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

500 questions, 470 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 71.7 [67.7–75.7] | 23.8 [20.2–27.9] | 71.7 [67.7–75.7] |
| 3 | 88.5 [85.5–91.5] | 62.8 [58.3–67.2] | 73.7 [70.6–76.8] |
| 5 | 91.9 [89.4–94.5] | 74.5 [70.4–78.5] | 77.4 [74.4–80.1] |
| 10 | 94.5 [92.3–96.4] | 84.7 [81.3–87.9] | 80.2 [77.6–82.7] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 47.7 [43.0–52.1] | 18.7 [15.3–22.3] | 47.7 [43.0–52.1] |
| 3 | 72.3 [68.3–76.4] | 39.6 [35.1–44.3] | 52.2 [48.5–55.6] |
| 5 | 82.6 [78.9–86.0] | 55.1 [50.4–59.8] | 58.3 [54.8–61.6] |
| 10 | 88.7 [85.7–91.5] | 69.4 [65.1–73.4] | 62.5 [59.4–65.6] |
| 30 | 94.7 [92.6–96.6] | 83.4 [80.0–86.8] | 65.8 [62.9–68.5] |
| 50 | 96.0 [94.0–97.7] | 88.5 [85.5–91.5] | 66.6 [63.7–69.3] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 72 | 87.5 [79.2–94.4] | 98.6 [95.8–100.0] | – |
| multi-session | 121 | 58.7 [50.4–66.9] | 76.0 [68.6–83.5] | – |
| single-session-assistant | 56 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| single-session-preference | 30 | 56.7 [36.7–73.3] | 70.0 [53.3–86.7] | – |
| single-session-user | 64 | 95.3 [89.1–100.0] | 96.9 [92.2–100.0] | – |
| temporal-reasoning | 127 | 64.6 [55.9–73.2] | 75.6 [67.7–82.7] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 72.4 ms · p95 115.2 ms · p99 128.0 ms · n=500 |
| — of which SQL hybrid search (Postgres) | p50 49.4 ms · p95 88.5 ms · p99 107.5 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 18.6 ms · p95 28.1 ms |
| Ingest | 1227278 rounds, 1234 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-m)** | session | **74.5** | **77.4** | **84.7** | **80.2** |
| **MemHouse (this run, longmemeval-m)** | round | **55.1** | **58.3** | **69.4** | **62.5** |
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

