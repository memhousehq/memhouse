# MemHouse benchmark: longmemeval-s — refresh-tr-top3

Run `20261128-033153-8d1c89` · 2026-11-28 03:31 UTC · 29 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=temporal-reasoning |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

133 questions, 127 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 86.6 [80.3–92.1] | 9.4 [4.7–15.0] | 86.6 [80.3–92.1] |
| 3 | 93.7 [89.0–97.6] | 74.8 [66.9–81.9] | 86.4 [81.2–91.1] |
| 5 | 96.1 [92.1–99.2] | 83.5 [77.2–89.8] | 88.4 [84.0–92.6] |
| 10 | 98.4 [96.1–100.0] | 90.6 [85.0–95.3] | 89.8 [85.9–93.4] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 52.0 [43.3–60.6] | 7.9 [3.9–12.6] | 52.0 [43.3–60.6] |
| 3 | 78.0 [70.9–84.3] | 40.9 [32.3–49.6] | 55.9 [49.5–62.2] |
| 5 | 86.6 [80.3–92.1] | 63.0 [54.3–70.9] | 63.1 [57.2–68.8] |
| 10 | 90.6 [85.0–95.3] | 79.5 [72.4–85.8] | 67.6 [62.2–72.7] |
| 30 | 96.9 [93.7–99.2] | 95.3 [91.3–98.4] | 70.8 [66.3–75.2] |
| 50 | 97.6 [94.5–100.0] | 96.9 [93.7–99.2] | 71.0 [66.6–75.4] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| temporal-reasoning | 127 | 83.5 [77.2–89.8] | 90.6 [85.0–95.3] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 34.6 ms · p95 46.2 ms · p99 51.0 ms · n=133 |
| — of which SQL hybrid search (Postgres) | p50 11.8 ms · p95 18.0 ms · p99 22.2 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 19.5 ms · p95 27.2 ms |
| Ingest | 33017 rounds, 1252 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-s)** | session | **83.5** | **88.4** | **90.6** | **89.8** |
| **MemHouse (this run, longmemeval-s)** | round | **63.0** | **63.1** | **79.5** | **67.6** |
| BM25 | session | 63.4 | 51.6 | 71.0 | 54.0 |
| Contriever | session | 72.3 | 63.4 | 82.3 | 66.3 |
| Stella V5 1.5B | session | 72.0 | 59.4 | 79.4 | 61.5 |
| Contriever + fact keys (LLM-extracted) | session | 76.2 | 63.2 | 86.2 | 65.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | session | 73.2 | 52.0 | 86.2 | 55.2 |
| BM25 | round | 47.2 | 35.2 | 53.8 | 37.2 |
| Contriever | round | 58.9 | 45.4 | 74.7 | 49.5 |
| Stella V5 1.5B | round | 66.0 | 49.8 | 78.4 | 52.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | round | 64.4 | 49.8 | 78.4 | 53.6 |

## Reference: published answer accuracy on longmemeval-s

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| Full context (no memory system) | 60.2 | GPT-4o | [Zep paper](https://arxiv.org/abs/2501.13956) |
| Zep | 71.2 | GPT-4o | [vendor](https://arxiv.org/abs/2501.13956) |
| Bedrock AgentCore memory | 77.0 | GPT-4o | [Redis re-run](https://redis.io/resources/agent-memory-benchmark-report/) |
| MemOS | 77.8 | GPT-4o-mini | [vendor](https://huggingface.co/datasets/MemTensor/MemOS_eval_result) |
| Emergence (fast) | 81.3 | GPT-4o | [Redis re-run](https://redis.io/resources/agent-memory-benchmark-report/) |
| Supermemory | 81.6 | GPT-4o | [vendor](https://supermemory.ai/research) |
| Hindsight | 83.6 | GPT-OSS-20B answer, GPT-OSS-120B judge | [vendor](https://arxiv.org/abs/2512.12818) |
| Mastra Observational Memory | 84.2 | GPT-4o | [vendor; Redis reproduced 84.2](https://mastra.ai/research/observational-memory) |
| Mem0 (2026 algorithm) | 94.4 | not fully disclosed | [vendor](https://github.com/mem0ai/memory-benchmarks) |

Published search latencies (Mem0 paper, LoCoMo, hosted services incl. network): Mem0 p50 148 / p95 200 ms; Mem0 graph p50 476 / p95 657 ms; Zep (measured by Mem0) p50 513 / p95 778 ms; A-Mem p50 668 / p95 1485 ms; LangMem p50 17990 / p95 59820 ms.

