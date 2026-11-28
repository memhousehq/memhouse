# MemHouse benchmark: longmemeval-m — g38-final-m

Run `20261128-153820-d00062` · 2026-11-28 15:38 UTC · 1111 s wall time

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
| 1 | 72.8 [68.7–76.6] | 24.0 [20.4–28.1] | 72.8 [68.7–76.6] |
| 3 | 88.5 [85.5–91.3] | 64.0 [59.8–68.7] | 74.2 [71.0–77.4] |
| 5 | 91.3 [88.7–93.8] | 73.6 [69.8–77.7] | 77.5 [74.5–80.3] |
| 10 | 95.1 [93.0–97.0] | 84.3 [80.9–87.4] | 80.4 [77.9–82.9] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 48.5 [44.0–53.2] | 18.9 [15.5–22.6] | 48.5 [44.0–53.2] |
| 3 | 72.1 [68.1–76.2] | 39.4 [34.9–44.0] | 52.0 [48.5–55.8] |
| 5 | 81.9 [78.5–85.5] | 54.0 [49.1–58.7] | 57.7 [54.4–61.2] |
| 10 | 89.1 [86.4–91.9] | 70.0 [66.0–74.3] | 62.5 [59.5–65.6] |
| 30 | 94.7 [92.6–96.6] | 84.0 [80.6–87.2] | 65.7 [62.9–68.5] |
| 50 | 95.7 [93.8–97.4] | 88.1 [85.1–90.9] | 66.3 [63.7–69.1] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 72 | 88.9 [80.6–95.8] | 100.0 [100.0–100.0] | – |
| multi-session | 121 | 56.2 [47.1–65.3] | 71.1 [62.8–78.5] | – |
| single-session-assistant | 56 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| single-session-preference | 30 | 56.7 [40.0–73.3] | 80.0 [63.3–93.3] | – |
| single-session-user | 64 | 92.2 [85.9–98.4] | 96.9 [92.2–100.0] | – |
| temporal-reasoning | 127 | 64.6 [56.7–73.2] | 75.6 [67.7–82.7] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 90.5 ms · p95 147.2 ms · p99 168.3 ms · n=500 |
| — of which SQL hybrid search (Postgres) | p50 65.5 ms · p95 119.9 ms · p99 142.6 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 18.9 ms · p95 27.9 ms |
| Ingest | 1227278 rounds, 1124 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-m)** | session | **73.6** | **77.5** | **84.3** | **80.4** |
| **MemHouse (this run, longmemeval-m)** | round | **54.0** | **57.7** | **70.0** | **62.5** |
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

