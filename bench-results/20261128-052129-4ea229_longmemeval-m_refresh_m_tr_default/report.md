# MemHouse benchmark: longmemeval-m — refresh-m-tr-default

Run `20261128-052129-4ea229` · 2026-11-28 05:21 UTC · 288 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=temporal-reasoning |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

133 questions, 127 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 66.9 [58.3–74.8] | 4.7 [1.6–8.7] | 66.9 [58.3–74.8] |
| 3 | 85.8 [78.7–92.1] | 52.8 [44.1–62.2] | 67.2 [60.8–73.2] |
| 5 | 86.6 [80.3–92.9] | 64.6 [55.9–73.2] | 71.1 [64.7–76.9] |
| 10 | 90.6 [85.0–95.3] | 75.6 [67.7–82.7] | 74.4 [68.6–79.8] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 40.2 [31.5–48.8] | 3.9 [0.8–7.1] | 40.2 [31.5–48.8] |
| 3 | 67.7 [59.1–75.6] | 29.1 [21.3–37.0] | 43.8 [37.7–50.0] |
| 5 | 77.2 [69.3–84.3] | 48.0 [39.4–56.7] | 51.0 [44.7–57.0] |
| 10 | 84.3 [77.2–90.6] | 60.6 [52.0–69.3] | 55.5 [49.6–61.3] |
| 30 | 87.4 [81.1–92.9] | 78.0 [70.1–85.0] | 58.5 [52.7–64.0] |
| 50 | 89.8 [84.3–94.5] | 83.5 [77.2–89.8] | 59.5 [54.0–64.8] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| temporal-reasoning | 127 | 64.6 [55.9–73.2] | 75.6 [68.5–83.5] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 78.6 ms · p95 131.5 ms · p99 186.3 ms · n=133 |
| — of which SQL hybrid search (Postgres) | p50 53.1 ms · p95 92.7 ms · p99 149.9 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 20.4 ms · p95 32.0 ms |
| Ingest | 325521 rounds, 1178 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-m)** | session | **64.6** | **71.1** | **75.6** | **74.4** |
| **MemHouse (this run, longmemeval-m)** | round | **48.0** | **51.0** | **60.6** | **55.5** |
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

