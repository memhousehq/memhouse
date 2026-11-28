# MemHouse benchmark: longmemeval-m — refresh-m-tr-noanalysis

Run `20261128-051634-730bd3` · 2026-11-28 05:16 UTC · 294 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | off |
| Selection | limit=all stride=1 offset=0 types=temporal-reasoning |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

133 questions, 127 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 67.7 [59.1–75.6] | 5.5 [1.6–10.2] | 67.7 [59.1–75.6] |
| 3 | 85.0 [78.7–91.3] | 52.0 [43.3–60.6] | 67.1 [60.4–73.4] |
| 5 | 86.6 [80.3–92.1] | 64.6 [55.9–72.4] | 71.3 [64.7–77.1] |
| 10 | 91.3 [85.8–96.1] | 75.6 [67.7–82.7] | 74.9 [68.8–80.3] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 40.9 [32.3–49.6] | 4.7 [1.6–8.7] | 40.9 [32.3–49.6] |
| 3 | 66.9 [58.3–74.8] | 28.3 [21.3–36.2] | 43.7 [37.4–50.2] |
| 5 | 75.6 [67.7–82.7] | 47.2 [38.6–55.9] | 50.8 [44.4–57.2] |
| 10 | 82.7 [75.6–89.0] | 59.8 [50.4–68.5] | 55.1 [48.9–61.2] |
| 30 | 87.4 [81.1–92.9] | 77.2 [70.1–84.3] | 58.5 [52.7–64.1] |
| 50 | 89.8 [84.3–94.5] | 83.5 [76.4–89.8] | 59.5 [54.0–65.0] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| temporal-reasoning | 127 | 64.6 [55.9–72.4] | 75.6 [67.7–82.7] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 73.1 ms · p95 108.2 ms · p99 117.3 ms · n=133 |
| — of which SQL hybrid search (Postgres) | p50 49.0 ms · p95 77.7 ms · p99 90.2 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 20.4 ms · p95 28.1 ms |
| Ingest | 325521 rounds, 1156 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-m)** | session | **64.6** | **71.3** | **75.6** | **74.9** |
| **MemHouse (this run, longmemeval-m)** | round | **47.2** | **50.8** | **59.8** | **55.1** |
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

